//! The installed plugins, read once at start from the plugins folder, and what the app
//! gives them: read-only queries on the active connection for panels that may run them.
//! Which plugins are on is in the settings; see `deltos-plugins` for the sandbox.

use std::path::PathBuf;
use std::sync::Arc;

use deltos_data::{Connection, DriverKind, ExecuteOptions};
use deltos_plugins::host::QueryFn;
use deltos_plugins::{Broken, Installed};
use futures::StreamExt;
use gpui::{App, Global};
use parking_lot::Mutex;
use serde_json::{Value as Json, json};

/// What the plugins folder held at start.
#[derive(Default)]
pub struct Plugins {
    pub dir: Option<PathBuf>,
    pub installed: Vec<Installed>,
    pub broken: Vec<Broken>,
}

impl Global for Plugins {}

/// Reads the plugins folder: `DELTOS_PLUGINS` when set, else `plugins` beside the
/// settings. The demo reads none unless `DELTOS_PLUGINS` names a folder.
pub fn init(dir: Option<PathBuf>, demo: bool, cx: &mut App) {
    let dir = std::env::var_os("DELTOS_PLUGINS")
        .map(PathBuf::from)
        .or(if demo { None } else { dir });
    let (installed, broken) = dir
        .as_deref()
        .map(deltos_plugins::discover)
        .unwrap_or_default();
    for b in &broken {
        tracing::warn!("plugin in {} not loaded: {}", b.dir.display(), b.error);
    }
    cx.set_global(Plugins {
        dir,
        installed,
        broken,
    });
}

/// The installed plugin `id`, if there is one.
pub fn find<'a>(id: &str, cx: &'a App) -> Option<&'a Installed> {
    cx.try_global::<Plugins>()?
        .installed
        .iter()
        .find(|p| p.manifest.id == id)
}

/// Whether the person turned `manifest`'s plugin on, granting all it asks for now.
pub fn is_on(settings: &deltos_settings::Plugins, manifest: &deltos_plugins::Manifest) -> bool {
    settings.is_enabled(&manifest.id, &manifest.permissions.grants())
}

/// The connection a panel plugin's queries run on, kept current by the panel.
pub type QueryTarget = Arc<Mutex<Option<(Arc<dyn Connection>, DriverKind)>>>;

/// Most rows a plugin query returns.
const QUERY_ROWS: usize = 10_000;

/// Runs a plugin's query on `target`, refusing anything that could write. It blocks the
/// plugin's own thread, never the UI's.
pub fn query_fn(target: QueryTarget, runtime: tokio::runtime::Handle) -> QueryFn {
    Arc::new(move |sql, limit| {
        let Some((conn, kind)) = target.lock().clone() else {
            return Err("No connection is open.".into());
        };
        if !deltos_drivers::classify::assess(sql, kind).is_read_only() {
            return Err("Plugins may only run statements that read.".into());
        }
        let limit = (limit as usize).min(QUERY_ROWS);
        let sql = sql.to_owned();
        runtime.block_on(async move {
            let options = ExecuteOptions {
                batch_size: limit.clamp(1, 1000) as u32,
                namespace: None,
            };
            let mut stream = conn
                .execute(&sql, &options)
                .await
                .map_err(|e| e.to_string())?;
            let columns: Vec<Json> = stream
                .columns
                .iter()
                .map(|c| json!({"name": c.name, "type": c.type_name}))
                .collect();
            let mut rows: Vec<Json> = Vec::new();
            // Never read past the limit: the rest of the result is left unread.
            while rows.len() < limit {
                let Some(batch) = stream.batches.next().await else {
                    break;
                };
                let batch = batch.map_err(|e| e.to_string())?;
                for row in batch.rows {
                    if rows.len() >= limit {
                        break;
                    }
                    rows.push(Json::Array(row.iter().map(cell).collect()));
                }
            }
            Ok(json!({"columns": columns, "rows": rows}))
        })
    })
}

fn cell(v: &deltos_data::Value) -> Json {
    use deltos_data::Value;
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => json!(b),
        Value::Int(i) => json!(i),
        Value::Float(f) => json!(f),
        Value::Text(s) => json!(s.as_ref()),
        Value::Json(s) => serde_json::from_str(s).unwrap_or_else(|_| json!(s.as_ref())),
        Value::Bytes(b) => json!({ "$base64": base64_encode(b) }),
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_cells() {
        use deltos_data::Value;
        assert_eq!(cell(&Value::Json("{\"a\":1}".into())), json!({"a": 1}));
        assert_eq!(cell(&Value::Json("not json".into())), json!("not json"));
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn plugin_queries_only_read() {
        let target: QueryTarget = Arc::new(Mutex::new(None));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let q = query_fn(target.clone(), rt.handle().clone());
        assert_eq!(q("select 1", 10).unwrap_err(), "No connection is open.");
        let conn: Arc<dyn Connection> = Arc::new(crate::demo::DemoConnection::new());
        *target.lock() = Some((conn, DriverKind::Postgres));
        assert!(
            q("delete from orders", 10)
                .unwrap_err()
                .contains("only run statements that read")
        );
        let r = q("SELECT * FROM users LIMIT 1000", 3).unwrap();
        assert_eq!(r["rows"].as_array().unwrap().len(), 3);
        assert!(!r["columns"].as_array().unwrap().is_empty());
    }
}
