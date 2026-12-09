//! Queries across connections: the `deltos(connection, statement)` table function, which
//! every DuckDB connection has. It runs `statement` on another connection, in that
//! database's own language, and streams the rows into DuckDB, where they join with
//! DuckDB tables, data files and other `deltos()` calls:
//!
//! ```sql
//! SELECT c.name, sum(o.total)
//! FROM deltos('Shop (prod)', 'SELECT id, name FROM customers') c
//! JOIN deltos('Orders', 'db.orders.find({status: "paid"})') o ON o.customer = c.id
//! JOIN 'returns.parquet' r ON r.order_id = o._id
//! GROUP BY 1
//! ```
//!
//! Connection names are looked up by [`crate::federation`]. Each call reads through a
//! session of its own, opened read-only, and only statements that read are sent: anything
//! else is refused before it reaches the other database, since the outer statement, a
//! `SELECT`, would not look like a write to the safety checks. A DuckDB connection is not
//! reachable this way; `ATTACH` its file.
//!
//! `deltos()` runs only in statements the person runs, never in the table view or the
//! catalog: a view in a DuckDB file that calls it does not connect anywhere until the
//! person queries it. Binding the call starts the other statement, so `EXPLAIN`,
//! `DESCRIBE`, `LIMIT 0` and `PREPARE` run it too; a prepared statement holds its session
//! until it is executed or deallocated. Stopping the DuckDB statement cancels the other
//! statements once they run; a connection still being opened stops at its timeout.
//!
//! Columns keep their kind: booleans, integers, floats and bytes arrive as DuckDB
//! `BOOLEAN`, `BIGINT`, `DOUBLE` and `BLOB`; everything else, dates and JSON included, as
//! `VARCHAR` in the source database's text form, ready for a cast. A value that does not
//! fit its column's kind, as SQLite and MongoDB allow, stops the read with an error
//! rather than turning into NULL.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ::duckdb as db;
use ::duckdb::arrow::array::{
    ArrayRef, BooleanBuilder, Float64Builder, Int64Builder, LargeBinaryBuilder, LargeStringBuilder,
};
use ::duckdb::arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use ::duckdb::arrow::record_batch::RecordBatch;
use ::duckdb::core::{DataChunkHandle, LogicalTypeHandle, LogicalTypeId};
use ::duckdb::vtab::{
    BindInfo, InitInfo, TableFunctionInfo, VTab, record_batch_to_duckdb_data_chunk,
    to_duckdb_logical_type,
};
use deltos_data::{Column, DriverKind, ExecuteOptions, Row, RowBatch, Value, ValueKind};
use futures::StreamExt;
use futures::stream::BoxStream;

use super::Shared;
use crate::federation::{Found, Lease, block_on, find, lease};
use crate::util;

/// The table function's name.
pub const FUNCTION: &str = "deltos";

/// DuckDB's vector size: the most rows one call may hand back.
const CHUNK: usize = 2048;

/// Registers `deltos()` on a DuckDB connection. Every connection to the same database
/// shares it.
pub(super) fn register(conn: &db::Connection) -> db::Result<()> {
    conn.register_table_function::<DeltosScan>(FUNCTION)
}

/// The arrow type a column of `kind` arrives as.
fn arrow_type(kind: ValueKind) -> DataType {
    match kind {
        ValueKind::Bool => DataType::Boolean,
        ValueKind::Int => DataType::Int64,
        ValueKind::Float => DataType::Float64,
        // Large offsets: a chunk of long texts can pass 2 GiB.
        ValueKind::Bytes => DataType::LargeBinary,
        _ => DataType::LargeUtf8,
    }
}

/// What a call of `deltos()` reads from, shared by DuckDB's threads.
struct Bind {
    found: Found,
    name: String,
    statement: String,
    schema: SchemaRef,
    /// The connection whose statement this is, to cancel the read with it.
    shared: Arc<Shared>,
    /// The read bind started, for the first scan. A later scan of the same call, such as
    /// a recursive query's next step, runs the statement again.
    first: Mutex<Option<Source>>,
}

/// One scan's read.
struct Init {
    source: Mutex<Option<Source>>,
}

/// A running statement on another connection. The fields drop in order: the stream goes
/// before its session returns to the pool, and the cancel registration with them.
struct Source {
    stream: Option<BoxStream<'static, deltos_data::Result<RowBatch>>>,
    /// Rows of a batch not handed to DuckDB yet.
    queue: VecDeque<Row>,
    lease: Lease,
    _cancel: Registered,
}

/// The other statement's cancel handle, listed with the DuckDB connection's interrupts
/// while it runs.
struct Registered {
    shared: Arc<Shared>,
    id: Option<u64>,
}

impl Drop for Registered {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.shared.unregister_remote(id);
        }
    }
}

struct DeltosScan;

impl VTab for DeltosScan {
    type InitData = Init;
    type BindData = Bind;

    fn bind(bind: &BindInfo) -> Result<Self::BindData, Box<dyn std::error::Error>> {
        if bind.get_parameter_count() != 2 {
            return Err(usage().into());
        }
        let (name, statement) = (bind.get_parameter(0), bind.get_parameter(1));
        if name.is_null() || statement.is_null() {
            return Err(usage().into());
        }
        let (name, statement) = (name.to_string(), statement.to_string());
        let name = name.trim().to_string();
        if name.is_empty() || statement.trim().is_empty() {
            return Err(usage().into());
        }
        let Some(shared) = super::current_statement() else {
            return Err(format!(
                "{FUNCTION}() runs only in statements you run in the query editor, not in the table view"
            )
            .into());
        };
        let found = find(&name).map_err(|e| format!("{name}: {e}"))?;
        if found.kind == DriverKind::Duckdb {
            return Err(attach_instead(&name).into());
        }
        let (columns, source) = start(&found, &name, &statement, &shared)?;
        let schema = schema(&columns);
        for field in schema.fields() {
            bind.add_result_column(field.name(), to_duckdb_logical_type(field.data_type())?);
        }
        Ok(Bind {
            found,
            name,
            statement,
            schema,
            shared,
            first: Mutex::new(Some(source)),
        })
    }

    fn init(init: &InitInfo) -> Result<Self::InitData, Box<dyn std::error::Error>> {
        init.set_max_threads(1);
        Ok(Init {
            source: Mutex::new(None),
        })
    }

    fn func(
        func: &TableFunctionInfo<Self>,
        output: &mut DataChunkHandle,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bind = func.get_bind_data();
        let mut slot = func
            .get_init_data()
            .source
            .lock()
            .map_err(|_| "the cross-database read stopped after an earlier error")?;
        if slot.is_none() {
            let first = bind.first.lock().ok().and_then(|mut f| f.take());
            let source = match first {
                Some(source) => source,
                None => {
                    let (columns, source) =
                        start(&bind.found, &bind.name, &bind.statement, &bind.shared)?;
                    if schema(&columns) != bind.schema {
                        return Err(format!(
                            "{}: the statement returned other columns when run again",
                            bind.name
                        )
                        .into());
                    }
                    source
                }
            };
            *slot = Some(source);
        }
        let Some(source) = slot.as_mut() else {
            output.set_len(0);
            return Ok(());
        };
        let rows = next_rows(source).map_err(|e| {
            if e.starts_with("Interrupted") {
                format!("Interrupted: {} was stopped", bind.name)
            } else {
                format!("{}: {e}", bind.name)
            }
        })?;
        if rows.is_empty() {
            output.set_len(0);
            return Ok(());
        }
        let batch = to_record_batch(&bind.schema, &rows).map_err(|e| format!("{}: {e}", bind.name));
        let batch = match batch {
            Ok(batch) => batch,
            Err(e) => {
                source.lease.spoil();
                return Err(e.into());
            }
        };
        record_batch_to_duckdb_data_chunk(&batch, output)?;
        output.set_len(rows.len());
        Ok(())
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![
            LogicalTypeHandle::from(LogicalTypeId::Varchar),
            LogicalTypeHandle::from(LogicalTypeId::Varchar),
        ])
    }
}

fn usage() -> String {
    format!(
        "{FUNCTION}() takes a connection name and a statement: {FUNCTION}('Shop', 'SELECT * FROM orders')"
    )
}

fn attach_instead(name: &str) -> String {
    format!(
        "{name} is a DuckDB database; ATTACH its file instead of reading it through {FUNCTION}()."
    )
}

/// The message for an error of the other connection. A cancelled read says
/// "Interrupted", so the DuckDB statement ends as stopped rather than failed.
fn remote_error(name: &str, e: deltos_data::Error) -> String {
    match e {
        deltos_data::Error::Cancelled => format!("Interrupted: {name} was stopped"),
        other => format!("{name}: {other}"),
    }
}

/// Runs `statement` on a session of its own to the connection `found` names, and returns
/// the result's columns with the running read.
fn start(
    found: &Found,
    name: &str,
    statement: &str,
    shared: &Arc<Shared>,
) -> Result<(Vec<Column>, Source), String> {
    let lease = lease(found, false).map_err(|e| format!("{name}: {e}"))?;
    run(lease, found, name, statement, shared)
}

/// [`start`] on a newly opened session.
fn start_fresh(
    found: &Found,
    name: &str,
    statement: &str,
    shared: &Arc<Shared>,
) -> Result<(Vec<Column>, Source), String> {
    let lease = lease(found, true).map_err(|e| format!("{name}: {e}"))?;
    run(lease, found, name, statement, shared)
}

fn run(
    mut lease: Lease,
    found: &Found,
    name: &str,
    statement: &str,
    shared: &Arc<Shared>,
) -> Result<(Vec<Column>, Source), String> {
    let Some(conn) = lease.conn().cloned() else {
        return Err(format!("{name}: the connection was closed"));
    };
    // A plugin can open any kind; the saved kind said otherwise.
    if conn.kind() == DriverKind::Duckdb {
        return Err(attach_instead(name));
    }
    let assessment = crate::classify::assess(statement, conn.kind());
    if !assessment.is_read_only() {
        return Err(format!(
            "{FUNCTION}() only reads, and this statement changes data ({}). Run it on {name} itself.",
            assessment.what
        ));
    }
    let cancel = Registered {
        shared: shared.clone(),
        id: conn.cancel_handle().map(|h| shared.register_remote(h)),
    };
    let options = ExecuteOptions {
        batch_size: CHUNK as u32,
        namespace: None,
    };
    let result = match block_on(conn.execute(statement, &options)) {
        Ok(result) => result,
        // A pooled session may have died while it waited: one more try on a new one.
        Err(e) if lease.reused() && !matches!(e, deltos_data::Error::Cancelled) => {
            lease.spoil();
            drop(cancel);
            tracing::debug!("{name}: a kept session failed ({e}); opening a new one");
            return start_fresh(found, name, statement, shared);
        }
        Err(e) => {
            lease.spoil();
            return Err(remote_error(name, e));
        }
    };
    if result.columns.is_empty() {
        return Err(format!("{name}: the statement returned no columns."));
    }
    let columns = result.columns.to_vec();
    Ok((
        columns,
        Source {
            stream: Some(result.batches),
            queue: VecDeque::new(),
            lease,
            _cancel: cancel,
        },
    ))
}

/// The Arrow schema for result columns. Repeated names get a number, since DuckDB needs
/// them distinct; a NUL in a name, which DuckDB cannot take, becomes a space.
fn schema(columns: &[Column]) -> SchemaRef {
    let mut names: Vec<String> = Vec::with_capacity(columns.len());
    let fields: Vec<Field> = columns
        .iter()
        .map(|c| {
            let base = match c.name.replace('\0', " ") {
                n if n.trim().is_empty() => "column".to_string(),
                n => n,
            };
            let mut name = base.clone();
            let mut n = 2;
            while names.iter().any(|seen| seen.eq_ignore_ascii_case(&name)) {
                name = format!("{base}_{n}");
                n += 1;
            }
            names.push(name.clone());
            Field::new(name, arrow_type(c.kind), true)
        })
        .collect();
    Arc::new(Schema::new(fields))
}

/// Up to [`CHUNK`] rows, pulling a batch from the stream when none are queued. Empty at
/// the end.
fn next_rows(source: &mut Source) -> Result<Vec<Row>, String> {
    while source.queue.is_empty() {
        let Some(stream) = source.stream.as_mut() else {
            return Ok(Vec::new());
        };
        match block_on(stream.next()) {
            Some(Ok(batch)) => source.queue.extend(batch.rows),
            Some(Err(e)) => {
                source.stream = None;
                source.lease.spoil();
                return Err(match e {
                    deltos_data::Error::Cancelled => "Interrupted".to_string(),
                    other => other.to_string(),
                });
            }
            None => {
                source.stream = None;
                return Ok(Vec::new());
            }
        }
    }
    let take = source.queue.len().min(CHUNK);
    Ok(source.queue.drain(..take).collect())
}

/// Rows as a record batch of `schema`; rows shorter than the schema are padded with NULL.
fn to_record_batch(schema: &SchemaRef, rows: &[Row]) -> Result<RecordBatch, String> {
    let columns = schema
        .fields()
        .iter()
        .enumerate()
        .map(|(i, field)| column(field, rows, i))
        .collect::<Result<Vec<ArrayRef>, String>>()?;
    RecordBatch::try_new(schema.clone(), columns).map_err(|e| e.to_string())
}

fn cell(row: &Row, i: usize) -> &Value {
    row.get(i).unwrap_or(&Value::Null)
}

/// The error for a value that does not fit its column.
fn misfit(field: &Field, value: &Value) -> String {
    let mut shown = value.to_string();
    if shown.len() > 40 {
        let mut end = 40;
        while !shown.is_char_boundary(end) {
            end -= 1;
        }
        shown.truncate(end);
        shown.push('…');
    }
    format!(
        "column {} is {} but holds {shown}; cast it to text in the statement",
        field.name(),
        match field.data_type() {
            DataType::Boolean => "boolean",
            DataType::Int64 => "an integer",
            DataType::Float64 => "a float",
            _ => "binary",
        }
    )
}

fn column(field: &Field, rows: &[Row], i: usize) -> Result<ArrayRef, String> {
    Ok(match field.data_type() {
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(rows.len());
            for row in rows {
                b.append_option(match cell(row, i) {
                    Value::Null => None,
                    Value::Bool(v) => Some(*v),
                    Value::Int(0) => Some(false),
                    Value::Int(1) => Some(true),
                    other => return Err(misfit(field, other)),
                });
            }
            Arc::new(b.finish())
        }
        DataType::Int64 => {
            let mut b = Int64Builder::with_capacity(rows.len());
            for row in rows {
                b.append_option(match cell(row, i) {
                    Value::Null => None,
                    Value::Int(n) => Some(*n),
                    Value::Bool(v) => Some(i64::from(*v)),
                    Value::Float(f)
                        if f.fract() == 0.0 && *f >= i64::MIN as f64 && *f < i64::MAX as f64 =>
                    {
                        Some(*f as i64)
                    }
                    other => return Err(misfit(field, other)),
                });
            }
            Arc::new(b.finish())
        }
        DataType::Float64 => {
            let mut b = Float64Builder::with_capacity(rows.len());
            for row in rows {
                b.append_option(match cell(row, i) {
                    Value::Null => None,
                    Value::Float(f) => Some(*f),
                    Value::Int(n) => Some(*n as f64),
                    other => return Err(misfit(field, other)),
                });
            }
            Arc::new(b.finish())
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::new();
            for row in rows {
                match cell(row, i) {
                    Value::Null => b.append_null(),
                    Value::Bytes(bytes) => b.append_value(bytes),
                    other => return Err(misfit(field, other)),
                }
            }
            Arc::new(b.finish())
        }
        _ => {
            let mut b = LargeStringBuilder::new();
            for row in rows {
                match cell(row, i) {
                    Value::Null => b.append_null(),
                    Value::Text(s) | Value::Json(s) => b.append_value(s),
                    Value::Bytes(bytes) => {
                        let mut hex = String::from("\\x");
                        util::push_hex(&mut hex, bytes);
                        b.append_value(hex);
                    }
                    other => b.append_value(other.to_string()),
                }
            }
            Arc::new(b.finish())
        }
    })
}
