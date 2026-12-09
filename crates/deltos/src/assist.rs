//! The schema a plain-language question is answered from, read from the live connection
//! each time: the objects whose names fit the question, described, and the tables their
//! foreign keys lead to. Only names, types, keys, indexes and comments are taken, and for
//! document collections the field shapes from a sample; no row is read into the prompt.

use std::collections::HashSet;
use std::sync::Arc;

use deltos_assist::{Dialect, Field, ForeignKey, Table};
use deltos_data::{Connection, DriverKind, NamespaceKind, ObjectKind, ObjectRef};
use futures::StreamExt;

/// Most namespaces listed for one question.
const MAX_NAMESPACES: usize = 32;
/// Most objects considered for one question.
const MAX_OBJECTS: usize = 5_000;
/// Tables reached by foreign keys added past the ones the question picked.
const MAX_NEIGHBORS: usize = 10;
/// Documents sampled per collection for its field shapes.
const SAMPLE: u32 = 200;
/// Describes run at once.
const PARALLEL: usize = 6;

/// The language the query is written in.
pub fn dialect(kind: DriverKind, version: &str) -> Dialect {
    let (name, documents) = match kind {
        DriverKind::Postgres => ("PostgreSQL", false),
        DriverKind::Mysql => ("MySQL or MariaDB", false),
        DriverKind::Sqlite => ("SQLite", false),
        DriverKind::Mongodb => ("MongoDB", true),
        other => (other.label(), false),
    };
    Dialect {
        name: name.to_owned(),
        version: (!version.trim().is_empty()).then(|| version.trim().to_owned()),
        documents,
    }
}

/// How queries write `object`. SQL: unqualified in PostgreSQL's `public` schema and
/// when the connection has one namespace, else `namespace.name`. MongoDB: `db.name`, or
/// `db.getSiblingDB("other").name` when there are several databases.
fn written(kind: DriverKind, object: &ObjectRef, qualify: bool) -> String {
    let last = object.namespace.last().map(String::as_str);
    if kind == DriverKind::Mongodb {
        return match last {
            Some(db) if qualify => format!(
                "db.getSiblingDB({}).getCollection({})",
                json_string(db),
                json_string(&object.name)
            ),
            _ => format!("db.getCollection({})", json_string(&object.name)),
        };
    }
    match last {
        None => object.name.clone(),
        Some("public") if kind == DriverKind::Postgres => object.name.clone(),
        Some(_) if !qualify => object.name.clone(),
        Some(ns) => format!("{ns}.{}", object.name),
    }
}

fn json_string(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

/// Namespaces that belong to the server rather than the person's data.
fn is_system(kind: DriverKind, name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    match kind {
        DriverKind::Postgres => n == "information_schema" || n.starts_with("pg_"),
        DriverKind::Mysql => matches!(
            n.as_str(),
            "mysql" | "information_schema" | "performance_schema" | "sys"
        ),
        DriverKind::Mongodb => matches!(n.as_str(), "admin" | "config" | "local"),
        _ => false,
    }
}

/// Longest the schema may take to read before the question is given up.
const READ_SCHEMA: std::time::Duration = std::time::Duration::from_secs(60);
/// Most fields described per collection.
const MAX_FIELDS: usize = 300;
/// A document with more fields than this, most of them rare, is keyed by data (ids,
/// emails, dates): its keys are not sent, only that it has such keys.
const DYNAMIC_KEYS: usize = 20;

fn kind_word(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::View => "view",
        ObjectKind::MaterializedView => "materialized view",
        ObjectKind::Collection => "collection",
        _ => "table",
    }
}

/// The described tables for `question`, and the names of the others.
pub async fn gather(
    conn: Arc<dyn Connection>,
    kind: DriverKind,
    question: String,
    max_tables: usize,
) -> Result<(Vec<Table>, Vec<String>), String> {
    tokio::time::timeout(
        READ_SCHEMA,
        gather_unbounded(conn, kind, question, max_tables),
    )
    .await
    .unwrap_or_else(|_| Err("Reading the schema took longer than a minute.".into()))
}

async fn gather_unbounded(
    conn: Arc<dyn Connection>,
    kind: DriverKind,
    question: String,
    max_tables: usize,
) -> Result<(Vec<Table>, Vec<String>), String> {
    let namespaces = conn.namespaces().await.map_err(|e| e.to_string())?;
    // Where schemas are listed, objects live in them; elsewhere in databases.
    let has_schemas = namespaces.iter().any(|n| n.kind == NamespaceKind::Schema);
    let wanted = if has_schemas {
        NamespaceKind::Schema
    } else {
        NamespaceKind::Database
    };
    let paths: Vec<Vec<String>> = namespaces
        .into_iter()
        .filter(|n| n.kind == wanted)
        .filter(|n| !n.path.last().is_some_and(|l| is_system(kind, l)))
        .map(|n| n.path)
        .take(MAX_NAMESPACES)
        .collect();
    let paths = if paths.is_empty() {
        vec![Vec::new()]
    } else {
        paths
    };
    let qualify = paths.len() > 1;
    let mut objects = Vec::new();
    for path in &paths {
        let Ok(list) = conn.objects(path).await else {
            continue;
        };
        objects.extend(list.into_iter().filter(|e| {
            matches!(
                e.object.kind,
                ObjectKind::Table
                    | ObjectKind::View
                    | ObjectKind::MaterializedView
                    | ObjectKind::Collection
            )
        }));
        if objects.len() >= MAX_OBJECTS {
            objects.truncate(MAX_OBJECTS);
            break;
        }
    }
    let named: Vec<(String, Option<String>)> = objects
        .iter()
        .map(|e| (written(kind, &e.object, qualify), e.comment.clone()))
        .collect();
    let picked = deltos_assist::rank(&question, &named, max_tables.max(1));
    let picked_set: HashSet<usize> = picked.iter().copied().collect();
    let refs: Vec<(ObjectRef, Option<u64>, Option<String>)> = picked
        .iter()
        .map(|&i| {
            let e = &objects[i];
            (e.object.clone(), e.estimated_rows, e.comment.clone())
        })
        .collect();
    let mut tables = describe_all(&conn, kind, refs, qualify).await;
    // The tables linked to the picked ones by foreign keys, so joins have both ends.
    let have: HashSet<String> = tables.iter().map(|t| t.0.name.clone()).collect();
    let mut neighbors: Vec<(ObjectRef, Option<u64>, Option<String>)> = Vec::new();
    for (_, targets) in &tables {
        for target in targets {
            let name = written(kind, target, qualify);
            if !have.contains(&name)
                && !neighbors.iter().any(|n| n.0 == *target)
                && neighbors.len() < MAX_NEIGHBORS
            {
                neighbors.push((target.clone(), None, None));
            }
        }
    }
    tables.extend(describe_all(&conn, kind, neighbors, qualify).await);
    if tables.is_empty() && !picked.is_empty() {
        return Err("The schema could not be read from this connection.".into());
    }
    let described: HashSet<String> = tables.iter().map(|t| t.0.name.clone()).collect();
    let others: Vec<String> = named
        .into_iter()
        .enumerate()
        .filter(|(i, (n, _))| !picked_set.contains(i) && !described.contains(n))
        .map(|(_, (n, _))| n)
        .collect();
    Ok((tables.into_iter().map(|t| t.0).collect(), others))
}

/// Each object described, with the objects its foreign keys link it to, either way. Objects that fail
/// to describe are left out.
async fn describe_all(
    conn: &Arc<dyn Connection>,
    kind: DriverKind,
    refs: Vec<(ObjectRef, Option<u64>, Option<String>)>,
    qualify: bool,
) -> Vec<(Table, Vec<ObjectRef>)> {
    let jobs = refs.into_iter().map(|(object, rows, comment)| {
        let conn = conn.clone();
        async move { describe(conn, kind, object, rows, comment, qualify).await }
    });
    futures::stream::iter(jobs)
        .buffered(PARALLEL)
        .filter_map(|t| async move { t })
        .collect()
        .await
}

async fn describe(
    conn: Arc<dyn Connection>,
    kind: DriverKind,
    object: ObjectRef,
    rows: Option<u64>,
    comment: Option<String>,
    qualify: bool,
) -> Option<(Table, Vec<ObjectRef>)> {
    let mut table = Table {
        name: written(kind, &object, qualify),
        kind: kind_word(object.kind),
        comment,
        estimated_rows: rows,
        ..Table::default()
    };
    if object.kind == ObjectKind::Collection {
        let schema = conn.schema(&object, SAMPLE).await.ok()?;
        table.estimated_rows = table.estimated_rows.or(schema.total);
        document_fields(&schema.fields, "", &mut table.fields);
        return Some((table, Vec::new()));
    }
    let info = conn.describe(&object).await.ok()?;
    table.estimated_rows = table.estimated_rows.or(info.estimated_rows);
    table.comment = table.comment.or(info.comment.clone());
    table.fields = info
        .columns
        .iter()
        .map(|c| Field {
            name: c.name.clone(),
            type_name: c.type_name.clone(),
            primary_key: c.primary_key.is_some(),
            nullable: c.nullable,
            share: None,
            comment: c.comment.clone(),
        })
        .collect();
    table.foreign_keys = info
        .foreign_keys
        .iter()
        .map(|fk| ForeignKey {
            columns: fk.columns.clone(),
            target: written(kind, &fk.target, qualify),
            target_columns: fk.target_columns.clone(),
        })
        .collect();
    table.indexes = info
        .indexes
        .iter()
        .filter(|ix| !ix.primary)
        .take(20)
        .map(|ix| {
            format!(
                "{}{} ({})",
                if ix.unique { "UNIQUE " } else { "" },
                ix.name,
                ix.columns.join(", ")
            )
        })
        .collect();
    // Both ends of every key: the tables this one points at, then those pointing here.
    let targets = info
        .foreign_keys
        .iter()
        .chain(&info.referenced_by)
        .map(|fk| fk.target.clone())
        .collect();
    Some((table, targets))
}

/// Whether `fields` look like keys made from data rather than a fixed shape: many of
/// them, most present in few documents.
fn keyed_by_data(fields: &[deltos_data::SchemaField]) -> bool {
    fields.len() > DYNAMIC_KEYS
        && fields.iter().filter(|f| f.share() < 0.2).count() * 2 > fields.len()
}

/// The sampled fields under `fields`, flattened to paths, at most [`MAX_FIELDS`]. A
/// document keyed by data is written `parent.<key>` with no key named, so values used
/// as keys never reach the prompt.
fn document_fields(fields: &[deltos_data::SchemaField], parent: &str, out: &mut Vec<Field>) {
    if keyed_by_data(fields) {
        let mut types: Vec<&str> = Vec::new();
        for f in fields {
            for t in &f.types {
                if !types.contains(&t.name.as_str()) && types.len() < 3 {
                    types.push(&t.name);
                }
            }
        }
        if out.len() < MAX_FIELDS {
            out.push(Field {
                name: if parent.is_empty() {
                    "<key>".into()
                } else {
                    format!("{parent}.<key>")
                },
                type_name: format!("{} (keys vary by document)", types.join("|")),
                ..Field::default()
            });
        }
        return;
    }
    for f in fields {
        if out.len() >= MAX_FIELDS {
            return;
        }
        let types: Vec<&str> = f.types.iter().map(|t| t.name.as_str()).take(3).collect();
        out.push(Field {
            name: f.path.clone(),
            type_name: types.join("|"),
            primary_key: f.key,
            share: Some(f.share()),
            ..Field::default()
        });
        document_fields(&f.fields, &f.path, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_demo_schema_for_a_question() {
        let conn: Arc<dyn Connection> = Arc::new(crate::demo::DemoConnection::new());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tables, others) = rt
            .block_on(gather(
                conn,
                DriverKind::Postgres,
                "countries of users who signed up this year".into(),
                5,
            ))
            .unwrap();
        let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names[0], "users", "{names:?}");
        // orders points at users: described too, for the join.
        assert!(names.contains(&"orders"), "{names:?}");
        assert!(tables.iter().all(|t| !t.fields.is_empty()));
        assert!(!others.is_empty());
        assert!(others.iter().all(|o| !names.contains(&o.as_str())));
    }

    #[test]
    fn data_keys_are_not_sent() {
        use deltos_data::{SchemaField, SchemaType, ValueKind};
        let leaf = |name: &str, share: u64| SchemaField {
            name: name.into(),
            path: format!("by_email.{name}"),
            types: vec![SchemaType {
                name: "int".into(),
                kind: ValueKind::Int,
                count: share,
            }],
            present: share,
            of: 100,
            ..SchemaField::default()
        };
        let emails: Vec<SchemaField> = (0..40)
            .map(|i| leaf(&format!("p{i}@mail.test"), 1))
            .collect();
        let top = vec![SchemaField {
            name: "by_email".into(),
            path: "by_email".into(),
            present: 100,
            of: 100,
            fields: emails,
            ..SchemaField::default()
        }];
        let mut out = Vec::new();
        document_fields(&top, "", &mut out);
        let names: Vec<&str> = out.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["by_email", "by_email.<key>"]);
        assert!(out.iter().all(|f| !f.type_name.contains('@')));
    }

    #[test]
    fn writes_names_as_queries_do() {
        let o = |ns: &[&str], name: &str| ObjectRef {
            namespace: ns.iter().map(|s| (*s).to_owned()).collect(),
            name: name.into(),
            kind: ObjectKind::Table,
        };
        assert_eq!(
            written(DriverKind::Postgres, &o(&["db", "public"], "t"), true),
            "t"
        );
        assert_eq!(
            written(DriverKind::Postgres, &o(&["db", "s"], "t"), true),
            "s.t"
        );
        assert_eq!(
            written(DriverKind::Mysql, &o(&["public"], "t"), true),
            "public.t"
        );
        assert_eq!(written(DriverKind::Mysql, &o(&["shop"], "t"), false), "t");
        assert_eq!(
            written(DriverKind::Mongodb, &o(&["shop"], "users"), true),
            r#"db.getSiblingDB("shop").getCollection("users")"#
        );
        assert_eq!(
            written(DriverKind::Mongodb, &o(&["shop"], "users"), false),
            r#"db.getCollection("users")"#
        );
        assert!(is_system(DriverKind::Postgres, "pg_catalog"));
        assert!(is_system(DriverKind::Mysql, "performance_schema"));
        assert!(is_system(DriverKind::Mongodb, "admin"));
        assert!(!is_system(DriverKind::Sqlite, "main"));
    }

    #[test]
    fn names_the_dialect() {
        let d = dialect(DriverKind::Postgres, " 16.4 ");
        assert_eq!(d.name, "PostgreSQL");
        assert_eq!(d.version.as_deref(), Some("16.4"));
        assert!(dialect(DriverKind::Mongodb, "").documents);
        assert_eq!(dialect(DriverKind::Mysql, "").version, None);
    }
}
