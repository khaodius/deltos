//! Redis, and servers that speak its protocol (Valkey, KeyDB, Dragonfly), through
//! redis-rs.
//!
//! # How keys look like tables
//!
//! Each logical database (`0` to `15` by default) is a namespace. Inside one, every key
//! pattern is an object: `*` for all keys, and one `prefix:*` per first segment of the key
//! names seen in a sample, so `user:1`, `user:2` and `session:9` give `user:*` and
//! `session:*`. Browsing a pattern lists its keys as rows of `key`, `type`, `ttl` (seconds,
//! NULL when the key does not expire), `size` (length or number of members) and `value`: a
//! string's text, or the first [`PREVIEW_ITEMS`] members of a list, set, sorted set, hash
//! or stream as JSON.
//!
//! Keys are read with `SCAN`, never `KEYS`, so a database of any size is listed without
//! blocking the server. A page remembers the `SCAN` cursor it ended on and how far into
//! that cursor's batch, and the next page carries on from there. Rows come in `SCAN`'s
//! order, which cannot be sorted; the filter bar works on `key`, `type`, `ttl` and `size`,
//! and the raw condition is a `MATCH` pattern.
//!
//! In the table view, a string's value, any key's TTL and the key's name can be edited,
//! keys added as strings and deleted. Everything else is a command in the editor, typed
//! as for `redis-cli` (see [`command`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use ::redis as rd;
use deltos_data::{
    BrowsePage, BrowseRequest, CancelHandle, Capabilities, Column, Connection, ConnectionConfig,
    Driver, DriverKind, Error, ExecuteOptions, Filter, FilterOp, Index, Namespace, NamespaceKind,
    ObjectEntry, ObjectInfo, ObjectKind, ObjectRef, Result, Row, RowBatch, RowEdit, RowStream,
    TlsMode, Value, ValueKind,
};
use futures::future::BoxFuture;
use rd::IntoConnectionInfo;
use rd::aio::MultiplexedConnection;
use tokio::runtime::Handle;
use tokio::sync::Mutex;

use crate::{runtime, util};

pub mod command;
#[cfg(test)]
mod tests;

/// Members of a collection shown in the `value` column.
pub const PREVIEW_ITEMS: usize = 20;
/// Bytes of a string shown in the `value` column.
pub const PREVIEW_BYTES: usize = 64 * 1024;
/// Keys asked of each `SCAN` call.
const SCAN_COUNT: usize = 1000;
/// Keys sampled to find the prefix groups of a database.
const SAMPLE_KEYS: usize = 10_000;
/// Prefix groups listed at most, the largest first.
const MAX_GROUPS: usize = 200;

/// The pattern that stands for every key.
pub const ALL_KEYS: &str = "*";

/// Commands that would hold the connection forever.
const REFUSED: &[&str] = &[
    "SUBSCRIBE",
    "PSUBSCRIBE",
    "SSUBSCRIBE",
    "MONITOR",
    "SYNC",
    "PSYNC",
];

/// Opens Redis connections. `ConnectionConfig::database` is the database number to open
/// first. TLS `require` and `verify-full` connect with `rediss://`; `require` skips the
/// certificate check, as it does for the other drivers.
#[derive(Debug, Clone, Copy, Default)]
pub struct RedisDriver;

impl Driver for RedisDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Redis
    }

    fn connect<'a>(
        &'a self,
        config: &'a ConnectionConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn Connection>>> {
        Box::pin(async move {
            let connection = RedisConnection::open(config).await?;
            Ok(Arc::new(connection) as Arc<dyn Connection>)
        })
    }
}

/// How long the editor's session waits for a reply before it gives up and reconnects.
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);

/// How redis-rs connects for `config`: the URL's address and credentials when there is a
/// URL, with the form's user and password filling the gaps, else the form's fields. `tls`
/// asks for TLS where the address does not already have it. The database is chosen per
/// connection, so this names database 0.
pub(crate) fn connection_info(
    config: &ConnectionConfig,
    resp3: bool,
    tls: bool,
) -> Result<rd::ConnectionInfo> {
    let base = match config
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        // The URL itself is not echoed: it can hold a password.
        Some(url) => url
            .into_connection_info()
            .map_err(|e| Error::Connect(format!("The Redis URL could not be read: {e}")))?,
        None => {
            let host = match config.host.trim() {
                "" => "127.0.0.1".to_string(),
                h => h.trim_start_matches('[').trim_end_matches(']').to_string(),
            };
            rd::ConnectionAddr::Tcp(host, config.port.unwrap_or(6379))
                .into_connection_info()
                .map_err(connect_error)?
        }
    };
    let addr = match base.addr().clone() {
        rd::ConnectionAddr::Tcp(host, port) if tls => rd::ConnectionAddr::TcpTls {
            host,
            port,
            insecure: config.tls != TlsMode::VerifyFull,
            tls_params: None,
        },
        rd::ConnectionAddr::TcpTls {
            host,
            port,
            insecure,
            tls_params,
        } => rd::ConnectionAddr::TcpTls {
            host,
            port,
            insecure: insecure || config.tls == TlsMode::Require,
            tls_params,
        },
        other => other,
    };
    let mut redis = base
        .redis_settings()
        .clone()
        .set_db(0)
        .set_protocol(if resp3 {
            rd::ProtocolVersion::RESP3
        } else {
            rd::ProtocolVersion::RESP2
        });
    if redis.username().is_none() && !config.user.trim().is_empty() {
        redis = redis.set_username(config.user.trim());
    }
    if redis.password().is_none()
        && let Some(password) = config.password.as_deref().filter(|p| !p.is_empty())
    {
        redis = redis.set_password(password);
    }
    Ok(base.set_addr(addr).set_redis_settings(redis))
}

/// Whether to try TLS, in order: the URL's own choice when it names `rediss://`, else the
/// TLS setting. Redis does not offer TLS on a plain port, and a plain server never answers
/// a TLS greeting, so "prefer" tries plain first; a TLS-only server closes a plain
/// connection at once.
fn tls_attempts(config: &ConnectionConfig) -> &'static [bool] {
    let url_tls = config
        .url
        .as_deref()
        .and_then(|u| u.trim().split_once("://"))
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    match (url_tls.as_deref(), config.tls) {
        (Some("rediss" | "valkeys"), _) => &[false],
        (Some(s), _) if s.contains("unix") => &[false],
        (_, TlsMode::Require | TlsMode::VerifyFull) => &[true],
        (_, TlsMode::Disable) => &[false],
        (Some(_), TlsMode::Prefer) => &[false],
        (None, TlsMode::Prefer) => &[false, true],
    }
}

/// The database number a config or URL names, 0 when it names none.
fn first_database(config: &ConnectionConfig) -> i64 {
    let from_url = config.url.as_deref().and_then(|url| {
        let rest = url.split_once("://")?.1;
        let path = rest.split(['?', '#']).next()?.split_once('/')?.1;
        path.trim_matches('/').parse().ok()
    });
    from_url
        .or_else(|| config.database.trim().parse().ok())
        .unwrap_or(0)
}

/// The editor's connection: opened when first needed, and again after it broke.
struct Session {
    conn: Option<MultiplexedConnection>,
    /// The database the connection has selected.
    selected: i64,
}

/// An open Redis server.
pub struct RedisConnection {
    handle: Handle,
    client: rd::Client,
    /// One connection per database, for the sidebar and the table view.
    databases: Arc<Mutex<Vec<(i64, MultiplexedConnection)>>>,
    session: Arc<Mutex<Session>>,
    /// The editor connection's `CLIENT ID`, for Stop; 0 when unknown.
    session_id: Arc<AtomicI64>,
    /// Set by Stop, so the broken reply reads as stopped.
    stopped: Arc<AtomicBool>,
    first: i64,
    version: String,
    database_count: i64,
}

/// A failed command; a connection that broke or timed out is [`Error::Other`], so the
/// caller drops it.
fn error(e: rd::RedisError) -> Error {
    if broken(&e) {
        Error::Other(format!("the connection to the server broke: {e}"))
    } else {
        Error::Query(e.to_string())
    }
}

fn connect_error(e: rd::RedisError) -> Error {
    Error::Connect(e.to_string())
}

fn async_config(timeout: Option<Duration>) -> rd::AsyncConnectionConfig {
    rd::AsyncConnectionConfig::new()
        .set_connection_timeout(Some(Duration::from_secs(15)))
        .set_response_timeout(timeout)
}

/// Whether the connection behind `e` can no longer be trusted to be in step.
fn broken(e: &rd::RedisError) -> bool {
    e.is_timeout() || e.is_io_error() || e.is_connection_dropped() || e.is_unrecoverable_error()
}

/// Selects database `db`. Inside an open `MULTI` the server only queues the `SELECT`, so
/// the block is discarded and the statement refused.
async fn select(conn: &mut MultiplexedConnection, db: i64) -> Result<()> {
    let reply: rd::Value = rd::cmd("SELECT")
        .arg(db)
        .query_async(conn)
        .await
        .map_err(error)?;
    match reply {
        rd::Value::Okay => Ok(()),
        rd::Value::SimpleString(s) if s.eq_ignore_ascii_case("OK") => Ok(()),
        _ => {
            let _ = rd::cmd("DISCARD").query_async::<rd::Value>(conn).await;
            Err(Error::Query(
                "A MULTI block was left open, so it was discarded. Run MULTI and EXEC in one statement."
                    .into(),
            ))
        }
    }
}

impl RedisConnection {
    pub async fn open(config: &ConnectionConfig) -> Result<Self> {
        let handle = runtime::handle()?;
        let config = config.clone();
        runtime::spawn(&handle.clone(), async move {
            // RESP3 tells maps and sets apart from lists; servers before Redis 6 only
            // speak RESP2.
            let mut last = None;
            for &tls in tls_attempts(&config) {
                for resp3 in [true, false] {
                    let client = rd::Client::open(connection_info(&config, resp3, tls)?)
                        .map_err(connect_error)?;
                    match client
                        .get_multiplexed_async_connection_with_config(&async_config(Some(
                            REPLY_TIMEOUT,
                        )))
                        .await
                    {
                        Ok(session) => {
                            return Self::finish(handle, client, session, &config).await;
                        }
                        // RESP2 only helps a server that answered and refused RESP3; one
                        // that did not answer will not answer RESP2 either.
                        Err(e) if broken(&e) => {
                            last = Some(e);
                            break;
                        }
                        Err(e) => last = Some(e),
                    }
                }
            }
            Err(last.map_or(Error::Closed, connect_error))
        })
        .await
    }

    async fn finish(
        handle: Handle,
        client: rd::Client,
        mut session: MultiplexedConnection,
        config: &ConnectionConfig,
    ) -> Result<Self> {
        // Under RESP2 nothing is sent at connect that needs a password; PING tells.
        if let Err(e) = rd::cmd("PING").query_async::<rd::Value>(&mut session).await
            && e.code() != Some("NOPERM")
        {
            return Err(connect_error(e));
        }
        let first = first_database(config);
        if first != 0 {
            select(&mut session, first).await.map_err(|e| match e {
                Error::Query(m) => Error::Connect(m),
                other => other,
            })?;
        }
        let info: String = rd::cmd("INFO")
            .query_async(&mut session)
            .await
            .unwrap_or_default();
        let field = |name: &str| {
            info.lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
                .map(|v| v.trim().to_string())
        };
        if field("cluster_enabled").as_deref() == Some("1") {
            return Err(Error::Connect(
                "This is a Redis Cluster node. Deltos reads standalone servers and replicas; connect to a server outside the cluster."
                    .into(),
            ));
        }
        let version = match (field("valkey_version"), field("redis_version")) {
            (Some(v), _) => format!("Valkey {v}"),
            (None, Some(v)) => format!("Redis {v}"),
            _ => "Redis".to_string(),
        };
        // CONFIG may be renamed or refused by ACLs; 16 is the default.
        let database_count = rd::cmd("CONFIG")
            .arg("GET")
            .arg("databases")
            .query_async::<rd::Value>(&mut session)
            .await
            .ok()
            .and_then(|v| match v {
                rd::Value::Map(pairs) => pairs.into_iter().next().map(|(_, v)| v),
                rd::Value::Array(items) => items.into_iter().nth(1),
                _ => None,
            })
            .and_then(|v| text_of(&v)?.parse().ok())
            .filter(|n: &i64| *n > 0)
            .unwrap_or(16);
        let id = client_id(&mut session).await;
        Ok(Self {
            handle,
            client,
            databases: Arc::new(Mutex::new(Vec::new())),
            session: Arc::new(Mutex::new(Session {
                conn: Some(session),
                selected: first,
            })),
            session_id: Arc::new(AtomicI64::new(id)),
            stopped: Arc::new(AtomicBool::new(false)),
            first,
            version,
            database_count,
        })
    }

    /// Runs `job` with the metadata connection of database `db`, on the runtime.
    fn with_db<T, F, Fut>(&self, db: i64, job: F) -> BoxFuture<'static, Result<T>>
    where
        T: Send + 'static,
        F: FnOnce(MultiplexedConnection) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        let client = self.client.clone();
        let databases = self.databases.clone();
        runtime::spawn(&self.handle, async move {
            let conn = {
                let mut list = databases.lock().await;
                match list.iter().find(|(d, _)| *d == db) {
                    Some((_, conn)) => conn.clone(),
                    None => {
                        let mut conn = client
                            .get_multiplexed_async_connection_with_config(&async_config(Some(
                                Duration::from_secs(60),
                            )))
                            .await
                            .map_err(error)?;
                        if db != 0 {
                            select(&mut conn, db).await?;
                        }
                        list.push((db, conn.clone()));
                        conn
                    }
                }
            };
            let result = job(conn).await;
            // A connection that timed out may answer the old request next; start over.
            if let Err(Error::Other(_)) = &result {
                databases.lock().await.retain(|(d, _)| *d != db);
            }
            result
        })
    }
}

/// The connection's `CLIENT ID`, or 0 when the server does not say.
async fn client_id(conn: &mut MultiplexedConnection) -> i64 {
    rd::cmd("CLIENT")
        .arg("ID")
        .query_async(conn)
        .await
        .unwrap_or(0)
}

/// The database number of a namespace path.
fn database_of(namespace: &[String], default: i64) -> Result<i64> {
    match namespace.first() {
        None => Ok(default),
        Some(n) => n
            .trim()
            .parse()
            .map_err(|_| Error::Query(format!("“{n}” is not a Redis database number."))),
    }
}

/// Why the editor will not send `command`, if it will not: it would keep the connection
/// waiting forever, end it, or change how it speaks.
fn refusal(command: &command::Command) -> Option<String> {
    let name = command.name();
    let arg = |i: usize| -> Option<String> {
        command
            .args
            .get(i)
            .map(|a| String::from_utf8_lossy(a).to_ascii_uppercase())
    };
    let forever = |timeout: Option<String>| {
        timeout.is_some_and(|t| t.trim().parse::<f64>().is_ok_and(|t| t <= 0.0))
    };
    let last = command.args.len().checked_sub(1).and_then(arg);
    let waits_forever = match name.as_str() {
        "BLPOP" | "BRPOP" | "BZPOPMIN" | "BZPOPMAX" | "BRPOPLPUSH" | "BLMOVE" => forever(last),
        // BLMPOP timeout numkeys key ...; WAIT numreplicas timeout.
        "BLMPOP" | "BZMPOP" => forever(arg(1)),
        "WAIT" => forever(arg(2)),
        "WAITAOF" => forever(arg(3)),
        "XREAD" | "XREADGROUP" => {
            let at = command
                .args
                .iter()
                .position(|a| a.eq_ignore_ascii_case(b"BLOCK"));
            at.is_some_and(|i| forever(arg(i + 1)))
        }
        _ => false,
    };
    if waits_forever {
        return Some(format!(
            "{name} with a timeout of 0 waits forever. Give it a timeout in seconds."
        ));
    }
    let message = match (name.as_str(), arg(1).as_deref()) {
        (n, _) if REFUSED.contains(&n) => {
            "keeps the connection waiting for messages, which the editor cannot show. Use redis-cli for it."
        }
        ("QUIT" | "RESET" | "HELLO", _) | ("CLIENT", Some("REPLY")) => {
            "changes the editor's own connection, which Deltos manages. Use redis-cli for it."
        }
        _ => return None,
    };
    Some(format!("{name} {message}"))
}

/// Stops the editor's command by closing its connection on the server.
struct Stop {
    client: rd::Client,
    id: Arc<AtomicI64>,
    stopped: Arc<AtomicBool>,
    handle: Handle,
}

impl CancelHandle for Stop {
    fn cancel(&self) -> BoxFuture<'static, Result<()>> {
        let id = self.id.load(Ordering::SeqCst);
        if id == 0 {
            return Box::pin(async {
                Err(Error::Query(
                    "The server did not give the editor's connection an id, so it cannot be stopped."
                        .into(),
                ))
            });
        }
        self.stopped.store(true, Ordering::SeqCst);
        let client = self.client.clone();
        runtime::spawn(&self.handle, async move {
            let mut conn = client
                .get_multiplexed_async_connection_with_config(&async_config(Some(
                    Duration::from_secs(10),
                )))
                .await
                .map_err(error)?;
            rd::cmd("CLIENT")
                .arg("KILL")
                .arg("ID")
                .arg(id)
                .query_async::<rd::Value>(&mut conn)
                .await
                .map_err(error)?;
            Ok(())
        })
    }
}

impl Connection for RedisConnection {
    fn kind(&self) -> DriverKind {
        DriverKind::Redis
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            schemas: false,
            transactions: false,
            edit_rows: true,
            cancel: true,
            language: "redis",
            documents: false,
        }
    }

    fn server_version(&self) -> String {
        self.version.clone()
    }

    fn namespaces(&self) -> BoxFuture<'_, Result<Vec<Namespace>>> {
        let count = self.database_count;
        Box::pin(async move {
            Ok((0..count)
                .map(|n| Namespace {
                    path: vec![n.to_string()],
                    kind: NamespaceKind::Database,
                })
                .collect())
        })
    }

    fn objects<'a>(&'a self, namespace: &'a [String]) -> BoxFuture<'a, Result<Vec<ObjectEntry>>> {
        let db = match database_of(namespace, self.first) {
            Ok(db) => db,
            Err(e) => return Box::pin(async { Err(e) }),
        };
        self.with_db(
            db,
            move |mut conn| async move { objects(&mut conn, db).await },
        )
    }

    fn describe<'a>(&'a self, object: &'a ObjectRef) -> BoxFuture<'a, Result<ObjectInfo>> {
        let db = database_of(&object.namespace, self.first);
        Box::pin(async move {
            db?;
            Ok(ObjectInfo {
                columns: columns().to_vec(),
                indexes: vec![Index {
                    name: "key".into(),
                    columns: vec!["key".into()],
                    unique: true,
                    primary: true,
                    method: None,
                    constraint: true,
                }],
                comment: Some(if object.name == ALL_KEYS {
                    "All keys".to_string()
                } else {
                    format!("Keys matching {}", object.name)
                }),
                ..ObjectInfo::default()
            })
        })
    }

    fn browse<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
    ) -> BoxFuture<'a, Result<BrowsePage>> {
        let db = match database_of(&object.namespace, self.first) {
            Ok(db) => db,
            Err(e) => return Box::pin(async { Err(e) }),
        };
        let pattern = pattern_of(&object.name, request);
        let request = request.clone();
        self.with_db(db, move |mut conn| async move {
            browse(&mut conn, &pattern, &request).await
        })
    }

    fn count<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
        exact: bool,
    ) -> BoxFuture<'a, Result<u64>> {
        let db = match database_of(&object.namespace, self.first) {
            Ok(db) => db,
            Err(e) => return Box::pin(async { Err(e) }),
        };
        let pattern = pattern_of(&object.name, request);
        let request = request.clone();
        self.with_db(db, move |mut conn| async move {
            count(&mut conn, &pattern, &request, exact).await
        })
    }

    fn execute<'a>(
        &'a self,
        statement: &'a str,
        options: &'a ExecuteOptions,
    ) -> BoxFuture<'a, Result<RowStream>> {
        let session = self.session.clone();
        let client = self.client.clone();
        let session_id = self.session_id.clone();
        let stopped = self.stopped.clone();
        let statement = statement.to_string();
        let namespace = options.namespace.clone();
        let batch_size = options.batch_size.max(1) as usize;
        runtime::spawn(&self.handle, async move {
            let commands = command::parse(&statement).map_err(Error::Query)?;
            // Nothing runs when any line would be refused.
            if let Some(message) = commands.iter().find_map(refusal) {
                return Err(Error::Query(message));
            }
            let mut guard = session.lock().await;
            // A Stop that came after the last statement ended closed the idle connection.
            if stopped.swap(false, Ordering::SeqCst) {
                guard.conn = None;
            }
            let mut conn = match guard.conn.clone() {
                Some(conn) => conn,
                None => {
                    let mut conn = client
                        .get_multiplexed_async_connection_with_config(&async_config(Some(
                            REPLY_TIMEOUT,
                        )))
                        .await
                        .map_err(error)?;
                    if guard.selected != 0 {
                        select(&mut conn, guard.selected).await?;
                    }
                    session_id.store(client_id(&mut conn).await, Ordering::SeqCst);
                    guard.conn = Some(conn.clone());
                    conn
                }
            };
            // The database is chosen for every statement that names one, so nothing a
            // statement did before (MULTI, RESET, SWAPDB) can send it elsewhere.
            if let Some(db) = namespace
                .as_deref()
                .filter(|n| !n.is_empty())
                .map(|n| database_of(n, guard.selected))
                .transpose()?
            {
                if let Err(e) = select(&mut conn, db).await {
                    if matches!(e, Error::Other(_)) {
                        guard.conn = None;
                    }
                    return Err(e);
                }
                guard.selected = db;
            }
            let mut last = None;
            for command in &commands {
                let name = command.name();
                let mut cmd = rd::cmd(&String::from_utf8_lossy(&command.args[0]));
                for arg in &command.args[1..] {
                    cmd.arg(arg.as_slice());
                }
                let reply: rd::Value = match cmd.query_async(&mut conn).await {
                    Ok(reply) => reply,
                    Err(e) => {
                        if broken(&e) {
                            guard.conn = None;
                        }
                        if stopped.swap(false, Ordering::SeqCst) {
                            return Err(Error::Cancelled);
                        }
                        return Err(error(e).in_statement(&statement[command.range.clone()]));
                    }
                };
                if name == "SELECT"
                    && matches!(reply, rd::Value::Okay)
                    && let Some(db) = command
                        .args
                        .get(1)
                        .and_then(|a| std::str::from_utf8(a).ok()?.parse().ok())
                {
                    guard.selected = db;
                }
                last = Some(reply);
            }
            Ok(match last {
                Some(reply) => reply_stream(reply, batch_size),
                None => RowStream::affected(None),
            })
        })
    }

    fn apply_edits<'a>(
        &'a self,
        object: &'a ObjectRef,
        edits: &'a [RowEdit],
    ) -> BoxFuture<'a, Result<u64>> {
        let db = match database_of(&object.namespace, self.first) {
            Ok(db) => db,
            Err(e) => return Box::pin(async { Err(e) }),
        };
        let edits = edits.to_vec();
        let client = self.client.clone();
        runtime::spawn(&self.handle, async move {
            // A connection of its own: WATCH and MULTI hold state that a shared one would
            // mix with other requests.
            let mut conn = client
                .get_multiplexed_async_connection_with_config(&async_config(Some(
                    Duration::from_secs(60),
                )))
                .await
                .map_err(error)?;
            if db != 0 {
                select(&mut conn, db).await?;
            }
            apply_edits(&mut conn, &edits).await
        })
    }

    fn cancel_handle(&self) -> Option<Arc<dyn CancelHandle>> {
        Some(Arc::new(Stop {
            client: self.client.clone(),
            id: self.session_id.clone(),
            stopped: self.stopped.clone(),
            handle: self.handle.clone(),
        }))
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

// ---------------------------------------------------------------------------------------
// Replies.

fn text_of(value: &rd::Value) -> Option<String> {
    match value {
        rd::Value::BulkString(b) => Some(String::from_utf8_lossy(b).into_owned()),
        rd::Value::SimpleString(s) => Some(s.clone()),
        rd::Value::VerbatimString { text, .. } => Some(text.clone()),
        rd::Value::Int(n) => Some(n.to_string()),
        rd::Value::Okay => Some("OK".into()),
        _ => None,
    }
}

/// A reply as a cell: scalars as themselves, nested replies as JSON.
pub(crate) fn cell(value: &rd::Value) -> Value {
    match value {
        rd::Value::Nil => Value::Null,
        rd::Value::Int(n) => Value::Int(*n),
        rd::Value::BulkString(b) => match std::str::from_utf8(b) {
            Ok(s) => Value::Text(s.into()),
            Err(_) => Value::Bytes(b.clone().into()),
        },
        rd::Value::SimpleString(s) => Value::Text(s.as_str().into()),
        rd::Value::Okay => Value::text("OK"),
        rd::Value::Double(f) => Value::Float(*f),
        rd::Value::Boolean(b) => Value::Bool(*b),
        rd::Value::VerbatimString { text, .. } => Value::Text(text.as_str().into()),
        rd::Value::ServerError(e) => Value::Text(format!("{e:?}").into()),
        rd::Value::Array(_)
        | rd::Value::Set(_)
        | rd::Value::Map(_)
        | rd::Value::Push { .. }
        | rd::Value::Attribute { .. } => Value::Json(json(value).into()),
        other => Value::Text(format!("{other:?}").into()),
    }
}

/// A reply as compact JSON. Maps become objects, binary strings `\x`-prefixed hex.
pub(crate) fn json(value: &rd::Value) -> String {
    let mut out = String::new();
    push_json(&mut out, value);
    out
}

fn push_json(out: &mut String, value: &rd::Value) {
    let string = |out: &mut String, s: &str| {
        out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()))
    };
    match value {
        rd::Value::Nil => out.push_str("null"),
        rd::Value::Int(n) => out.push_str(&n.to_string()),
        rd::Value::Double(f) if f.is_finite() => out.push_str(&f.to_string()),
        rd::Value::Double(f) => string(out, &util::float_text(*f)),
        rd::Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        rd::Value::BulkString(b) => match std::str::from_utf8(b) {
            Ok(s) => string(out, s),
            Err(_) => {
                let mut hex = String::from("\\x");
                util::push_hex(&mut hex, b);
                string(out, &hex);
            }
        },
        rd::Value::Array(items) | rd::Value::Set(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json(out, item);
            }
            out.push(']');
        }
        rd::Value::Push { data, .. } => push_json(out, &rd::Value::Array(data.clone())),
        rd::Value::Attribute { data, .. } => push_json(out, data),
        rd::Value::Map(pairs) => {
            out.push('{');
            for (i, (k, v)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                string(out, &text_of(k).unwrap_or_else(|| json(k)));
                out.push(':');
                push_json(out, v);
            }
            out.push('}');
        }
        other => match text_of(other) {
            Some(s) => string(out, &s),
            None => string(out, &format!("{other:?}")),
        },
    }
}

/// Rows of a command's reply shown at most; the server sends the whole reply, so a
/// `KEYS *` or `HGETALL` on a huge key is cut here rather than kept.
pub const MAX_REPLY_ROWS: usize = 100_000;

/// The result grid for a command's reply: a list as one row per item, a map as key and
/// value columns, anything else as one cell. Rows go out in batches of `batch_size`.
pub(crate) fn reply_stream(reply: rd::Value, batch_size: usize) -> RowStream {
    let total;
    let (columns, rows): (Vec<Column>, Vec<Row>) = match reply {
        rd::Value::Map(pairs) => {
            total = pairs.len();
            (
                vec![
                    Column::new("key", "", ValueKind::Text),
                    Column::new("value", "", ValueKind::Text),
                ],
                pairs
                    .into_iter()
                    .take(MAX_REPLY_ROWS)
                    .map(|(k, v)| util::row(vec![cell(&k), cell(&v)]))
                    .collect(),
            )
        }
        rd::Value::Array(items) | rd::Value::Set(items) => {
            total = items.len();
            (
                vec![Column::new("value", "", ValueKind::Text)],
                items
                    .into_iter()
                    .take(MAX_REPLY_ROWS)
                    .map(|v| util::row(vec![cell(&v)]))
                    .collect(),
            )
        }
        other => {
            total = 1;
            (
                vec![Column::new("result", "", ValueKind::Text)],
                vec![util::row(vec![cell(&other)])],
            )
        }
    };
    let mut messages = Vec::new();
    if total > rows.len() {
        messages.push(format!(
            "Showing the first {} of {total} items. Use SCAN, HSCAN, SSCAN, ZSCAN or a range to read the rest.",
            rows.len()
        ));
    }
    let size = batch_size.max(1);
    let mut rows = rows.into_iter();
    let batches = std::iter::from_fn(move || {
        let batch: Vec<Row> = rows.by_ref().take(size).collect();
        (!batch.is_empty()).then_some(Ok(RowBatch { rows: batch }))
    });
    RowStream {
        columns: columns.into(),
        batches: Box::pin(futures::stream::iter(batches)),
        affected: None,
        messages,
    }
}

// ---------------------------------------------------------------------------------------
// Keys as rows.

fn columns() -> [Column; 5] {
    let mut key = Column::new("key", "string", ValueKind::Text);
    key.primary_key = Some(0);
    key.nullable = Some(false);
    let mut kind = Column::new("type", "type", ValueKind::Text);
    kind.nullable = Some(false);
    let mut ttl = Column::new("ttl", "seconds", ValueKind::Int);
    ttl.comment = Some("Seconds until the key expires; NULL when it does not.".into());
    let size = Column::new("size", "length", ValueKind::Int);
    let value = Column::new("value", "value", ValueKind::Text);
    [key, kind, ttl, size, value]
}

/// Escapes the glob characters `SCAN MATCH` reads.
pub fn escape_glob(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The `MATCH` pattern for a browse: the raw condition when one is typed, else the
/// object's own.
fn pattern_of(object: &str, request: &BrowseRequest) -> String {
    match request.raw_where.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => raw.to_string(),
        _ => object.to_string(),
    }
}

async fn objects(conn: &mut MultiplexedConnection, db: i64) -> Result<Vec<ObjectEntry>> {
    // An ACL user may not be allowed DBSIZE; the sample still lists the groups.
    let total: Option<u64> = rd::cmd("DBSIZE").query_async(conn).await.ok();
    let mut groups: Vec<(String, u64)> = Vec::new();
    let mut cursor: u64 = 0;
    let mut sampled = 0usize;
    loop {
        let (next, keys): (u64, Vec<Vec<u8>>) = rd::cmd("SCAN")
            .arg(cursor)
            .arg("COUNT")
            .arg(SCAN_COUNT)
            .query_async(conn)
            .await
            .map_err(error)?;
        for key in &keys {
            // A prefix that is not UTF-8 would make a pattern that matches nothing.
            let Ok(key) = std::str::from_utf8(key) else {
                continue;
            };
            if let Some((prefix, _)) = key.split_once(':') {
                match groups.iter_mut().find(|(p, _)| p == prefix) {
                    Some((_, n)) => *n += 1,
                    None => groups.push((prefix.to_string(), 1)),
                }
            }
        }
        sampled += keys.len();
        cursor = next;
        if cursor == 0 || sampled >= SAMPLE_KEYS {
            break;
        }
    }
    // Counts from a sample are scaled to the whole database.
    let scale = match total {
        Some(total) if cursor != 0 && sampled > 0 => total as f64 / sampled as f64,
        _ => 1.0,
    };
    groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    groups.truncate(MAX_GROUPS);
    groups.sort_by_cached_key(|g| g.0.to_lowercase());
    let namespace = vec![db.to_string()];
    let entry = |name: String, rows: Option<u64>, comment: String| ObjectEntry {
        object: ObjectRef {
            namespace: namespace.clone(),
            name,
            kind: ObjectKind::Collection,
        },
        estimated_rows: rows,
        size_bytes: None,
        comment: Some(comment),
    };
    let all = total.or((cursor == 0).then_some(sampled as u64));
    let mut out = vec![entry(ALL_KEYS.to_string(), all, "All keys".into())];
    for (prefix, n) in groups {
        out.push(entry(
            format!("{}:*", escape_glob(&prefix)),
            Some((n as f64 * scale).round() as u64),
            format!("Keys starting with {prefix}:"),
        ));
    }
    Ok(out)
}

/// What filters need to know about a key beyond its name.
fn needs_details(filters: &[Filter]) -> bool {
    filters.iter().any(|f| f.column != "key")
}

/// Whether the filters can be judged here; a filter on `value` cannot.
fn check_filters(filters: &[Filter]) -> Result<()> {
    for f in filters {
        if !matches!(f.column.as_str(), "key" | "type" | "ttl" | "size") {
            return Err(Error::Query(format!(
                "Redis keys can be filtered by key, type, ttl and size, not by {}.",
                f.column
            )));
        }
    }
    Ok(())
}

/// A key's name, type, TTL and size, for filters and rows.
#[derive(Debug, Clone)]
struct KeyInfo {
    key: Vec<u8>,
    kind: String,
    ttl: Option<i64>,
    size: Option<i64>,
}

/// Type and TTL of `keys` in one round trip, and sizes when `sizes` is set. Keys that
/// vanished in between come back with type `none`.
async fn details(
    conn: &mut MultiplexedConnection,
    keys: &[Vec<u8>],
    sizes: bool,
) -> Result<Vec<KeyInfo>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut pipe = rd::pipe();
    for key in keys {
        pipe.cmd("TYPE").arg(key.as_slice());
        pipe.cmd("TTL").arg(key.as_slice());
    }
    let replies: Vec<rd::Value> = pipe.query_async(conn).await.map_err(error)?;
    let mut out: Vec<KeyInfo> = keys
        .iter()
        .enumerate()
        .map(|(i, key)| {
            let kind = replies
                .get(2 * i)
                .and_then(text_of)
                .unwrap_or_else(|| "none".into());
            let ttl = match replies.get(2 * i + 1) {
                Some(rd::Value::Int(n)) if *n >= 0 => Some(*n),
                _ => None,
            };
            KeyInfo {
                key: key.clone(),
                kind,
                ttl,
                size: None,
            }
        })
        .collect();
    if sizes {
        let mut pipe = rd::pipe();
        let mut asked = Vec::new();
        for (i, info) in out.iter().enumerate() {
            let size_cmd = match info.kind.as_str() {
                "string" => "STRLEN",
                "list" => "LLEN",
                "set" => "SCARD",
                "zset" => "ZCARD",
                "hash" => "HLEN",
                "stream" => "XLEN",
                _ => continue,
            };
            pipe.cmd(size_cmd).arg(info.key.as_slice());
            asked.push(i);
        }
        if !asked.is_empty() {
            let sizes: Vec<rd::Value> = pipe.query_async(conn).await.map_err(error)?;
            for (i, reply) in asked.into_iter().zip(sizes) {
                if let rd::Value::Int(n) = reply {
                    out[i].size = Some(n);
                }
            }
        }
    }
    Ok(out)
}

/// The cell a filter compares: the key's name, type, TTL or size.
fn field(info: &KeyInfo, column: &str) -> Value {
    match column {
        "key" => Value::Text(String::from_utf8_lossy(&info.key).into()),
        "type" => Value::Text(info.kind.as_str().into()),
        "ttl" => info.ttl.map_or(Value::Null, Value::Int),
        "size" => info.size.map_or(Value::Null, Value::Int),
        _ => Value::Null,
    }
}

/// Whether `value` passes `filter`. Numbers compare as numbers, text as text; matching
/// by substring ignores case, as the other drivers do.
pub(crate) fn passes(filter: &Filter, value: &Value) -> bool {
    use std::cmp::Ordering;
    let text = |v: &Value| match v {
        Value::Null => None,
        other => Some(other.to_string()),
    };
    let compare = |a: &Value, b: &Value| -> Option<Ordering> {
        let (a, b) = (text(a)?, text(b)?);
        match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
            (Ok(x), Ok(y)) => x.partial_cmp(&y),
            _ => Some(a.cmp(&b)),
        }
    };
    let lower = |v: &Value| text(v).map(|s| s.to_lowercase());
    let (mine, theirs) = (lower(value), lower(&filter.value));
    match filter.op {
        FilterOp::IsNull => value.is_null(),
        FilterOp::IsNotNull => !value.is_null(),
        FilterOp::IsEmpty => text(value).is_none_or(|s| s.is_empty()),
        FilterOp::IsNotEmpty => text(value).is_some_and(|s| !s.is_empty()),
        FilterOp::Eq => compare(value, &filter.value) == Some(Ordering::Equal),
        FilterOp::NotEq => compare(value, &filter.value).is_some_and(|o| o != Ordering::Equal),
        FilterOp::Lt => compare(value, &filter.value) == Some(Ordering::Less),
        FilterOp::LtEq => {
            matches!(
                compare(value, &filter.value),
                Some(Ordering::Less | Ordering::Equal)
            )
        }
        FilterOp::Gt => compare(value, &filter.value) == Some(Ordering::Greater),
        FilterOp::GtEq => matches!(
            compare(value, &filter.value),
            Some(Ordering::Greater | Ordering::Equal)
        ),
        FilterOp::Contains => matches!((mine, theirs), (Some(m), Some(t)) if m.contains(&t)),
        FilterOp::NotContains => {
            matches!((mine, theirs), (Some(m), Some(t)) if !m.contains(&t))
        }
        FilterOp::StartsWith => {
            matches!((mine, theirs), (Some(m), Some(t)) if m.starts_with(&t))
        }
        FilterOp::EndsWith => matches!((mine, theirs), (Some(m), Some(t)) if m.ends_with(&t)),
        FilterOp::In => filter
            .values
            .iter()
            .any(|v| compare(value, v) == Some(Ordering::Equal)),
        FilterOp::NotIn => {
            !value.is_null()
                && filter
                    .values
                    .iter()
                    .all(|v| compare(value, v) != Some(Ordering::Equal))
        }
        FilterOp::Between => match filter.values.as_slice() {
            [low, high] => {
                matches!(
                    compare(value, low),
                    Some(Ordering::Greater | Ordering::Equal)
                ) && matches!(compare(value, high), Some(Ordering::Less | Ordering::Equal))
            }
            _ => false,
        },
        FilterOp::Like => match (text(value), text(&filter.value)) {
            (Some(v), Some(p)) => like(&v, &p),
            _ => false,
        },
    }
}

/// SQL `LIKE`: `%` for any run of characters, `_` for one.
fn like(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    // Iterative matching with backtracking to the last `%`.
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while i < t.len() {
        if j < p.len() && (p[j] == '_' || p[j] == t[i]) {
            i += 1;
            j += 1;
        } else if j < p.len() && p[j] == '%' {
            star = Some((j, i));
            j += 1;
        } else if let Some((sj, si)) = star {
            j = sj + 1;
            i = si + 1;
            star = Some((sj, si + 1));
        } else {
            return false;
        }
    }
    while j < p.len() && p[j] == '%' {
        j += 1;
    }
    j == p.len()
}

fn matches_all(filters: &[Filter], match_any: bool, info: &KeyInfo) -> bool {
    if filters.is_empty() {
        return true;
    }
    let mut results = filters.iter().map(|f| passes(f, &field(info, &f.column)));
    if match_any {
        results.any(|r| r)
    } else {
        results.all(|r| r)
    }
}

/// Where the next page starts: the `SCAN` cursor of a batch, how many keys of that batch
/// the last page took, and the last key it took. A key deleted or added in between shifts
/// the batch, so the key, when it is still there, says where to go on.
#[derive(Debug, Clone, PartialEq)]
struct Position {
    cursor: u64,
    used: usize,
    key: Option<Vec<u8>>,
}

fn position(seek: &Option<Vec<(String, Value)>>) -> Option<Position> {
    let seek = seek.as_ref()?;
    let get = |name: &str| seek.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    let cursor = match get("cursor")? {
        Value::Text(s) => s.parse().ok()?,
        Value::Int(n) => u64::try_from(*n).ok()?,
        _ => return None,
    };
    let used = match get("used")? {
        Value::Int(n) => usize::try_from(*n).ok()?,
        _ => return None,
    };
    let key = match get("after") {
        Some(Value::Bytes(b)) => Some(b.to_vec()),
        Some(Value::Text(s)) => Some(s.as_bytes().to_vec()),
        _ => None,
    };
    Some(Position { cursor, used, key })
}

fn position_key(p: &Position) -> Vec<(String, Value)> {
    let mut out = vec![
        (
            "cursor".to_string(),
            Value::Text(p.cursor.to_string().into()),
        ),
        ("used".to_string(), Value::Int(p.used as i64)),
    ];
    if let Some(key) = &p.key {
        out.push(("after".to_string(), Value::Bytes(key.clone().into())));
    }
    out
}

/// Where to start in a re-read batch, whose keys are sorted: after the page's last key,
/// by order, so a batch that comes back in another order or with keys added or gone
/// still resumes at the right place. Without a key, after as many keys as the page used.
fn resume_at(keys: &[Vec<u8>], p: &Position) -> usize {
    match &p.key {
        Some(last) => keys.partition_point(|k| k <= last),
        None => p.used.min(keys.len()),
    }
}

async fn browse(
    conn: &mut MultiplexedConnection,
    pattern: &str,
    request: &BrowseRequest,
) -> Result<BrowsePage> {
    if !request.sort.is_empty() {
        return Err(Error::Query(
            "Redis lists keys in the order SCAN finds them, which cannot be sorted.".into(),
        ));
    }
    check_filters(&request.filters)?;
    let detailed = needs_details(&request.filters);
    let sized = request.filters.iter().any(|f| f.column == "size");
    let limit = (request.limit as usize).max(1);
    let count = SCAN_COUNT;
    let resume = position(&request.seek_after);
    let (mut cursor, mut skip_matches) = match &resume {
        Some(p) => (p.cursor, 0),
        None => (0, request.offset),
    };
    let mut page: Vec<KeyInfo> = Vec::with_capacity(limit.min(10_000));
    let mut next_position = None;
    let mut scans = 0;
    loop {
        let batch_cursor = cursor;
        let (next, mut keys): (u64, Vec<Vec<u8>>) = rd::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(count)
            .query_async(conn)
            .await
            .map_err(error)?;
        // SCAN returns a cursor's keys in the order of the hash table, which changes
        // while Redis resizes it, and may repeat a key. Sorted and without repeats, a
        // batch read again for the next page lines up with the first reading.
        keys.sort_unstable();
        keys.dedup();
        scans += 1;
        let start = match &resume {
            Some(p) if scans == 1 => resume_at(&keys, p),
            _ => 0,
        };
        let infos = if detailed {
            details(conn, &keys[start..], sized).await?
        } else {
            keys[start..]
                .iter()
                .map(|k| KeyInfo {
                    key: k.clone(),
                    kind: String::new(),
                    ttl: None,
                    size: None,
                })
                .collect()
        };
        let mut full = false;
        for (i, info) in infos.into_iter().enumerate() {
            if page.len() == limit {
                // The page ends inside this batch.
                next_position = Some(Position {
                    cursor: batch_cursor,
                    used: start + i,
                    key: page.last().map(|k| k.key.clone()),
                });
                full = true;
                break;
            }
            if detailed && info.kind == "none" {
                continue;
            }
            if !matches_all(&request.filters, request.match_any, &info) {
                continue;
            }
            if skip_matches > 0 {
                skip_matches -= 1;
                continue;
            }
            page.push(info);
        }
        if full {
            break;
        }
        cursor = next;
        if cursor == 0 {
            break;
        }
        if page.len() == limit {
            // The page ends with a whole batch: the next one starts at the next cursor.
            next_position = Some(Position {
                cursor,
                used: 0,
                key: None,
            });
            break;
        }
    }
    let keys: Vec<Vec<u8>> = page.iter().map(|i| i.key.clone()).collect();
    let rows = rows_for(conn, &keys).await?;
    Ok(BrowsePage {
        columns: columns().to_vec().into(),
        rows,
        more: next_position.is_some(),
        last_key: next_position.as_ref().map(position_key),
    })
}

/// Rows for `keys`: type, TTL, size and a preview of the value, in two round trips.
async fn rows_for(conn: &mut MultiplexedConnection, keys: &[Vec<u8>]) -> Result<Vec<Row>> {
    let infos = details(conn, keys, true).await?;
    let mut pipe = rd::pipe();
    let last = (PREVIEW_ITEMS as i64 - 1).to_string();
    let mut asked = Vec::new();
    for (i, info) in infos.iter().enumerate() {
        let key = info.key.as_slice();
        match info.kind.as_str() {
            "string" => {
                pipe.cmd("GETRANGE")
                    .arg(key)
                    .arg(0)
                    .arg(PREVIEW_BYTES as i64 - 1);
            }
            "list" => {
                pipe.cmd("LRANGE").arg(key).arg(0).arg(&last);
            }
            "set" => {
                pipe.cmd("SSCAN")
                    .arg(key)
                    .arg(0)
                    .arg("COUNT")
                    .arg(PREVIEW_ITEMS);
            }
            "zset" => {
                pipe.cmd("ZRANGE")
                    .arg(key)
                    .arg(0)
                    .arg(&last)
                    .arg("WITHSCORES");
            }
            "hash" => {
                pipe.cmd("HSCAN")
                    .arg(key)
                    .arg(0)
                    .arg("COUNT")
                    .arg(PREVIEW_ITEMS);
            }
            "stream" => {
                pipe.cmd("XRANGE")
                    .arg(key)
                    .arg("-")
                    .arg("+")
                    .arg("COUNT")
                    .arg(10);
            }
            _ => continue,
        }
        asked.push(i);
    }
    let mut values = vec![Value::Null; infos.len()];
    if !asked.is_empty() {
        let replies: Vec<rd::Value> = pipe.query_async(conn).await.map_err(error)?;
        for (i, reply) in asked.into_iter().zip(replies) {
            values[i] = preview(&infos[i].kind, reply);
        }
    }
    Ok(infos
        .into_iter()
        .zip(values)
        .map(|(info, value)| {
            let key = match std::str::from_utf8(&info.key) {
                Ok(s) => Value::Text(s.into()),
                Err(_) => Value::Bytes(info.key.clone().into()),
            };
            util::row(vec![
                key,
                Value::Text(info.kind.into()),
                info.ttl.map_or(Value::Null, Value::Int),
                info.size.map_or(Value::Null, Value::Int),
                value,
            ])
        })
        .collect())
}

/// The `value` cell for a key of `kind`, from the reply that read it. A cell holds at
/// most [`PREVIEW_BYTES`]: longer text is cut, and a cut collection shows as text ending
/// in `…`, since it is no longer valid JSON.
fn preview(kind: &str, reply: rd::Value) -> Value {
    // SSCAN and HSCAN answer with [cursor, items]; on small keys they return every item.
    let reply = match (kind, reply) {
        ("set" | "hash", rd::Value::Array(mut parts)) if parts.len() == 2 => parts.remove(1),
        (_, reply) => reply,
    };
    let capped = |json: String| {
        if json.len() <= PREVIEW_BYTES {
            return Value::Json(json.into());
        }
        let mut end = PREVIEW_BYTES;
        while !json.is_char_boundary(end) {
            end -= 1;
        }
        Value::Text(format!("{}…", &json[..end]).into())
    };
    match (kind, reply) {
        ("string", rd::Value::BulkString(bytes)) if bytes.len() >= PREVIEW_BYTES => {
            string_preview(bytes)
        }
        ("string", reply) => cell(&reply),
        // A flat [field, value, ...] list (RESP2) as an object.
        ("hash", rd::Value::Array(items)) => {
            let pairs = items
                .chunks(2)
                .take(PREVIEW_ITEMS)
                .filter_map(|p| Some((p.first()?.clone(), p.get(1)?.clone())))
                .collect();
            capped(json(&rd::Value::Map(pairs)))
        }
        ("hash", rd::Value::Map(pairs)) => capped(json(&rd::Value::Map(
            pairs.into_iter().take(PREVIEW_ITEMS).collect(),
        ))),
        ("zset", rd::Value::Array(items))
            if items.iter().all(|i| !matches!(i, rd::Value::Array(_))) =>
        {
            // RESP2 flattens [member, score, ...]; make it [[member, score], ...].
            let pairs: Vec<rd::Value> = items
                .chunks(2)
                .map(|p| rd::Value::Array(p.to_vec()))
                .collect();
            capped(json(&rd::Value::Array(pairs)))
        }
        (_, rd::Value::Array(items)) => capped(json(&rd::Value::Array(
            items.into_iter().take(PREVIEW_ITEMS).collect(),
        ))),
        (_, rd::Value::Set(items)) => capped(json(&rd::Value::Array(
            items.into_iter().take(PREVIEW_ITEMS).collect(),
        ))),
        (_, reply) => capped(json(&reply)),
    }
}

/// The first [`PREVIEW_BYTES`] of a string as text, or as bytes when it is not UTF-8. A
/// character cut at the end of the preview does not make it bytes.
fn string_preview(bytes: Vec<u8>) -> Value {
    match String::from_utf8(bytes) {
        Ok(s) => Value::Text(s.into()),
        Err(e) => {
            let utf8 = e.utf8_error();
            let tail = e.as_bytes().len() - utf8.valid_up_to();
            // Only an unfinished character at the very end, of at most three bytes.
            if utf8.error_len().is_none() && tail < 4 {
                let mut bytes = e.into_bytes();
                bytes.truncate(utf8.valid_up_to());
                Value::Text(String::from_utf8_lossy(&bytes).into_owned().into())
            } else {
                Value::Bytes(e.into_bytes().into())
            }
        }
    }
}

async fn count(
    conn: &mut MultiplexedConnection,
    pattern: &str,
    request: &BrowseRequest,
    exact: bool,
) -> Result<u64> {
    check_filters(&request.filters)?;
    if pattern == ALL_KEYS
        && request.filters.is_empty()
        && let Ok(n) = rd::cmd("DBSIZE").query_async(conn).await
    {
        return Ok(n);
    }
    let detailed = needs_details(&request.filters);
    let sized = request.filters.iter().any(|f| f.column == "size");
    // Without DBSIZE, which an ACL may deny, the count is exact.
    let total: Option<u64> = if exact {
        None
    } else {
        rd::cmd("DBSIZE").query_async(conn).await.ok()
    };
    let mut cursor = 0u64;
    let mut seen = 0usize;
    let mut matched = 0u64;
    loop {
        let (next, keys): (u64, Vec<Vec<u8>>) = rd::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(SCAN_COUNT)
            .query_async(conn)
            .await
            .map_err(error)?;
        seen += SCAN_COUNT;
        if detailed {
            for info in details(conn, &keys, sized).await? {
                if info.kind != "none" && matches_all(&request.filters, request.match_any, &info) {
                    matched += 1;
                }
            }
        } else {
            matched += keys.len() as u64;
        }
        cursor = next;
        if cursor == 0 {
            return Ok(matched);
        }
        if let Some(total) = total
            && seen >= SAMPLE_KEYS
        {
            // Scale what the sample matched to the whole database.
            let ratio = matched as f64 / seen as f64;
            return Ok((ratio * total as f64).round() as u64);
        }
    }
}

fn key_of(key: &[(String, Value)]) -> Result<Vec<u8>> {
    match key.iter().find(|(c, _)| c == "key").map(|(_, v)| v) {
        Some(Value::Text(s)) => Ok(s.as_bytes().to_vec()),
        Some(Value::Bytes(b)) => Ok(b.to_vec()),
        _ => Err(Error::Query("This row has no key to change.".into())),
    }
}

fn bytes_of(value: &Value) -> Vec<u8> {
    match value {
        Value::Bytes(b) => b.to_vec(),
        Value::Null => Vec::new(),
        other => other.to_string().into_bytes(),
    }
}

/// The longest TTL taken, 100 years: the server adds it to the clock in milliseconds.
const MAX_TTL: i64 = 100 * 365 * 24 * 3600;

fn ttl_of(value: &Value) -> Result<Option<i64>> {
    match value {
        Value::Null => Ok(None),
        Value::Int(n) if (1..=MAX_TTL).contains(n) => Ok(Some(*n)),
        Value::Text(s) if s.trim().is_empty() => Ok(None),
        Value::Text(s) => match s.trim().parse::<i64>() {
            Ok(n) if (1..=MAX_TTL).contains(&n) => Ok(Some(n)),
            _ => Err(Error::Query(format!(
                "A TTL is a number of seconds above 0, or empty for none, not “{s}”."
            ))),
        },
        other => Err(Error::Query(format!(
            "A TTL is a number of seconds above 0, not {other}."
        ))),
    }
}

/// One change a table edit makes, checked as far as the edits alone allow.
enum Change {
    Set {
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Ttl {
        key: Vec<u8>,
        seconds: Option<i64>,
    },
    Rename {
        from: Vec<u8>,
        to: Vec<u8>,
    },
    Insert {
        key: Vec<u8>,
        value: Vec<u8>,
        seconds: Option<i64>,
    },
    Delete {
        key: Vec<u8>,
    },
}

/// What has to hold on the server before a set of edits applies.
#[derive(Debug, Default)]
struct Plan {
    /// Every key the edits name, each once.
    touched: Vec<Vec<u8>>,
    /// Keys that must exist.
    present: Vec<Vec<u8>>,
    /// Keys that must not exist.
    absent: Vec<Vec<u8>>,
    /// Keys whose string value is replaced: they must be strings shown whole.
    strings: Vec<Vec<u8>>,
}

impl Plan {
    fn touch(&mut self, key: &[u8]) -> Result<()> {
        if self.touched.iter().any(|k| k == key) {
            return Err(Error::Query(format!(
                "These changes name the key {} twice. Save one change, then make the other.",
                String::from_utf8_lossy(key)
            )));
        }
        self.touched.push(key.to_vec());
        Ok(())
    }
}

/// The changes `edits` make, and what must hold for them.
fn plan_edits(edits: &[RowEdit]) -> Result<(Plan, Vec<Change>)> {
    let mut plan = Plan::default();
    let mut changes = Vec::new();
    for edit in edits {
        match edit {
            RowEdit::Update { key, changes: cols } => {
                let key = key_of(key)?;
                plan.touch(&key)?;
                plan.present.push(key.clone());
                let mut renamed = None;
                let mut ttl = None;
                for (column, value) in cols {
                    match column.as_str() {
                        "value" => {
                            plan.strings.push(key.clone());
                            changes.push(Change::Set {
                                key: key.clone(),
                                value: bytes_of(value),
                            });
                        }
                        // After the value, whose SET keeps the old TTL.
                        "ttl" => {
                            ttl = Some(Change::Ttl {
                                key: key.clone(),
                                seconds: ttl_of(value)?,
                            })
                        }
                        "key" => {
                            if value.is_null() {
                                return Err(Error::Query("A key needs a name.".into()));
                            }
                            renamed = Some(bytes_of(value));
                        }
                        other => {
                            return Err(Error::Query(format!(
                                "The {other} column is read from the key and cannot be edited."
                            )));
                        }
                    }
                }
                changes.extend(ttl);
                // The rename goes last, after the changes made under the old name.
                if let Some(to) = renamed
                    && to != key
                {
                    plan.touch(&to)?;
                    plan.absent.push(to.clone());
                    changes.push(Change::Rename { from: key, to });
                }
            }
            RowEdit::Insert { values } => {
                let get = |name: &str| values.iter().find(|(c, _)| c == name).map(|(_, v)| v);
                let key = match get("key") {
                    Some(v) if !v.is_null() => bytes_of(v),
                    _ => return Err(Error::Query("A new key needs a name.".into())),
                };
                if let Some(kind) = get("type").filter(|v| !v.is_null()).map(|v| v.to_string())
                    && !kind.is_empty()
                    && kind != "string"
                {
                    return Err(Error::Query(
                        "New keys from the table are strings. Make other types with commands in the query editor."
                            .into(),
                    ));
                }
                plan.touch(&key)?;
                plan.absent.push(key.clone());
                changes.push(Change::Insert {
                    key,
                    value: get("value").map(bytes_of).unwrap_or_default(),
                    seconds: get("ttl").map(ttl_of).transpose()?.flatten(),
                });
            }
            RowEdit::Delete { key } => {
                let key = key_of(key)?;
                plan.touch(&key)?;
                plan.present.push(key.clone());
                changes.push(Change::Delete { key });
            }
        }
    }
    Ok((plan, changes))
}

/// Applies table edits on a connection of their own. The keys they name are watched and
/// checked first: edited keys still exist, new names are free, and a replaced string is
/// one the table showed whole. The changes then go in one `MULTI` block, which the server
/// drops if another client changed a watched key in between, so all apply or none.
async fn apply_edits(conn: &mut MultiplexedConnection, edits: &[RowEdit]) -> Result<u64> {
    let (plan, changes) = plan_edits(edits)?;
    if changes.is_empty() {
        return Ok(0);
    }
    let mut watch = rd::cmd("WATCH");
    for key in &plan.touched {
        watch.arg(key.as_slice());
    }
    watch.query_async::<()>(conn).await.map_err(error)?;
    let result = check_and_apply(conn, &plan, &changes).await;
    if result.is_err() {
        let _ = rd::cmd("UNWATCH").query_async::<()>(conn).await;
    }
    result.map(|()| edits.len() as u64)
}

async fn check_and_apply(
    conn: &mut MultiplexedConnection,
    plan: &Plan,
    changes: &[Change],
) -> Result<()> {
    // One round trip of checks: EXISTS for each key, then TYPE, STRLEN and PTTL for each
    // replaced string.
    let mut checks = rd::pipe();
    for key in plan.present.iter().chain(&plan.absent) {
        checks.cmd("EXISTS").arg(key.as_slice());
    }
    for key in &plan.strings {
        checks.cmd("TYPE").arg(key.as_slice());
        checks.cmd("STRLEN").arg(key.as_slice());
        checks.cmd("PTTL").arg(key.as_slice());
    }
    let replies: Vec<rd::Value> = checks.query_async(conn).await.map_err(error)?;
    let int = |i: usize| match replies.get(i) {
        Some(rd::Value::Int(n)) => *n,
        _ => 0,
    };
    let mut i = 0;
    for _ in &plan.present {
        if int(i) == 0 {
            return Err(crate::sql::edit_mismatch(0));
        }
        i += 1;
    }
    for key in &plan.absent {
        if int(i) != 0 {
            return Err(Error::Query(format!(
                "A key named {} already exists.",
                String::from_utf8_lossy(key)
            )));
        }
        i += 1;
    }
    let mut ttls = Vec::new();
    for key in &plan.strings {
        let kind = replies.get(i).and_then(text_of).unwrap_or_default();
        if kind != "string" {
            return Err(Error::Query(format!(
                "Only a string's value is edited in the table. Change this {kind} with commands in the query editor."
            )));
        }
        if int(i + 1) as usize > PREVIEW_BYTES {
            return Err(Error::Query(format!(
                "The table shows the first {} KB of {}, so saving it would cut the rest. Change it with SET in the query editor.",
                PREVIEW_BYTES / 1024,
                String::from_utf8_lossy(key)
            )));
        }
        ttls.push((key.clone(), int(i + 2)));
        i += 3;
    }

    let mut pipe = rd::pipe();
    // Each command's error comes back in its place, so one failure is told apart.
    pipe.atomic().ignore_errors();
    for change in changes {
        match change {
            Change::Set { key, value } => {
                pipe.cmd("SET").arg(key.as_slice()).arg(value.as_slice());
                // KEEPTTL needs Redis 6; the TTL read above works everywhere.
                if let Some((_, ms)) = ttls.iter().find(|(k, _)| k == key)
                    && *ms > 0
                {
                    pipe.arg("PX").arg(*ms);
                }
            }
            Change::Ttl { key, seconds } => match seconds {
                Some(seconds) => {
                    pipe.cmd("EXPIRE").arg(key.as_slice()).arg(*seconds);
                }
                None => {
                    pipe.cmd("PERSIST").arg(key.as_slice());
                }
            },
            Change::Rename { from, to } => {
                pipe.cmd("RENAME").arg(from.as_slice()).arg(to.as_slice());
            }
            Change::Insert {
                key,
                value,
                seconds,
            } => {
                pipe.cmd("SET").arg(key.as_slice()).arg(value.as_slice());
                if let Some(seconds) = seconds {
                    pipe.arg("EX").arg(*seconds);
                }
            }
            Change::Delete { key } => {
                pipe.cmd("DEL").arg(key.as_slice());
            }
        }
    }
    let reply: rd::Value = pipe.query_async(conn).await.map_err(error)?;
    match reply {
        rd::Value::Nil => Err(Error::Query(
            "Another client changed these keys while they were being saved, so nothing was changed. Reload and try again."
                .into(),
        )),
        rd::Value::Array(items) => match items.iter().find_map(|v| match v {
            rd::Value::ServerError(e) => Some(format!("{e:?}")),
            _ => None,
        }) {
            // Checked as above, a command can still fail on the server; the others
            // in the block have applied.
            Some(e) => Err(Error::Query(format!(
                "One change failed and the others were saved: {e}"
            ))),
            None => Ok(()),
        },
        _ => Ok(()),
    }
}
