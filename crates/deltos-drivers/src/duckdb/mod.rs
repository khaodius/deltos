//! DuckDB, through duckdb-rs and the bundled DuckDB library, with its Parquet and JSON
//! readers built in.
//!
//! `ConnectionConfig::database` (or a `duckdb://` URL) names what to open:
//!
//! - a DuckDB database file;
//! - a CSV, TSV, Parquet or JSON file, a glob over such files (`/logs/*.parquet`) or a
//!   folder of them, each opened as a view in an in-memory database (see [`files`]);
//! - nothing, or `:memory:`, for a scratch in-memory database. With the `deltos()` table
//!   function (see [`federation`]) that is the place to join data across connections.
//!
//! Options: `create=true` creates a database file that does not exist yet (otherwise a
//! mistyped path is an error rather than a new empty database), and `read_only=true`.
//!
//! # Threads and memory
//!
//! A DuckDB connection is used from one thread at a time, so each [`DuckdbConnection`]
//! runs two: a metadata thread for the sidebar, the table view and edits, and a query
//! thread for statements the person runs, which keeps their transaction and session
//! settings. Results stream: DuckDB hands over one chunk of about two thousand rows at a
//! time as the caller pulls, so a result of any size costs one batch of memory.
//!
//! The query thread holds one open result at a time. A statement started while one is
//! open runs on a fresh connection to the same database, in its own thread, unless the
//! person has a transaction open: then it must run in that transaction, and the result
//! still open ends with a message that says why.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use ::duckdb as db;
use ::duckdb::arrow::record_batch::RecordBatch;
use deltos_data::{
    BrowsePage, BrowseRequest, CancelHandle, Capabilities, Column, Connection, ConnectionConfig,
    Driver, DriverKind, Error, ExecuteOptions, ForeignKey, Index, Namespace, NamespaceKind,
    ObjectEntry, ObjectInfo, ObjectKind, ObjectRef, Result, Row, RowBatch, RowEdit, RowStream,
    Value, ValueKind,
};
use futures::future::BoxFuture;
use tokio::sync::oneshot;

use crate::sql::{self, BrowseSql, Dialect, order_keys};
use crate::util;

mod convert;
mod federation;
mod files;
#[cfg(test)]
mod tests;

/// DuckDB reads PostgreSQL's quoting and `$1` parameters, so the shared SQL builders
/// write for it as for PostgreSQL. The metadata session also sorts NULLs the PostgreSQL
/// way (see [`DuckdbConnection::open`]), which the seek conditions rely on.
const DIALECT: Dialect = Dialect::Postgres;

/// Opens DuckDB databases and data files.
#[derive(Debug, Clone, Copy, Default)]
pub struct DuckdbDriver;

impl Driver for DuckdbDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Duckdb
    }

    fn connect<'a>(
        &'a self,
        config: &'a ConnectionConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn Connection>>> {
        Box::pin(async move {
            let connection = DuckdbConnection::open(config).await?;
            Ok(Arc::new(connection) as Arc<dyn Connection>)
        })
    }
}

/// The path a `duckdb://`, `duckdb:` or `file://` URL names, or the text itself.
pub(crate) fn url_path(url: &str) -> String {
    crate::url::duckdb_path(url)
}

type Job = Box<dyn FnOnce(&db::Connection) + Send>;

enum Msg {
    Open(OpenRequest),
    Next {
        cursor: u64,
        reply: oneshot::Sender<Result<Option<RowBatch>>>,
    },
    Close {
        cursor: u64,
    },
    Shutdown,
}

struct OpenRequest {
    sql: String,
    batch: usize,
    namespace: Option<Vec<String>>,
    reply: oneshot::Sender<Result<Opened>>,
}

struct Opened {
    /// The open cursor. It is made on the thread that serves it, so a reply nobody reads
    /// still closes the cursor when it is dropped.
    cursor: Option<CursorHandle>,
    columns: Arc<[Column]>,
    affected: Option<u64>,
}

impl Opened {
    fn affected(affected: Option<u64>) -> Self {
        Self {
            cursor: None,
            columns: Arc::from(Vec::new()),
            affected,
        }
    }
}

/// What every thread of one connection shares.
struct Shared {
    next_cursor: AtomicU64,
    /// Interrupt handles of the query thread and of every side thread still running.
    interrupts: Mutex<Vec<(u64, Arc<db::InterruptHandle>)>>,
    /// Cancel handles of the statements `deltos()` runs on other connections.
    remote: Mutex<Vec<(u64, Arc<dyn CancelHandle>)>>,
}

thread_local! {
    /// The connection whose statements this thread runs, on the query and side threads.
    /// The catalog thread has none, so `deltos()` does not run there.
    static STATEMENTS: std::cell::RefCell<Option<Arc<Shared>>> =
        const { std::cell::RefCell::new(None) };
}

/// The connection whose statement is running on this thread, if it is a statement thread.
fn current_statement() -> Option<Arc<Shared>> {
    STATEMENTS.with(|s| s.borrow().clone())
}

fn serve_statements(shared: &Arc<Shared>) {
    STATEMENTS.with(|s| *s.borrow_mut() = Some(shared.clone()));
}

impl Shared {
    fn register(&self, handle: Arc<db::InterruptHandle>) -> u64 {
        let id = self.next_cursor.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut list) = self.interrupts.lock() {
            list.push((id, handle));
        }
        id
    }

    fn unregister(&self, id: u64) {
        if let Ok(mut list) = self.interrupts.lock() {
            list.retain(|(i, _)| *i != id);
        }
    }

    fn register_remote(&self, handle: Arc<dyn CancelHandle>) -> u64 {
        let id = self.next_cursor.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut list) = self.remote.lock() {
            list.push((id, handle));
        }
        id
    }

    fn unregister_remote(&self, id: u64) {
        if let Ok(mut list) = self.remote.lock() {
            list.retain(|(i, _)| *i != id);
        }
    }

    fn interrupt_all(&self) {
        if let Ok(list) = self.interrupts.lock() {
            for (_, handle) in list.iter() {
                handle.interrupt();
            }
        }
        let remote: Vec<Arc<dyn CancelHandle>> = self
            .remote
            .lock()
            .map(|list| list.iter().map(|(_, h)| h.clone()).collect())
            .unwrap_or_default();
        if remote.is_empty() {
            return;
        }
        if let Ok(handle) = crate::runtime::handle() {
            for cancel in remote {
                handle.spawn(async move {
                    if let Err(e) = cancel.cancel().await {
                        tracing::debug!(
                            "could not cancel a {FUNCTION}() read: {e}",
                            FUNCTION = federation::FUNCTION
                        );
                    }
                });
            }
        }
    }
}

/// An open DuckDB database or set of data files.
pub struct DuckdbConnection {
    /// `None` stops the thread.
    meta: mpsc::Sender<Option<Job>>,
    query: mpsc::Sender<Msg>,
    /// Stops a catalog query or page read when the connection closes.
    meta_interrupt: Arc<db::InterruptHandle>,
    shared: Arc<Shared>,
    version: String,
    /// Opened from data files: the views are read-only.
    files: bool,
}

impl DuckdbConnection {
    /// Opens what `config` names and starts the connection's threads.
    pub async fn open(config: &ConnectionConfig) -> Result<Self> {
        let path = match &config.url {
            Some(url) if !url.trim().is_empty() => url_path(url),
            _ => config.database.trim().to_string(),
        };
        let option = |name: &str| {
            config
                .options
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.trim().to_ascii_lowercase())
        };
        let is_true =
            |value: Option<String>| matches!(value.as_deref(), Some("true" | "1" | "yes"));
        let read_only = is_true(option("read_only"));
        let create = is_true(option("create"));

        let (ready, opened) = oneshot::channel();
        std::thread::Builder::new()
            .name("deltos-duckdb-open".to_string())
            .spawn(move || {
                let _ = ready.send(open_blocking(&path, read_only, create));
            })
            .map_err(|e| Error::Connect(format!("could not start the DuckDB thread: {e}")))?;
        let parts = opened.await.map_err(|_| Error::Closed)??;

        let shared = Arc::new(Shared {
            next_cursor: AtomicU64::new(1),
            interrupts: Mutex::new(Vec::new()),
            remote: Mutex::new(Vec::new()),
        });
        let (meta, meta_jobs) = mpsc::channel::<Option<Job>>();
        let meta_conn = parts.meta;
        let meta_interrupt = meta_conn.interrupt_handle();
        std::thread::Builder::new()
            .name("deltos-duckdb-meta".to_string())
            .spawn(move || {
                while let Ok(Some(job)) = meta_jobs.recv() {
                    job(&meta_conn);
                }
            })
            .map_err(|e| Error::Connect(format!("could not start the DuckDB thread: {e}")))?;

        let (query, query_msgs) = mpsc::channel::<Msg>();
        let me = query.clone();
        let thread_shared = shared.clone();
        let query_conn = parts.query;
        std::thread::Builder::new()
            .name("deltos-duckdb-query".to_string())
            .spawn(move || {
                let handle = query_conn.interrupt_handle();
                let id = thread_shared.register(handle);
                serve_statements(&thread_shared);
                let mut ctx = Ctx {
                    conn: query_conn,
                    st: State {
                        rx: query_msgs,
                        me,
                        shared: thread_shared.clone(),
                        in_transaction: false,
                        namespace: None,
                        superseded: HashSet::new(),
                    },
                };
                serve_main(&mut ctx);
                thread_shared.unregister(id);
            })
            .map_err(|e| Error::Connect(format!("could not start the DuckDB thread: {e}")))?;

        Ok(Self {
            meta,
            meta_interrupt,
            query,
            shared,
            version: parts.version,
            files: parts.files,
        })
    }

    /// Runs `job` on the metadata thread.
    fn call<T, F>(&self, job: F) -> BoxFuture<'static, Result<T>>
    where
        T: Send + 'static,
        F: FnOnce(&db::Connection) -> Result<T> + Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        let sent = self.meta.send(Some(Box::new(move |conn| {
            let _ = reply.send(job(conn));
        })));
        Box::pin(async move {
            sent.map_err(|_| Error::Closed)?;
            answer.await.map_err(|_| Error::Closed)?
        })
    }
}

impl Drop for DuckdbConnection {
    fn drop(&mut self) {
        let _ = self.query.send(Msg::Shutdown);
        let _ = self.meta.send(None);
    }
}

struct Parts {
    query: db::Connection,
    meta: db::Connection,
    version: String,
    files: bool,
}

fn open_blocking(path: &str, read_only: bool, create: bool) -> Result<Parts> {
    let source = files::source(path).map_err(Error::Connect)?;
    let connect = |e: db::Error| Error::Connect(e.to_string());
    let (conn, files) = match &source {
        files::Source::Memory | files::Source::Files(_) => (
            db::Connection::open_in_memory().map_err(connect)?,
            matches!(source, files::Source::Files(_)),
        ),
        files::Source::Database(file) => {
            if !create && !std::path::Path::new(file).exists() {
                return Err(Error::Connect(format!(
                    "There is no database file at {file}. Turn on “create” to make a new one."
                )));
            }
            let mut flags = db::Config::default();
            if read_only {
                flags = flags
                    .access_mode(db::AccessMode::ReadOnly)
                    .map_err(connect)?;
            }
            let conn = db::Connection::open_with_flags(file, flags)
                .map_err(|e| Error::Connect(format!("could not open {file}: {e}")))?;
            (conn, false)
        }
    };
    if let files::Source::Files(list) = &source {
        // One file that does not read stops a single file, but only itself in a folder.
        let mut opened = 0;
        let mut first_error = None;
        for file in list {
            match conn.execute_batch(&files::view_sql(file)) {
                Ok(()) => opened += 1,
                Err(e) => {
                    tracing::warn!("skipping {}: {e}", file.path);
                    first_error.get_or_insert_with(|| format!("could not read {}: {e}", file.path));
                }
            }
        }
        if opened == 0
            && let Some(message) = first_error
        {
            return Err(Error::Connect(message));
        }
    }
    // Every connection to this database shares the function, its clones included.
    federation::register(&conn).map_err(|e| {
        Error::Connect(format!(
            "could not add the {}() function: {e}",
            federation::FUNCTION
        ))
    })?;
    // Sorts and joins larger than memory spill to the system's temp folder, not to the
    // folder Deltos was started from.
    let spill = std::env::temp_dir().join("deltos-duckdb");
    let mut set_temp = String::from("SET temp_directory = ");
    DIALECT.push_string_literal(&mut set_temp, &spill.to_string_lossy());
    if let Err(e) = conn.execute_batch(&set_temp) {
        tracing::debug!("could not set DuckDB's temp directory: {e}");
    }
    let version = conn
        .query_row("SELECT version()", [], |row| row.get::<_, String>(0))
        .map(|v| format!("DuckDB {}", v.trim_start_matches('v')))
        .unwrap_or_else(|_| "DuckDB".to_string());
    let meta = conn.try_clone().map_err(connect)?;
    // The table view's seek conditions expect NULLs last when ascending and first when
    // descending, PostgreSQL's order. Only this session changes; the person's own
    // queries keep DuckDB's default.
    meta.execute_batch("SET SESSION default_null_order = 'nulls_last_on_asc_first_on_desc'")
        .map_err(connect)?;
    Ok(Parts {
        query: conn,
        meta,
        version,
        files,
    })
}

impl Connection for DuckdbConnection {
    fn kind(&self) -> DriverKind {
        DriverKind::Duckdb
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            schemas: true,
            transactions: true,
            edit_rows: !self.files,
            cancel: true,
            language: "sql",
            documents: false,
        }
    }

    fn server_version(&self) -> String {
        self.version.clone()
    }

    fn namespaces(&self) -> BoxFuture<'_, Result<Vec<Namespace>>> {
        self.call(namespaces)
    }

    fn objects<'a>(&'a self, namespace: &'a [String]) -> BoxFuture<'a, Result<Vec<ObjectEntry>>> {
        let namespace = namespace.to_vec();
        self.call(move |conn| objects(conn, &namespace))
    }

    fn describe<'a>(&'a self, object: &'a ObjectRef) -> BoxFuture<'a, Result<ObjectInfo>> {
        let object = object.clone();
        self.call(move |conn| describe(conn, &object))
    }

    fn browse<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
    ) -> BoxFuture<'a, Result<BrowsePage>> {
        let object = object.clone();
        let request = request.clone();
        self.call(move |conn| browse(conn, &object, &request))
    }

    fn count<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
        exact: bool,
    ) -> BoxFuture<'a, Result<u64>> {
        let object = object.clone();
        let request = request.clone();
        self.call(move |conn| count(conn, &object, &request, exact))
    }

    fn execute<'a>(
        &'a self,
        statement: &'a str,
        options: &'a ExecuteOptions,
    ) -> BoxFuture<'a, Result<RowStream>> {
        let (reply, answer) = oneshot::channel();
        let sent = self.query.send(Msg::Open(OpenRequest {
            sql: statement.to_string(),
            batch: util::batch_size(options.batch_size),
            namespace: options.namespace.clone(),
            reply,
        }));
        Box::pin(async move {
            sent.map_err(|_| Error::Closed)?;
            let opened = answer.await.map_err(|_| Error::Closed)??;
            let batches = match opened.cursor {
                Some(handle) => cursor_stream(handle),
                None => Box::pin(futures::stream::empty()),
            };
            Ok(RowStream {
                columns: opened.columns,
                batches,
                affected: opened.affected,
                messages: Vec::new(),
            })
        })
    }

    fn apply_edits<'a>(
        &'a self,
        object: &'a ObjectRef,
        edits: &'a [RowEdit],
    ) -> BoxFuture<'a, Result<u64>> {
        let object = object.clone();
        let edits = edits.to_vec();
        self.call(move |conn| apply_edits(conn, &object, &edits))
    }

    fn apply_schema<'a>(
        &'a self,
        namespace: &'a [String],
        statements: &'a [String],
    ) -> BoxFuture<'a, Result<()>> {
        let namespace = namespace.to_vec();
        let statements = statements.to_vec();
        self.call(move |conn| apply_schema(conn, &namespace, &statements))
    }

    fn cancel_handle(&self) -> Option<Arc<dyn CancelHandle>> {
        Some(Arc::new(Interrupt(self.shared.clone())))
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.shared.interrupt_all();
        self.meta_interrupt.interrupt();
        let _ = self.query.send(Msg::Shutdown);
        let _ = self.meta.send(None);
        Box::pin(async {})
    }
}

struct Interrupt(Arc<Shared>);

impl CancelHandle for Interrupt {
    fn cancel(&self) -> BoxFuture<'static, Result<()>> {
        self.0.interrupt_all();
        Box::pin(async { Ok(()) })
    }
}

/// Tells the thread serving a cursor to close it when the stream goes away.
struct CursorHandle {
    id: u64,
    jobs: mpsc::Sender<Msg>,
}

impl Drop for CursorHandle {
    fn drop(&mut self) {
        let _ = self.jobs.send(Msg::Close { cursor: self.id });
    }
}

fn cursor_stream(handle: CursorHandle) -> futures::stream::BoxStream<'static, Result<RowBatch>> {
    Box::pin(futures::stream::unfold(Some(handle), |state| async move {
        let handle = state?;
        let (reply, answer) = oneshot::channel();
        if handle
            .jobs
            .send(Msg::Next {
                cursor: handle.id,
                reply,
            })
            .is_err()
        {
            return Some((Err(Error::Closed), None));
        }
        match answer.await {
            Ok(Ok(Some(batch))) => Some((Ok(batch), Some(handle))),
            Ok(Ok(None)) => None,
            Ok(Err(e)) => Some((Err(e), None)),
            Err(_) => Some((Err(Error::Closed), None)),
        }
    }))
}

// ---------------------------------------------------------------------------------------
// The query threads.

struct Ctx {
    conn: db::Connection,
    st: State,
}

/// A query thread's state apart from its connection, so it can change while a statement
/// borrows the connection.
struct State {
    rx: mpsc::Receiver<Msg>,
    me: mpsc::Sender<Msg>,
    shared: Arc<Shared>,
    in_transaction: bool,
    /// The namespace last made current with `USE`.
    namespace: Option<Vec<String>>,
    /// Cursors a later statement in the same transaction closed early.
    superseded: HashSet<u64>,
}

/// How a statement's turn on a thread ended.
enum End {
    /// No cursor was left open.
    Done,
    /// The cursor read to its end.
    Exhausted,
    /// The stream went away.
    Closed,
    /// A message to handle once the cursor is gone.
    Then(Msg),
}

const SUPERSEDED: &str = "This result was closed because another statement that changes the session, or runs in the same transaction, started before it was read to the end.";

/// Answers a message for a cursor that is no longer open.
fn stale(st: &mut State, msg: Msg) {
    match msg {
        Msg::Next { cursor, reply } => {
            let answer = if st.superseded.remove(&cursor) {
                Err(Error::Query(SUPERSEDED.to_string()))
            } else {
                Ok(None)
            };
            let _ = reply.send(answer);
        }
        Msg::Close { cursor } => {
            st.superseded.remove(&cursor);
        }
        Msg::Open(_) | Msg::Shutdown => {}
    }
}

/// The query thread: runs until the connection shuts down.
fn serve_main(ctx: &mut Ctx) {
    let mut next: Option<Msg> = None;
    loop {
        let msg = match next.take() {
            Some(msg) => msg,
            None => match ctx.st.rx.recv() {
                Ok(msg) => msg,
                Err(_) => return,
            },
        };
        match msg {
            Msg::Open(request) => {
                if let End::Then(msg) = run(ctx, request) {
                    next = Some(msg);
                }
            }
            Msg::Shutdown => return,
            other => stale(&mut ctx.st, other),
        }
    }
}

/// Runs `request` on a new connection to the same database, in a thread of its own that
/// lives as long as its cursor.
fn run_on_side(conn: &db::Connection, st: &State, request: OpenRequest) {
    let conn = match conn.try_clone() {
        Ok(conn) => conn,
        Err(e) => {
            let _ = request.reply.send(Err(Error::Query(e.to_string())));
            return;
        }
    };
    let shared = st.shared.clone();
    let (me, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("deltos-duckdb-cursor".to_string())
        .spawn(move || {
            let id = shared.register(conn.interrupt_handle());
            serve_statements(&shared);
            let mut side = Ctx {
                conn,
                st: State {
                    rx,
                    me,
                    shared: shared.clone(),
                    in_transaction: false,
                    namespace: None,
                    superseded: HashSet::new(),
                },
            };
            if let End::Exhausted = run(&mut side, request) {
                // The stream still asks once more before it sees the end.
                while let Ok(msg) = side.st.rx.recv() {
                    match msg {
                        Msg::Close { .. } | Msg::Shutdown => break,
                        other => stale(&mut side.st, other),
                    }
                }
            }
            shared.unregister(id);
        });
    if let Err(e) = spawned {
        tracing::warn!("could not start a DuckDB cursor thread: {e}");
    }
}

fn track_transaction(st: &mut State, keyword: &str) {
    match keyword {
        "BEGIN" | "START" => st.in_transaction = true,
        "COMMIT" | "END" | "ROLLBACK" | "ABORT" => st.in_transaction = false,
        _ => {}
    }
}

/// Runs a script: every statement but the last to its end, then the last one either to
/// its end or, when it returns rows, as a cursor this thread serves until it closes.
fn run(ctx: &mut Ctx, request: OpenRequest) -> End {
    let OpenRequest {
        sql,
        batch,
        namespace,
        reply,
    } = request;
    let Ctx { conn, st } = ctx;
    if let Some(namespace) = namespace.filter(|n| !n.is_empty())
        && st.namespace.as_ref() != Some(&namespace)
    {
        let mut use_sql = String::from("USE ");
        for (i, part) in namespace.iter().enumerate() {
            if i > 0 {
                use_sql.push('.');
            }
            DIALECT.push_ident(&mut use_sql, part);
        }
        if let Err(e) = conn.execute_batch(&use_sql) {
            let _ = reply.send(Err(error(e)));
            return End::Done;
        }
        st.namespace = Some(namespace);
    }
    let pieces = sql::split_statements(&sql, DIALECT);
    let Some((last, before)) = pieces.split_last() else {
        let _ = reply.send(Ok(Opened::affected(None)));
        return End::Done;
    };
    for piece in before {
        let text = &sql[piece.clone()];
        let keyword = sql::first_keyword(text);
        let result = conn.execute_batch(text);
        track_transaction(st, &keyword);
        if let Err(e) = result {
            let _ = reply.send(Err(error(e).in_statement(text)));
            return End::Done;
        }
    }
    let text = &sql[last.clone()];
    let keyword = sql::first_keyword(text);
    let mut stmt = match conn.prepare(text) {
        Ok(stmt) => stmt,
        Err(e) => {
            track_transaction(st, &keyword);
            let _ = reply.send(Err(error(e)));
            return End::Done;
        }
    };
    let mut stream = match stmt.stream_arrow([]) {
        Ok(stream) => stream,
        Err(e) => {
            drop(stmt);
            track_transaction(st, &keyword);
            let _ = reply.send(Err(error(e)));
            return End::Done;
        }
    };
    let schema = stream.get_schema();
    let fields = schema.fields();
    // DuckDB answers a statement that returns no rows of its own with one column: `Count`
    // for those that change rows (and `CREATE TABLE`), `Success` for the rest.
    let status = fields.len() == 1
        && matches!(fields[0].name().as_str(), "Count" | "Success")
        && !returns_rows(&keyword);
    if fields.is_empty() || status {
        let affected = if status && fields[0].name() == "Count" {
            match first_int(&mut stream) {
                Ok(n) => n,
                Err(e) => {
                    drop(stream);
                    drop(stmt);
                    track_transaction(st, &keyword);
                    let _ = reply.send(Err(e));
                    return End::Done;
                }
            }
        } else {
            None
        };
        drop(stream);
        drop(stmt);
        track_transaction(st, &keyword);
        let _ = reply.send(Ok(Opened::affected(affected)));
        return End::Done;
    }
    let columns: Vec<Column> = fields
        .iter()
        .map(|f| convert::column(f.name(), f.data_type()))
        .collect();
    let id = st.shared.next_cursor.fetch_add(1, Ordering::Relaxed);
    let opened = Opened {
        cursor: Some(CursorHandle {
            id,
            jobs: st.me.clone(),
        }),
        columns: columns.into(),
        affected: None,
    };
    if reply.send(Ok(opened)).is_err() {
        return End::Closed;
    }
    let mut cursor = Cursor {
        stream: &mut stream,
        pending: None,
        batch,
        finished: false,
    };
    loop {
        let Ok(msg) = st.rx.recv() else {
            return End::Then(Msg::Shutdown);
        };
        match msg {
            Msg::Next { cursor: c, reply } if c == id => {
                let _ = reply.send(cursor.next_batch());
                if cursor.finished {
                    return End::Exhausted;
                }
            }
            Msg::Close { cursor: c } if c == id => return End::Closed,
            Msg::Open(request) => {
                // Only a read can run beside the open result, on a connection of its own.
                // Anything else may change the session (a transaction, a setting, a
                // temporary table), so it runs here and the open result ends.
                if st.in_transaction || !only_queries(&request.sql) {
                    st.superseded.insert(id);
                    return End::Then(Msg::Open(request));
                }
                run_on_side(conn, st, request);
            }
            Msg::Shutdown => return End::Then(Msg::Shutdown),
            other => stale(st, other),
        }
    }
}

/// Whether every statement of `sql` is a query, which can run on a connection of its own.
fn only_queries(sql: &str) -> bool {
    let pieces = sql::split_statements(sql, DIALECT);
    !pieces.is_empty()
        && pieces.iter().all(|p| {
            returns_rows(&sql::first_keyword(&sql[p.clone()])) && !is_side_effect(&sql[p.clone()])
        })
}

/// Queries that still change the session.
fn is_side_effect(statement: &str) -> bool {
    let keyword = sql::first_keyword(statement);
    // PRAGMA and CALL can change settings.
    matches!(keyword.as_str(), "PRAGMA" | "CALL")
}

/// Whether a statement starting with `keyword` is a query, whose columns are its own
/// even when one is named `Count` or `Success`.
fn returns_rows(keyword: &str) -> bool {
    matches!(
        keyword,
        "SELECT"
            | "WITH"
            | "FROM"
            | "VALUES"
            | "TABLE"
            | "SHOW"
            | "DESCRIBE"
            | "PRAGMA"
            | "CALL"
            | "EXPLAIN"
            | "SUMMARIZE"
            | "PIVOT"
            | "UNPIVOT"
    )
}

/// The first value of a result, as a row count.
fn first_int(stream: &mut db::ArrowStream<'_>) -> Result<Option<u64>> {
    let Some(batch) = stream.next() else {
        return Ok(None);
    };
    let batch = batch.map_err(error)?;
    if batch.num_rows() == 0 || batch.num_columns() == 0 {
        return Ok(None);
    }
    let prepared = convert::prepare(batch.column(0));
    let reader = convert::Reader::new(&prepared, convert::options());
    Ok(match reader.value(0) {
        Value::Int(n) => u64::try_from(n).ok(),
        Value::Text(s) => s.parse().ok(),
        _ => None,
    })
}

/// A result being read.
struct Cursor<'s, 'st> {
    stream: &'s mut db::ArrowStream<'st>,
    /// A chunk partly handed out, and how far.
    pending: Option<(RecordBatch, usize)>,
    batch: usize,
    finished: bool,
}

impl Cursor<'_, '_> {
    fn next_batch(&mut self) -> Result<Option<RowBatch>> {
        if self.finished {
            return Ok(None);
        }
        let mut rows: Vec<Row> = Vec::with_capacity(self.batch.min(4096));
        while rows.len() < self.batch {
            if self.pending.is_none() {
                match self.stream.next() {
                    Some(Ok(chunk)) => self.pending = Some((chunk, 0)),
                    Some(Err(e)) => {
                        self.finished = true;
                        return Err(error(e));
                    }
                    None => {
                        self.finished = true;
                        break;
                    }
                }
            }
            let Some((chunk, at)) = self.pending.as_mut() else {
                break;
            };
            let take = (chunk.num_rows() - *at).min(self.batch - rows.len());
            read_rows(chunk, *at, take, &mut rows);
            *at += take;
            if *at >= chunk.num_rows() {
                self.pending = None;
            }
        }
        Ok((!rows.is_empty()).then_some(RowBatch { rows }))
    }
}

fn read_rows(chunk: &RecordBatch, from: usize, count: usize, out: &mut Vec<Row>) {
    let options = convert::options();
    let prepared: Vec<convert::Prepared> = chunk.columns().iter().map(convert::prepare).collect();
    let readers: Vec<convert::Reader<'_>> = prepared
        .iter()
        .map(|array| convert::Reader::new(array, options))
        .collect();
    for row in from..from + count {
        out.push(util::row(readers.iter().map(|r| r.value(row)).collect()));
    }
}

// ---------------------------------------------------------------------------------------
// Values.

fn error(e: db::Error) -> Error {
    let message = e.to_string();
    if message.contains("INTERRUPT") || message.contains("Interrupted") {
        return Error::Cancelled;
    }
    Error::Query(message)
}

fn to_sql(value: &Value) -> db::types::Value {
    use db::types::Value as Sql;
    match value {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Boolean(*b),
        Value::Int(i) => Sql::BigInt(*i),
        Value::Float(f) => Sql::Double(*f),
        Value::Text(s) | Value::Json(s) => Sql::Text(s.to_string()),
        Value::Bytes(b) => Sql::Blob(b.to_vec()),
    }
}

fn params(values: &[Value]) -> db::ParamsFromIter<Vec<db::types::Value>> {
    db::params_from_iter(values.iter().map(to_sql).collect::<Vec<_>>())
}

/// The kind for a type as DuckDB's catalog names it.
pub fn kind_for_type(name: &str) -> ValueKind {
    let t = name.trim().to_ascii_uppercase();
    if t.ends_with(']') {
        return ValueKind::Array;
    }
    let base = t.split(['(', ' ']).next().unwrap_or("");
    match base {
        "BOOLEAN" | "BOOL" => ValueKind::Bool,
        "TINYINT" | "SMALLINT" | "INTEGER" | "INT" | "BIGINT" | "UTINYINT" | "USMALLINT"
        | "UINTEGER" => ValueKind::Int,
        "UBIGINT" | "HUGEINT" | "UHUGEINT" | "DECIMAL" | "NUMERIC" | "VARINT" | "BIGNUM" => {
            ValueKind::Decimal
        }
        "FLOAT" | "REAL" | "DOUBLE" => ValueKind::Float,
        "VARCHAR" | "TEXT" | "STRING" | "CHAR" | "BPCHAR" => ValueKind::Text,
        "BLOB" | "BYTEA" | "BIT" | "BITSTRING" => ValueKind::Bytes,
        "DATE" => ValueKind::Date,
        "TIME" | "TIMETZ" => ValueKind::Time,
        "TIMESTAMP" | "TIMESTAMPTZ" | "TIMESTAMP_S" | "TIMESTAMP_MS" | "TIMESTAMP_NS"
        | "DATETIME" => ValueKind::DateTime,
        "UUID" => ValueKind::Uuid,
        "JSON" | "STRUCT" | "MAP" | "UNION" => ValueKind::Json,
        "LIST" => ValueKind::Array,
        "ENUM" => ValueKind::Text,
        _ => ValueKind::Other,
    }
}

// ---------------------------------------------------------------------------------------
// Introspection and browsing, on the metadata thread.

/// Runs a catalog query and reads every row. Catalog answers are small.
fn query_all(conn: &db::Connection, sql: &str, values: &[Value]) -> Result<Vec<Row>> {
    let mut stmt = conn.prepare(sql).map_err(error)?;
    let stream = stmt.stream_arrow(params(values)).map_err(error)?;
    let mut rows = Vec::new();
    for chunk in stream {
        let chunk = chunk.map_err(error)?;
        read_rows(&chunk, 0, chunk.num_rows(), &mut rows);
    }
    Ok(rows)
}

fn text(row: &Row, i: usize) -> String {
    match row.get(i) {
        Some(Value::Text(s)) | Some(Value::Json(s)) => s.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn opt_text(row: &Row, i: usize) -> Option<String> {
    Some(text(row, i)).filter(|s| !s.is_empty())
}

fn int(row: &Row, i: usize) -> Option<i64> {
    match row.get(i) {
        Some(Value::Int(n)) => Some(*n),
        Some(Value::Text(s)) => s.parse().ok(),
        _ => None,
    }
}

fn boolean(row: &Row, i: usize) -> bool {
    matches!(row.get(i), Some(Value::Bool(true)))
}

/// A DuckDB list of names, read from its JSON form.
fn names(row: &Row, i: usize) -> Vec<String> {
    match row.get(i) {
        Some(Value::Json(s)) | Some(Value::Text(s)) => {
            serde_json::from_str::<Vec<Option<String>>>(s)
                .map(|v| v.into_iter().flatten().collect())
                .unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

fn namespaces(conn: &db::Connection) -> Result<Vec<Namespace>> {
    let rows = query_all(
        conn,
        "SELECT database_name, schema_name FROM duckdb_schemas() \
         WHERE database_name NOT IN ('system', 'temp') \
           AND schema_name NOT IN ('information_schema', 'pg_catalog') \
         ORDER BY database_name <> current_database(), database_name, schema_name <> 'main', schema_name",
        &[],
    )?;
    Ok(rows
        .iter()
        .map(|row| Namespace {
            path: vec![text(row, 0), text(row, 1)],
            kind: NamespaceKind::Schema,
        })
        .collect())
}

/// The database and schema of a namespace path; a one-part path is a schema of the
/// current database.
fn split_namespace(conn: &db::Connection, namespace: &[String]) -> Result<(String, String)> {
    match namespace {
        [database, schema, ..] => Ok((database.clone(), schema.clone())),
        [schema] => Ok((current_database(conn)?, schema.clone())),
        [] => Ok((current_database(conn)?, "main".to_string())),
    }
}

fn current_database(conn: &db::Connection) -> Result<String> {
    conn.query_row("SELECT current_database()", [], |row| {
        row.get::<_, String>(0)
    })
    .map_err(error)
}

fn objects(conn: &db::Connection, namespace: &[String]) -> Result<Vec<ObjectEntry>> {
    let (database, schema) = split_namespace(conn, namespace)?;
    let rows = query_all(
        conn,
        "SELECT table_name, 'table', estimated_size, comment FROM duckdb_tables() \
           WHERE database_name = $1 AND schema_name = $2 AND NOT internal \
         UNION ALL \
         SELECT view_name, 'view', NULL, comment FROM duckdb_views() \
           WHERE database_name = $1 AND schema_name = $2 AND NOT internal",
        &[Value::text(database.clone()), Value::text(schema.clone())],
    )?;
    let mut out: Vec<ObjectEntry> = rows
        .iter()
        .map(|row| ObjectEntry {
            object: ObjectRef {
                namespace: vec![database.clone(), schema.clone()],
                name: text(row, 0),
                kind: if text(row, 1) == "view" {
                    ObjectKind::View
                } else {
                    ObjectKind::Table
                },
            },
            estimated_rows: int(row, 2).and_then(|n| u64::try_from(n).ok()),
            size_bytes: None,
            comment: opt_text(row, 3),
        })
        .collect();
    out.sort_by_key(|e| e.object.name.to_lowercase());
    Ok(out)
}

/// What browsing and describing need to know about a table or view.
struct TableInfo {
    database: String,
    schema: String,
    name: String,
    is_view: bool,
    sql: Option<String>,
    comment: Option<String>,
    estimated_rows: Option<u64>,
    columns: Vec<Column>,
    /// The columns that make the order total.
    tie_break: Vec<String>,
    /// `rowid`, selected in addition to the visible columns, when it is the tie break.
    hidden: Option<String>,
}

impl TableInfo {
    fn load(conn: &db::Connection, object: &ObjectRef) -> Result<Self> {
        let (database, schema) = split_namespace(conn, &object.namespace)?;
        let name = object.name.clone();
        let args = [
            Value::text(database.clone()),
            Value::text(schema.clone()),
            Value::text(name.clone()),
        ];
        let found = query_all(
            conn,
            "SELECT 'table', sql, comment, estimated_size FROM duckdb_tables() \
               WHERE database_name = $1 AND schema_name = $2 AND table_name = $3 \
             UNION ALL \
             SELECT 'view', sql, comment, NULL FROM duckdb_views() \
               WHERE database_name = $1 AND schema_name = $2 AND view_name = $3",
            &args,
        )?;
        let Some(head) = found.first() else {
            return Err(Error::Query(format!(
                "There is no table or view named {name} in {database}.{schema}."
            )));
        };
        let is_view = text(head, 0) == "view";
        let sql = opt_text(head, 1);
        let comment = opt_text(head, 2);
        let estimated_rows = int(head, 3).and_then(|n| u64::try_from(n).ok());

        let rows = query_all(
            conn,
            "SELECT column_name, data_type, is_nullable, column_default, comment \
             FROM duckdb_columns() \
             WHERE database_name = $1 AND schema_name = $2 AND table_name = $3 \
             ORDER BY column_index",
            &args,
        )?;
        let mut columns: Vec<Column> = rows
            .iter()
            .map(|row| {
                let type_name = text(row, 1);
                Column {
                    name: text(row, 0),
                    kind: kind_for_type(&type_name),
                    type_name,
                    nullable: Some(boolean(row, 2)),
                    primary_key: None,
                    default: opt_text(row, 3),
                    comment: opt_text(row, 4),
                }
            })
            .collect();
        let mut tie_break = Vec::new();
        let mut hidden = None;
        if !is_view {
            let key = query_all(
                conn,
                "SELECT constraint_column_names FROM duckdb_constraints() \
                 WHERE database_name = $1 AND schema_name = $2 AND table_name = $3 \
                   AND constraint_type = 'PRIMARY KEY'",
                &args,
            )?;
            if let Some(row) = key.first() {
                for (i, column) in names(row, 0).iter().enumerate() {
                    if let Some(c) = columns.iter_mut().find(|c| &c.name == column) {
                        c.primary_key = Some(i as u16);
                        c.nullable = Some(false);
                        tie_break.push(c.name.clone());
                    }
                }
            }
            if tie_break.is_empty() && !columns.iter().any(|c| c.name.eq_ignore_ascii_case("rowid"))
            {
                tie_break.push("rowid".to_string());
                hidden = Some("rowid".to_string());
            }
        }
        Ok(Self {
            database,
            schema,
            name,
            is_view,
            sql,
            comment,
            estimated_rows,
            columns,
            tie_break,
            hidden,
        })
    }

    fn table(&self) -> String {
        DIALECT.qualified(&[&self.database, &self.schema], &self.name)
    }

    fn nullable(&self, column: &str) -> bool {
        if self.hidden.as_deref() == Some(column) {
            return false;
        }
        self.columns
            .iter()
            .find(|c| c.name == column)
            .is_none_or(|c| c.nullable != Some(false))
    }
}

fn browse(
    conn: &db::Connection,
    object: &ObjectRef,
    request: &BrowseRequest,
) -> Result<BrowsePage> {
    let info = TableInfo::load(conn, object)?;
    let mut order = order_keys(&request.sort, &info.tie_break, |c| info.nullable(c));
    // A row value comparison, `(a, b) > ($1, $2)`, binds its parameters as text, and
    // DuckDB will not compare a tuple holding a DATE, DECIMAL or UUID with one holding
    // text. Over several columns the expanded form, where each comparison takes its type
    // from its column, is used instead; it is what a nullable key gets anyway.
    if order.len() > 1 {
        for key in &mut order {
            key.nullable = true;
        }
    }
    let mut select_list = String::new();
    for (i, column) in info.columns.iter().enumerate() {
        if i > 0 {
            select_list.push_str(", ");
        }
        DIALECT.push_ident(&mut select_list, &column.name);
    }
    if let Some(hidden) = &info.hidden {
        select_list.push_str(", ");
        select_list.push_str(hidden);
    }
    let from = info.table();
    let built = BrowseSql {
        dialect: DIALECT,
        select_list: &select_list,
        from: &from,
        order: &order,
        total: !info.tie_break.is_empty(),
    }
    .build(request)?;

    let mut stmt = conn.prepare(&built.sql).map_err(error)?;
    let stream = stmt.stream_arrow(params(&built.params)).map_err(error)?;
    let limit = request.limit as usize;
    let mut out: Vec<Row> = Vec::with_capacity(limit.min(10_000));
    let mut more = false;
    for chunk in stream {
        let chunk = chunk.map_err(error)?;
        let room = limit - out.len();
        let take = chunk.num_rows().min(room);
        read_rows(&chunk, 0, take, &mut out);
        if chunk.num_rows() > take {
            more = true;
            break;
        }
    }

    let width = info.columns.len();
    let position = |name: &str| -> Option<usize> {
        if info.hidden.as_deref() == Some(name) {
            Some(width)
        } else {
            info.columns.iter().position(|c| c.name == name)
        }
    };
    let last_key = match out.last() {
        Some(last) if !info.tie_break.is_empty() => order
            .iter()
            .map(|key| {
                let i = position(&key.column)?;
                Some((key.column.clone(), last.get(i)?.clone()))
            })
            .collect::<Option<Vec<_>>>(),
        _ => None,
    };
    if info.hidden.is_some() {
        for row in &mut out {
            let mut values = std::mem::take(row).into_vec();
            values.truncate(width);
            *row = values.into_boxed_slice();
        }
    }
    Ok(BrowsePage {
        columns: info.columns.into(),
        rows: out,
        more,
        last_key,
    })
}

fn count(
    conn: &db::Connection,
    object: &ObjectRef,
    request: &BrowseRequest,
    exact: bool,
) -> Result<u64> {
    let (database, schema) = split_namespace(conn, &object.namespace)?;
    let unfiltered = request.filters.is_empty()
        && request
            .raw_where
            .as_deref()
            .is_none_or(|r| r.trim().is_empty());
    if !exact && unfiltered {
        let rows = query_all(
            conn,
            "SELECT estimated_size FROM duckdb_tables() \
             WHERE database_name = $1 AND schema_name = $2 AND table_name = $3",
            &[
                Value::text(database.clone()),
                Value::text(schema.clone()),
                Value::text(object.name.clone()),
            ],
        )?;
        if let Some(n) = rows
            .first()
            .and_then(|row| int(row, 0))
            .and_then(|n| u64::try_from(n).ok())
        {
            return Ok(n);
        }
    }
    let from = DIALECT.qualified(&[&database, &schema], &object.name);
    let (sql, values) = sql::count_sql(DIALECT, &from, request)?;
    let rows = query_all(conn, &sql, &values)?;
    Ok(rows
        .first()
        .and_then(|row| int(row, 0))
        .map_or(0, |n| n.max(0) as u64))
}

fn describe(conn: &db::Connection, object: &ObjectRef) -> Result<ObjectInfo> {
    let info = TableInfo::load(conn, object)?;
    let args = [
        Value::text(info.database.clone()),
        Value::text(info.schema.clone()),
        Value::text(info.name.clone()),
    ];
    let mut indexes = Vec::new();
    let mut foreign_keys = Vec::new();
    let mut referenced_by = Vec::new();
    let mut definition = info.sql.clone().map(|sql| {
        let sql = sql.trim_end().trim_end_matches(';').to_string();
        format!("{sql};")
    });
    if !info.is_view {
        let constraints = query_all(
            conn,
            "SELECT constraint_type, constraint_name, constraint_column_names, \
                    referenced_table, referenced_column_names \
             FROM duckdb_constraints() \
             WHERE database_name = $1 AND schema_name = $2 AND table_name = $3 \
               AND constraint_type IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY') \
             ORDER BY constraint_index",
            &args,
        )?;
        for row in &constraints {
            let kind = text(row, 0);
            let columns = names(row, 2);
            match kind.as_str() {
                "PRIMARY KEY" | "UNIQUE" => indexes.push(Index {
                    name: opt_text(row, 1).unwrap_or_else(|| kind.clone()),
                    columns,
                    unique: true,
                    primary: kind == "PRIMARY KEY",
                    method: None,
                    constraint: true,
                }),
                _ => foreign_keys.push(ForeignKey {
                    name: opt_text(row, 1).unwrap_or_else(|| format!("fk_{}", info.name)),
                    columns,
                    target: ObjectRef {
                        namespace: vec![info.database.clone(), info.schema.clone()],
                        name: text(row, 3),
                        kind: ObjectKind::Table,
                    },
                    target_columns: names(row, 4),
                    on_delete: Default::default(),
                    on_update: Default::default(),
                }),
            }
        }
        let index_rows = query_all(
            conn,
            "SELECT index_name, is_unique, expressions, sql FROM duckdb_indexes() \
             WHERE database_name = $1 AND schema_name = $2 AND table_name = $3 \
             ORDER BY index_name",
            &args,
        )?;
        for row in &index_rows {
            let columns = names(row, 2)
                .into_iter()
                .map(|c| c.trim_matches('"').to_string())
                .collect();
            indexes.push(Index {
                name: text(row, 0),
                columns,
                unique: boolean(row, 1),
                primary: false,
                method: Some("ART".to_string()),
                constraint: false,
            });
            if let (Some(definition), Some(sql)) = (definition.as_mut(), opt_text(row, 3)) {
                definition.push_str("\n\n");
                definition.push_str(sql.trim_end().trim_end_matches(';'));
                definition.push(';');
            }
        }
        let incoming = query_all(
            conn,
            "SELECT table_name, constraint_name, constraint_column_names, referenced_column_names \
             FROM duckdb_constraints() \
             WHERE database_name = $1 AND schema_name = $2 AND referenced_table = $3 \
               AND constraint_type = 'FOREIGN KEY' \
             ORDER BY table_name, constraint_index",
            &args,
        )?;
        for row in &incoming {
            referenced_by.push(ForeignKey {
                name: opt_text(row, 1).unwrap_or_else(|| format!("fk_{}", text(row, 0))),
                columns: names(row, 3),
                target: ObjectRef {
                    namespace: vec![info.database.clone(), info.schema.clone()],
                    name: text(row, 0),
                    kind: ObjectKind::Table,
                },
                target_columns: names(row, 2),
                on_delete: Default::default(),
                on_update: Default::default(),
            });
        }
    }
    Ok(ObjectInfo {
        columns: info.columns,
        indexes,
        foreign_keys,
        referenced_by,
        estimated_rows: info.estimated_rows,
        size_bytes: None,
        comment: info.comment,
        definition,
    })
}

/// Runs `body` in a transaction on the metadata session, rolling back when it fails.
fn in_transaction<T>(
    conn: &db::Connection,
    body: impl FnOnce(&db::Connection) -> Result<T>,
) -> Result<T> {
    conn.execute_batch("BEGIN TRANSACTION").map_err(error)?;
    match body(conn) {
        Ok(value) => {
            conn.execute_batch("COMMIT").map_err(error)?;
            Ok(value)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn apply_edits(conn: &db::Connection, object: &ObjectRef, edits: &[RowEdit]) -> Result<u64> {
    let (database, schema) = split_namespace(conn, &object.namespace)?;
    let table = DIALECT.qualified(&[&database, &schema], &object.name);
    in_transaction(conn, |conn| {
        let mut total = 0u64;
        for edit in edits {
            let Some(statement) = sql::edit_sql(DIALECT, &table, edit)? else {
                continue;
            };
            let n = conn
                .execute(&statement.sql, params(&statement.params))
                .map_err(error)? as u64;
            if statement.expect_one && n != 1 {
                return Err(sql::edit_mismatch(n));
            }
            total += n;
        }
        Ok(total)
    })
}

fn apply_schema(conn: &db::Connection, namespace: &[String], statements: &[String]) -> Result<()> {
    if namespace.is_empty() {
        return run_schema(conn, statements);
    }
    // `USE` lasts for the session, so the catalog connection goes back to where it was.
    let (before_db, before_schema): (String, String) = conn
        .query_row("SELECT current_database(), current_schema()", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(error)?;
    let (database, schema) = split_namespace(conn, namespace)?;
    conn.execute_batch(&use_sql(&database, &schema))
        .map_err(error)?;
    let result = run_schema(conn, statements);
    let restored = conn
        .execute_batch(&use_sql(&before_db, &before_schema))
        .map_err(error);
    result.and(restored)
}

fn use_sql(database: &str, schema: &str) -> String {
    let mut sql = String::from("USE ");
    DIALECT.push_ident(&mut sql, database);
    sql.push('.');
    DIALECT.push_ident(&mut sql, schema);
    sql
}

fn run_schema(conn: &db::Connection, statements: &[String]) -> Result<()> {
    in_transaction(conn, |conn| {
        for statement in statements {
            conn.execute_batch(statement)
                .map_err(|e| error(e).in_statement(statement))?;
        }
        Ok(())
    })
}
