//! The installed plugins, read once at start from the plugins folder, and what the app
//! gives them: read-only queries on the active connection for panels that may run them.
//! Which plugins are on is in the settings; see `deltos-plugins` for the sandbox.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use deltos_data::{Connection, ConnectionConfig, DriverKind, ExecuteOptions};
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

/// What turning `plugin` on grants: its permissions, bound to its version and folder, so
/// a new version or another copy under the same id is off until turned on again.
pub fn asks(plugin: &Installed) -> Vec<String> {
    let mut asks = plugin.manifest.permissions.grants();
    asks.push(format!("version:{}", plugin.manifest.version));
    asks.push(format!("folder:{}", plugin.folder()));
    asks
}

/// Whether the person turned `plugin` on, granting all it asks for now.
pub fn is_on(settings: &deltos_settings::Plugins, plugin: &Installed) -> bool {
    settings.is_enabled(&plugin.manifest.id, &asks(plugin))
}

/// The session a panel plugin's queries go to, kept current by the panel.
#[derive(Clone)]
pub struct TargetSession {
    pub id: String,
    pub kind: DriverKind,
    pub conn: Arc<dyn Connection>,
    /// The config to open a read-only connection beside `conn` with, for plugin queries
    /// alone. `None` runs them on `conn`: the demo, a session that is already read-only,
    /// and databases without read-only sessions, where the statement check is the guard.
    pub reader_config: Option<ConnectionConfig>,
}

impl TargetSession {
    pub fn new(session: &crate::state::Session) -> Self {
        let in_memory = |c: &ConnectionConfig| {
            let path = c.url.as_deref().unwrap_or(&c.database);
            path.contains(":memory:") || path.contains("mode=memory")
        };
        let reader_config = match session.kind {
            _ if session.read_only || session.id == crate::state::DEMO_ID => None,
            DriverKind::Postgres | DriverKind::Mysql => Some(session.config.clone()),
            // A read-only reopen of an in-memory database would be another, empty one.
            DriverKind::Sqlite if !in_memory(&session.config) => Some(session.config.clone()),
            _ => None,
        }
        .map(|mut c| {
            c.options
                .retain(|(k, _)| !k.eq_ignore_ascii_case("read_only"));
            c.options.push(("read_only".into(), "true".into()));
            c
        });
        Self {
            id: session.id.clone(),
            kind: session.kind,
            conn: session.conn.clone(),
            reader_config,
        }
    }
}

/// Where one run of a panel plugin sends its queries.
#[derive(Default)]
pub struct Target {
    session: Option<TargetSession>,
    /// The read-only connection opened for `session`, by session id.
    reader: Option<(String, Arc<dyn Connection>)>,
    /// Set when the plugin is turned off: every later query is refused.
    revoked: bool,
}

impl Target {
    /// Points queries at `session`, or at nothing. A reader for another session closes.
    pub fn point(&mut self, session: Option<TargetSession>) {
        if self.revoked {
            return;
        }
        let id = session.as_ref().map(|s| s.id.as_str());
        if self.reader.as_ref().map(|(r, _)| r.as_str()) != id {
            self.reader = None;
        }
        self.session = session;
    }

    /// Refuses every query from now on and closes the reader.
    pub fn revoke(&mut self) {
        self.revoked = true;
        self.session = None;
        self.reader = None;
    }
}

pub type QueryTarget = Arc<Mutex<Target>>;

/// Most rows a plugin query returns.
const QUERY_ROWS: usize = 10_000;
/// About how many bytes of cells a plugin query returns before it stops reading.
const QUERY_BYTES: usize = 16 * 1024 * 1024;
/// Longest a plugin query runs, from opening the reader to the last row.
const QUERY_WAIT: Duration = Duration::from_secs(30);
/// Longest opening the read-only connection may take.
const READER_CONNECT: Duration = Duration::from_secs(20);

/// Runs a plugin's query on the session `target` points at, refusing anything that could
/// write. Where the database has read-only sessions, the query runs on a connection of
/// its own opened read-only, so the server refuses writes the statement check misses. It
/// blocks the plugin's own thread, never the UI's.
pub fn query_fn(target: QueryTarget, runtime: tokio::runtime::Handle) -> QueryFn {
    Arc::new(move |sql, limit| {
        let (session, reader) = {
            let t = target.lock();
            if t.revoked {
                return Err("This plugin was turned off.".into());
            }
            let Some(session) = t.session.clone() else {
                return Err("No connection is open.".into());
            };
            let reader = t
                .reader
                .as_ref()
                .filter(|(id, _)| *id == session.id)
                .map(|(_, c)| c.clone());
            (session, reader)
        };
        if !deltos_drivers::classify::assess(sql, session.kind).is_read_only() {
            return Err("Plugins may only run statements that read.".into());
        }
        let limit = (limit as usize).min(QUERY_ROWS);
        let sql = sql.to_owned();
        let target = target.clone();
        let job = async move {
            let conn = match (reader, &session.reader_config) {
                (Some(c), _) => c,
                (None, None) => session.conn.clone(),
                (None, Some(config)) => {
                    let driver = deltos_drivers::driver(session.kind)
                        .ok_or("This database is not supported in this build.")?;
                    let conn = tokio::time::timeout(READER_CONNECT, driver.connect(config))
                        .await
                        .map_err(|_| "The read-only connection did not open in time.")?
                        .map_err(|e| e.to_string())?;
                    let mut t = target.lock();
                    if t.revoked {
                        return Err("This plugin was turned off.".into());
                    }
                    if t.session.as_ref().is_some_and(|s| s.id == session.id) {
                        t.reader = Some((session.id.clone(), conn.clone()));
                    }
                    conn
                }
            };
            read_rows(conn, &sql, limit).await
        };
        runtime.block_on(async move {
            tokio::time::timeout(QUERY_WAIT, job)
                .await
                .unwrap_or_else(|_| Err("The query took longer than 30 seconds.".into()))
        })
    })
}

/// The first `limit` rows of `sql`, stopping early past [`QUERY_BYTES`].
async fn read_rows(conn: Arc<dyn Connection>, sql: &str, limit: usize) -> Result<Json, String> {
    let options = ExecuteOptions {
        batch_size: limit.clamp(1, 1000) as u32,
        namespace: None,
    };
    let mut stream = conn
        .execute(sql, &options)
        .await
        .map_err(|e| e.to_string())?;
    let columns: Vec<Json> = stream
        .columns
        .iter()
        .map(|c| json!({"name": c.name, "type": c.type_name}))
        .collect();
    let mut rows: Vec<Json> = Vec::new();
    let mut bytes = 0usize;
    let mut truncated = false;
    // Never read past the limit: the rest of the result is left unread.
    'read: while rows.len() < limit {
        let Some(batch) = stream.batches.next().await else {
            break;
        };
        let batch = batch.map_err(|e| e.to_string())?;
        for row in batch.rows {
            if rows.len() >= limit {
                break 'read;
            }
            bytes += row.iter().map(cell_size).sum::<usize>();
            if bytes > QUERY_BYTES {
                truncated = true;
                break 'read;
            }
            rows.push(Json::Array(row.iter().map(cell).collect()));
        }
    }
    Ok(json!({"columns": columns, "rows": rows, "truncated": truncated}))
}

/// About how many bytes `v` takes as JSON.
fn cell_size(v: &deltos_data::Value) -> usize {
    use deltos_data::Value;
    match v {
        Value::Text(s) | Value::Json(s) => s.len() + 8,
        Value::Bytes(b) => b.len() * 4 / 3 + 16,
        _ => 8,
    }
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
        let target: QueryTarget = Arc::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let q = query_fn(target.clone(), rt.handle().clone());
        assert_eq!(q("select 1", 10).unwrap_err(), "No connection is open.");
        let conn: Arc<dyn Connection> = Arc::new(crate::demo::DemoConnection::new());
        target.lock().point(Some(TargetSession {
            id: "demo".into(),
            kind: DriverKind::Postgres,
            conn,
            reader_config: None,
        }));
        assert!(
            q("delete from orders", 10)
                .unwrap_err()
                .contains("only run statements that read")
        );
        let r = q("SELECT * FROM users LIMIT 1000", 3).unwrap();
        assert_eq!(r["rows"].as_array().unwrap().len(), 3);
        assert!(!r["columns"].as_array().unwrap().is_empty());
        assert_eq!(r["truncated"], json!(false));
        target.lock().revoke();
        assert!(q("select 1", 1).unwrap_err().contains("turned off"));
        target.lock().point(None);
        assert!(q("select 1", 1).unwrap_err().contains("turned off"));
    }
}
