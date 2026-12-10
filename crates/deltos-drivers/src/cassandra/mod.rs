//! Cassandra and ScyllaDB over CQL, through the ScyllaDB Rust driver.
//!
//! # How the cluster looks
//!
//! Keyspaces are namespaces; their tables and materialized views are the objects.
//! Keyspaces whose names start with `system` are listed last.
//!
//! # Which nodes it talks to
//!
//! By default every request goes to the node in the connection form, which coordinates it
//! for the cluster. The driver still learns the other nodes, but connects to each of them
//! through that one address. This is what works through an SSH tunnel, NAT, Docker and
//! cloud networks, where the addresses nodes give for each other cannot be reached from
//! here. The option `routing=cluster` connects to every node directly instead, which
//! spreads the work when all of them can be reached.
//!
//! # Browsing
//!
//! Tables are read with the server's own paging: a page remembers the paging state it
//! ended on and the next page carries on from there, so any part of any size of table
//! opens without reading what lies before it. Rows come in token order, which cannot be
//! sorted. Filters become `WHERE` conditions with `ALLOW FILTERING`, which the server may
//! still refuse for some columns; the raw condition goes into the `WHERE` as it is.
//!
//! # Editing
//!
//! Rows are located by their whole primary key. An update runs `UPDATE ... IF EXISTS` and
//! an insert `INSERT ... IF NOT EXISTS`, so an edit never brings a deleted row back or
//! overwrites one added since, at the cost of a lightweight transaction each. Cassandra
//! has no transactions across statements, so a list of edits stops at the first that
//! fails and says how many went through.
//!
//! TLS is not available yet: the driver's TLS support needs a crypto library the other
//! drivers avoid.

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use deltos_data::{
    BrowsePage, BrowseRequest, CancelHandle, Capabilities, Column, Connection, ConnectionConfig,
    Driver, DriverKind, Error, ExecuteOptions, Filter, FilterOp, Index, Namespace, NamespaceKind,
    ObjectEntry, ObjectInfo, ObjectKind, ObjectRef, Result, Row, RowBatch, RowEdit, RowStream,
    TlsMode, Value,
};
use futures::future::BoxFuture;
use scylla::client::PoolSize;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::errors::TranslationError;
use scylla::policies::address_translator::{AddressTranslator, UntranslatedPeer};
use scylla::response::query_result::{QueryResult, QueryRowsResult};
use scylla::response::{PagingState, PagingStateResponse};
use scylla::statement::Statement;
use scylla::statement::prepared::PreparedStatement;
use scylla::value::Row as CqlRow;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};

use crate::{runtime, util};

pub(crate) mod convert;
pub mod cql;
#[cfg(test)]
mod tests;

use convert::ident;

/// How long to wait for the first node to answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a statement typed in the editor may run on the server.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(120);
/// Rows read and dropped per request when a page starts at an offset with no paging
/// state to resume from.
const SKIP_PAGE: usize = 5000;
/// The key a page's paging state travels under in [`BrowsePage::last_key`].
const PAGING_KEY: &str = "paging_state";
/// Rows counted outright for an estimate before the server's statistics are used.
const PROBE_ROWS: u64 = 100_000;

/// Opens Cassandra and ScyllaDB connections. `ConnectionConfig::database` is the
/// keyspace unqualified names resolve to in the editor when none is picked.
#[derive(Debug, Clone, Copy, Default)]
pub struct CassandraDriver;

impl Driver for CassandraDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Cassandra
    }

    fn connect<'a>(
        &'a self,
        config: &'a ConnectionConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn Connection>>> {
        Box::pin(async move {
            let rt = runtime::handle()?;
            let config = config.clone();
            let connection = runtime::spawn(&rt, {
                let rt = rt.clone();
                async move { CassandraConnection::open(config, rt).await }
            })
            .await?;
            Ok(Arc::new(connection) as Arc<dyn Connection>)
        })
    }
}

/// Where to connect, read from the URL when there is one, else from the form.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Target {
    pub hosts: Vec<(String, u16)>,
    pub user: String,
    pub password: Option<String>,
    pub keyspace: String,
    pub cluster_routing: bool,
}

pub(crate) fn target(config: &ConnectionConfig) -> Result<Target> {
    if matches!(config.tls, TlsMode::Require | TlsMode::VerifyFull) {
        return Err(Error::Connect(
            "TLS is not available for Cassandra in this version of Deltos. Set TLS to \
             \"prefer\" or \"disable\", or connect through an SSH tunnel."
                .into(),
        ));
    }
    let default_port = DriverKind::Cassandra.default_port().unwrap_or(9042);
    let mut user = config.user.trim().to_string();
    let mut password = config.password.clone().filter(|p| !p.is_empty());
    let mut keyspace = config.database.trim().to_string();
    let mut hosts = Vec::new();
    let mut options = config.options.clone();
    if let Some(url) = config
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        let (_, parsed) = crate::url::parse_url(url)?;
        if user.is_empty() {
            user = parsed.user;
        }
        if password.is_none() {
            password = parsed.password.filter(|p| !p.is_empty());
        }
        if keyspace.is_empty() {
            keyspace = parsed.database;
        }
        options.extend(parsed.options);
        // The URL can name several hosts; a tunnel rewrites the first.
        let authority = url
            .split_once("://")
            .map_or("", |(_, rest)| rest)
            .split(['/', '?'])
            .next()
            .unwrap_or("");
        let list = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        for (i, host) in list.split(',').enumerate() {
            let (name, port) = split_host_port(host);
            let (name, port) = if i == 0 && !config.host.trim().is_empty() {
                // The form's host wins: it is what a tunnel points at.
                let host = config.host.trim();
                (
                    host.trim_start_matches('[')
                        .trim_end_matches(']')
                        .to_string(),
                    config.port.or(port),
                )
            } else {
                (name, port)
            };
            if !name.is_empty() {
                hosts.push((name, port.unwrap_or(default_port)));
            }
        }
    }
    if hosts.is_empty() {
        let host = match config.host.trim() {
            "" => "127.0.0.1".to_string(),
            h => h.trim_start_matches('[').trim_end_matches(']').to_string(),
        };
        hosts.push((host, config.port.unwrap_or(default_port)));
    }
    let cluster_routing = options.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("routing") && v.trim().eq_ignore_ascii_case("cluster")
    });
    Ok(Target {
        hosts,
        user,
        password,
        keyspace,
        cluster_routing,
    })
}

fn split_host_port(host: &str) -> (String, Option<u16>) {
    let decode = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8_lossy()
            .into_owned()
    };
    if let Some(rest) = host.strip_prefix('[') {
        let (name, after) = rest.split_once(']').unwrap_or((rest, ""));
        let port = after.strip_prefix(':').and_then(|p| p.parse().ok());
        return (decode(name), port);
    }
    match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') => (decode(name), port.parse().ok()),
        _ => (decode(host), None),
    }
}

/// Sends every node's traffic to one address: the node the person named, which then
/// coordinates each request for the cluster.
#[derive(Debug)]
struct ThroughContact(SocketAddr);

#[async_trait::async_trait]
impl AddressTranslator for ThroughContact {
    async fn translate_address(
        &self,
        _peer: &UntranslatedPeer,
    ) -> std::result::Result<SocketAddr, TranslationError> {
        Ok(self.0)
    }
}

struct Inner {
    session: Session,
    rt: Handle,
    version: String,
    /// The keyspace the session uses for unqualified names, as far as this side knows.
    /// Held while a statement is prepared, so two editors on different keyspaces each
    /// resolve their names in their own.
    keyspace: tokio::sync::Mutex<Option<String>>,
    /// The keyspace for editors that pick none: the form's, until a `USE` picks another.
    chosen: std::sync::Mutex<Option<String>>,
    /// Whether the server is ScyllaDB, which keeps a view behind each secondary index.
    scylla: bool,
    /// Bumped by Stop; running work watches it.
    cancel: watch::Sender<u64>,
}

pub struct CassandraConnection {
    inner: Arc<Inner>,
}

impl CassandraConnection {
    async fn open(config: ConnectionConfig, rt: Handle) -> Result<Self> {
        let target = target(&config)?;
        let mut builder = SessionBuilder::new()
            .connection_timeout(CONNECT_TIMEOUT)
            .fetch_schema_metadata(false);
        if !target.user.is_empty() || target.password.is_some() {
            builder = builder.user(
                target.user.clone(),
                target.password.clone().unwrap_or_default(),
            );
        }
        let session = if target.cluster_routing {
            for (host, port) in &target.hosts {
                builder = builder.known_node(join_host_port(host, *port));
            }
            builder.build().await.map_err(connect_error)?
        } else {
            // Each address of each host in turn, until one answers.
            let mut last = None;
            let mut session = None;
            'hosts: for (host, port) in &target.hosts {
                let addrs = match resolve(host, *port).await {
                    Ok(addrs) => addrs,
                    Err(e) => {
                        last = Some(e);
                        continue;
                    }
                };
                for addr in addrs {
                    let attempt = builder
                        .clone()
                        .known_node_addr(addr)
                        .address_translator(Arc::new(ThroughContact(addr)))
                        .pool_size(PoolSize::PerHost(NonZeroUsize::MIN))
                        .disallow_shard_aware_port(true)
                        .build()
                        .await;
                    match attempt {
                        Ok(s) => {
                            session = Some(s);
                            break 'hosts;
                        }
                        Err(e) => {
                            let e = connect_error(e);
                            // A refused password is the same on every node.
                            if e.to_string().contains("user name or password") {
                                return Err(e);
                            }
                            last = Some(e);
                        }
                    }
                }
            }
            session.ok_or_else(|| {
                last.unwrap_or_else(|| Error::Connect("no host to connect to".into()))
            })?
        };
        let version = server_version(&session).await;
        let keyspace = match target.keyspace.trim() {
            "" => None,
            name => Some(open_keyspace(&session, name).await?),
        };
        let (cancel, _) = watch::channel(0);
        Ok(Self {
            inner: Arc::new(Inner {
                session,
                rt,
                scylla: version.starts_with("ScyllaDB"),
                version,
                keyspace: tokio::sync::Mutex::new(keyspace.clone()),
                chosen: std::sync::Mutex::new(keyspace),
                cancel,
            }),
        })
    }

    fn spawn<T, F>(&self, f: impl FnOnce(Arc<Inner>) -> F) -> BoxFuture<'static, Result<T>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        runtime::spawn(&self.inner.rt, f(self.inner.clone()))
    }

    /// Like [`Self::spawn`], but stops the work when the caller stops waiting: a page
    /// far into a table is read through from the start, which nobody should pay for after
    /// scrolling elsewhere.
    fn spawn_abortable<T, F>(
        &self,
        f: impl FnOnce(Arc<Inner>) -> F,
    ) -> BoxFuture<'static, Result<T>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        struct AbortOnDrop(tokio::task::AbortHandle);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let task = self.inner.rt.spawn(f(self.inner.clone()));
        let guard = AbortOnDrop(task.abort_handle());
        Box::pin(async move {
            let _guard = guard;
            match task.await {
                Ok(result) => result,
                Err(e) if e.is_cancelled() => Err(Error::Cancelled),
                Err(_) => Err(Error::Other(
                    "the database task stopped unexpectedly".to_string(),
                )),
            }
        })
    }
}

fn connect_error(e: impl std::fmt::Display) -> Error {
    let text = e.to_string();
    if text.contains("uthenticat") {
        Error::Connect(format!(
            "the server refused the user name or password: {text}"
        ))
    } else {
        Error::Connect(text)
    }
}

/// Switches a new session to the form's keyspace and returns its name as the server
/// keeps it. A name in double quotes is used as written; any other is tried as written,
/// then in lower case, the way CQL reads an unquoted name.
async fn open_keyspace(session: &Session, name: &str) -> Result<String> {
    let quoted = name
        .strip_prefix('"')
        .and_then(|n| n.strip_suffix('"'))
        .map(|n| n.replace("\"\"", "\""));
    let tries = match quoted {
        Some(exact) => vec![exact],
        None if name.to_ascii_lowercase() != name => {
            vec![name.to_string(), name.to_ascii_lowercase()]
        }
        None => vec![name.to_string()],
    };
    let mut last = None;
    for keyspace in tries {
        match session.use_keyspace(keyspace.clone(), true).await {
            Ok(()) => return Ok(keyspace),
            Err(e) => last = Some(e),
        }
    }
    Err(Error::Connect(format!(
        "the keyspace {name} could not be used: {}",
        last.map(|e| e.to_string()).unwrap_or_default()
    )))
}

fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| Error::Connect(format!("{host} could not be found: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(Error::Connect(format!("{host} has no address")));
    }
    Ok(addrs)
}

/// "ScyllaDB 6.2.0" or "Cassandra 5.0.2".
async fn server_version(session: &Session) -> String {
    let scylla = session
        .query_unpaged(
            "SELECT version FROM system.versions WHERE key = 'local'",
            (),
        )
        .await
        .ok()
        .and_then(|r| r.into_rows_result().ok())
        .and_then(|r| r.maybe_first_row::<(Option<String>,)>().ok().flatten())
        .and_then(|(v,)| v);
    if let Some(version) = scylla {
        return format!("ScyllaDB {version}");
    }
    let cassandra = session
        .query_unpaged(
            "SELECT release_version FROM system.local WHERE key = 'local'",
            (),
        )
        .await
        .ok()
        .and_then(|r| r.into_rows_result().ok())
        .and_then(|r| r.maybe_first_row::<(Option<String>,)>().ok().flatten())
        .and_then(|(v,)| v);
    match cassandra {
        Some(version) => format!("Cassandra {version}"),
        None => "Cassandra".to_string(),
    }
}

fn query_error(e: impl std::fmt::Display) -> Error {
    Error::Query(e.to_string())
}

/// Runs `work` until it ends or Stop is pressed.
async fn cancellable<T>(
    cancel: &mut watch::Receiver<u64>,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        result = work => result,
        _ = cancel.changed() => Err(Error::Cancelled),
    }
}

/// A result's rows, read as dynamic values.
fn rows_of(result: &QueryRowsResult) -> Result<Vec<Row>> {
    let mut out = Vec::with_capacity(result.rows_num());
    for row in result.rows::<CqlRow>().map_err(query_error)? {
        let row = row.map_err(query_error)?;
        out.push(util::row(
            row.columns
                .iter()
                .map(|c| convert::value(c.as_ref()))
                .collect(),
        ));
    }
    Ok(out)
}

fn columns_of(result: &QueryRowsResult) -> Vec<Column> {
    result
        .column_specs()
        .iter()
        .map(|spec| {
            let name = convert::type_name(spec.typ());
            let kind = convert::kind_of(&name);
            Column::new(spec.name(), name, kind)
        })
        .collect()
}

fn more_pages(state: PagingStateResponse) -> Option<PagingState> {
    match state {
        PagingStateResponse::HasMorePages { state } => Some(state),
        PagingStateResponse::NoMorePages => None,
    }
}

/// The columns of a table or view, partition key first, then clustering columns, then
/// the rest in name order.
async fn table_columns(inner: &Inner, object: &ObjectRef) -> Result<Vec<Column>> {
    let keyspace = keyspace_of(&object.namespace)?;
    let result = inner
        .session
        .query_unpaged(
            "SELECT column_name, kind, position, type FROM system_schema.columns \
             WHERE keyspace_name = ? AND table_name = ?",
            (keyspace, object.name.as_str()),
        )
        .await
        .map_err(query_error)?
        .into_rows_result()
        .map_err(query_error)?;
    let mut found: Vec<(u8, i32, Column)> = Vec::new();
    for row in result
        .rows::<(String, String, i32, String)>()
        .map_err(query_error)?
    {
        let (name, kind, position, type_name) = row.map_err(query_error)?;
        let rank = match kind.as_str() {
            "partition_key" => 0,
            "clustering" => 1,
            "static" => 2,
            _ => 3,
        };
        let mut column = Column::new(name, type_name.clone(), convert::kind_of(&type_name));
        column.nullable = Some(rank >= 2);
        found.push((rank, position, column));
    }
    if found.is_empty() {
        return Err(Error::Query(format!(
            "{}.{} was not found.",
            keyspace, object.name
        )));
    }
    found.sort_by(|a, b| (a.0, a.1, &a.2.name).cmp(&(b.0, b.1, &b.2.name)));
    let mut key = 0u16;
    Ok(found
        .into_iter()
        .map(|(rank, _, mut column)| {
            if rank < 2 {
                key += 1;
                column.primary_key = Some(key);
            }
            column
        })
        .collect())
}

fn keyspace_of(namespace: &[String]) -> Result<&str> {
    namespace
        .first()
        .map(String::as_str)
        .ok_or_else(|| Error::Query("Pick a keyspace first.".into()))
}

fn qualified(object: &ObjectRef) -> Result<String> {
    Ok(format!(
        "{}.{}",
        ident(keyspace_of(&object.namespace)?),
        ident(&object.name)
    ))
}

/// The `WHERE` clause for a browse request's filters, with `ALLOW FILTERING`, or empty.
pub fn where_clause(columns: &[Column], request: &BrowseRequest) -> Result<String> {
    if request.match_any && request.filters.len() > 1 {
        return Err(Error::Query(
            "CQL has no OR: Cassandra filters can only all apply at once.".into(),
        ));
    }
    let mut conditions = Vec::new();
    for filter in &request.filters {
        conditions.push(condition(columns, filter)?);
    }
    if let Some(raw) = request
        .raw_where
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        conditions.push(raw.to_string());
    }
    if conditions.is_empty() {
        return Ok(String::new());
    }
    Ok(format!(
        " WHERE {} ALLOW FILTERING",
        conditions.join(" AND ")
    ))
}

fn condition(columns: &[Column], filter: &Filter) -> Result<String> {
    let column = columns
        .iter()
        .find(|c| c.name == filter.column)
        .ok_or_else(|| Error::Query(format!("There is no column {}.", filter.column)))?;
    let name = ident(&column.name);
    let lit = |v: &Value| convert::literal(&column.type_name, v);
    let op = match filter.op {
        FilterOp::Eq => "=",
        FilterOp::Lt => "<",
        FilterOp::LtEq => "<=",
        FilterOp::Gt => ">",
        FilterOp::GtEq => ">=",
        FilterOp::NotEq => "!=",
        FilterOp::In => {
            if filter.values.is_empty() {
                return Err(Error::Query("IN needs at least one value.".into()));
            }
            let list: Result<Vec<String>> = filter.values.iter().map(lit).collect();
            return Ok(format!("{name} IN ({})", list?.join(", ")));
        }
        FilterOp::Between => {
            let [low, high] = filter.values.as_slice() else {
                return Err(Error::Query("BETWEEN needs two values.".into()));
            };
            return Ok(format!(
                "{name} >= {} AND {name} <= {}",
                lit(low)?,
                lit(high)?
            ));
        }
        FilterOp::Contains if column.kind == deltos_data::ValueKind::Json => {
            // An element of a list or set, or a value of a map.
            let element = element_type(&column.type_name);
            let value = convert::literal(&element, &filter.value)?;
            return Ok(format!("{name} CONTAINS {value}"));
        }
        _ => {
            return Err(Error::Query(
                "Cassandra filters with =, !=, <, <=, >, >=, IN, BETWEEN, and CONTAINS on \
                 collections."
                    .into(),
            ));
        }
    };
    Ok(format!("{name} {op} {}", lit(&filter.value)?))
}

/// The element type of a list or set, or the value type of a map.
fn element_type(type_name: &str) -> String {
    let mut t = type_name.trim();
    while let Some(inner) = t.strip_prefix("frozen<").and_then(|r| r.strip_suffix('>')) {
        t = inner.trim();
    }
    let Some((outer, rest)) = t.split_once('<') else {
        return "text".into();
    };
    let inner = rest.strip_suffix('>').unwrap_or(rest);
    if outer.trim().eq_ignore_ascii_case("map") {
        // The value type follows the first comma outside brackets.
        let mut depth = 0;
        for (i, c) in inner.char_indices() {
            match c {
                '<' => depth += 1,
                '>' => depth -= 1,
                ',' if depth == 0 => return inner[i + 1..].trim().to_string(),
                _ => {}
            }
        }
    }
    inner.trim().to_string()
}

/// A paging state as a page's `last_key`.
fn paging_key(state: &PagingState) -> Option<Vec<(String, Value)>> {
    let bytes = state.as_bytes_slice()?;
    Some(vec![(
        PAGING_KEY.to_string(),
        Value::Bytes(bytes.to_vec().into()),
    )])
}

fn paging_from(seek: &Option<Vec<(String, Value)>>) -> Option<PagingState> {
    let seek = seek.as_ref()?;
    match seek.iter().find(|(k, _)| k == PAGING_KEY).map(|(_, v)| v) {
        Some(Value::Bytes(b)) => Some(PagingState::new_from_raw_bytes(b.to_vec())),
        _ => None,
    }
}

impl Inner {
    fn watch(&self) -> watch::Receiver<u64> {
        self.cancel.subscribe()
    }

    async fn browse(&self, object: &ObjectRef, request: &BrowseRequest) -> Result<BrowsePage> {
        if !request.sort.is_empty() {
            return Err(Error::Query(
                "Cassandra returns rows in the order of their partition tokens, which \
                 cannot be sorted here. Use ORDER BY on a clustering column in the editor."
                    .into(),
            ));
        }
        let columns = table_columns(self, object).await?;
        let list: Vec<String> = columns.iter().map(|c| ident(&c.name)).collect();
        let text = format!(
            "SELECT {} FROM {}{}",
            list.join(", "),
            qualified(object)?,
            where_clause(&columns, request)?
        );
        let limit = (request.limit as usize).clamp(1, util::MAX_BATCH);
        let mut state = paging_from(&request.seek_after);
        let mut cancel = self.watch();
        if state.is_none() && request.offset > 0 {
            // No paging state to resume from: read up to the offset and drop the rows.
            let mut skip = request.offset;
            let mut at = PagingState::start();
            while skip > 0 {
                let size = skip.min(SKIP_PAGE as u64) as usize;
                let (result, next) = cancellable(&mut cancel, self.page(&text, size, at)).await?;
                let got = result.into_rows_result().map_err(query_error)?.rows_num() as u64;
                skip = skip.saturating_sub(got);
                match more_pages(next) {
                    Some(next) => at = next,
                    None => {
                        return Ok(BrowsePage {
                            columns: columns.into(),
                            rows: Vec::new(),
                            more: false,
                            last_key: None,
                        });
                    }
                }
            }
            state = Some(at);
        }
        let mut at = state.unwrap_or_else(PagingState::start);
        let mut rows = Vec::with_capacity(limit.min(10_000));
        let mut next_state = None;
        while rows.len() < limit {
            let (result, next) =
                cancellable(&mut cancel, self.page(&text, limit - rows.len(), at)).await?;
            let result = result.into_rows_result().map_err(query_error)?;
            rows.extend(rows_of(&result)?);
            match more_pages(next) {
                Some(next) => {
                    at = next.clone();
                    next_state = Some(next);
                }
                None => {
                    next_state = None;
                    break;
                }
            }
        }
        Ok(BrowsePage {
            columns: columns.into(),
            rows,
            more: next_state.is_some(),
            last_key: next_state.as_ref().and_then(paging_key),
        })
    }

    async fn page(
        &self,
        text: &str,
        size: usize,
        at: PagingState,
    ) -> Result<(QueryResult, PagingStateResponse)> {
        let mut statement = Statement::new(text.to_string());
        statement.set_page_size(size.clamp(1, i32::MAX as usize) as i32);
        self.session
            .query_single_page(statement, (), at)
            .await
            .map_err(query_error)
    }

    async fn count(&self, object: &ObjectRef, request: &BrowseRequest, exact: bool) -> Result<u64> {
        let filtered = !request.filters.is_empty()
            || request
                .raw_where
                .as_deref()
                .is_some_and(|r| !r.trim().is_empty());
        let columns = table_columns(self, object).await?;
        if !exact {
            if filtered {
                // Counting filtered rows reads the whole table; that waits for a request.
                return Err(Error::Query(
                    "Cassandra keeps no estimate of filtered rows; count them exactly to \
                     scan the table."
                        .into(),
                ));
            }
            return self.estimate(object, &columns).await;
        }
        let text = format!(
            "SELECT COUNT(*) FROM {}{}",
            qualified(object)?,
            where_clause(&columns, request)?
        );
        let mut statement = Statement::new(text);
        statement.set_request_timeout(Some(STATEMENT_TIMEOUT));
        let mut cancel = self.watch();
        let result = cancellable(&mut cancel, async {
            self.session
                .query_unpaged(statement, ())
                .await
                .map_err(query_error)
        })
        .await?
        .into_rows_result()
        .map_err(query_error)?;
        let (n,) = result.first_row::<(i64,)>().map_err(query_error)?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// About how many rows a table has. Rows are counted outright, reading only a key
    /// column, up to [`PROBE_ROWS`]. Past that, a table with one row per partition uses
    /// the partition count the server keeps; any other is reported at the probe's size,
    /// since partitions say nothing of how many rows each holds.
    async fn estimate(&self, object: &ObjectRef, columns: &[Column]) -> Result<u64> {
        let first = columns
            .first()
            .ok_or_else(|| Error::Query("The table has no columns.".into()))?;
        let text = format!("SELECT {} FROM {}", ident(&first.name), qualified(object)?);
        let mut cancel = self.watch();
        let mut seen: u64 = 0;
        let mut at = PagingState::start();
        loop {
            let (result, next) = cancellable(&mut cancel, self.page(&text, SKIP_PAGE, at)).await?;
            seen += result.into_rows_result().map_err(query_error)?.rows_num() as u64;
            match more_pages(next) {
                Some(next) if seen < PROBE_ROWS => at = next,
                Some(_) => break,
                None => return Ok(seen),
            }
        }
        let clustered = columns.iter().filter(|c| c.primary_key.is_some()).count()
            > self.partition_key_len(object).await.unwrap_or(0);
        if !clustered && let Some(partitions) = self.partitions(object).await {
            return Ok(partitions.max(seen));
        }
        Ok(seen)
    }

    /// How many columns make up a table's partition key.
    async fn partition_key_len(&self, object: &ObjectRef) -> Option<usize> {
        let keyspace = object.namespace.first()?;
        let result = self
            .session
            .query_unpaged(
                "SELECT kind FROM system_schema.columns WHERE keyspace_name = ? AND table_name = ?",
                (keyspace.as_str(), object.name.as_str()),
            )
            .await
            .ok()?
            .into_rows_result()
            .ok()?;
        let mut n = 0;
        for row in result.rows::<(String,)>().ok()? {
            if row.ok()?.0 == "partition_key" {
                n += 1;
            }
        }
        Some(n)
    }

    /// The partition count the server keeps for a table, when it has one above zero.
    async fn partitions(&self, object: &ObjectRef) -> Option<u64> {
        let keyspace = object.namespace.first()?;
        let result = self
            .session
            .query_unpaged(
                "SELECT partitions_count FROM system.size_estimates \
                 WHERE keyspace_name = ? AND table_name = ?",
                (keyspace.as_str(), object.name.as_str()),
            )
            .await
            .ok()?
            .into_rows_result()
            .ok()?;
        let mut total: u64 = 0;
        for row in result.rows::<(Option<i64>,)>().ok()? {
            let (n,) = row.ok()?;
            total = total.saturating_add(u64::try_from(n.unwrap_or(0)).unwrap_or(0));
        }
        (total > 0).then_some(total)
    }

    /// Switches the session to `keyspace` unless it is there already. Call with the
    /// keyspace lock held, and do not cancel: the driver finishes a switch it has begun
    /// even when its caller stops waiting, so a dropped switch would leave the record
    /// behind the session.
    async fn switch(&self, current: &mut Option<String>, keyspace: &str) -> Result<()> {
        if current.as_deref() == Some(keyspace) {
            return Ok(());
        }
        *current = None;
        self.session
            .use_keyspace(keyspace.to_string(), true)
            .await
            .map_err(query_error)?;
        *current = Some(keyspace.to_string());
        Ok(())
    }

    /// Prepares `text` with the session on `keyspace`, so unqualified names resolve
    /// there whatever another editor picks next. A prepared statement keeps the tables
    /// it resolved, so later pages do not depend on the session's keyspace.
    async fn prepare(&self, text: &str, keyspace: Option<&str>) -> Result<PreparedStatement> {
        let mut current = self.keyspace.lock().await;
        if let Some(keyspace) = keyspace {
            self.switch(&mut current, keyspace).await?;
        }
        self.session
            .prepare(text.to_string())
            .await
            .map_err(query_error)
    }

    async fn execute(
        self: Arc<Self>,
        statement: String,
        options: ExecuteOptions,
    ) -> Result<RowStream> {
        let text = statement.trim().trim_end_matches(';').trim().to_string();
        if text.is_empty() {
            return Ok(RowStream::affected(None));
        }
        let size = util::batch_size(options.batch_size);
        let mut cancel = self.watch();
        if let Some(keyspace) = cql::use_target(&text) {
            // Kept as the keyspace for statements that name none, as in cqlsh.
            let mut current = self.keyspace.lock().await;
            self.switch(&mut current, &keyspace).await?;
            if let Ok(mut chosen) = self.chosen.lock() {
                *chosen = Some(keyspace.clone());
            }
            let mut stream = RowStream::affected(None);
            stream
                .messages
                .push(format!("Now using keyspace {keyspace}."));
            return Ok(stream);
        }
        let keyspace = options
            .namespace
            .as_ref()
            .and_then(|n| n.first().cloned())
            .or_else(|| self.chosen.lock().ok().and_then(|c| c.clone()));
        if keyspace.is_none() && needs_keyspace(&text) && !names_keyspace(&text) {
            // The session may sit in a keyspace another part of the app switched to,
            // which the person never picked; an unqualified name would land there.
            let current = self.keyspace.lock().await;
            if current.is_some() {
                return Err(Error::Query(
                    "This connection has no keyspace picked. Run USE with one first, or \
                     write names as keyspace.table."
                        .into(),
                ));
            }
        }
        // A line comment on the last line would otherwise run to the end of the text,
        // past where the server expects more.
        let text = format!("{text}\n");
        let mut prepared = self.prepare(&text, keyspace.as_deref()).await?;
        prepared.set_page_size(size.min(i32::MAX as usize) as i32);
        prepared.set_request_timeout(Some(STATEMENT_TIMEOUT));
        let (result, next) = cancellable(&mut cancel, async {
            self.session
                .execute_single_page(&prepared, (), PagingState::start())
                .await
                .map_err(query_error)
        })
        .await?;
        let messages: Vec<String> = result.warnings().map(str::to_string).collect();
        if !result.is_rows() {
            let mut stream = RowStream::affected(None);
            stream.messages = messages;
            return Ok(stream);
        }
        let result = result.into_rows_result().map_err(query_error)?;
        let columns: Arc<[Column]> = columns_of(&result).into();
        let first = rows_of(&result)?;
        drop(result);
        let (tx, rx) = mpsc::channel::<Result<RowBatch>>(1);
        let inner = self.clone();
        self.rt.spawn(async move {
            if tx.send(Ok(RowBatch { rows: first })).await.is_err() {
                return;
            }
            let mut at = more_pages(next);
            while let Some(state) = at.take() {
                let page = tokio::select! {
                    page = inner.session.execute_single_page(&prepared, (), state) => page,
                    _ = cancel.changed() => {
                        let _ = tx.send(Err(Error::Cancelled)).await;
                        return;
                    }
                    _ = tx.closed() => return,
                };
                let batch = page.map_err(query_error).and_then(|(result, next)| {
                    at = more_pages(next);
                    let result = result.into_rows_result().map_err(query_error)?;
                    rows_of(&result)
                });
                if batch.as_ref().is_ok_and(|rows| rows.is_empty()) {
                    continue;
                }
                let failed = batch.is_err();
                if tx.send(batch.map(|rows| RowBatch { rows })).await.is_err() || failed {
                    return;
                }
            }
        });
        Ok(RowStream {
            columns,
            batches: util::channel_stream(rx),
            affected: None,
            messages,
        })
    }

    /// Whether the `SELECT` of an [`EditStatement::check`] finds the row.
    async fn row_exists(&self, check: &str) -> Result<bool> {
        let result = self
            .session
            .query_unpaged(check.to_string(), ())
            .await
            .map_err(query_error)?
            .into_rows_result()
            .map_err(query_error)?;
        Ok(result.rows_num() > 0)
    }

    /// Runs one edit; false when its condition (`IF EXISTS`, `IF NOT EXISTS`) failed.
    async fn run_edit(&self, text: String, conditional: bool) -> Result<bool> {
        let mut statement = Statement::new(text);
        statement.set_request_timeout(Some(STATEMENT_TIMEOUT));
        let result = self
            .session
            .query_unpaged(statement, ())
            .await
            .map_err(query_error)?;
        if !conditional || !result.is_rows() {
            return Ok(true);
        }
        // A conditional statement answers with `[applied]` first.
        let result = result.into_rows_result().map_err(query_error)?;
        let applied = result
            .rows::<CqlRow>()
            .map_err(query_error)?
            .next()
            .and_then(|r| r.ok())
            .and_then(|r| r.columns.into_iter().next().flatten());
        Ok(!matches!(
            applied,
            Some(scylla::value::CqlValue::Boolean(false))
        ))
    }

    async fn apply_edits(&self, object: &ObjectRef, edits: &[RowEdit]) -> Result<u64> {
        let columns = table_columns(self, object).await?;
        let mut done = 0u64;
        let progress = |e: Error, done: u64| match done {
            0 => e,
            n => Error::Query(format!(
                "{e}\n{n} of {} edits were saved before this one; Cassandra keeps them.",
                edits.len()
            )),
        };
        for edit in edits {
            let Some(statement) =
                edit_statement(object, &columns, edit).map_err(|e| progress(e, done))?
            else {
                continue;
            };
            let mut outcome = self.run_edit(statement.text, statement.conditional).await;
            if statement.conditional
                && let Err(e) = &outcome
                && refuses_conditions(&e.to_string())
            {
                // Without lightweight transactions the condition is checked with a read
                // first. Another client can still slip in between the two.
                let found = self.row_exists(&statement.check).await;
                outcome = match (found, edit) {
                    (Err(e), _) => Err(e),
                    (Ok(true), RowEdit::Insert { .. }) | (Ok(false), RowEdit::Update { .. }) => {
                        Ok(false)
                    }
                    _ => self.run_edit(statement.plain, false).await,
                };
            }
            match outcome {
                Ok(true) => done += 1,
                Ok(false) => {
                    return Err(progress(Error::Query(statement.refused.to_string()), done));
                }
                Err(e) => return Err(progress(e, done)),
            }
        }
        Ok(done)
    }

    async fn namespaces(&self) -> Result<Vec<Namespace>> {
        let result = self
            .session
            .query_unpaged("SELECT keyspace_name FROM system_schema.keyspaces", ())
            .await
            .map_err(query_error)?
            .into_rows_result()
            .map_err(query_error)?;
        let mut names = Vec::new();
        for row in result.rows::<(String,)>().map_err(query_error)? {
            names.push(row.map_err(query_error)?.0);
        }
        names.sort_by(|a, b| (a.starts_with("system"), a).cmp(&(b.starts_with("system"), b)));
        Ok(names
            .into_iter()
            .map(|name| Namespace {
                path: vec![name],
                kind: NamespaceKind::Keyspace,
            })
            .collect())
    }

    async fn objects(&self, namespace: &[String]) -> Result<Vec<ObjectEntry>> {
        let keyspace = keyspace_of(namespace)?;
        let tables = self
            .session
            .query_unpaged(
                "SELECT table_name, comment FROM system_schema.tables WHERE keyspace_name = ?",
                (keyspace,),
            )
            .await
            .map_err(query_error)?
            .into_rows_result()
            .map_err(query_error)?;
        let mut out = Vec::new();
        for row in tables
            .rows::<(String, Option<String>)>()
            .map_err(query_error)?
        {
            let (name, comment) = row.map_err(query_error)?;
            out.push(entry(namespace, name, ObjectKind::Table, comment));
        }
        // ScyllaDB keeps a view behind each secondary index; those are not the
        // person's own.
        let indexes = if self.scylla {
            self.index_names(keyspace).await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let views = self
            .session
            .query_unpaged(
                "SELECT view_name, comment FROM system_schema.views WHERE keyspace_name = ?",
                (keyspace,),
            )
            .await
            .map_err(query_error)?
            .into_rows_result()
            .map_err(query_error)?;
        for row in views
            .rows::<(String, Option<String>)>()
            .map_err(query_error)?
        {
            let (name, comment) = row.map_err(query_error)?;
            if self.scylla && indexes.iter().any(|i| format!("{i}_index") == name) {
                continue;
            }
            out.push(entry(
                namespace,
                name,
                ObjectKind::MaterializedView,
                comment,
            ));
        }
        out.sort_by(|a, b| a.object.name.cmp(&b.object.name));
        Ok(out)
    }

    async fn index_names(&self, keyspace: &str) -> Result<Vec<String>> {
        let result = self
            .session
            .query_unpaged(
                "SELECT index_name FROM system_schema.indexes WHERE keyspace_name = ?",
                (keyspace,),
            )
            .await
            .map_err(query_error)?
            .into_rows_result()
            .map_err(query_error)?;
        let mut out = Vec::new();
        for row in result.rows::<(String,)>().map_err(query_error)? {
            out.push(row.map_err(query_error)?.0);
        }
        Ok(out)
    }

    async fn describe(&self, object: &ObjectRef) -> Result<ObjectInfo> {
        let columns = table_columns(self, object).await?;
        let keyspace = keyspace_of(&object.namespace)?;
        let mut indexes = vec![Index {
            name: "PRIMARY KEY".to_string(),
            columns: columns
                .iter()
                .filter(|c| c.primary_key.is_some())
                .map(|c| c.name.clone())
                .collect(),
            unique: true,
            primary: true,
            method: None,
            constraint: true,
        }];
        let result = self
            .session
            .query_unpaged(
                "SELECT index_name, kind, options FROM system_schema.indexes \
                 WHERE keyspace_name = ? AND table_name = ?",
                (keyspace, object.name.as_str()),
            )
            .await
            .map_err(query_error)?
            .into_rows_result()
            .map_err(query_error)?;
        for row in result
            .rows::<(
                String,
                Option<String>,
                Option<std::collections::HashMap<String, String>>,
            )>()
            .map_err(query_error)?
        {
            let (name, kind, options) = row.map_err(query_error)?;
            let options = options.unwrap_or_default();
            let target = options.get("target").cloned().unwrap_or_default();
            let method = options
                .get("class_name")
                .cloned()
                .or(kind)
                .map(|m| m.to_ascii_lowercase());
            indexes.push(Index {
                name,
                columns: vec![target.trim_matches('"').to_string()],
                unique: false,
                primary: false,
                method,
                constraint: false,
            });
        }
        let (comment, definition) = match object.kind {
            ObjectKind::MaterializedView => self.view_definition(keyspace, &object.name).await?,
            _ => (self.table_comment(keyspace, &object.name).await, None),
        };
        Ok(ObjectInfo {
            columns,
            indexes,
            comment,
            definition,
            ..ObjectInfo::default()
        })
    }

    async fn table_comment(&self, keyspace: &str, table: &str) -> Option<String> {
        let result = self
            .session
            .query_unpaged(
                "SELECT comment FROM system_schema.tables WHERE keyspace_name = ? AND table_name = ?",
                (keyspace, table),
            )
            .await
            .ok()?
            .into_rows_result()
            .ok()?;
        let (comment,) = result.maybe_first_row::<(Option<String>,)>().ok()??;
        comment.filter(|c| !c.is_empty())
    }

    async fn view_definition(
        &self,
        keyspace: &str,
        view: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let result = self
            .session
            .query_unpaged(
                "SELECT base_table_name, where_clause, comment FROM system_schema.views \
                 WHERE keyspace_name = ? AND view_name = ?",
                (keyspace, view),
            )
            .await
            .map_err(query_error)?
            .into_rows_result()
            .map_err(query_error)?;
        let Some((base, filter, comment)) = result
            .maybe_first_row::<(Option<String>, Option<String>, Option<String>)>()
            .map_err(query_error)?
        else {
            return Ok((None, None));
        };
        let definition = base.map(|base| {
            let mut text = format!("SELECT * FROM {}.{}", ident(keyspace), ident(&base));
            if let Some(filter) = filter.filter(|f| !f.trim().is_empty()) {
                text.push_str(" WHERE ");
                text.push_str(&filter);
            }
            text
        });
        Ok((comment.filter(|c| !c.is_empty()), definition))
    }
}

/// Whether a server error says it runs no conditional statements.
/// Whether a server error says the table takes no lightweight transactions at all, as
/// ScyllaDB says for a keyspace that uses tablets. A Paxos timeout or contention is not
/// that, and must not lead to a write without its condition.
fn refuses_conditions(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    (m.contains("lightweight transaction") || m.contains("lwt"))
        && (m.contains("not supported") || m.contains("not yet supported"))
}

/// Whether a statement names a table, type or function, which an unqualified name
/// resolves in the session's keyspace. Statements on keyspaces and roles do not.
fn needs_keyspace(text: &str) -> bool {
    let text = cql::for_assessment(text).to_ascii_uppercase();
    let words: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .take(5)
        .collect();
    match words.first().copied() {
        Some("SELECT" | "INSERT" | "UPDATE" | "DELETE" | "TRUNCATE" | "BEGIN") => true,
        Some("CREATE" | "ALTER" | "DROP") => words[1..]
            .iter()
            .find(|w| !matches!(**w, "OR" | "REPLACE" | "CUSTOM"))
            .is_some_and(|w| {
                matches!(
                    *w,
                    "TABLE"
                        | "COLUMNFAMILY"
                        | "INDEX"
                        | "TYPE"
                        | "FUNCTION"
                        | "AGGREGATE"
                        | "MATERIALIZED"
                        | "TRIGGER"
                )
            }),
        _ => false,
    }
}

/// Whether CQL text names a table as `keyspace.table`: a dot between two names, outside
/// strings and comments, rather than in a number.
fn names_keyspace(text: &str) -> bool {
    let text = cql::for_assessment(text);
    let bytes = text.as_bytes();
    bytes.iter().enumerate().any(|(i, b)| {
        *b == b'.'
            && i > 0
            && bytes
                .get(i + 1)
                .is_some_and(|n| n.is_ascii_alphabetic() || *n == b'_' || *n == b'"')
            && {
                // The name before the dot starts with a letter, an underscore or a quote.
                let start = bytes[..i]
                    .iter()
                    .rposition(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
                    .map_or(0, |p| p + 1);
                bytes[i - 1] == b'"'
                    || bytes
                        .get(start)
                        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
                        && start < i
            }
    })
}

/// The CQL that applies one edit from the table view.
#[derive(Debug, Clone, PartialEq)]
pub struct EditStatement {
    pub text: String,
    /// Whether it carries an `IF` condition the server may refuse.
    pub conditional: bool,
    /// What to say when the condition is refused.
    pub refused: &'static str,
    /// The statement without its condition, for a server that runs no lightweight
    /// transactions (ScyllaDB keyspaces with tablets, for one).
    pub plain: String,
    /// A `SELECT` that finds the row, to check the condition by hand there.
    pub check: String,
}

/// The statement for `edit` on `object`, whose columns (with their CQL types and primary
/// key) are `columns`. `None` for an update that changes nothing. Values are checked
/// against their columns' types, so a cell typed into the grid cannot become anything but
/// a literal.
pub fn edit_statement(
    object: &ObjectRef,
    columns: &[Column],
    edit: &RowEdit,
) -> Result<Option<EditStatement>> {
    if object.kind != ObjectKind::Table {
        return Err(Error::Query(
            "A materialized view changes with its base table.".into(),
        ));
    }
    let table = qualified(object)?;
    let column = |name: &str| {
        columns
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| Error::Query(format!("There is no column {name}.")))
    };
    let key_names: Vec<&str> = columns
        .iter()
        .filter(|c| c.primary_key.is_some())
        .map(|c| c.name.as_str())
        .collect();
    if key_names.is_empty() {
        return Err(Error::Query(format!(
            "The primary key of {} is not known.",
            object.name
        )));
    }
    let key_clause = |key: &[(String, Value)]| -> Result<String> {
        let mut parts = Vec::new();
        for name in &key_names {
            let value = key
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v)
                .filter(|v| !v.is_null())
                .ok_or_else(|| Error::Query(format!("The row's key has no value for {name}.")))?;
            let c = column(name)?;
            parts.push(format!(
                "{} = {}",
                ident(name),
                convert::literal(&c.type_name, value)?
            ));
        }
        Ok(parts.join(" AND "))
    };
    let first_key = ident(key_names[0]);
    let check = |key: &str| format!("SELECT {first_key} FROM {table} WHERE {key} LIMIT 1");
    Ok(Some(match edit {
        RowEdit::Update { key, changes } => {
            if changes.is_empty() {
                return Ok(None);
            }
            let mut sets = Vec::new();
            for (name, value) in changes {
                let c = column(name)?;
                if c.primary_key.is_some() {
                    return Err(Error::Query(format!(
                        "{name} is part of the primary key, which Cassandra cannot change. \
                         Insert a copy of the row and delete the old one."
                    )));
                }
                let lit = convert::literal(&c.type_name, value)?;
                sets.push(format!("{} = {lit}", ident(name)));
            }
            let key = key_clause(key)?;
            let plain = format!("UPDATE {table} SET {} WHERE {key}", sets.join(", "));
            EditStatement {
                text: format!("{plain} IF EXISTS"),
                conditional: true,
                refused: "The row was not found; it may have been deleted.",
                plain,
                check: check(&key),
            }
        }
        RowEdit::Insert { values } => {
            for name in &key_names {
                if !values.iter().any(|(k, v)| k == name && !v.is_null()) {
                    return Err(Error::Query(format!(
                        "A new row needs a value for {name}, which is part of the primary key."
                    )));
                }
            }
            let mut names = Vec::new();
            let mut lits = Vec::new();
            for (name, value) in values {
                if value.is_null() {
                    continue;
                }
                let c = column(name)?;
                names.push(ident(name));
                lits.push(convert::literal(&c.type_name, value)?);
            }
            let plain = format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                names.join(", "),
                lits.join(", ")
            );
            EditStatement {
                text: format!("{plain} IF NOT EXISTS"),
                conditional: true,
                refused: "A row with this primary key already exists.",
                plain,
                check: check(&key_clause(values)?),
            }
        }
        RowEdit::Delete { key } => {
            let key = key_clause(key)?;
            let text = format!("DELETE FROM {table} WHERE {key}");
            EditStatement {
                plain: text.clone(),
                text,
                conditional: false,
                refused: "",
                check: check(&key),
            }
        }
    }))
}

fn entry(
    namespace: &[String],
    name: String,
    kind: ObjectKind,
    comment: Option<String>,
) -> ObjectEntry {
    ObjectEntry {
        object: ObjectRef {
            namespace: namespace.to_vec(),
            name,
            kind,
        },
        estimated_rows: None,
        size_bytes: None,
        comment: comment.filter(|c| !c.is_empty()),
    }
}

struct Stop(watch::Sender<u64>);

impl CancelHandle for Stop {
    fn cancel(&self) -> BoxFuture<'static, Result<()>> {
        self.0.send_modify(|n| *n = n.wrapping_add(1));
        Box::pin(async { Ok(()) })
    }
}

impl Connection for CassandraConnection {
    fn kind(&self) -> DriverKind {
        DriverKind::Cassandra
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            schemas: false,
            transactions: false,
            edit_rows: true,
            cancel: true,
            language: "cql",
            documents: false,
        }
    }

    fn server_version(&self) -> String {
        self.inner.version.clone()
    }

    fn namespaces(&self) -> BoxFuture<'_, Result<Vec<Namespace>>> {
        self.spawn(|inner| async move { inner.namespaces().await })
    }

    fn objects<'a>(&'a self, namespace: &'a [String]) -> BoxFuture<'a, Result<Vec<ObjectEntry>>> {
        let namespace = namespace.to_vec();
        self.spawn(|inner| async move { inner.objects(&namespace).await })
    }

    fn describe<'a>(&'a self, object: &'a ObjectRef) -> BoxFuture<'a, Result<ObjectInfo>> {
        let object = object.clone();
        self.spawn(|inner| async move { inner.describe(&object).await })
    }

    fn browse<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
    ) -> BoxFuture<'a, Result<BrowsePage>> {
        let object = object.clone();
        let request = request.clone();
        self.spawn_abortable(|inner| async move { inner.browse(&object, &request).await })
    }

    fn count<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
        exact: bool,
    ) -> BoxFuture<'a, Result<u64>> {
        let object = object.clone();
        let request = request.clone();
        self.spawn_abortable(|inner| async move { inner.count(&object, &request, exact).await })
    }

    fn execute<'a>(
        &'a self,
        statement: &'a str,
        options: &'a ExecuteOptions,
    ) -> BoxFuture<'a, Result<RowStream>> {
        let statement = statement.to_string();
        let options = options.clone();
        self.spawn(|inner| inner.execute(statement, options))
    }

    fn apply_edits<'a>(
        &'a self,
        object: &'a ObjectRef,
        edits: &'a [RowEdit],
    ) -> BoxFuture<'a, Result<u64>> {
        let object = object.clone();
        let edits = edits.to_vec();
        self.spawn(|inner| async move { inner.apply_edits(&object, &edits).await })
    }

    fn cancel_handle(&self) -> Option<Arc<dyn CancelHandle>> {
        Some(Arc::new(Stop(self.inner.cancel.clone())))
    }
}
