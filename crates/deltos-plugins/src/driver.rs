//! A driver plugin seen through the driver contract every built-in driver follows, so its
//! connections open, browse and run queries like any other.
//!
//! Each connection runs its own plugin instance. The requests it sends:
//!
//! | `method` | with | answers |
//! | --- | --- | --- |
//! | `connect` | `config` | `{"version": "...", "schemas": bool}` |
//! | `namespaces` | | `[{"path": [...], "kind": "database" \| "schema" \| "keyspace"}]` |
//! | `objects` | `namespace` | `[{"name": "...", "kind": "table" \| "view" \| "collection", "rows": n}]` |
//! | `describe` | `object` | `{"columns": [{"name", "type", "nullable", "primary_key"}]}` |
//! | `browse` | `object`, `offset`, `limit`, `sort` | a result |
//! | `count` | `object` | a number |
//! | `execute` | `statement`, `batch_size`, `namespace` | a result, with `cursor` while rows remain |
//! | `fetch` | `cursor` | `{"rows": [...], "cursor": ...}` |
//! | `close` | | anything |
//!
//! A result is `{"columns": [{"name", "type"}], "rows": [[value, ...]], "affected": n,
//! "more": bool}`. Values are JSON; `{"$base64": "..."}` is bytes, and any other array
//! or object is shown as JSON.

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use deltos_data::{
    BrowsePage, BrowseRequest, Capabilities, Column, Connection, ConnectionConfig, Driver,
    DriverKind, Error as DbError, ExecuteOptions, Namespace, NamespaceKind, ObjectEntry,
    ObjectInfo, ObjectKind, ObjectRef, Result as DbResult, Row, RowBatch, RowStream, Value,
    ValueKind,
};
use futures::future::BoxFuture;
use serde_json::{Value as Json, json};

use crate::manifest::Manifest;
use crate::runtime::Host;
use crate::worker::Worker;

/// Builds the host for a new connection's plugin instance.
pub type HostFactory = Arc<dyn Fn() -> Box<dyn Host> + Send + Sync>;

/// Most rows one answer may carry, whatever the plugin sends.
pub const MAX_ROWS: usize = 10_000;

/// Opens connections through a driver plugin.
pub struct PluginDriver {
    manifest: Arc<Manifest>,
    wasm: Arc<[u8]>,
    kind: DriverKind,
    host: HostFactory,
}

impl std::fmt::Debug for PluginDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginDriver")
            .field("plugin", &self.manifest.id)
            .finish_non_exhaustive()
    }
}

impl PluginDriver {
    /// `kind` is what the app calls plugin connections.
    pub fn new(
        manifest: Arc<Manifest>,
        wasm: Arc<[u8]>,
        kind: DriverKind,
        host: HostFactory,
    ) -> Self {
        Self {
            manifest,
            wasm,
            kind,
            host,
        }
    }
}

fn db_err(e: crate::Error) -> DbError {
    DbError::Query(e.to_string())
}

fn config_json(c: &ConnectionConfig) -> Json {
    json!({
        "host": c.host,
        "port": c.port,
        "user": c.user,
        "password": c.password,
        "database": c.database,
        "url": c.url,
        "options": c.options,
    })
}

/// Whether `request` narrows the rows, which version 1 of the interface cannot pass on:
/// an unfiltered page would look like a filtered one.
fn filtered(request: &BrowseRequest) -> bool {
    !request.filters.is_empty()
        || request
            .raw_where
            .as_ref()
            .is_some_and(|w| !w.trim().is_empty())
}

impl Driver for PluginDriver {
    fn kind(&self) -> DriverKind {
        self.kind
    }

    fn connect<'a>(
        &'a self,
        config: &'a ConnectionConfig,
    ) -> BoxFuture<'a, DbResult<Arc<dyn Connection>>> {
        Box::pin(async move {
            let worker = Worker::start(
                self.wasm.clone(),
                &self.manifest.id,
                (self.host)(),
                crate::runtime::MAX_MESSAGE,
            )
            .await
            .map_err(|e| DbError::Connect(e.to_string()))?;
            let info = worker
                .request(json!({"method": "connect", "config": config_json(config)}))
                .await
                .map_err(|e| DbError::Connect(e.to_string()))?;
            let language = match self.manifest.driver.as_ref().map(|d| d.language.as_str()) {
                Some("text") => "text",
                _ => "sql",
            };
            let label = self
                .manifest
                .driver
                .as_ref()
                .map_or(self.manifest.name.as_str(), |d| d.label.as_str());
            let version = info
                .get("version")
                .and_then(Json::as_str)
                .map_or_else(|| label.to_owned(), |v| format!("{label} {v}"));
            Ok(Arc::new(PluginConnection {
                worker,
                kind: self.kind,
                version,
                capabilities: Capabilities {
                    schemas: info.get("schemas").and_then(Json::as_bool).unwrap_or(false),
                    transactions: false,
                    edit_rows: false,
                    cancel: false,
                    language,
                    documents: false,
                },
            }) as Arc<dyn Connection>)
        })
    }
}

/// One open connection of a driver plugin.
pub struct PluginConnection {
    worker: Worker,
    kind: DriverKind,
    version: String,
    capabilities: Capabilities,
}

fn namespace_kind(s: &str) -> NamespaceKind {
    match s {
        "schema" => NamespaceKind::Schema,
        "keyspace" => NamespaceKind::Keyspace,
        _ => NamespaceKind::Database,
    }
}

fn object_kind(s: &str) -> ObjectKind {
    match s {
        "view" => ObjectKind::View,
        "collection" => ObjectKind::Collection,
        _ => ObjectKind::Table,
    }
}

fn object_kind_name(k: ObjectKind) -> &'static str {
    match k {
        ObjectKind::View | ObjectKind::MaterializedView => "view",
        ObjectKind::Collection => "collection",
        _ => "table",
    }
}

/// The kind of value a column holds, from the type name a plugin gives.
pub fn value_kind(type_name: &str) -> ValueKind {
    let t = type_name.to_ascii_lowercase();
    if t.contains("bool") {
        ValueKind::Bool
    } else if t.contains("int") || t == "long" || t == "serial" {
        ValueKind::Int
    } else if t.contains("float") || t.contains("double") || t == "real" {
        ValueKind::Float
    } else if t.contains("decimal") || t.contains("numeric") {
        ValueKind::Decimal
    } else if t.contains("json") || t == "map" || t == "list" || t == "object" {
        ValueKind::Json
    } else if t.contains("byte") || t.contains("blob") || t == "binary" {
        ValueKind::Bytes
    } else if t.contains("timestamp") || t.contains("datetime") {
        ValueKind::DateTime
    } else if t == "date" {
        ValueKind::Date
    } else if t == "time" {
        ValueKind::Time
    } else if t == "uuid" {
        ValueKind::Uuid
    } else {
        ValueKind::Text
    }
}

/// A plugin's JSON value as a cell value.
pub fn value(v: &Json) -> Value {
    match v {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => match n.as_i64() {
            Some(i) => Value::Int(i),
            None => n.as_f64().map_or(Value::Null, Value::Float),
        },
        Json::String(s) => Value::text(s.as_str()),
        Json::Object(o) if o.len() == 1 && o.contains_key("$base64") => o
            .get("$base64")
            .and_then(Json::as_str)
            .and_then(|b| B64.decode(b).ok())
            .map_or(Value::Null, |b| Value::Bytes(b.into())),
        other => Value::Json(other.to_string().into()),
    }
}

fn columns(v: &Json) -> Arc<[Column]> {
    v.get("columns")
        .and_then(Json::as_array)
        .map(|cols| {
            cols.iter()
                .map(|c| {
                    let name = c.get("name").and_then(Json::as_str).unwrap_or("?");
                    let ty = c.get("type").and_then(Json::as_str).unwrap_or("text");
                    let mut col = Column::new(name, ty, value_kind(ty));
                    col.nullable = c.get("nullable").and_then(Json::as_bool);
                    col.primary_key = c
                        .get("primary_key")
                        .and_then(Json::as_u64)
                        .and_then(|p| u16::try_from(p).ok());
                    col
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Rows, each cut or padded to `width` values, at most [`MAX_ROWS`].
fn rows(v: &Json, width: usize) -> Vec<Row> {
    v.get("rows")
        .and_then(Json::as_array)
        .map(|rows| {
            rows.iter()
                .take(MAX_ROWS)
                .map(|r| {
                    let cells = r.as_array().map(Vec::as_slice).unwrap_or(&[]);
                    (0..width)
                        .map(|i| cells.get(i).map_or(Value::Null, value))
                        .collect::<Vec<_>>()
                        .into_boxed_slice()
                })
                .collect()
        })
        .unwrap_or_default()
}

fn object_json(o: &ObjectRef) -> Json {
    json!({"namespace": o.namespace, "name": o.name, "kind": object_kind_name(o.kind)})
}

impl PluginConnection {
    async fn ask(&self, request: Json) -> DbResult<Json> {
        self.worker.request(request).await.map_err(db_err)
    }
}

impl Connection for PluginConnection {
    fn kind(&self) -> DriverKind {
        self.kind
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    fn server_version(&self) -> String {
        self.version.clone()
    }

    fn namespaces(&self) -> BoxFuture<'_, DbResult<Vec<Namespace>>> {
        Box::pin(async move {
            let v = self.ask(json!({"method": "namespaces"})).await?;
            Ok(v.as_array()
                .map(|list| {
                    list.iter()
                        .filter_map(|n| {
                            let path: Vec<String> = n
                                .get("path")?
                                .as_array()?
                                .iter()
                                .filter_map(|p| p.as_str().map(str::to_owned))
                                .collect();
                            (!path.is_empty()).then(|| Namespace {
                                path,
                                kind: namespace_kind(
                                    n.get("kind").and_then(Json::as_str).unwrap_or(""),
                                ),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default())
        })
    }

    fn objects<'a>(&'a self, namespace: &'a [String]) -> BoxFuture<'a, DbResult<Vec<ObjectEntry>>> {
        Box::pin(async move {
            let v = self
                .ask(json!({"method": "objects", "namespace": namespace}))
                .await?;
            Ok(v.as_array()
                .map(|list| {
                    list.iter()
                        .filter_map(|o| {
                            let name = o.get("name")?.as_str()?.to_owned();
                            Some(ObjectEntry {
                                object: ObjectRef {
                                    namespace: namespace.to_vec(),
                                    name,
                                    kind: object_kind(
                                        o.get("kind").and_then(Json::as_str).unwrap_or(""),
                                    ),
                                },
                                estimated_rows: o.get("rows").and_then(Json::as_u64),
                                size_bytes: None,
                                comment: o.get("comment").and_then(Json::as_str).map(Into::into),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default())
        })
    }

    fn describe<'a>(&'a self, object: &'a ObjectRef) -> BoxFuture<'a, DbResult<ObjectInfo>> {
        Box::pin(async move {
            let v = self
                .ask(json!({"method": "describe", "object": object_json(object)}))
                .await?;
            Ok(ObjectInfo {
                columns: columns(&v).to_vec(),
                comment: v.get("comment").and_then(Json::as_str).map(Into::into),
                ..ObjectInfo::default()
            })
        })
    }

    fn browse<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
    ) -> BoxFuture<'a, DbResult<BrowsePage>> {
        Box::pin(async move {
            if filtered(request) {
                return Err(DbError::Unsupported("filtering rows of a plugin database"));
            }
            let sort: Vec<Json> = request
                .sort
                .iter()
                .map(|s| {
                    json!({"column": s.column, "descending": matches!(s.direction, deltos_data::SortDirection::Descending)})
                })
                .collect();
            let v = self
                .ask(json!({
                    "method": "browse",
                    "object": object_json(object),
                    "offset": request.offset,
                    "limit": request.limit,
                    "sort": sort,
                }))
                .await?;
            let cols = columns(&v);
            let mut page_rows = rows(&v, cols.len());
            page_rows.truncate(request.limit as usize);
            Ok(BrowsePage {
                more: v.get("more").and_then(Json::as_bool).unwrap_or(false),
                columns: cols,
                rows: page_rows,
                last_key: None,
            })
        })
    }

    fn count<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
        _exact: bool,
    ) -> BoxFuture<'a, DbResult<u64>> {
        Box::pin(async move {
            if filtered(request) {
                return Err(DbError::Unsupported("filtering rows of a plugin database"));
            }
            let v = self
                .ask(json!({"method": "count", "object": object_json(object)}))
                .await?;
            v.as_u64().ok_or(DbError::Unsupported("counting rows"))
        })
    }

    fn execute<'a>(
        &'a self,
        statement: &'a str,
        options: &'a ExecuteOptions,
    ) -> BoxFuture<'a, DbResult<RowStream>> {
        Box::pin(async move {
            let v = self
                .ask(json!({
                    "method": "execute",
                    "statement": statement,
                    "batch_size": options.batch_size,
                    "namespace": options.namespace,
                }))
                .await?;
            let cols = columns(&v);
            let width = cols.len();
            let first = rows(&v, width);
            let cursor = v.get("cursor").filter(|c| !c.is_null()).cloned();
            let worker = self.worker.clone();
            // The first batch came with the answer; the rest are fetched as the grid asks.
            let state = (Some(first), cursor, worker);
            let batches =
                futures::stream::unfold(state, move |(first, cursor, worker)| async move {
                    if let Some(rows) = first {
                        return Some((Ok(RowBatch { rows }), (None, cursor, worker)));
                    }
                    let c = cursor?;
                    match worker
                        .request(json!({"method": "fetch", "cursor": c}))
                        .await
                    {
                        Ok(v) => {
                            let next = v.get("cursor").filter(|c| !c.is_null()).cloned();
                            let batch = rows(&v, width);
                            if batch.is_empty() && next.is_none() {
                                return None;
                            }
                            Some((Ok(RowBatch { rows: batch }), (None, next, worker)))
                        }
                        Err(e) => Some((Err(db_err(e)), (None, None, worker))),
                    }
                });
            Ok(RowStream {
                columns: cols,
                batches: Box::pin(batches),
                affected: v.get("affected").and_then(Json::as_u64),
                messages: v
                    .get("messages")
                    .and_then(Json::as_array)
                    .map(|m| {
                        m.iter()
                            .filter_map(|s| s.as_str().map(str::to_owned))
                            .take(100)
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.worker.request(json!({"method": "close"})).await.ok();
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_and_kinds() {
        assert_eq!(value(&json!(null)), Value::Null);
        assert_eq!(value(&json!(3)), Value::Int(3));
        assert_eq!(value(&json!(1.5)), Value::Float(1.5));
        assert_eq!(value(&json!("a")), Value::text("a"));
        assert_eq!(
            value(&json!({"$base64": "AQI="})),
            Value::Bytes(vec![1, 2].into())
        );
        assert_eq!(value(&json!({"$base64": "!!"})), Value::Null);
        assert_eq!(
            value(&json!([1, {"a": 2}])),
            Value::Json("[1,{\"a\":2}]".into())
        );
        assert_eq!(value(&json!(u64::MAX)), Value::Float(u64::MAX as f64));
        assert_eq!(value_kind("BIGINT"), ValueKind::Int);
        assert_eq!(value_kind("timestamp with time zone"), ValueKind::DateTime);
        assert_eq!(value_kind("whatever"), ValueKind::Text);
    }

    #[test]
    fn rows_are_squared_and_bounded() {
        let v = json!({"rows": [[1], [1, 2, 3], "junk"]});
        let r = rows(&v, 2);
        assert_eq!(r.len(), 3);
        assert_eq!(&*r[0], &[Value::Int(1), Value::Null]);
        assert_eq!(&*r[1], &[Value::Int(1), Value::Int(2)]);
        assert_eq!(&*r[2], &[Value::Null, Value::Null]);
        let many = json!({"rows": vec![json!([1]); MAX_ROWS + 5]});
        assert_eq!(rows(&many, 1).len(), MAX_ROWS);
        let c = columns(&json!({"columns": [{"name": "id", "type": "int", "primary_key": 0}, {}]}));
        assert_eq!(c[0].primary_key, Some(0));
        assert_eq!(c[1].name, "?");
    }
}
