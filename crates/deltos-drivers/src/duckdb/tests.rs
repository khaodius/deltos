use std::path::PathBuf;

use deltos_data::{Filter, FilterOp, Sort, SortDirection};
use futures::StreamExt;

use super::*;

/// A path in the temp directory, removed with everything next to it when the test ends.
struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("deltos-duckdb-{}-{name}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(path: &str) -> ConnectionConfig {
    ConnectionConfig {
        database: path.to_string(),
        options: vec![("create".into(), "true".into())],
        ..Default::default()
    }
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    futures::executor::block_on(f)
}

fn open(path: &str) -> DuckdbConnection {
    block(DuckdbConnection::open(&config(path))).expect("open")
}

fn run(conn: &DuckdbConnection, sql: &str) -> (Vec<Column>, Vec<Row>, Option<u64>) {
    block(async {
        let mut stream = conn
            .execute(sql, &ExecuteOptions::default())
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        let mut rows = Vec::new();
        while let Some(batch) = stream.batches.next().await {
            rows.extend(batch.expect("batch").rows);
        }
        (stream.columns.to_vec(), rows, stream.affected)
    })
}

fn object(name: &str, kind: ObjectKind) -> ObjectRef {
    ObjectRef {
        namespace: vec!["memory".into(), "main".into()],
        name: name.into(),
        kind,
    }
}

#[test]
fn streams_large_results_in_batches() {
    let conn = open(":memory:");
    block(async {
        let options = ExecuteOptions {
            batch_size: 1000,
            namespace: None,
        };
        let mut stream = conn
            .execute("SELECT range AS n FROM range(1000000)", &options)
            .await
            .expect("execute");
        assert_eq!(stream.columns[0].kind, ValueKind::Int);
        let mut total = 0usize;
        let mut batches = 0usize;
        while let Some(batch) = stream.batches.next().await {
            let batch = batch.expect("batch");
            assert!(batch.rows.len() <= 1000);
            total += batch.rows.len();
            batches += 1;
            if batches == 3 {
                break;
            }
        }
        assert_eq!(total, 3000);
    });
    // The connection keeps working after a result is dropped half read.
    let (_, rows, _) = run(&conn, "SELECT 42");
    assert_eq!(rows[0][0], Value::Int(42));
}

#[test]
fn reports_changes_and_types() {
    let conn = open(":memory:");
    let (columns, _, affected) = run(&conn, "CREATE TABLE t (id INTEGER PRIMARY KEY, v VARCHAR)");
    assert_eq!((columns.len(), affected), (0, None));
    let (columns, _, _) = run(&conn, "SET threads = 2");
    assert!(columns.is_empty());
    let (columns, _, affected) = run(&conn, "CREATE TABLE t2 AS SELECT * FROM range(5)");
    assert_eq!((columns.len(), affected), (0, Some(5)));
    let (columns, rows, _) = run(&conn, "SELECT 3 AS \"Count\"");
    assert_eq!((columns.len(), rows.len()), (1, 1));
    let (_, _, affected) = run(&conn, "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, NULL)");
    assert_eq!(affected, Some(3));
    let (columns, rows, _) = run(
        &conn,
        "SELECT 1.5::DECIMAL(10,2) AS d, DATE '2024-02-29' AS day, [1, 2] AS l, \
         {'a': 1, 'b': 'x'} AS s, MAP {'k': 1} AS m, 'x'::BLOB AS b, \
         TIMESTAMP '2024-01-02 03:04:05' AS ts, 18446744073709551615::UBIGINT AS u",
    );
    let kinds: Vec<ValueKind> = columns.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        [
            ValueKind::Decimal,
            ValueKind::Date,
            ValueKind::Array,
            ValueKind::Json,
            ValueKind::Json,
            ValueKind::Bytes,
            ValueKind::DateTime,
            ValueKind::Decimal
        ]
    );
    let row = &rows[0];
    assert_eq!(row[0], Value::text("1.50"));
    assert_eq!(row[1], Value::text("2024-02-29"));
    assert_eq!(row[2], Value::Json("[1,2]".into()));
    assert_eq!(row[3], Value::Json("{\"a\":1,\"b\":\"x\"}".into()));
    assert_eq!(row[4], Value::Json("{\"k\":1}".into()));
    assert_eq!(row[5], Value::Bytes(b"x".to_vec().into()));
    assert_eq!(row[6], Value::text("2024-01-02 03:04:05"));
    assert_eq!(row[7], Value::text("18446744073709551615"));

    let (_, rows, _) = run(
        &conn,
        "SELECT TIMESTAMPTZ '2024-01-02 03:04:05+00' AS tz, 'infinity'::TIMESTAMP AS inf, \
         '-infinity'::DATE AS ninf, union_value(n := 5) AS u",
    );
    assert_eq!(rows[0][0], Value::text("2024-01-02 03:04:05+00"));
    assert_eq!(rows[0][1], Value::text("infinity"));
    assert_eq!(rows[0][2], Value::text("-infinity"));
    assert_ne!(rows[0][3], Value::Json("null".into()));
    assert_ne!(rows[0][3], Value::Null);
}

#[test]
fn keeps_the_transaction_of_the_query_session() {
    let conn = open(":memory:");
    run(&conn, "CREATE TABLE t (id INTEGER)");
    run(&conn, "BEGIN TRANSACTION");
    run(&conn, "INSERT INTO t VALUES (1)");
    let (_, rows, _) = run(&conn, "SELECT count(*) FROM t");
    assert_eq!(rows[0][0], Value::Int(1));
    run(&conn, "ROLLBACK");
    let (_, rows, _) = run(&conn, "SELECT count(*) FROM t");
    assert_eq!(rows[0][0], Value::Int(0));
    // Temporary tables live in the query session.
    run(&conn, "CREATE TEMP TABLE scratch AS SELECT 7 AS x");
    let (_, rows, _) = run(&conn, "SELECT x FROM scratch");
    assert_eq!(rows[0][0], Value::Int(7));
}

#[test]
fn opens_a_second_result_while_one_is_open() {
    let conn = open(":memory:");
    block(async {
        let options = ExecuteOptions {
            batch_size: 10,
            namespace: None,
        };
        let mut first = conn
            .execute("SELECT * FROM range(100)", &options)
            .await
            .expect("first");
        let one = first.batches.next().await.expect("some").expect("batch");
        assert_eq!(one.rows.len(), 10);
        let mut second = conn
            .execute("SELECT * FROM range(25)", &options)
            .await
            .expect("second");
        let mut n = 0;
        while let Some(batch) = second.batches.next().await {
            n += batch.expect("batch").rows.len();
        }
        assert_eq!(n, 25);
        let mut rest = 10;
        while let Some(batch) = first.batches.next().await {
            rest += batch.expect("batch").rows.len();
        }
        assert_eq!(rest, 100);
    });
}

#[test]
fn a_statement_in_a_transaction_closes_the_open_result() {
    let conn = open(":memory:");
    run(&conn, "BEGIN");
    block(async {
        let options = ExecuteOptions {
            batch_size: 10,
            namespace: None,
        };
        let mut first = conn
            .execute("SELECT * FROM range(100)", &options)
            .await
            .expect("first");
        first.batches.next().await.expect("some").expect("batch");
        let mut second = conn.execute("SELECT 1", &options).await.expect("second");
        while second.batches.next().await.is_some() {}
        let after = first.batches.next().await.expect("an error");
        assert!(after.is_err(), "{after:?}");
    });
    run(&conn, "COMMIT");
}

#[test]
fn opens_data_files_as_views() {
    let temp = Temp::new("files");
    let csv = temp.file("people.csv");
    std::fs::write(&csv, "id,name,age\n1,Ann,31\n2,Bob,\n3,Cy,25\n").expect("csv");
    let conn = open(&csv);
    assert!(!conn.capabilities().edit_rows);
    let entries = block(conn.objects(&["memory".into(), "main".into()])).expect("objects");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].object.name, "people");
    assert_eq!(entries[0].object.kind, ObjectKind::View);
    let people = object("people", ObjectKind::View);
    let request = BrowseRequest {
        limit: 10,
        sort: vec![Sort {
            column: "age".into(),
            direction: SortDirection::Descending,
        }],
        ..Default::default()
    };
    let page = block(conn.browse(&people, &request)).expect("browse");
    let names: Vec<String> = page.rows.iter().map(|r| r[1].to_string()).collect();
    assert_eq!(names, ["Bob", "Ann", "Cy"]);
    assert!(!page.more);

    // Parquet written by DuckDB itself, then a folder of both.
    let parquet = temp.file("orders.parquet");
    run(
        &conn,
        &format!(
            "COPY (SELECT range AS id, range % 3 AS k FROM range(10)) TO '{parquet}' (FORMAT parquet)"
        ),
    );
    drop(conn);
    let folder = open(&temp.0.to_string_lossy());
    let names: Vec<String> = block(folder.objects(&["memory".into(), "main".into()]))
        .expect("objects")
        .into_iter()
        .map(|e| e.object.name)
        .collect();
    assert_eq!(names, ["orders", "people"]);
    let (_, rows, _) = run(
        &folder,
        "SELECT count(*) FROM orders o JOIN people p ON o.id = p.id",
    );
    assert_eq!(rows[0][0], Value::Int(3));
}

#[test]
fn refuses_missing_files() {
    let missing = ConnectionConfig {
        database: "/no/such/place/data.duckdb".into(),
        ..Default::default()
    };
    assert!(block(DuckdbConnection::open(&missing)).is_err());
    let csv = ConnectionConfig {
        database: "/no/such/place/data.csv".into(),
        ..Default::default()
    };
    assert!(block(DuckdbConnection::open(&csv)).is_err());
}

/// Pages through `t` by seeking and checks the result against one sorted read.
fn pages_match(conn: &DuckdbConnection, object: &ObjectRef, sort: Vec<Sort>, filters: Vec<Filter>) {
    let mut order = String::new();
    for s in &sort {
        order.push_str(&format!(
            "{} {}, ",
            s.column,
            match s.direction {
                SortDirection::Ascending => "ASC NULLS LAST",
                SortDirection::Descending => "DESC NULLS FIRST",
            }
        ));
    }
    let filter = if filters.is_empty() {
        ""
    } else {
        " WHERE a > 50"
    };
    let (_, expected, _) = run(conn, &format!("SELECT * FROM t{filter} ORDER BY {order}id"));
    let mut got: Vec<Row> = Vec::new();
    let mut request = BrowseRequest {
        limit: 997,
        sort,
        filters,
        ..Default::default()
    };
    loop {
        let page = block(conn.browse(object, &request)).expect("browse");
        got.extend(page.rows);
        if !page.more {
            break;
        }
        request.offset = got.len() as u64;
        request.seek_after = page.last_key;
        assert!(request.seek_after.is_some());
    }
    assert_eq!(got.len(), expected.len());
    assert!(got == expected, "pages differ from the sorted read");
}

#[test]
fn browses_by_key_through_nulls_and_ties() {
    let temp = Temp::new("browse");
    let conn = open(&temp.file("app.duckdb"));
    run(
        &conn,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b VARCHAR); \
         INSERT INTO t SELECT range::INTEGER AS id, \
           CASE WHEN range % 7 = 0 THEN NULL ELSE (range * 31) % 100 END AS a, \
           CASE WHEN range % 11 = 0 THEN NULL ELSE 's' || ((range * 17) % 37) END AS b \
         FROM range(20000)",
    );
    let t = ObjectRef {
        namespace: vec!["app".into(), "main".into()],
        name: "t".into(),
        kind: ObjectKind::Table,
    };
    let info = block(conn.describe(&t)).expect("describe");
    assert_eq!(info.primary_key().len(), 1);
    for (column, direction) in [
        ("a", SortDirection::Ascending),
        ("a", SortDirection::Descending),
        ("b", SortDirection::Descending),
    ] {
        pages_match(
            &conn,
            &t,
            vec![Sort {
                column: column.into(),
                direction,
            }],
            Vec::new(),
        );
    }
    pages_match(
        &conn,
        &t,
        Vec::new(),
        vec![Filter::new("a", FilterOp::Gt, Value::Int(50))],
    );
    let count = block(conn.count(&t, &BrowseRequest::default(), true)).expect("count");
    assert_eq!(count, 20000);
}

#[test]
fn browses_tables_without_a_key_by_rowid_and_edits_keyed_ones() {
    let conn = open(":memory:");
    run(
        &conn,
        "CREATE TABLE loose AS SELECT range AS n FROM range(2500)",
    );
    let loose = object("loose", ObjectKind::Table);
    let mut request = BrowseRequest {
        limit: 1000,
        ..Default::default()
    };
    let mut seen = 0;
    loop {
        let page = block(conn.browse(&loose, &request)).expect("browse");
        assert_eq!(page.columns.len(), 1);
        assert!(page.rows.iter().all(|r| r.len() == 1));
        seen += page.rows.len();
        if !page.more {
            break;
        }
        request.offset = seen as u64;
        request.seek_after = page.last_key;
    }
    assert_eq!(seen, 2500);

    run(
        &conn,
        "CREATE TABLE k (id INTEGER PRIMARY KEY, day DATE, v VARCHAR)",
    );
    run(&conn, "INSERT INTO k VALUES (1, DATE '2024-01-01', 'a')");
    let k = object("k", ObjectKind::Table);
    let edits = [
        RowEdit::Update {
            key: vec![("id".into(), Value::Int(1))],
            changes: vec![
                ("v".into(), Value::text("b")),
                ("day".into(), Value::text("2025-05-06")),
            ],
        },
        RowEdit::Insert {
            values: vec![("id".into(), Value::Int(2)), ("v".into(), Value::text("c"))],
        },
    ];
    assert_eq!(block(conn.apply_edits(&k, &edits)).expect("edits"), 2);
    let (_, rows, _) = run(&conn, "SELECT day::VARCHAR, v FROM k ORDER BY id");
    assert_eq!(rows[0][0], Value::text("2025-05-06"));
    assert_eq!(rows[1][1], Value::text("c"));
    // A key that matches nothing rolls everything back.
    let bad = [
        RowEdit::Delete {
            key: vec![("id".into(), Value::Int(1))],
        },
        RowEdit::Delete {
            key: vec![("id".into(), Value::Int(99))],
        },
    ];
    assert!(block(conn.apply_edits(&k, &bad)).is_err());
    let (_, rows, _) = run(&conn, "SELECT count(*) FROM k");
    assert_eq!(rows[0][0], Value::Int(2));
}

#[test]
fn seeks_over_keys_of_dates_and_decimals() {
    let conn = open(":memory:");
    run(
        &conn,
        "CREATE TABLE d (day DATE, n DECIMAL(10,2), id INTEGER, PRIMARY KEY (day, n, id)); \
         INSERT INTO d SELECT DATE '2024-01-01' + (range % 40)::INTEGER, (range % 7) / 4, range \
         FROM range(3000)",
    );
    let d = object("d", ObjectKind::Table);
    let mut request = BrowseRequest {
        limit: 250,
        ..Default::default()
    };
    let mut seen = 0;
    loop {
        let page = block(conn.browse(&d, &request)).expect("browse");
        seen += page.rows.len();
        if !page.more {
            break;
        }
        request.offset = seen as u64;
        request.seek_after = page.last_key;
    }
    assert_eq!(seen, 3000);
}

#[test]
fn describes_keys_and_lists_schemas() {
    let conn = open(":memory:");
    run(
        &conn,
        "CREATE SCHEMA shop; \
         CREATE TABLE shop.customers (id INTEGER PRIMARY KEY, email VARCHAR UNIQUE); \
         CREATE TABLE shop.orders (id INTEGER PRIMARY KEY, customer INTEGER REFERENCES shop.customers(id)); \
         CREATE INDEX orders_customer ON shop.orders(customer)",
    );
    let namespaces = block(conn.namespaces()).expect("namespaces");
    let paths: Vec<Vec<String>> = namespaces.into_iter().map(|n| n.path).collect();
    assert_eq!(
        paths,
        [
            vec!["memory".to_string(), "main".to_string()],
            vec!["memory".to_string(), "shop".to_string()]
        ]
    );
    let orders = ObjectRef {
        namespace: vec!["memory".into(), "shop".into()],
        name: "orders".into(),
        kind: ObjectKind::Table,
    };
    let info = block(conn.describe(&orders)).expect("describe");
    assert_eq!(info.foreign_keys.len(), 1);
    assert_eq!(info.foreign_keys[0].target.name, "customers");
    assert_eq!(info.foreign_keys[0].target_columns, ["id"]);
    assert!(info.indexes.iter().any(|i| i.name == "orders_customer"));
    assert!(
        info.definition
            .as_deref()
            .is_some_and(|d| d.contains("CREATE INDEX"))
    );
    let customers = ObjectRef {
        name: "customers".into(),
        ..orders
    };
    let info = block(conn.describe(&customers)).expect("describe");
    assert_eq!(info.referenced_by.len(), 1);
    assert_eq!(info.referenced_by[0].target.name, "orders");
    assert!(info.indexes.iter().any(|i| i.unique && !i.primary));

    // A schema change runs in its namespace and leaves the catalog session where it was.
    let shop = ["memory".to_string(), "shop".to_string()];
    block(conn.apply_schema(&shop, &["CREATE TABLE items (id INTEGER)".to_string()]))
        .expect("apply schema");
    let objects = block(conn.objects(&shop)).expect("objects");
    assert!(objects.iter().any(|o| o.object.name == "items"));
    let main = ["memory".to_string(), "main".to_string()];
    block(conn.apply_schema(&[], &["CREATE TABLE notes (id INTEGER)".to_string()]))
        .expect("apply schema");
    let objects = block(conn.objects(&main)).expect("objects");
    assert!(objects.iter().any(|o| o.object.name == "notes"));
}

#[test]
fn cancels_a_running_statement() {
    let conn = open(":memory:");
    let cancel = conn.cancel_handle().expect("cancel");
    let started = std::time::Instant::now();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        block(cancel.cancel()).expect("cancel");
    });
    let result = block(async {
        let mut stream = conn
            .execute(
                "SELECT count(*) FROM range(10000000000) a, range(1000) b",
                &ExecuteOptions::default(),
            )
            .await?;
        while let Some(batch) = stream.batches.next().await {
            batch?;
        }
        Ok::<_, Error>(())
    });
    canceller.join().expect("join");
    assert!(result.is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
    let (_, rows, _) = run(&conn, "SELECT 1");
    assert_eq!(rows[0][0], Value::Int(1));
}

#[test]
fn reads_urls() {
    assert_eq!(url_path("duckdb:///data/app.duckdb"), "/data/app.duckdb");
    assert_eq!(url_path("DuckDB::memory:"), ":memory:");
    assert_eq!(url_path("/plain/path.duckdb"), "/plain/path.duckdb");
    assert_eq!(kind_for_type("INTEGER[]"), ValueKind::Array);
    assert_eq!(kind_for_type("DECIMAL(18,3)"), ValueKind::Decimal);
    assert_eq!(
        kind_for_type("TIMESTAMP WITH TIME ZONE"),
        ValueKind::DateTime
    );
    assert_eq!(kind_for_type("STRUCT(a INTEGER)"), ValueKind::Json);
}

/// Names for `deltos()` in the tests: "shop" is a SQLite file, "local" a DuckDB one.
struct TestResolver {
    shop: String,
    local: String,
}

impl crate::federation::Resolve for TestResolver {
    fn find(&self, name: &str) -> std::result::Result<crate::federation::Found, String> {
        let kind = match name {
            "shop" => DriverKind::Sqlite,
            "local" => DriverKind::Duckdb,
            other => return Err(format!("there is no saved connection named {other}")),
        };
        Ok(crate::federation::Found {
            key: name.to_string(),
            kind,
        })
    }

    fn open(
        &self,
        key: &str,
    ) -> futures::future::BoxFuture<'static, std::result::Result<crate::federation::Remote, String>>
    {
        let (kind, path) = match key {
            "shop" => (DriverKind::Sqlite, self.shop.clone()),
            _ => (DriverKind::Duckdb, self.local.clone()),
        };
        Box::pin(async move {
            let driver = crate::driver(kind).ok_or("no driver")?;
            let conn = driver
                .connect(&config(&path))
                .await
                .map_err(|e| e.to_string())?;
            Ok(crate::federation::Remote {
                conn,
                keep_alive: None,
            })
        })
    }
}

#[test]
fn reads_other_connections_with_deltos() {
    let temp = Temp::new("federation");
    let shop = temp.file("shop.sqlite");
    let local = temp.file("local.duckdb");
    {
        let sqlite = block(
            crate::driver(DriverKind::Sqlite)
                .expect("sqlite")
                .connect(&config(&shop)),
        )
        .expect("sqlite");
        block(async {
            let sql = "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT, score REAL, active BOOLEAN, photo BLOB, born TEXT); \
                 INSERT INTO customers VALUES (1, 'Ada', 9.5, 1, x'0102', '1815-12-10'), (2, 'Grace', NULL, 0, NULL, NULL); \
                 CREATE TABLE numbers AS WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10000) SELECT i FROM n";
            let mut stream = sqlite
                .execute(sql, &ExecuteOptions::default())
                .await
                .expect("seed");
            while stream.batches.next().await.is_some() {}
            sqlite.close().await;
        });
    }
    drop(open(&local));
    crate::federation::set_resolver(Arc::new(TestResolver { shop, local }));

    let conn = open(":memory:");
    run(
        &conn,
        "CREATE TABLE orders (customer BIGINT, total DOUBLE); INSERT INTO orders VALUES (1, 10), (1, 5), (2, 7)",
    );
    let (columns, rows, _) = run(
        &conn,
        "SELECT c.name, sum(o.total) AS spent \
         FROM deltos('shop', 'SELECT id, name FROM customers') c \
         JOIN orders o ON o.customer = c.id GROUP BY 1 ORDER BY 1",
    );
    assert_eq!(columns.len(), 2);
    let rows: Vec<Vec<Value>> = rows.into_iter().map(Vec::from).collect();
    assert_eq!(
        rows,
        vec![
            vec![Value::Text("Ada".into()), Value::Float(15.0)],
            vec![Value::Text("Grace".into()), Value::Float(7.0)],
        ]
    );

    // Kinds come through; everything else is text, ready for a cast.
    let (columns, rows, _) = run(
        &conn,
        "SELECT id, score, active, photo, born::DATE AS born FROM deltos('shop', 'SELECT * FROM customers ORDER BY id')",
    );
    let types: Vec<&str> = columns.iter().map(|c| c.type_name.as_str()).collect();
    assert_eq!(types, ["BIGINT", "DOUBLE", "BOOLEAN", "BLOB", "DATE"]);
    assert_eq!(rows[0][0], Value::Int(1));
    assert_eq!(rows[0][1], Value::Float(9.5));
    assert_eq!(rows[0][3], Value::Bytes(vec![1, 2].into()));
    assert_eq!(rows[0][4], Value::Text("1815-12-10".into()));
    assert_eq!(rows[1][1], Value::Null);

    // Results longer than one batch stream through.
    let (_, rows, _) = run(
        &conn,
        "SELECT count(*), sum(i)::BIGINT FROM deltos('shop', 'SELECT i FROM numbers')",
    );
    assert_eq!(&*rows[0], [Value::Int(10000), Value::Int(50005000)]);

    let fails = |sql: &str| {
        block(async {
            match conn.execute(sql, &ExecuteOptions::default()).await {
                Err(e) => e.to_string(),
                Ok(mut stream) => {
                    let mut error = String::new();
                    while let Some(batch) = stream.batches.next().await {
                        if let Err(e) = batch {
                            error = e.to_string();
                        }
                    }
                    error
                }
            }
        })
    };
    let error = fails("SELECT * FROM deltos('shop', 'DELETE FROM customers')");
    assert!(error.contains("only reads"), "{error}");
    let error = fails("SELECT * FROM deltos('nowhere', 'SELECT 1')");
    assert!(
        error.contains("no saved connection named nowhere"),
        "{error}"
    );
    let error = fails("SELECT * FROM deltos('local', 'SELECT 1')");
    assert!(error.contains("ATTACH"), "{error}");
    let error = fails("SELECT * FROM deltos('shop')");
    assert!(!error.is_empty());
    let error = fails("SELECT * FROM deltos(NULL, 'SELECT 1')");
    assert!(error.contains("takes a connection name"), "{error}");
    let error = fails("SELECT * FROM deltos('shop', NULL)");
    assert!(error.contains("takes a connection name"), "{error}");
    // A value that does not fit its column stops the read instead of becoming NULL.
    let error = fails(
        "SELECT * FROM deltos('shop', 'SELECT id AS n FROM customers UNION ALL SELECT ''abc''')",
    );
    assert!(error.contains("column n"), "{error}");

    // The same connection twice in one statement, each read with a session of its own.
    let (_, rows, _) = run(
        &conn,
        "SELECT count(*) FROM deltos('shop', 'SELECT i FROM numbers') a \
         JOIN deltos('shop', 'SELECT i FROM numbers') b USING (i)",
    );
    assert_eq!(&*rows[0], [Value::Int(10000)]);
    // Stopping early, then reading again.
    let (_, rows, _) = run(
        &conn,
        "SELECT i FROM deltos('shop', 'SELECT i FROM numbers') LIMIT 3",
    );
    assert_eq!(rows.len(), 3);
    let (_, rows, _) = run(
        &conn,
        "SELECT count(*) FROM deltos('shop', 'SELECT i FROM numbers')",
    );
    assert_eq!(&*rows[0], [Value::Int(10000)]);
    // A recursive query scans the call once per step.
    let (_, rows, _) = run(
        &conn,
        "WITH RECURSIVE r(step, n) AS (\
           SELECT 0, (SELECT count(*) FROM deltos('shop', 'SELECT id FROM customers')) \
           UNION ALL \
           SELECT step + 1, (SELECT count(*) FROM deltos('shop', 'SELECT id FROM customers')) FROM r WHERE step < 2) \
         SELECT sum(n)::BIGINT FROM r",
    );
    assert_eq!(&*rows[0], [Value::Int(6)]);
    // The table view does not reach other connections.
    run(
        &conn,
        "CREATE VIEW remote AS SELECT * FROM deltos('shop', 'SELECT id FROM customers')",
    );
    let error = block(conn.browse(
        &object("remote", ObjectKind::View),
        &BrowseRequest::default(),
    ))
    .err()
    .map(|e| e.to_string())
    .unwrap_or_default();
    assert!(error.contains("query editor"), "{error}");
    // The refused delete did not run.
    let (_, rows, _) = run(
        &conn,
        "SELECT count(*) FROM deltos('shop', 'SELECT id FROM customers')",
    );
    assert_eq!(&*rows[0], [Value::Int(2)]);
    crate::federation::forget_all();
}
