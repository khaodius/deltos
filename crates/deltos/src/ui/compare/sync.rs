//! The statements that make a target table's rows match the source's, one per difference
//! a data comparison finds, written as they are found.
//!
//! SQL targets get an `INSERT` for a row only in the source, a `DELETE` for a row only in
//! the target and an `UPDATE` of the changed columns for a row in both. Values are
//! literals in the target's dialect, as the editor's own previews write them. A row only
//! in the source inserts the columns the target has; the others are listed in the
//! comparison's summary.
//!
//! MongoDB targets get a `replaceOne` with `upsert` for a document to insert or change,
//! which leaves it exactly as the source has it, and a `deleteOne` for a document only in
//! the target, each matched on `_id`. These run in Deltos' shell and in `mongosh`.
//!
//! Deletes come first in the script, so a row that goes away frees any unique value a
//! row inserted or updated after it takes over. They are written to `out` as they are
//! found and the rest to `later`, which the caller appends.

use std::collections::HashSet;
use std::io::{self, Write};

use deltos_data::{DriverKind, Value};
use deltos_diff::{Field, RowChange};

use crate::ui::edit;

/// Writes the sync statements for one target table into `out`.
pub struct SyncWriter<W: Write> {
    kind: DriverKind,
    /// The table, quoted and qualified, or for MongoDB the collection call.
    table: String,
    /// The target's columns, when known; inserts leave out columns it lacks.
    columns: Option<HashSet<String>>,
    /// The header and the deletes.
    out: W,
    /// Inserts and updates, which run after every delete.
    later: W,
    pub statements: u64,
}

impl<W: Write> SyncWriter<W> {
    pub fn new(
        kind: DriverKind,
        table: String,
        columns: Option<HashSet<String>>,
        out: W,
        later: W,
    ) -> Self {
        Self {
            kind,
            table,
            columns,
            out,
            later,
            statements: 0,
        }
    }

    pub fn header(&mut self, source: &str, target: &str) -> io::Result<()> {
        let comment = if self.kind == DriverKind::Mongodb {
            "//"
        } else {
            "--"
        };
        writeln!(
            self.out,
            "{comment} Makes the rows of {target} match {source}.\n"
        )
    }

    pub fn write(&mut self, change: &RowChange) -> io::Result<()> {
        let statement = if self.kind == DriverKind::Mongodb {
            self.mongo(change)
        } else {
            self.sql(change)
        };
        if let Some(statement) = statement {
            let out = if matches!(change, RowChange::Extra { .. }) {
                &mut self.out
            } else {
                &mut self.later
            };
            out.write_all(statement.as_bytes())?;
            out.write_all(b";\n")?;
            self.statements += 1;
        }
        Ok(())
    }

    /// Flushes both parts and hands them back: `out`, then `later`, make the script.
    pub fn finish(mut self) -> io::Result<(W, W)> {
        self.out.flush()?;
        self.later.flush()?;
        Ok((self.out, self.later))
    }

    fn literal(&self, value: &Value) -> String {
        edit::literal(self.kind, value)
    }

    fn ident(&self, name: &str) -> String {
        let quote = if self.kind == DriverKind::Mysql {
            '`'
        } else {
            '"'
        };
        let mut out = String::with_capacity(name.len() + 2);
        out.push(quote);
        for c in name.chars().filter(|c| *c != '\0') {
            if c == quote {
                out.push(quote);
            }
            out.push(c);
        }
        out.push(quote);
        out
    }

    fn condition(&self, key: &[Field]) -> String {
        key.iter()
            .map(|f| {
                if f.value.is_null() {
                    format!("{} IS NULL", self.ident(&f.name))
                } else {
                    format!("{} = {}", self.ident(&f.name), self.literal(&f.value))
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    fn sql(&self, change: &RowChange) -> Option<String> {
        match change {
            RowChange::Missing { values, .. } => {
                let values: Vec<&Field> = values
                    .iter()
                    .filter(|f| self.columns.as_ref().is_none_or(|c| c.contains(&f.name)))
                    .collect();
                if values.is_empty() {
                    return None;
                }
                let names: Vec<String> = values.iter().map(|f| self.ident(&f.name)).collect();
                let literals: Vec<String> = values.iter().map(|f| self.literal(&f.value)).collect();
                Some(format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    self.table,
                    names.join(", "),
                    literals.join(", ")
                ))
            }
            RowChange::Extra { key } => Some(format!(
                "DELETE FROM {} WHERE {}",
                self.table,
                self.condition(key)
            )),
            RowChange::Changed { key, changes, .. } => {
                if changes.is_empty() {
                    return None;
                }
                let set: Vec<String> = changes
                    .iter()
                    .map(|c| format!("{} = {}", self.ident(&c.column), self.literal(&c.after)))
                    .collect();
                Some(format!(
                    "UPDATE {} SET {} WHERE {}",
                    self.table,
                    set.join(", "),
                    self.condition(key)
                ))
            }
        }
    }

    fn mongo(&self, change: &RowChange) -> Option<String> {
        let id = change.key().iter().find(|f| f.name == "_id")?;
        let filter = format!("{{ \"_id\": {} }}", edit::mongo_literal(&id.value, id.kind));
        match change {
            RowChange::Extra { .. } => Some(format!("{}.deleteOne({filter})", self.table)),
            RowChange::Missing { values, .. } | RowChange::Changed { values, .. } => {
                let fields: Vec<String> = values
                    .iter()
                    .filter(|f| !f.value.is_null())
                    .map(|f| {
                        format!(
                            "{}: {}",
                            edit::json_string(&f.name),
                            edit::mongo_literal(&f.value, f.kind)
                        )
                    })
                    .collect();
                let doc = if fields.is_empty() {
                    "{}".to_owned()
                } else {
                    format!("{{ {} }}", fields.join(", "))
                };
                Some(format!(
                    "{}.replaceOne({filter}, {doc}, {{ \"upsert\": true }})",
                    self.table
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deltos_data::ValueKind;
    use deltos_diff::data::ColumnChange;

    fn field(name: &str, kind: ValueKind, value: Value) -> Field {
        Field {
            name: name.into(),
            kind,
            value,
        }
    }

    fn script(
        kind: DriverKind,
        table: &str,
        columns: Option<&[&str]>,
        changes: &[RowChange],
    ) -> String {
        let columns = columns.map(|c| c.iter().map(|s| s.to_string()).collect());
        let mut w = SyncWriter::new(kind, table.into(), columns, Vec::new(), Vec::new());
        for c in changes {
            w.write(c).unwrap();
        }
        let (mut out, later) = w.finish().unwrap();
        out.extend(later);
        String::from_utf8(out).unwrap()
    }

    fn sample() -> Vec<RowChange> {
        let key = |n| vec![field("id", ValueKind::Int, Value::Int(n))];
        vec![
            RowChange::Missing {
                key: key(1),
                values: vec![
                    field("id", ValueKind::Int, Value::Int(1)),
                    field("name", ValueKind::Text, Value::text("O'Brien")),
                    field("gone", ValueKind::Text, Value::text("x")),
                ],
            },
            RowChange::Extra { key: key(2) },
            RowChange::Changed {
                key: key(3),
                changes: vec![ColumnChange {
                    column: "name".into(),
                    before: Value::text("a"),
                    after: Value::Null,
                }],
                values: Vec::new(),
            },
        ]
    }

    #[test]
    fn sql_statements_per_difference() {
        let out = script(
            DriverKind::Postgres,
            "\"public\".\"t\"",
            Some(&["id", "name"]),
            &sample(),
        );
        assert_eq!(
            out,
            "DELETE FROM \"public\".\"t\" WHERE \"id\" = 2;\n\
             INSERT INTO \"public\".\"t\" (\"id\", \"name\") VALUES (1, 'O''Brien');\n\
             UPDATE \"public\".\"t\" SET \"name\" = NULL WHERE \"id\" = 3;\n"
        );
        let out = script(DriverKind::Mysql, "`t`", None, &sample());
        assert!(
            out.contains("INSERT INTO `t` (`id`, `name`, `gone`)"),
            "{out}"
        );
    }

    #[test]
    fn mongo_replaces_and_deletes_by_id() {
        let id = |hex: &str| vec![field("_id", ValueKind::ObjectId, Value::text(hex))];
        let hex = "65a1b2c3d4e5f60718293a4b";
        let changes = vec![
            RowChange::Missing {
                key: id(hex),
                values: vec![
                    field("_id", ValueKind::ObjectId, Value::text(hex)),
                    field("tags", ValueKind::Array, Value::Json("[\"a\"]".into())),
                    field("gone", ValueKind::Text, Value::Null),
                ],
            },
            RowChange::Extra { key: id(hex) },
        ];
        let out = script(
            DriverKind::Mongodb,
            "db.getCollection(\"c\")",
            None,
            &changes,
        );
        assert_eq!(
            out,
            format!(
                "db.getCollection(\"c\").deleteOne({{ \"_id\": ObjectId(\"{hex}\") }});\n\
                 db.getCollection(\"c\").replaceOne({{ \"_id\": ObjectId(\"{hex}\") }}, {{ \"_id\": ObjectId(\"{hex}\"), \"tags\": [\"a\"] }}, {{ \"upsert\": true }});\n"
            )
        );
    }
}
