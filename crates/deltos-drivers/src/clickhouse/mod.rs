//! ClickHouse, over its HTTP interface.
//!
//! Every statement is a POST of the SQL text. Results come back as
//! `JSONCompactEachRowWithNamesAndTypes`: a line of column names, a line of types, then
//! one JSON array per row. The response body is read as the caller pulls batches, so
//! HTTP flow control holds the server back and a result of any size costs one batch of
//! memory. Each statement carries a `query_id`; cancelling sends `KILL QUERY` for it on a
//! second request, and a stream dropped early closes its HTTP connection, which ends the
//! query on the server.
//!
//! Browsing pages with `LIMIT` and `OFFSET`, ordered by the sort columns and then the
//! table's sorting key, since ClickHouse rows have no identity to seek by. Rows are not
//! edited in the table view: ClickHouse changes rows through asynchronous mutations,
//! which belong in the editor where their cost is visible.
//!
//! Values are inlined as literals, escaped for ClickHouse, rather than bound: a bound
//! `{p:String}` parameter does not compare with numeric columns, while a string literal
//! is converted to the column's type.
//!
//! A result is read only as fast as the grid asks for rows. ClickHouse closes a result
//! that has waited unread for longer than its `http_send_timeout` (30 seconds by
//! default, a server setting a request cannot change), so a large result left standing
//! ends with a message that says so; running the statement again reads it afresh.
//!
//! The editor's `SET` and `USE` are kept on this side and sent with every later request,
//! rather than in a server session: ClickHouse locks a session for as long as one of its
//! results is being read, and a result the grid has not read to its end would block
//! every statement after it. Temporary tables, which only live in a session, are not
//! kept between statements.
//!
//! A connection marked read-only runs with `readonly=2`, sent after every other setting
//! so a `SET` cannot undo it. That refuses writes to tables on the server while still
//! taking settings. It does not stop every write: `INSERT INTO FUNCTION file(...)`,
//! `BACKUP` and `KILL QUERY` get past it, so the app's statement check
//! ([`crate::classify`], which reads the text the way ClickHouse does and lets only
//! ClickHouse's own reads through), is what keeps such a connection read-only.
//!
//! A server user that is itself `readonly=1` may not change any setting, so for such a
//! user requests carry only the format, database and query id. Without the settings
//! that quote them, 64-bit integers past the range of a double and wide decimals may lose
//! digits there.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use deltos_data::{
    BrowsePage, BrowseRequest, CancelHandle, Capabilities, Column, Connection, ConnectionConfig,
    Driver, DriverKind, Error, ExecuteOptions, Filter, FilterOp, Index, Namespace, NamespaceKind,
    ObjectEntry, ObjectInfo, ObjectKind, ObjectRef, Result, Row, RowBatch, RowStream,
    SortDirection, TlsMode, Value, ValueKind,
};
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use tokio::runtime::Handle;

use crate::sql::{self, Dialect};
use crate::{runtime, util};

#[cfg(test)]
mod tests;

/// The format every result is read in.
const FORMAT: &str = "JSONCompactEachRowWithNamesAndTypes";

/// Opens ClickHouse connections. The port is the HTTP one: 8123, or 8443 with TLS. TLS
/// `require` skips the certificate check; `verify-full`, and an `https` or `clickhouses`
/// URL, check it against the system and bundled roots.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClickhouseDriver;

impl Driver for ClickhouseDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Clickhouse
    }

    fn connect<'a>(
        &'a self,
        config: &'a ConnectionConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn Connection>>> {
        Box::pin(async move {
            let connection = ClickhouseConnection::open(config).await?;
            Ok(Arc::new(connection) as Arc<dyn Connection>)
        })
    }
}

/// Where and how to send requests.
#[derive(Clone)]
struct Endpoint {
    http: reqwest::Client,
    base: String,
    user: String,
    password: String,
    database: String,
    /// The settings the editor's `SET` statements chose.
    settings: Vec<(String, String)>,
    /// Send `readonly=2` with every request.
    read_only: bool,
    /// The server user may change no setting: send only the format, database and id.
    minimal: bool,
}

/// The most of a response kept as an error message.
const MAX_ERROR: usize = 16 * 1024;
/// The longest line of a result: one row. A longer one fails rather than grow memory.
const MAX_LINE: usize = 64 << 20;

/// The base URL for `config`, without a path.
pub(crate) fn base_url(config: &ConnectionConfig) -> Result<String> {
    if let Some(url) = config.url.as_deref().filter(|u| !u.trim().is_empty()) {
        let url = url.trim();
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| Error::Connect(format!("“{url}” is not a ClickHouse URL.")))?;
        let tls = matches!(config.tls, TlsMode::Require | TlsMode::VerifyFull);
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "https" | "clickhouses" => "https",
            _ if tls => "https",
            _ => "http",
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        if host.is_empty() {
            return Err(Error::Connect(format!("“{url}” has no host.")));
        }
        // A port after the host, or after the brackets of an IPv6 address.
        let has_port = match host.rsplit_once(']') {
            Some((_, after)) => after.starts_with(':'),
            None => host.contains(':'),
        };
        if has_port {
            return Ok(format!("{scheme}://{host}"));
        }
        let port = if scheme == "https" { 8443 } else { 8123 };
        return Ok(format!("{scheme}://{host}:{port}"));
    }
    let tls = matches!(config.tls, TlsMode::Require | TlsMode::VerifyFull);
    let host = match config.host.trim() {
        "" => "127.0.0.1".to_string(),
        h if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
        h => h.to_string(),
    };
    let port = config.port.unwrap_or(if tls { 8443 } else { 8123 });
    Ok(format!(
        "{}://{host}:{port}",
        if tls { "https" } else { "http" }
    ))
}

/// The user, password and database a URL carries, over the fields.
fn credentials(config: &ConnectionConfig) -> (String, String, String) {
    let mut user = config.user.clone();
    let mut password = config.password.clone().unwrap_or_default();
    let mut database = config.database.trim().to_string();
    if let Some(url) = config.url.as_deref()
        && let Some((_, rest)) = url.trim().split_once("://")
    {
        let decode = |s: &str| {
            percent_encoding::percent_decode_str(s)
                .decode_utf8_lossy()
                .into_owned()
        };
        let (before_query, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, path) = before_query.split_once('/').unwrap_or((before_query, ""));
        if let Some((info, _)) = authority.rsplit_once('@') {
            let (u, p) = info.split_once(':').unwrap_or((info, ""));
            if !u.is_empty() {
                user = decode(u);
            }
            if !p.is_empty() {
                password = decode(p);
            }
        }
        if !path.trim_matches('/').is_empty() {
            database = decode(path.trim_matches('/'));
        }
        for pair in query.split('&') {
            match pair.split_once('=') {
                Some(("user", v)) => user = decode(v),
                Some(("password", v)) => password = decode(v),
                Some(("database", v)) => database = decode(v),
                _ => {}
            }
        }
    }
    if user.is_empty() {
        user = "default".to_string();
    }
    (user, password, database)
}

impl Endpoint {
    fn request(&self, query_id: Option<&str>) -> reqwest::RequestBuilder {
        let mut params: Vec<(&str, &str)> = Vec::new();
        if !self.minimal {
            // The editor's settings first, so the ones the reading below depends on,
            // sent after them, win.
            for (name, value) in &self.settings {
                params.push((name, value));
            }
        }
        params.push(("default_format", FORMAT));
        if !self.minimal {
            params.extend_from_slice(&[
                // Exact 64-bit integers and decimals, as strings.
                ("output_format_json_quote_64bit_integers", "1"),
                ("output_format_json_quote_decimals", "1"),
                ("output_format_json_quote_denormals", "1"),
                ("output_format_json_named_tuples_as_objects", "1"),
                // Binary strings as valid UTF-8 rather than a broken line.
                ("output_format_json_validate_utf8", "1"),
                // An error after the result started comes as plain text after the rows,
                // not as one more row.
                ("http_write_exception_in_output_format", "0"),
                ("send_progress_in_http_headers", "0"),
                // A result dropped before its end closes the connection; this makes the
                // server stop the query then rather than run it to the end for nobody.
                ("cancel_http_readonly_queries_on_client_close", "1"),
            ]);
            if self.read_only {
                params.push(("readonly", "2"));
            }
        }
        if !self.database.is_empty() {
            params.push(("database", &self.database));
        }
        if let Some(id) = query_id {
            params.push(("query_id", id));
        }
        self.http
            .post(format!("{}/", self.base))
            .query(&params)
            .header("X-ClickHouse-User", &self.user)
            .header("X-ClickHouse-Key", &self.password)
    }

    /// Sends `sql` and fails with the server's message when it answers with an error.
    async fn send(&self, sql: &str, query_id: Option<&str>) -> Result<reqwest::Response> {
        let response = self
            .request(query_id)
            .body(sql.to_string())
            .send()
            .await
            .map_err(|e| Error::Query(format!("ClickHouse did not answer: {e}")))?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let mut text = Vec::new();
        let mut body = response.bytes_stream();
        while let Some(Ok(chunk)) = body.next().await {
            text.extend_from_slice(&chunk);
            if text.len() >= MAX_ERROR {
                text.truncate(MAX_ERROR);
                break;
            }
        }
        let text = String::from_utf8_lossy(&text);
        let message = text.trim();
        if message.is_empty() {
            return Err(Error::Query(format!("ClickHouse answered {status}.")));
        }
        // Where settings may not be sent, the error comes in the result's format, as
        // rows: `[]`, `[]`, then `["Code: ..."]`.
        let in_rows =
            message
                .lines()
                .find_map(|line| {
                    match serde_json::from_str::<Vec<serde_json::Value>>(line.trim())
                        .ok()?
                        .as_slice()
                    {
                        [serde_json::Value::String(s)] if s.starts_with("Code:") => Some(s.clone()),
                        _ => None,
                    }
                });
        Err(Error::Query(in_rows.unwrap_or_else(|| message.to_string())))
    }

    /// Runs a small query and reads every row.
    async fn rows(&self, sql: &str) -> Result<(Vec<Column>, Vec<Row>)> {
        let response = self.send(sql, None).await?;
        let mut reader = Lines::new(Box::pin(response.bytes_stream()));
        let Some((columns, kinds)) = reader.header().await? else {
            return Ok((Vec::new(), Vec::new()));
        };
        let mut rows = Vec::new();
        while let Some(row) = next_row(&mut reader, &kinds, self.minimal).await? {
            rows.push(row);
        }
        Ok((columns, rows))
    }

    /// Runs one of this driver's own queries, whose rows must hold at least `width`
    /// values, so they can be indexed.
    async fn table(&self, sql: &str, width: usize) -> Result<Vec<Row>> {
        let (columns, rows) = self.rows(sql).await?;
        if columns.len() < width && !rows.is_empty() {
            return Err(Error::Query(format!(
                "ClickHouse answered with {} columns where {width} were asked for.",
                columns.len()
            )));
        }
        Ok(rows)
    }
}

/// Splits a response body into lines as it arrives.
struct Lines {
    body: BoxStream<'static, reqwest::Result<bytes::Bytes>>,
    buffer: Vec<u8>,
    /// Where the next line starts in `buffer`.
    start: usize,
    /// How far `buffer` is known to hold no line end, so a long line is searched once
    /// rather than again with every chunk.
    scanned: usize,
    done: bool,
}

impl Lines {
    fn new(body: BoxStream<'static, reqwest::Result<bytes::Bytes>>) -> Self {
        Self {
            body,
            buffer: Vec::new(),
            start: 0,
            scanned: 0,
            done: false,
        }
    }

    /// The next line that is not empty, without its line end.
    async fn line(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            if let Some(i) = self.buffer[self.scanned..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|i| i + self.scanned)
            {
                let mut end = i;
                if end > self.start && self.buffer[end - 1] == b'\r' {
                    end -= 1;
                }
                let line = self.buffer[self.start..end].to_vec();
                self.start = i + 1;
                self.scanned = self.start;
                if line.is_empty() {
                    continue;
                }
                return Ok(Some(line));
            }
            self.scanned = self.buffer.len();
            if self.buffer.len() - self.start > MAX_LINE {
                return Err(Error::Query(format!(
                    "A row of the result is larger than {} MiB.",
                    MAX_LINE >> 20
                )));
            }
            if self.done {
                let line = self.buffer[self.start..].to_vec();
                self.buffer.clear();
                self.start = 0;
                self.scanned = 0;
                return Ok((!line.is_empty()).then_some(line));
            }
            // Drop the lines already handed out before reading more.
            if self.start > 0 {
                self.buffer.drain(..self.start);
                self.scanned -= self.start;
                self.start = 0;
            }
            match self.body.next().await {
                Some(Ok(chunk)) => self.buffer.extend_from_slice(&chunk),
                Some(Err(e)) => {
                    return Err(Error::Query(format!(
                        "The result ended early ({e}). ClickHouse closes a result left unread \
                         for longer than its http_send_timeout, 30 seconds by default; run \
                         the statement again to read on."
                    )));
                }
                None => self.done = true,
            }
        }
    }

    /// The error ClickHouse wrote into the body after `first`, the line that started it.
    async fn failure(&mut self, first: &[u8]) -> Error {
        let mut text = String::from_utf8_lossy(first).into_owned();
        while text.len() < MAX_ERROR {
            match self.line().await {
                Ok(Some(line)) => {
                    text.push('\n');
                    text.push_str(&String::from_utf8_lossy(&line));
                }
                _ => break,
            }
        }
        exception_message(&text)
    }

    /// The names and types lines, as columns. `None` for a statement with no result.
    async fn header(&mut self) -> Result<Option<(Vec<Column>, Vec<ValueKind>)>> {
        let Some(names) = self.line().await? else {
            return Ok(None);
        };
        if starts_exception(&names) {
            return Err(self.failure(&names).await);
        }
        let text = |values: Vec<serde_json::Value>| -> Vec<String> {
            values
                .into_iter()
                .map(|v| match v {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                })
                .collect()
        };
        let names = text(parse_json(&names)?);
        let types = match self.line().await? {
            Some(line) if starts_exception(&line) => return Err(self.failure(&line).await),
            Some(line) => text(parse_json(&line)?),
            None => vec![String::new(); names.len()],
        };
        if types.len() != names.len() {
            return Err(Error::Query(
                "ClickHouse sent a different number of column names and types.".to_string(),
            ));
        }
        let columns: Vec<Column> = names
            .into_iter()
            .zip(types)
            .map(|(name, type_name)| {
                let mut column = Column::new(name, type_name.clone(), kind_for_type(&type_name));
                column.nullable = Some(is_nullable(&type_name));
                column
            })
            .collect();
        let kinds = columns.iter().map(|c| c.kind).collect();
        Ok(Some((columns, kinds)))
    }
}

/// Whether a line of the body starts an error ClickHouse wrote after the result began.
fn starts_exception(line: &[u8]) -> bool {
    line.starts_with(b"__exception__") || line.starts_with(b"Code: ")
}

/// The message in the text of an error, without the markers around it.
fn exception_message(text: &str) -> Error {
    let message = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("Code:"))
        .or_else(|| {
            text.lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && *l != "__exception__")
        })
        .unwrap_or("ClickHouse stopped the query.");
    Error::Query(message.to_string())
}

/// One line of the result: a JSON array.
fn parse_json(line: &[u8]) -> Result<Vec<serde_json::Value>> {
    serde_json::from_slice(line).map_err(|e| {
        let text = String::from_utf8_lossy(line);
        if text.contains("DB::Exception") {
            exception_message(&text)
        } else {
            Error::Query(format!("could not read ClickHouse's answer: {e}"))
        }
    })
}

/// The next row, or `None` at the end of the result.
async fn next_row(lines: &mut Lines, kinds: &[ValueKind], minimal: bool) -> Result<Option<Row>> {
    let Some(line) = lines.line().await? else {
        return Ok(None);
    };
    if starts_exception(&line) {
        return Err(lines.failure(&line).await);
    }
    let values = parse_json(&line)?;
    // Where settings may not be sent, ClickHouse writes an error as one more row
    // holding only its message.
    if let [serde_json::Value::String(s)] = values.as_slice()
        && (minimal || kinds.len() != 1)
        && s.starts_with("Code: ")
        && s.contains("DB::Exception")
    {
        return Err(exception_message(s));
    }
    if values.len() != kinds.len() {
        return Err(Error::Query(format!(
            "ClickHouse sent a row of {} values for {} columns.",
            values.len(),
            kinds.len()
        )));
    }
    Ok(Some(util::row(
        values
            .into_iter()
            .zip(kinds)
            .map(|(v, kind)| to_value(v, *kind))
            .collect(),
    )))
}

fn to_value(value: serde_json::Value, kind: ValueKind) -> Value {
    use serde_json::Value as J;
    match value {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(b),
        J::Number(n) => match (n.as_i64(), kind) {
            (Some(i), ValueKind::Int | ValueKind::Bool | ValueKind::Other) => Value::Int(i),
            (Some(i), ValueKind::Decimal) => Value::Text(i.to_string().into()),
            _ if kind == ValueKind::Float => n.as_f64().map_or(Value::Null, Value::Float),
            (Some(i), _) => Value::Int(i),
            (None, _) => match n.as_u64() {
                Some(u) => Value::Text(u.to_string().into()),
                None => n.as_f64().map_or(Value::Null, Value::Float),
            },
        },
        // NaN and the infinities come as strings in a Float column.
        J::String(s) if kind == ValueKind::Float => match s.as_str() {
            "nan" | "NaN" => Value::Float(f64::NAN),
            "inf" | "+inf" => Value::Float(f64::INFINITY),
            "-inf" => Value::Float(f64::NEG_INFINITY),
            _ => Value::Text(s.into()),
        },
        // 64-bit integers come quoted, so none loses digits on the way.
        J::String(s) if kind == ValueKind::Int => match s.parse::<i64>() {
            Ok(i) => Value::Int(i),
            Err(_) => Value::Text(s.into()),
        },
        J::String(s) => Value::Text(s.into()),
        other => Value::Json(other.to_string().into()),
    }
}

/// The kind for a ClickHouse type, looking through `Nullable` and `LowCardinality`.
pub fn kind_for_type(name: &str) -> ValueKind {
    let mut t = name.trim();
    loop {
        let unwrap = |prefix: &str| t.strip_prefix(prefix).and_then(|r| r.strip_suffix(')'));
        if let Some(inner) = unwrap("Nullable(").or_else(|| unwrap("LowCardinality(")) {
            t = inner.trim();
        } else if let Some(inner) = unwrap("SimpleAggregateFunction(") {
            // SimpleAggregateFunction(f, T): the type is the last argument.
            t = last_argument(inner).trim();
        } else {
            break;
        }
    }
    let base = t.split('(').next().unwrap_or("");
    match base {
        "Bool" => ValueKind::Bool,
        // A UInt64 past the range of i64 arrives as text.
        "Int8" | "Int16" | "Int32" | "Int64" | "UInt8" | "UInt16" | "UInt32" | "UInt64" => {
            ValueKind::Int
        }
        "Int128" | "UInt128" | "Int256" | "UInt256" | "Decimal" | "Decimal32" | "Decimal64"
        | "Decimal128" | "Decimal256" => ValueKind::Decimal,
        "Float32" | "Float64" | "BFloat16" => ValueKind::Float,
        "String" | "FixedString" | "Enum8" | "Enum16" | "IPv4" | "IPv6" => ValueKind::Text,
        "Date" | "Date32" => ValueKind::Date,
        "DateTime" | "DateTime64" => ValueKind::DateTime,
        "Time" | "Time64" => ValueKind::Time,
        "UUID" => ValueKind::Uuid,
        "Array" => ValueKind::Array,
        "Map" | "Tuple" | "JSON" | "Object" | "Nested" | "Variant" | "Dynamic" => ValueKind::Json,
        _ => ValueKind::Other,
    }
}

/// Whether a column of this type may hold NULL, looking through `LowCardinality`.
fn is_nullable(type_name: &str) -> bool {
    let t = type_name.trim();
    let t = t.strip_prefix("LowCardinality(").map_or(t, str::trim_start);
    t.starts_with("Nullable(")
}

/// The last of a comma-separated list of type arguments, past any nested parentheses.
fn last_argument(list: &str) -> &str {
    let mut depth = 0i32;
    let mut quoted = false;
    let mut start = 0;
    let mut chars = list.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if quoted => {
                chars.next();
            }
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => start = i + 1,
            _ => {}
        }
    }
    &list[start..]
}

/// An open ClickHouse server.
pub struct ClickhouseConnection {
    handle: Handle,
    endpoint: Endpoint,
    version: String,
    /// The query ids of statements still running, for cancelling.
    running: Arc<parking_lot::Mutex<Vec<String>>>,
    next_id: Arc<AtomicU64>,
    /// The prefix of this connection's query ids.
    session: String,
    /// What the editor's `USE` and `SET` chose.
    editor: Arc<parking_lot::Mutex<Chosen>>,
}

/// The database and settings the editor chose with `USE` and `SET`.
#[derive(Debug, Default)]
struct Chosen {
    database: Option<String>,
    settings: Vec<(String, String)>,
}

/// Settings a `SET` may not keep: they would undo a read-only connection or stop every
/// statement after them.
const FIXED_SETTINGS: &[&str] = &["readonly", "allow_ddl", "profile"];

/// Keeps a `USE` or `SET` statement's choice for the statements after it, once the
/// server has accepted it. Returns what to tell the person, or `None` for any other
/// statement.
async fn remember(
    endpoint: &mut Endpoint,
    editor: &parking_lot::Mutex<Chosen>,
    text: &str,
) -> Result<Option<String>> {
    let keyword = sql::first_keyword(text);
    if keyword == "USE" {
        let database = use_target(text).ok_or_else(|| {
            Error::Query("Could not read the database name in this USE statement.".to_string())
                .in_statement(text)
        })?;
        // The server checks that the database exists.
        drain(endpoint.send(text, None).await, endpoint.minimal)
            .await
            .map_err(|e| e.in_statement(text))?;
        endpoint.database = database.clone();
        editor.lock().database = Some(database.clone());
        return Ok(Some(format!("Now using database {database}.")));
    }
    if keyword == "SET" {
        let clean = strip_comments(text);
        // SET ROLE, SET DEFAULT ROLE and the like are not settings: the server runs them.
        let second = clean
            .trim()
            .get(3..)
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        if matches!(second.as_str(), "ROLE" | "DEFAULT" | "TRANSACTION") {
            return Ok(None);
        }
        let pairs = parse_set(&clean).ok_or_else(|| {
            Error::Query(
                "Only SET name = value, with a number, a word or a quoted string as the value, \
                 is kept for the statements that follow."
                    .to_string(),
            )
            .in_statement(text)
        })?;
        if let Some((name, _)) = pairs
            .iter()
            .find(|(n, _)| FIXED_SETTINGS.contains(&n.to_ascii_lowercase().as_str()))
        {
            return Err(Error::Query(format!(
                "The {name} setting is not kept between statements. Change it in the connection's settings or on the server."
            ))
            .in_statement(text));
        }
        // The server checks the names and values, without the values kept for the same
        // names, so a SET can always replace one that went wrong.
        let mut trial = endpoint.clone();
        trial
            .settings
            .retain(|(n, _)| !pairs.iter().any(|(name, _)| name == n));
        drain(trial.send(text, None).await, trial.minimal)
            .await
            .map_err(|e| e.in_statement(text))?;
        // Then a statement runs with them, so a setting that would make every later
        // statement fail, such as a tiny max_query_size, is not kept.
        trial.settings.extend(pairs.iter().cloned());
        if let Err(e) = drain(trial.send("SELECT 1", None).await, trial.minimal).await {
            return Err(Error::Query(format!(
                "These settings are not kept, since a statement fails with them: {e}"
            ))
            .in_statement(text));
        }
        let mut chosen = editor.lock();
        for (name, value) in pairs {
            chosen.settings.retain(|(n, _)| *n != name);
            chosen.settings.push((name.clone(), value.clone()));
            endpoint.settings.retain(|(n, _)| *n != name);
            endpoint.settings.push((name, value));
        }
        return Ok(Some(
            "Settings kept for the statements that follow.".to_string(),
        ));
    }
    Ok(None)
}

/// Reads a response to its end, so an error the server reports late is not missed.
async fn drain(response: Result<reqwest::Response>, minimal: bool) -> Result<()> {
    let mut lines = Lines::new(Box::pin(response?.bytes_stream()));
    while let Some(line) = lines.line().await? {
        if starts_exception(&line) {
            return Err(lines.failure(&line).await);
        }
        if minimal
            && line.starts_with(b"[\"Code: ")
            && line.windows(13).any(|w| w == b"DB::Exception")
        {
            return Err(exception_message(&String::from_utf8_lossy(&line)));
        }
    }
    Ok(())
}

/// `text` with its comments left out, outside quotes, and trimmed.
pub(crate) fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => {
                quote = Some(c);
                out.push(c);
            }
            '-' if chars.peek() == Some(&'-') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                out.push(' ');
            }
            '#' => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                out.push(' ');
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                out.push(' ');
            }
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

/// `text` as the statement checker should read it, with ClickHouse's own reading of
/// comments and quotes: comments, which nest and include `#!` and `# `, become spaces;
/// strings and heredocs become `''`; quoted names become a plain placeholder. What is
/// left has only the code the server runs, in a form every SQL reader agrees on.
pub fn for_assessment(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    // Skips a quoted run that ends at an unescaped `quote`; returns the index after it.
    let skip_quoted = |mut j: usize, quote: u8| -> usize {
        while j < bytes.len() {
            match bytes[j] {
                b'\\' => j += 2,
                c if c == quote => {
                    // A doubled quote stays inside.
                    if bytes.get(j + 1) == Some(&quote) {
                        j += 2;
                    } else {
                        return j + 1;
                    }
                }
                _ => j += 1,
            }
        }
        bytes.len()
    };
    while i < bytes.len() {
        let c = bytes[i];
        let next = bytes.get(i + 1).copied();
        match c {
            b'\'' => {
                i = skip_quoted(i + 1, b'\'');
                out.push_str("''");
            }
            b'"' | b'`' => {
                i = skip_quoted(i + 1, c);
                out.push_str(" x ");
            }
            b'-' if next == Some(b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                out.push(' ');
            }
            b'#' => {
                if matches!(next, Some(b' ') | Some(b'!')) {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
                out.push(' ');
            }
            b'/' if next == Some(b'*') => {
                let mut depth = 0usize;
                while i < bytes.len() {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                out.push(' ');
            }
            b'$' => {
                // A heredoc: `$tag$ ... $tag$`, the tag letters, digits and `_`.
                let tag_end = bytes[i + 1..]
                    .iter()
                    .position(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
                    .map(|n| i + 1 + n);
                match tag_end {
                    Some(end) if bytes[end] == b'$' => {
                        let tag = &text[i..=end];
                        let body = end + 1;
                        i = text[body..]
                            .find(tag)
                            .map_or(bytes.len(), |n| body + n + tag.len());
                        out.push_str("''");
                    }
                    _ => {
                        out.push('$');
                        i += 1;
                    }
                }
            }
            _ => {
                // Copy up to the next character that may start something special.
                let end = bytes[i..]
                    .iter()
                    .position(|b| matches!(b, b'\'' | b'"' | b'`' | b'-' | b'#' | b'/' | b'$'))
                    .map_or(bytes.len(), |n| i + n);
                let end = end.max(i + 1);
                // `end` stops on an ASCII byte or the end, so the slice is on a boundary;
                // a multi-byte character is copied whole.
                let end = (end..=bytes.len())
                    .find(|&e| text.is_char_boundary(e))
                    .unwrap_or(bytes.len());
                out.push_str(&text[i..end]);
                i = end;
            }
        }
    }
    out
}

/// The database a `USE` statement names, unquoted.
pub(crate) fn use_target(text: &str) -> Option<String> {
    let clean = strip_comments(text);
    let rest = clean.get(3..)?.trim().trim_end_matches(';').trim();
    // `USE DATABASE shop` is the same as `USE shop`.
    let rest = match rest.get(..8) {
        Some(word)
            if word.eq_ignore_ascii_case("DATABASE")
                && rest[8..].starts_with(char::is_whitespace) =>
        {
            rest[8..].trim()
        }
        _ => rest,
    };
    let name = unquote_ident(rest)?;
    (!name.is_empty()).then_some(name)
}

/// A name, unquoted from backticks or double quotes, or plain.
fn unquote_ident(text: &str) -> Option<String> {
    let text = text.trim();
    for quote in ['`', '"'] {
        if let Some(inner) = text.strip_prefix(quote) {
            let inner = inner.strip_suffix(quote)?;
            let mut out = String::new();
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => out.push(chars.next()?),
                    c if c == quote => {
                        // Only a doubled quote may stand inside.
                        if chars.next()? != quote {
                            return None;
                        }
                        out.push(quote);
                    }
                    c => out.push(c),
                }
            }
            return Some(out);
        }
    }
    (!text.is_empty() && text.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .then(|| text.to_string())
}

/// Whether `value` is a plain number or word: an optional sign, then letters, digits,
/// `_` and `.`.
fn plain_value(value: &str) -> bool {
    let body = value.strip_prefix(['+', '-']).unwrap_or(value);
    !body.is_empty()
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
}

/// The settings of `SET a = 1, b = 'x'`, as the values the HTTP interface takes.
/// `None` when the text is not a plain list of settings. Comments must be gone.
pub(crate) fn parse_set(text: &str) -> Option<Vec<(String, String)>> {
    let text = text.trim();
    if !text.get(..3)?.eq_ignore_ascii_case("SET") {
        return None;
    }
    let rest = text.get(3..)?.trim().trim_end_matches(';');
    let mut pairs = Vec::new();
    let mut piece = String::new();
    let mut quoted = false;
    let mut chars = rest.chars();
    let mut items = Vec::new();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                quoted = !quoted;
                piece.push(c);
            }
            '\\' if quoted => {
                piece.push(c);
                piece.push(chars.next()?);
            }
            ',' if !quoted => items.push(std::mem::take(&mut piece)),
            c => piece.push(c),
        }
    }
    if quoted {
        return None;
    }
    items.push(piece);
    for item in items {
        let (name, value) = item.split_once('=')?;
        // Setting names are plain words; a quoted name with an escape in it could read
        // differently on the server.
        if name.contains('\\') {
            return None;
        }
        let name = unquote_ident(name)?;
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        let value = value.trim();
        let value = match value.strip_prefix('\'') {
            Some(inner) => {
                let inner = inner.strip_suffix('\'')?;
                let mut out = String::new();
                let mut chars = inner.chars();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => out.push(match chars.next()? {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            '0' => '\0',
                            c => c,
                        }),
                        '\'' => {
                            if chars.next()? != '\'' {
                                return None;
                            }
                            out.push('\'');
                        }
                        c => out.push(c),
                    }
                }
                out
            }
            None if plain_value(value) => value.to_string(),
            None => return None,
        };
        pairs.push((name, value));
    }
    (!pairs.is_empty()).then_some(pairs)
}

impl ClickhouseConnection {
    pub async fn open(config: &ConnectionConfig) -> Result<Self> {
        let handle = runtime::handle()?;
        let base = base_url(config)?;
        let (user, password, database) = credentials(config);
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(30));
        if base.starts_with("https:") {
            let mode = if config.tls == TlsMode::Require {
                TlsMode::Require
            } else {
                TlsMode::VerifyFull
            };
            builder = builder
                .use_preconfigured_tls(crate::tls::client_config(mode).map_err(Error::Connect)?);
        }
        let http = builder
            .build()
            .map_err(|e| Error::Connect(format!("could not set up HTTP: {e}")))?;
        let endpoint = Endpoint {
            http,
            base,
            user,
            password,
            database,
            settings: Vec::new(),
            read_only: util::read_only(config),
            minimal: false,
        };
        let (endpoint, version) = runtime::spawn(&handle, async move {
            let mut endpoint = endpoint;
            let rows = match endpoint.rows("SELECT version()").await {
                Ok((_, rows)) => rows,
                // A user that may change no setting: ask again with none.
                Err(e) if refuses_settings(&e.to_string()) => {
                    endpoint.minimal = true;
                    let (_, rows) = endpoint
                        .rows("SELECT version()")
                        .await
                        .map_err(|e| Error::Connect(e.to_string()))?;
                    rows
                }
                Err(e) => return Err(Error::Connect(e.to_string())),
            };
            let version = rows
                .first()
                .and_then(|r| r.first())
                .map(|v| format!("ClickHouse {v}"))
                .unwrap_or_else(|| "ClickHouse".to_string());
            Ok((endpoint, version))
        })
        .await?;
        let session = format!(
            "deltos-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        Ok(Self {
            handle,
            endpoint,
            version,
            running: Arc::new(parking_lot::Mutex::new(Vec::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            session,
            editor: Arc::new(parking_lot::Mutex::new(Chosen::default())),
        })
    }

    /// Whether the server took every setting, or the user may change none.
    #[cfg(test)]
    fn minimal(&self) -> bool {
        self.endpoint.minimal
    }

    fn spawn<T, F>(&self, future: F) -> BoxFuture<'static, Result<T>>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        runtime::spawn(&self.handle, future)
    }
}

/// Whether an error says the user may not change settings.
fn refuses_settings(message: &str) -> bool {
    message.contains("Code: 164") || message.contains("in readonly mode")
}

/// Appends `name` quoted with backticks.
pub fn push_ident(out: &mut String, name: &str) {
    out.push('`');
    for c in name.chars() {
        match c {
            '`' => out.push_str("\\`"),
            '\\' => out.push_str("\\\\"),
            '\0' => {}
            c => out.push(c),
        }
    }
    out.push('`');
}

fn ident(name: &str) -> String {
    let mut out = String::new();
    push_ident(&mut out, name);
    out
}

/// Appends `text` as a string literal.
pub fn push_string(out: &mut String, text: &str) {
    out.push('\'');
    for c in text.chars() {
        match c {
            '\'' => out.push_str("\\'"),
            '\\' => out.push_str("\\\\"),
            '\0' => out.push_str("\\0"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('\'');
}

/// Appends `value` as a literal.
pub fn push_literal(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("NULL"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(i) => out.push_str(&i.to_string()),
        Value::Float(f) if f.is_finite() => out.push_str(&f.to_string()),
        Value::Float(f) if f.is_nan() => out.push_str("nan"),
        Value::Float(f) => out.push_str(if *f > 0.0 { "inf" } else { "-inf" }),
        Value::Bytes(b) => {
            out.push_str("unhex('");
            util::push_hex(out, b);
            out.push_str("')");
        }
        Value::Text(s) | Value::Json(s) => push_string(out, s),
    }
}

fn table_name(database: &str, name: &str) -> String {
    format!("{}.{}", ident(database), ident(name))
}

/// The `WHERE` clause for a request's filters and raw condition, or nothing.
pub fn where_clause(request: &BrowseRequest) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();
    for f in &request.filters {
        parts.push(condition(f)?);
    }
    let mut out = String::new();
    if !parts.is_empty() {
        let joiner = if request.match_any { " OR " } else { " AND " };
        out.push('(');
        out.push_str(&parts.join(joiner));
        out.push(')');
    }
    if let Some(raw) = request.raw_where.as_deref().map(str::trim)
        && !raw.is_empty()
    {
        sql::check_condition(Dialect::Mysql, raw)?;
        if !out.is_empty() {
            out.push_str(" AND ");
        }
        out.push('(');
        out.push_str(raw);
        out.push(')');
    }
    Ok(if out.is_empty() {
        String::new()
    } else {
        format!(" WHERE {out}")
    })
}

fn condition(f: &Filter) -> Result<String> {
    let column = ident(&f.column);
    let lit = |v: &Value| {
        let mut s = String::new();
        push_literal(&mut s, v);
        s
    };
    let text_lit = |v: &Value| {
        let mut s = String::new();
        push_string(&mut s, &v.to_string());
        s
    };
    let as_text = format!("toString({column})");
    Ok(match f.op {
        FilterOp::Eq => format!("{column} = {}", lit(&f.value)),
        FilterOp::NotEq => format!("{column} != {}", lit(&f.value)),
        FilterOp::Lt => format!("{column} < {}", lit(&f.value)),
        FilterOp::LtEq => format!("{column} <= {}", lit(&f.value)),
        FilterOp::Gt => format!("{column} > {}", lit(&f.value)),
        FilterOp::GtEq => format!("{column} >= {}", lit(&f.value)),
        FilterOp::Contains => format!(
            "positionCaseInsensitiveUTF8({as_text}, {}) > 0",
            text_lit(&f.value)
        ),
        FilterOp::NotContains => format!(
            "positionCaseInsensitiveUTF8({as_text}, {}) = 0",
            text_lit(&f.value)
        ),
        FilterOp::StartsWith => format!("startsWith({as_text}, {})", text_lit(&f.value)),
        FilterOp::EndsWith => format!("endsWith({as_text}, {})", text_lit(&f.value)),
        FilterOp::Like => format!("{as_text} LIKE {}", text_lit(&f.value)),
        FilterOp::IsNull => format!("isNull({column})"),
        FilterOp::IsNotNull => format!("isNotNull({column})"),
        FilterOp::IsEmpty => format!("(isNull({column}) OR {as_text} = '')"),
        FilterOp::IsNotEmpty => format!("(isNotNull({column}) AND {as_text} != '')"),
        FilterOp::In | FilterOp::NotIn => {
            if f.values.is_empty() {
                return Ok(if f.op == FilterOp::In { "0" } else { "1" }.to_string());
            }
            let list: Vec<String> = f.values.iter().map(lit).collect();
            format!(
                "{column} {} ({})",
                if f.op == FilterOp::In { "IN" } else { "NOT IN" },
                list.join(", ")
            )
        }
        FilterOp::Between => match f.values.as_slice() {
            [low, high] => format!("{column} BETWEEN {} AND {}", lit(low), lit(high)),
            _ => {
                return Err(Error::Query(
                    "Between needs a low and a high value.".to_string(),
                ));
            }
        },
    })
}

impl Connection for ClickhouseConnection {
    fn kind(&self) -> DriverKind {
        DriverKind::Clickhouse
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            schemas: false,
            transactions: false,
            edit_rows: false,
            cancel: true,
            language: "sql",
            documents: false,
        }
    }

    fn server_version(&self) -> String {
        self.version.clone()
    }

    fn namespaces(&self) -> BoxFuture<'_, Result<Vec<Namespace>>> {
        let endpoint = self.endpoint.clone();
        self.spawn(async move {
            let rows = endpoint
                .table(
                    "SELECT name FROM system.databases ORDER BY name = currentDatabase() DESC, lower(name)",
                    1,
                )
                .await?;
            Ok(rows
                .iter()
                .map(|r| Namespace {
                    path: vec![r[0].to_string()],
                    kind: NamespaceKind::Database,
                })
                .collect())
        })
    }

    fn objects<'a>(&'a self, namespace: &'a [String]) -> BoxFuture<'a, Result<Vec<ObjectEntry>>> {
        let endpoint = self.endpoint.clone();
        let database = namespace.first().cloned();
        self.spawn(async move {
            let database = match database {
                Some(d) => d,
                None => current_database(&endpoint).await?,
            };
            let mut sql = String::from(
                "SELECT name, engine, total_rows, total_bytes, comment FROM system.tables WHERE database = ",
            );
            push_string(&mut sql, &database);
            sql.push_str(" AND NOT is_temporary ORDER BY lower(name)");
            let rows = endpoint.table(&sql, 5).await?;
            Ok(rows
                .iter()
                .map(|r| {
                    let engine = r[1].to_string();
                    let kind = match engine.as_str() {
                        "View" | "LiveView" | "WindowView" => ObjectKind::View,
                        "MaterializedView" => ObjectKind::MaterializedView,
                        _ => ObjectKind::Table,
                    };
                    let number = |v: &Value| match v {
                        Value::Int(n) => u64::try_from(*n).ok(),
                        Value::Text(s) => s.parse().ok(),
                        _ => None,
                    };
                    ObjectEntry {
                        object: ObjectRef {
                            namespace: vec![database.clone()],
                            name: r[0].to_string(),
                            kind,
                        },
                        estimated_rows: number(&r[2]),
                        size_bytes: number(&r[3]),
                        comment: Some(r[4].to_string()).filter(|c| !c.is_empty() && c != "NULL"),
                    }
                })
                .collect())
        })
    }

    fn describe<'a>(&'a self, object: &'a ObjectRef) -> BoxFuture<'a, Result<ObjectInfo>> {
        let endpoint = self.endpoint.clone();
        let object = object.clone();
        self.spawn(async move { describe(&endpoint, &object).await })
    }

    fn browse<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
    ) -> BoxFuture<'a, Result<BrowsePage>> {
        let endpoint = self.endpoint.clone();
        let object = object.clone();
        let request = request.clone();
        self.spawn(async move { browse(&endpoint, &object, &request).await })
    }

    fn count<'a>(
        &'a self,
        object: &'a ObjectRef,
        request: &'a BrowseRequest,
        exact: bool,
    ) -> BoxFuture<'a, Result<u64>> {
        let endpoint = self.endpoint.clone();
        let object = object.clone();
        let request = request.clone();
        self.spawn(async move {
            let database = database_of(&endpoint, &object).await?;
            let unfiltered = request.filters.is_empty()
                && request
                    .raw_where
                    .as_deref()
                    .is_none_or(|r| r.trim().is_empty());
            if !exact && unfiltered {
                let mut sql =
                    String::from("SELECT total_rows FROM system.tables WHERE database = ");
                push_string(&mut sql, &database);
                sql.push_str(" AND name = ");
                push_string(&mut sql, &object.name);
                let rows = endpoint.table(&sql, 1).await?;
                if let Some(Value::Int(n)) = rows.first().and_then(|r| r.first())
                    && *n >= 0
                {
                    return Ok(*n as u64);
                }
            }
            let sql = format!(
                "SELECT count() FROM {}{}",
                table_name(&database, &object.name),
                where_clause(&request)?
            );
            let (_, rows) = endpoint.rows(&sql).await?;
            Ok(match rows.first().and_then(|r| r.first()) {
                Some(Value::Int(n)) => (*n).max(0) as u64,
                Some(Value::Text(s)) => s.parse().unwrap_or(0),
                _ => 0,
            })
        })
    }

    fn execute<'a>(
        &'a self,
        statement: &'a str,
        options: &'a ExecuteOptions,
    ) -> BoxFuture<'a, Result<RowStream>> {
        let mut endpoint = self.endpoint.clone();
        let editor = self.editor.clone();
        {
            let chosen = editor.lock();
            if let Some(database) = &chosen.database {
                endpoint.database = database.clone();
            }
            endpoint.settings.extend(chosen.settings.iter().cloned());
        }
        if let Some(database) = options.namespace.as_ref().and_then(|n| n.first()) {
            endpoint.database = database.clone();
        }
        let statement = statement.to_string();
        let batch = util::batch_size(options.batch_size);
        let running = self.running.clone();
        let id = format!(
            "{}-{}",
            self.session,
            self.next_id.fetch_add(1, Ordering::Relaxed)
        );
        self.spawn(async move {
            let pieces = sql::split_statements(&statement, Dialect::Mysql);
            let Some((last, before)) = pieces.split_last() else {
                return Ok(RowStream::affected(None));
            };
            for (n, piece) in before.iter().enumerate() {
                let text = &statement[piece.clone()];
                if remember(&mut endpoint, &editor, text).await?.is_some() {
                    continue;
                }
                // Each with an id of its own, so Stop reaches it too.
                let piece_id = format!("{id}-{n}");
                running.lock().push(piece_id.clone());
                let _guard = Running {
                    list: running.clone(),
                    id: piece_id.clone(),
                };
                drain(endpoint.send(text, Some(&piece_id)).await, endpoint.minimal)
                    .await
                    .map_err(|e| e.in_statement(text))?;
            }
            let text = &statement[last.clone()];
            if let Some(message) = remember(&mut endpoint, &editor, text).await? {
                let mut stream = RowStream::affected(None);
                stream.messages.push(message);
                return Ok(stream);
            }
            running.lock().push(id.clone());
            let guard = Running {
                list: running.clone(),
                id: id.clone(),
            };
            let response = endpoint.send(text, Some(&id)).await?;
            // A statement may ask for a format of its own; its lines are shown as text.
            let format = response
                .headers()
                .get("X-ClickHouse-Format")
                .and_then(|h| h.to_str().ok())
                .filter(|f| !f.is_empty() && *f != FORMAT)
                .map(str::to_string);
            let written = response
                .headers()
                .get("X-ClickHouse-Summary")
                .and_then(|h| h.to_str().ok())
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .and_then(|v| {
                    v.get("written_rows")?
                        .as_str()
                        .and_then(|s| s.parse::<u64>().ok())
                });
            let mut lines = Lines::new(Box::pin(response.bytes_stream()));
            let minimal = endpoint.minimal;
            if let Some(format) = format {
                return Ok(text_result(lines, format, batch, guard));
            }
            let Some((columns, kinds)) = lines.header().await? else {
                let counts = sql::counts_rows(&sql::first_keyword(text));
                return Ok(RowStream::affected(written.filter(|n| *n > 0 || counts)));
            };
            let stream =
                futures::stream::unfold(Some((lines, kinds, guard)), move |state| async move {
                    let (mut lines, kinds, guard) = state?;
                    let mut rows = Vec::with_capacity(batch.min(4096));
                    while rows.len() < batch {
                        match next_row(&mut lines, &kinds, minimal).await {
                            Ok(Some(row)) => rows.push(row),
                            Ok(None) => break,
                            Err(e) => return Some((Err(e), None)),
                        }
                    }
                    if rows.is_empty() {
                        return None;
                    }
                    let finished = rows.len() < batch;
                    let next = (!finished).then_some((lines, kinds, guard));
                    Some((Ok(RowBatch { rows }), next))
                });
            Ok(RowStream {
                columns: columns.into(),
                batches: Box::pin(stream),
                affected: None,
                messages: Vec::new(),
            })
        })
    }

    fn cancel_handle(&self) -> Option<Arc<dyn CancelHandle>> {
        Some(Arc::new(Cancel {
            handle: self.handle.clone(),
            endpoint: self.endpoint.clone(),
            running: self.running.clone(),
        }))
    }
}

/// A result in a format the statement chose, one text row per line.
fn text_result(lines: Lines, format: String, batch: usize, guard: Running) -> RowStream {
    let stream = futures::stream::unfold(Some((lines, guard)), move |state| async move {
        let (mut lines, guard) = state?;
        let mut rows = Vec::with_capacity(batch.min(4096));
        while rows.len() < batch {
            match lines.line().await {
                // Only the marker counts here: a line of text may well start with `Code: `.
                Ok(Some(line)) if line.starts_with(b"__exception__") => {
                    return Some((Err(lines.failure(&line).await), None));
                }
                Ok(Some(line)) => rows.push(util::row(vec![Value::Text(
                    String::from_utf8_lossy(&line).into_owned().into(),
                )])),
                Ok(None) => break,
                Err(e) => return Some((Err(e), None)),
            }
        }
        if rows.is_empty() {
            return None;
        }
        let next = (rows.len() == batch).then_some((lines, guard));
        Some((Ok(RowBatch { rows }), next))
    });
    RowStream {
        columns: vec![Column::new(format, "String", ValueKind::Text)].into(),
        batches: Box::pin(stream),
        affected: None,
        messages: Vec::new(),
    }
}

/// Takes a query id off the running list when its result is done with.
struct Running {
    list: Arc<parking_lot::Mutex<Vec<String>>>,
    id: String,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.list.lock().retain(|i| *i != self.id);
    }
}

struct Cancel {
    handle: Handle,
    endpoint: Endpoint,
    running: Arc<parking_lot::Mutex<Vec<String>>>,
}

impl CancelHandle for Cancel {
    fn cancel(&self) -> BoxFuture<'static, Result<()>> {
        let ids = self.running.lock().clone();
        let endpoint = self.endpoint.clone();
        runtime::spawn(&self.handle, async move {
            if ids.is_empty() {
                return Ok(());
            }
            let mut sql = String::from("KILL QUERY WHERE query_id IN (");
            for (i, id) in ids.iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                push_string(&mut sql, id);
            }
            sql.push_str(") ASYNC");
            endpoint.rows(&sql).await.map(|_| ())
        })
    }
}

async fn current_database(endpoint: &Endpoint) -> Result<String> {
    let (_, rows) = endpoint.rows("SELECT currentDatabase()").await?;
    Ok(rows
        .first()
        .and_then(|r| r.first())
        .map(|v| v.to_string())
        .unwrap_or_else(|| "default".to_string()))
}

async fn database_of(endpoint: &Endpoint, object: &ObjectRef) -> Result<String> {
    match object.namespace.first() {
        Some(d) => Ok(d.clone()),
        None => current_database(endpoint).await,
    }
}

/// Columns, sorting key and definition of a table.
async fn describe(endpoint: &Endpoint, object: &ObjectRef) -> Result<ObjectInfo> {
    let database = database_of(endpoint, object).await?;
    Ok(describe_in(endpoint, &database, object).await?.0)
}

/// What [`describe`] gives, for a table in `database`, with the table's engine and
/// sorting key as the server writes them.
async fn describe_in(
    endpoint: &Endpoint,
    database: &str,
    object: &ObjectRef,
) -> Result<(ObjectInfo, String, String)> {
    let database = database.to_string();
    let mut sql = String::from(
        "SELECT name, type, default_kind, default_expression, comment, is_in_primary_key, is_in_sorting_key \
         FROM system.columns WHERE database = ",
    );
    push_string(&mut sql, &database);
    sql.push_str(" AND table = ");
    push_string(&mut sql, &object.name);
    sql.push_str(" ORDER BY position");
    let rows = endpoint.table(&sql, 7).await?;
    if rows.is_empty() {
        return Err(Error::Query(format!(
            "There is no table named {} in {database}.",
            object.name
        )));
    }
    let text = |v: &Value| Some(v.to_string()).filter(|s| !s.is_empty() && s != "NULL");
    let mut key_position = 0u16;
    let mut primary = Vec::new();
    let mut sorting = Vec::new();
    let columns: Vec<Column> = rows
        .iter()
        .map(|r| {
            let type_name = r[1].to_string();
            let mut column = Column::new(
                r[0].to_string(),
                type_name.clone(),
                kind_for_type(&type_name),
            );
            column.nullable = Some(is_nullable(&type_name));
            column.default = match (text(&r[2]), text(&r[3])) {
                (Some(kind), Some(expr)) if kind != "DEFAULT" => Some(format!("{kind} {expr}")),
                (Some(kind), None) if kind != "DEFAULT" => Some(kind),
                (_, expr) => expr,
            };
            column.comment = text(&r[4]);
            if matches!(r[5], Value::Int(1) | Value::Bool(true)) {
                column.primary_key = Some(key_position);
                key_position += 1;
                primary.push(column.name.clone());
            }
            if matches!(r[6], Value::Int(1) | Value::Bool(true)) {
                sorting.push(column.name.clone());
            }
            column
        })
        .collect();
    let mut sql = String::from(
        "SELECT create_table_query, total_rows, total_bytes, comment, engine, sorting_key \
         FROM system.tables WHERE database = ",
    );
    push_string(&mut sql, &database);
    sql.push_str(" AND name = ");
    push_string(&mut sql, &object.name);
    let table = endpoint.table(&sql, 6).await?;
    let first = table.first();
    let number = |v: Option<&Value>| match v {
        Some(Value::Int(n)) => u64::try_from(*n).ok(),
        _ => None,
    };
    let mut indexes = Vec::new();
    if !primary.is_empty() {
        indexes.push(Index {
            name: "PRIMARY KEY".into(),
            columns: primary,
            unique: false,
            primary: true,
            method: Some("sparse".into()),
            constraint: true,
        });
    }
    if !sorting.is_empty() {
        indexes.push(Index {
            name: "ORDER BY".into(),
            columns: sorting,
            unique: false,
            primary: false,
            method: Some("sorting key".into()),
            constraint: true,
        });
    }
    let engine = first.map(|r| r[4].to_string()).unwrap_or_default();
    let sorting_key = first.map(|r| r[5].to_string()).unwrap_or_default();
    let info = ObjectInfo {
        columns,
        indexes,
        foreign_keys: Vec::new(),
        referenced_by: Vec::new(),
        estimated_rows: number(first.and_then(|r| r.get(1))),
        size_bytes: number(first.and_then(|r| r.get(2))),
        comment: first.and_then(|r| r.get(3)).and_then(text),
        definition: first
            .and_then(|r| r.first())
            .and_then(text)
            .map(|d| format!("{d};")),
    };
    Ok((info, engine, sorting_key))
}

/// Whether a column is `EPHEMERAL`: it has no stored value and cannot be selected.
fn ephemeral(column: &Column) -> bool {
    column
        .default
        .as_deref()
        .is_some_and(|d| d.starts_with("EPHEMERAL"))
}

async fn browse(
    endpoint: &Endpoint,
    object: &ObjectRef,
    request: &BrowseRequest,
) -> Result<BrowsePage> {
    let database = database_of(endpoint, object).await?;
    let (info, engine, sorting_key) = describe_in(endpoint, &database, object).await?;
    let columns: Vec<Column> = info.columns.into_iter().filter(|c| !ephemeral(c)).collect();
    let mut sql = String::from("SELECT ");
    for (i, c) in columns.iter().enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        push_ident(&mut sql, &c.name);
    }
    sql.push_str(" FROM ");
    sql.push_str(&table_name(&database, &object.name));
    sql.push_str(&where_clause(request)?);
    let mut order: Vec<String> = request
        .sort
        .iter()
        .map(|s| {
            format!(
                "{} {}",
                ident(&s.column),
                match s.direction {
                    SortDirection::Ascending => "ASC",
                    SortDirection::Descending => "DESC",
                }
            )
        })
        .collect();
    order.extend(tiebreak(&engine, &sorting_key, &columns));
    if !order.is_empty() {
        sql.push_str(" ORDER BY ");
        sql.push_str(&order.join(", "));
    }
    let limit = u64::from(request.limit);
    sql.push_str(&format!(" LIMIT {}", limit + 1));
    if request.offset > 0 {
        sql.push_str(&format!(" OFFSET {}", request.offset));
    }
    let (_, mut rows) = endpoint.rows(&sql).await?;
    let more = rows.len() as u64 > limit;
    rows.truncate(limit as usize);
    Ok(BrowsePage {
        columns: columns.into(),
        rows,
        more,
        last_key: None,
    })
}

/// What to order a table's pages by after the person's sort, so that each row has one
/// place and pages hold still between reads: the sorting key, then for a MergeTree table
/// the row's part and place in it. A table with neither is ordered by every column that
/// can be compared.
fn tiebreak(engine: &str, key: &str, columns: &[Column]) -> Vec<String> {
    let mut order = Vec::new();
    let key = key.trim();
    if !key.is_empty() && key != "NULL" && key != "tuple()" {
        // The key as the server wrote it: a list of expressions over the columns.
        order.push(key.to_string());
    }
    if engine.ends_with("MergeTree") {
        order.push("_part".to_string());
        order.push("_part_offset".to_string());
    } else if order.is_empty() {
        order.extend(
            columns
                .iter()
                .filter(|c| orderable(c))
                .map(|c| ident(&c.name)),
        );
    }
    order
}

/// Whether ClickHouse can order by a column of this type without a setting that
/// allows it: not a map, JSON, variant or aggregate state, nor an array of one.
fn orderable(column: &Column) -> bool {
    !matches!(column.kind, ValueKind::Json | ValueKind::Other)
        && ![
            "Dynamic",
            "Variant",
            "JSON",
            "Object",
            "Map",
            "AggregateFunction",
            "Nothing",
        ]
        .iter()
        .any(|t| column.type_name.contains(t))
}
