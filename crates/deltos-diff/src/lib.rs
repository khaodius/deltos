//! Comparing databases: their structure and their rows.
//!
//! **Schema.** A [`SchemaSnapshot`] is the structure of one namespace (a PostgreSQL
//! schema, a MySQL or MongoDB database, an SQLite file) as [`Connection::describe`]
//! reports it, read live with [`snapshot::capture`] or loaded from a file saved earlier.
//! [`schema::compare`] lines up two snapshots object by object and writes the statements
//! that turn the target into the source, through the same planner the structure editor
//! uses ([`deltos_drivers::ddl`]), so a migration reads exactly like an edit made by hand.
//!
//! **Data.** [`data::compare`] walks two tables or collections in key order, side by side,
//! a page at a time, and reports each row that is only in the source, only in the target
//! or different in both. Memory stays at about two pages whatever the table size. Each
//! difference goes to a callback, which can write a sync script, count, or keep a
//! sample to show.
//!
//! Nothing here touches the UI; the app drives both and shows the results.
//!
//! [`Connection::describe`]: deltos_data::Connection::describe

pub mod data;
pub mod schema;
pub mod snapshot;
pub mod values;

pub use data::{DataDiffOptions, DataSummary, Field, RowChange, RowSource};
pub use schema::{Change, CompareOptions, ObjectDiff, SchemaDiff};
pub use snapshot::SchemaSnapshot;
