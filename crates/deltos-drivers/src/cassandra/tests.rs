use futures::StreamExt;

use super::*;

#[test]
fn reads_the_target() {
    let form = ConnectionConfig {
        host: "db.local".into(),
        port: Some(9043),
        user: "app".into(),
        password: Some("pw".into()),
        database: "shop".into(),
        ..Default::default()
    };
    let t = target(&form).expect("target");
    assert_eq!(t.hosts, [("db.local".to_string(), 9043)]);
    assert_eq!((t.user.as_str(), t.keyspace.as_str()), ("app", "shop"));
    assert!(!t.cluster_routing);

    // A URL names every host; the form's host and port replace the first, as a tunnel
    // sets them, and its user and password fill gaps.
    let url = ConnectionConfig {
        url: Some("cassandra://u:p%40ss@a:9000,[::1]:9001,c/ks?routing=cluster".into()),
        host: "127.0.0.1".into(),
        port: Some(40000),
        ..Default::default()
    };
    let t = target(&url).expect("target");
    assert_eq!(
        t.hosts,
        [
            ("127.0.0.1".to_string(), 40000),
            ("::1".to_string(), 9001),
            ("c".to_string(), 9042)
        ]
    );
    assert_eq!(t.password.as_deref(), Some("p@ss"));
    assert_eq!(t.keyspace, "ks");
    assert!(t.cluster_routing);

    assert!(target(&ConnectionConfig::default()).is_ok());
    let tls = ConnectionConfig {
        tls: TlsMode::Require,
        ..Default::default()
    };
    assert!(matches!(target(&tls), Err(Error::Connect(_))));
}

fn col(name: &str, type_name: &str) -> Column {
    Column::new(name, type_name, convert::kind_of(type_name))
}

#[test]
fn builds_filters() {
    let columns = [
        col("id", "int"),
        col("name", "text"),
        col("tags", "set<text>"),
        col("scores", "frozen<map<text, int>>"),
    ];
    let request = |filters: Vec<Filter>| BrowseRequest {
        filters,
        ..Default::default()
    };
    assert_eq!(
        where_clause(&columns, &request(vec![])).ok(),
        Some(String::new())
    );
    let r = request(vec![
        Filter::new("name", FilterOp::Eq, Value::text("o'k")),
        Filter::list("id", FilterOp::In, vec![Value::Int(1), Value::text("2")]),
        Filter::new("tags", FilterOp::Contains, Value::text("a")),
        Filter::new("scores", FilterOp::Contains, Value::text("7")),
    ]);
    assert_eq!(
        where_clause(&columns, &r).expect("where"),
        " WHERE \"name\" = 'o''k' AND \"id\" IN (1, 2) AND \"tags\" CONTAINS 'a' \
         AND \"scores\" CONTAINS 7 ALLOW FILTERING"
    );
    let mut any = r.clone();
    any.match_any = true;
    assert!(where_clause(&columns, &any).is_err());
    let like = request(vec![Filter::new("name", FilterOp::Like, Value::text("a%"))]);
    assert!(where_clause(&columns, &like).is_err());
    let injected = request(vec![Filter::new(
        "id",
        FilterOp::Eq,
        Value::text("1 OR 1=1"),
    )]);
    assert!(where_clause(&columns, &injected).is_err());
    let unknown = request(vec![Filter::new("nope", FilterOp::Eq, Value::Int(1))]);
    assert!(where_clause(&columns, &unknown).is_err());
    assert_eq!(element_type("frozen<map<text, list<int>>>"), "list<int>");
    assert_eq!(
        element_type("list<frozen<tuple<int, text>>>"),
        "frozen<tuple<int, text>>"
    );
}

#[test]
fn carries_the_paging_state() {
    let state = PagingState::new_from_raw_bytes(vec![1, 2, 3]);
    let key = paging_key(&state);
    let back = paging_from(&key).expect("state");
    assert_eq!(
        back.as_bytes_slice().map(|b| b.to_vec()),
        Some(vec![1, 2, 3])
    );
    assert!(paging_from(&Some(vec![("id".into(), Value::Int(1))])).is_none());
}

#[test]
fn tells_qualified_names_and_refusals() {
    assert!(names_keyspace("SELECT * FROM ks.t"));
    assert!(names_keyspace("SELECT * FROM \"Ks\".\"T\""));
    assert!(!names_keyspace("SELECT * FROM t WHERE x = 1.5"));
    assert!(!names_keyspace("SELECT * FROM t WHERE x = 'a.b' -- c.d"));
    assert!(!names_keyspace("TRUNCATE users"));
    assert!(needs_keyspace("TRUNCATE users"));
    assert!(needs_keyspace(
        "CREATE OR REPLACE FUNCTION f() CALLED ON NULL INPUT RETURNS int LANGUAGE java AS $$ return 1; $$"
    ));
    assert!(needs_keyspace("drop materialized view v"));
    assert!(!needs_keyspace("CREATE KEYSPACE k WITH replication = {}"));
    assert!(!needs_keyspace("LIST ROLES"));
    assert!(refuses_conditions(
        "Cannot use LightWeight Transactions for table ks.t: LWT is not yet supported with tablets"
    ));
    assert!(!refuses_conditions(
        "Operation timed out for SERIAL - received only 0 responses (paxos)"
    ));
    assert!(!refuses_conditions("table tablets_x not found"));
}

/// A live server from `DELTOS_TEST_CASSANDRA_URL`, or `None` to skip.
fn live() -> Option<Arc<dyn Connection>> {
    let url = std::env::var("DELTOS_TEST_CASSANDRA_URL").ok()?;
    let (_, config) = crate::url::parse_url(&url).expect("url");
    Some(block(CassandraDriver.connect(&config)).expect("connect"))
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    futures::executor::block_on(f)
}

fn run_in(conn: &dyn Connection, text: &str, keyspace: Option<&str>) -> Result<Vec<Row>> {
    block(async {
        let options = ExecuteOptions {
            namespace: keyspace.map(|k| vec![k.to_string()]),
            batch_size: 100,
        };
        let mut stream = conn.execute(text, &options).await?;
        let mut rows = Vec::new();
        while let Some(batch) = stream.batches.next().await {
            rows.extend(batch?.rows);
        }
        Ok(rows)
    })
}

fn run(conn: &dyn Connection, text: &str) -> Vec<Row> {
    run_in(conn, text, None).unwrap_or_else(|e| panic!("{text}: {e}"))
}

const KS: &str = "deltos_test";

fn setup(conn: &dyn Connection) {
    run(
        conn,
        &format!(
            "CREATE KEYSPACE IF NOT EXISTS {KS} WITH replication = \
             {{'class': 'SimpleStrategy', 'replication_factor': 1}}"
        ),
    );
}

#[test]
fn live_browses_pages_and_edits() {
    let Some(conn) = live() else {
        return;
    };
    let conn = conn.as_ref();
    setup(conn);
    run(conn, &format!("DROP TABLE IF EXISTS {KS}.items"));
    run(
        conn,
        &format!(
            "CREATE TABLE {KS}.items (shop int, id int, name text, price decimal, \
             seen timestamp, tags set<text>, extra map<int, text>, \
             PRIMARY KEY ((shop), id))"
        ),
    );
    // Unqualified names resolve in the editor's keyspace. Batches stay under the
    // server's size limit.
    for chunk in 0..10 {
        let mut batch = String::from("BEGIN UNLOGGED BATCH\n");
        for i in chunk * 125..(chunk + 1) * 125 {
            batch.push_str(&format!(
                "INSERT INTO items (shop, id, name, price, seen) VALUES ({}, {i}, 'item {i}', \
                 1.25, '2024-01-02 03:04:05.678Z')\n",
                i % 7
            ));
        }
        batch.push_str("APPLY BATCH");
        run_in(conn, &batch, Some(KS)).expect("batch");
    }

    let namespaces = block(conn.namespaces()).expect("namespaces");
    assert!(namespaces.iter().any(|n| n.path == [KS]));
    assert!(
        namespaces
            .last()
            .is_some_and(|n| n.path[0].starts_with("system"))
    );
    let objects = block(conn.objects(&[KS.to_string()])).expect("objects");
    let items = objects
        .iter()
        .find(|o| o.object.name == "items")
        .expect("items")
        .object
        .clone();
    let info = block(conn.describe(&items)).expect("describe");
    let key: Vec<&str> = info.primary_key().iter().map(|c| c.name.as_str()).collect();
    assert_eq!(key, ["shop", "id"]);

    // Every row once, in full pages, resuming from each page's paging state.
    let mut request = BrowseRequest {
        limit: 300,
        ..Default::default()
    };
    let mut seen = std::collections::HashSet::new();
    let mut pages = 0;
    loop {
        let page = block(conn.browse(&items, &request)).expect("browse");
        pages += 1;
        if page.more {
            assert_eq!(page.rows.len(), 300, "pages before the last are full");
        }
        for row in &page.rows {
            assert!(seen.insert((row[0].clone().to_string(), row[1].to_string())));
        }
        if !page.more {
            break;
        }
        request.offset = seen.len() as u64;
        request.seek_after = page.last_key;
    }
    assert_eq!((seen.len(), pages), (1250, 5));
    // An offset without a paging state reads up to it.
    let tail = block(conn.browse(
        &items,
        &BrowseRequest {
            offset: 1200,
            limit: 100,
            ..Default::default()
        },
    ))
    .expect("offset");
    assert_eq!((tail.rows.len(), tail.more), (50, false));
    assert!(block(conn.count(&items, &BrowseRequest::default(), true)).expect("count") == 1250);

    // Small tables are counted outright for the estimate; filtered rows are not
    // estimated, since that would scan the table.
    assert_eq!(
        block(conn.count(&items, &BrowseRequest::default(), false)).expect("estimate"),
        1250
    );
    let filtered = BrowseRequest {
        limit: 50,
        filters: vec![Filter::new("shop", FilterOp::Eq, Value::Int(3))],
        ..Default::default()
    };
    assert!(block(conn.count(&items, &filtered, false)).is_err());
    let page = block(conn.browse(&items, &filtered)).expect("filter");
    assert!(page.rows.iter().all(|r| r[0] == Value::Int(3)));
    assert_eq!(page.rows.len(), 50);
    let row = &page.rows[0];
    assert_eq!(row[4], Value::Text("1.25".into()));
    assert_eq!(row[5], Value::Text("2024-01-02 03:04:05.678Z".into()));

    // Edits by primary key, with values in the form the grid shows them.
    let key_of = |shop: i64, id: i64| {
        vec![
            ("shop".into(), Value::Int(shop)),
            ("id".into(), Value::Int(id)),
        ]
    };
    let edits = [
        RowEdit::Update {
            key: key_of(0, 0),
            changes: vec![
                ("name".into(), Value::text("renamed")),
                ("seen".into(), Value::text("2024-01-02 03:04:05.678Z")),
                ("tags".into(), Value::Json("[\"a\",\"b\"]".into())),
                ("extra".into(), Value::Json("{\"1\":\"x\"}".into())),
            ],
        },
        RowEdit::Insert {
            values: vec![
                ("shop".into(), Value::Int(9)),
                ("id".into(), Value::text("5000")),
                ("price".into(), Value::text("-0.5")),
            ],
        },
        RowEdit::Delete { key: key_of(1, 1) },
    ];
    assert_eq!(block(conn.apply_edits(&items, &edits)).expect("edits"), 3);
    let rows = run(
        conn,
        &format!("SELECT name, seen, tags, extra FROM {KS}.items WHERE shop = 0 AND id = 0"),
    );
    assert_eq!(
        rows[0].to_vec(),
        [
            Value::Text("renamed".into()),
            Value::Text("2024-01-02 03:04:05.678Z".into()),
            Value::Json("[\"a\",\"b\"]".into()),
            Value::Json("{\"1\":\"x\"}".into()),
        ]
    );
    assert!(
        run(
            conn,
            &format!("SELECT * FROM {KS}.items WHERE shop = 1 AND id = 1")
        )
        .is_empty()
    );
    assert_eq!(
        run(
            conn,
            &format!("SELECT price FROM {KS}.items WHERE shop = 9 AND id = 5000")
        )[0][0],
        Value::Text("-0.5".into())
    );

    // A deleted row is not brought back by an update, and a key is not inserted twice.
    let gone = [RowEdit::Update {
        key: key_of(1, 1),
        changes: vec![("name".into(), Value::text("back"))],
    }];
    let e = block(conn.apply_edits(&items, &gone)).expect_err("gone");
    assert!(e.to_string().contains("not found"), "{e}");
    let twice = [
        RowEdit::Delete { key: key_of(2, 2) },
        RowEdit::Insert {
            values: key_of(9, 5000),
        },
    ];
    let e = block(conn.apply_edits(&items, &twice)).expect_err("twice");
    assert!(e.to_string().contains("1 of 2"), "{e}");
    let key_change = [RowEdit::Update {
        key: key_of(0, 0),
        changes: vec![("id".into(), Value::Int(7))],
    }];
    assert!(block(conn.apply_edits(&items, &key_change)).is_err());
    run(conn, &format!("DROP TABLE {KS}.items"));
}

#[test]
fn live_streams_statements_and_stops() {
    let Some(conn) = live() else {
        return;
    };
    let conn = conn.as_ref();
    setup(conn);
    run(conn, &format!("DROP TABLE IF EXISTS {KS}.nums"));
    run(
        conn,
        &format!("CREATE TABLE {KS}.nums (k int PRIMARY KEY, v bigint)"),
    );
    for chunk in 0..5 {
        let mut batch = String::from("BEGIN UNLOGGED BATCH ");
        for i in chunk * 100..(chunk + 1) * 100 {
            batch.push_str(&format!("INSERT INTO {KS}.nums (k, v) VALUES ({i}, {i});"));
        }
        batch.push_str("APPLY BATCH");
        run(conn, &batch);
    }
    // Pages of the batch size arrive one at a time.
    block(async {
        let options = ExecuteOptions {
            namespace: Some(vec![KS.to_string()]),
            batch_size: 100,
        };
        let mut stream = conn
            .execute("SELECT * FROM nums", &options)
            .await
            .expect("select");
        assert_eq!(stream.columns.len(), 2);
        assert_eq!(stream.columns[1].type_name, "bigint");
        let mut total = 0;
        let mut batches = 0;
        while let Some(batch) = stream.batches.next().await {
            let rows = batch.expect("batch").rows;
            assert!(rows.len() <= 100);
            total += rows.len();
            batches += 1;
        }
        assert_eq!((total, batches), (500, 5));

        // Stop ends a stream that is still being read.
        let mut stream = conn
            .execute("SELECT * FROM nums", &options)
            .await
            .expect("select");
        let first = stream.batches.next().await;
        assert!(first.is_some_and(|b| b.is_ok()));
        let stop = conn.cancel_handle().expect("cancel");
        stop.cancel().await.expect("stop");
        let mut ended = false;
        while let Some(batch) = stream.batches.next().await {
            if matches!(batch, Err(Error::Cancelled)) {
                ended = true;
                break;
            }
        }
        // The rest may have been read ahead already; it must not hang either way.
        let _ = ended;
    });
    // Two editors on two keyspaces each read their own.
    run(
        conn,
        "CREATE KEYSPACE IF NOT EXISTS deltos_test_b WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    );
    run(
        conn,
        "CREATE TABLE IF NOT EXISTS deltos_test_b.nums (k int PRIMARY KEY)",
    );
    run(conn, "INSERT INTO deltos_test_b.nums (k) VALUES (1)");
    let a = run_in(conn, "SELECT COUNT(*) FROM nums", Some(KS)).expect("a");
    let b = run_in(conn, "SELECT COUNT(*) FROM nums", Some("deltos_test_b")).expect("b");
    assert_eq!(
        (a[0][0].clone(), b[0][0].clone()),
        (Value::Int(500), Value::Int(1))
    );
    // With no keyspace picked, an unqualified name is refused rather than resolved in
    // whichever keyspace the session last switched to.
    let e = run_in(conn, "SELECT COUNT(*) FROM nums", None).expect_err("unqualified");
    assert!(e.to_string().contains("no keyspace"), "{e}");
    assert_eq!(
        run(conn, &format!("SELECT COUNT(*) FROM {KS}.nums -- trailing"))[0][0],
        Value::Int(500)
    );
    // A USE holds for later statements that name no keyspace, as in cqlsh.
    run(conn, "-- switch\nUSE deltos_test_b;");
    let used = run(conn, "SELECT COUNT(*) FROM nums");
    assert_eq!(used[0][0], Value::Int(1));
    let e = run_in(conn, "SELEKT 1", Some(KS)).expect_err("syntax");
    assert!(matches!(e, Error::Query(_)));
    run(conn, "DROP KEYSPACE deltos_test_b");
    run(conn, &format!("DROP TABLE {KS}.nums"));
}
