//! The schema comparison end to end on PostgreSQL, against the server named by
//! `DELTOS_TEST_POSTGRES_URL`: the migration between two schemas of one database is
//! applied, after which the two compare the same. Passes without doing anything when the
//! variable is unset.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use deltos_data::{Connection, ConnectionConfig, ExecuteOptions, TlsMode};
use deltos_diff::schema::{self, CompareOptions};
use deltos_diff::snapshot::{self, SchemaSnapshot};
use futures::StreamExt;

async fn connect() -> Option<Arc<dyn Connection>> {
    let url = std::env::var("DELTOS_TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())?;
    let config = ConnectionConfig {
        url: Some(url),
        tls: TlsMode::Prefer,
        ..Default::default()
    };
    let driver = deltos_drivers::driver(deltos_data::DriverKind::Postgres).expect("driver");
    Some(driver.connect(&config).await.expect("connect"))
}

async fn run(conn: &dyn Connection, sql: &str) {
    let mut stream = conn
        .execute(sql, &ExecuteOptions::default())
        .await
        .unwrap_or_else(|e| panic!("{e}: {sql}"));
    while let Some(batch) = stream.batches.next().await {
        batch.unwrap_or_else(|e| panic!("{e}: {sql}"));
    }
}

async fn capture(conn: &dyn Connection, database: &str, schema: &str) -> SchemaSnapshot {
    snapshot::capture(
        conn,
        schema,
        &[database.to_string(), schema.to_string()],
        &AtomicBool::new(false),
        &|_, _| {},
    )
    .await
    .expect("capture")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_migration_between_schemas_makes_them_match() {
    let Some(conn) = connect().await else {
        return;
    };
    let conn = conn.as_ref();
    // Schemas list as (database, schema); the database is the one connected to.
    let namespaces = conn.namespaces().await.expect("namespaces");
    let database = namespaces
        .iter()
        .find(|n| n.path.len() == 2)
        .or_else(|| namespaces.first())
        .map(|n| n.path[0].clone())
        .expect("a database");
    for schema in ["deltos_diff_dev", "deltos_diff_prod"] {
        run(conn, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
        run(conn, &format!("CREATE SCHEMA {schema}")).await;
    }
    run(
        conn,
        "CREATE TABLE deltos_diff_dev.users (id serial PRIMARY KEY, email text NOT NULL, code text, prefs jsonb);
         CREATE UNIQUE INDEX users_code ON deltos_diff_dev.users (code);
         CREATE INDEX users_prefs ON deltos_diff_dev.users USING gin (prefs jsonb_path_ops) WHERE prefs IS NOT NULL;
         CREATE TABLE deltos_diff_dev.orders (id bigserial PRIMARY KEY, user_code text REFERENCES deltos_diff_dev.users (code), note text DEFAULT 'deltos_diff_dev.example');
         CREATE TABLE deltos_diff_dev.tags (id serial PRIMARY KEY, owner integer REFERENCES deltos_diff_dev.users (id));
         CREATE TABLE deltos_diff_dev.calc (id int PRIMARY KEY, a int, b int GENERATED ALWAYS AS (a * 2) STORED)",
    )
    .await;
    run(
        conn,
        "CREATE TABLE deltos_diff_prod.users (id serial PRIMARY KEY, email text NOT NULL, prefs jsonb);
         CREATE INDEX users_prefs ON deltos_diff_prod.users (prefs);
         CREATE TABLE deltos_diff_prod.a (id int PRIMARY KEY, b_id int);
         CREATE TABLE deltos_diff_prod.b (id int PRIMARY KEY, a_id int REFERENCES deltos_diff_prod.a (id));
         ALTER TABLE deltos_diff_prod.a ADD FOREIGN KEY (b_id) REFERENCES deltos_diff_prod.b (id);
         CREATE VIEW deltos_diff_prod.v AS SELECT * FROM deltos_diff_prod.a",
    )
    .await;

    let source = capture(conn, &database, "deltos_diff_dev").await;
    let target = capture(conn, &database, "deltos_diff_prod").await;
    let diff = schema::compare(&source, &target, CompareOptions { drop_missing: true });
    let script = diff.script("dev", "prod");
    assert!(
        !script.contains("\"deltos_diff_dev\"") && !script.contains("nextval('deltos_diff_dev."),
        "{script}"
    );
    assert!(
        script.contains("'deltos_diff_dev.example'"),
        "plain text stays: {script}"
    );
    conn.apply_schema(
        &[database.clone(), "deltos_diff_prod".into()],
        &diff.statements,
    )
    .await
    .unwrap_or_else(|e| panic!("{e}\n{script}"));

    let after = schema::compare(
        &source,
        &capture(conn, &database, "deltos_diff_prod").await,
        CompareOptions::default(),
    );
    // A table with a generated column is left to the person, with a note; the rest
    // matches.
    let left: Vec<&str> = after.differences().map(|o| o.name.as_str()).collect();
    assert_eq!(left, ["calc"], "{after:#?}\n{script}");
    assert!(!script.contains("\"calc\""), "{script}");
    assert!(
        script.contains("calc: not scripted. It has generated columns"),
        "{script}"
    );
}
