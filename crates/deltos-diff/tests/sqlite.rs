//! Both comparisons end to end on two SQLite files: the migration a schema comparison
//! writes is applied to the target, after which the two compare the same; the data
//! comparison reads both through the driver and finds each kind of difference.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use deltos_data::{
    Connection, ConnectionConfig, DriverKind, ExecuteOptions, ObjectKind, ObjectRef,
};
use deltos_diff::data::{self, BrowseSource, DataDiffOptions, RowChange};
use deltos_diff::schema::{self, CompareOptions};
use deltos_diff::snapshot;
use futures::StreamExt;
use futures::executor::block_on;

fn path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("deltos-diff-{}-{name}.db", std::process::id()))
}

fn open(name: &str, sql: &str) -> Arc<dyn Connection> {
    let path = path(name);
    let _ = std::fs::remove_file(&path);
    let conn = block_on(async {
        let driver = deltos_drivers::driver(DriverKind::Sqlite).unwrap();
        let config = ConnectionConfig {
            database: path.to_string_lossy().into_owned(),
            options: vec![("create".into(), "true".into())],
            ..Default::default()
        };
        driver.connect(&config).await
    })
    .unwrap();
    run(&conn, sql);
    conn
}

fn run(conn: &Arc<dyn Connection>, sql: &str) {
    for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        block_on(async {
            let mut stream = conn.execute(statement, &ExecuteOptions::default()).await?;
            while let Some(batch) = stream.batches.next().await {
                batch?;
            }
            Ok::<_, deltos_data::Error>(())
        })
        .unwrap_or_else(|e| panic!("{e}: {statement}"));
    }
}

fn capture(conn: &Arc<dyn Connection>, label: &str) -> snapshot::SchemaSnapshot {
    block_on(snapshot::capture(
        conn.as_ref(),
        label,
        &["main".to_string()],
        &AtomicBool::new(false),
        &|_, _| {},
    ))
    .unwrap()
}

#[test]
fn a_migration_makes_the_target_match() {
    let dev = open(
        "schema-dev",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL, name TEXT);
         CREATE UNIQUE INDEX users_email ON users (email);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES users (id), total REAL);
         CREATE INDEX orders_user ON orders (user_id);
         CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT CHECK (name <> '') UNIQUE);
         CREATE INDEX tags_named ON tags (name) WHERE name IS NOT NULL",
    );
    // A trigger has semicolons of its own, so it goes in as one statement.
    block_on(dev.apply_schema(
        &["main".to_string()],
        &["CREATE TRIGGER tags_touch AFTER UPDATE ON tags BEGIN SELECT 1; END".to_string()],
    ))
    .unwrap();
    let prod = open(
        "schema-prod",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, legacy TEXT);
         CREATE TABLE audit (id INTEGER PRIMARY KEY)",
    );
    let source = capture(&dev, "dev");
    let target = capture(&prod, "prod");
    let diff = schema::compare(&source, &target, CompareOptions { drop_missing: true });
    assert!(!diff.is_same());
    assert!(!diff.statements.is_empty(), "{diff:#?}");
    block_on(prod.apply_schema(&["main".to_string()], &diff.statements))
        .unwrap_or_else(|e| panic!("{e}\n{}", diff.script("dev", "prod")));
    let script = diff.script("dev", "prod");
    assert!(script.contains("CHECK (name <> '')"), "{script}");
    assert!(script.contains("WHERE name IS NOT NULL"), "{script}");
    assert!(script.contains("CREATE TRIGGER tags_touch"), "{script}");
    let after = schema::compare(&source, &capture(&prod, "prod"), CompareOptions::default());
    assert!(
        after.is_same(),
        "{after:#?}\n{}",
        diff.script("dev", "prod")
    );

    // A snapshot saved to a file compares the same as the live schema.
    let saved = snapshot::SchemaSnapshot::from_json(&source.to_json().unwrap()).unwrap();
    assert!(schema::compare(&saved, &source, CompareOptions::default()).is_same());
}

#[test]
fn data_differences_are_found_through_the_driver() {
    let table = "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, n REAL, b BLOB);";
    let a = open(
        "data-a",
        &format!(
            "{table}
             INSERT INTO t VALUES (1, 'one', 1.5, X'00ff');
             INSERT INTO t VALUES (2, 'two', 2, NULL);
             INSERT INTO t VALUES (4, 'four', 4, NULL)"
        ),
    );
    let b = open(
        "data-b",
        &format!(
            "{table}
             INSERT INTO t VALUES (1, 'one', 1.5, X'00ff');
             INSERT INTO t VALUES (2, 'TWO', 2, NULL);
             INSERT INTO t VALUES (3, 'three', 3, NULL)"
        ),
    );
    // Many rows on both sides, so the walk crosses pages.
    let many: String = (10..2500)
        .map(|n| format!("INSERT INTO t VALUES ({n}, 'r{n}', {n}, NULL);"))
        .collect();
    run(&a, &many);
    run(&b, &many);
    let object = ObjectRef {
        namespace: vec!["main".into()],
        name: "t".into(),
        kind: ObjectKind::Table,
    };
    let key = vec!["id".to_string()];
    let mut source = BrowseSource::new(a, object.clone(), &key, None, 100);
    let mut target = BrowseSource::new(b, object, &key, None, 333);
    let mut changes = Vec::new();
    let summary = block_on(data::compare(
        &mut source,
        &mut target,
        &DataDiffOptions {
            key,
            ignore: Vec::new(),
            documents: false,
        },
        &mut |c| {
            changes.push(c);
            Ok(())
        },
        &mut |_| true,
    ))
    .unwrap();
    assert_eq!(
        (
            summary.same,
            summary.changed,
            summary.missing,
            summary.extra
        ),
        (2491, 1, 1, 1),
        "{changes:#?}"
    );
    assert!(
        matches!(&changes[0], RowChange::Changed { changes, .. } if changes[0].column == "name")
    );
    assert!(matches!(changes[1], RowChange::Extra { .. }));
    assert!(matches!(changes[2], RowChange::Missing { .. }));
}
