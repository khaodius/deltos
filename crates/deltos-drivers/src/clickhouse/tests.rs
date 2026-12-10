use futures::StreamExt;

use super::*;

#[test]
fn builds_the_address() {
    let form = ConnectionConfig {
        host: "ch.local".into(),
        ..Default::default()
    };
    assert_eq!(
        base_url(&form).ok().as_deref(),
        Some("http://ch.local:8123")
    );
    let tls = ConnectionConfig {
        host: "::1".into(),
        tls: TlsMode::VerifyFull,
        ..Default::default()
    };
    assert_eq!(base_url(&tls).ok().as_deref(), Some("https://[::1]:8443"));
    let url = |u: &str| ConnectionConfig {
        url: Some(u.into()),
        ..Default::default()
    };
    assert_eq!(
        base_url(&url("clickhouses://u:p@ch.example/db"))
            .ok()
            .as_deref(),
        Some("https://ch.example:8443")
    );
    assert_eq!(
        base_url(&url("clickhouse://[::1]:9123")).ok().as_deref(),
        Some("http://[::1]:9123")
    );
    assert!(base_url(&url("clickhouse:///db")).is_err());
    // TLS chosen on the form holds for a plain URL too.
    let tls_url = ConnectionConfig {
        url: Some("clickhouse://ch.example".into()),
        tls: TlsMode::Require,
        ..Default::default()
    };
    assert_eq!(
        base_url(&tls_url).ok().as_deref(),
        Some("https://ch.example:8443")
    );
    let (user, password, database) = credentials(&url("clickhouse://app:s%40cret@h/shop"));
    assert_eq!(
        (user.as_str(), password.as_str(), database.as_str()),
        ("app", "s@cret", "shop")
    );
    assert_eq!(credentials(&ConnectionConfig::default()).0, "default");
}

#[test]
fn reads_use_and_set() {
    assert_eq!(use_target("USE shop").as_deref(), Some("shop"));
    assert_eq!(use_target("use `my db`;").as_deref(), Some("my db"));
    assert_eq!(use_target("USE a b"), None);
    assert_eq!(
        use_target("-- pick one\nUSE /* the shop */ shop; -- done").as_deref(),
        Some("shop")
    );
    assert_eq!(
        strip_comments("SET a = '--x' -- note\n, b = 1 /* c */"),
        "SET a = '--x'  , b = 1"
    );
    assert_eq!(
        parse_set(&strip_comments("SET max_threads = -4 # four")),
        Some(vec![("max_threads".to_string(), "-4".to_string())])
    );
    // Values that are neither a plain word nor a quoted string are refused.
    assert_eq!(parse_set("SET a = 1+1"), None);
    assert_eq!(parse_set("SET a = 1 OR 1"), None);
    assert_eq!(parse_set("SET a = +-1"), None);
    assert_eq!(parse_set("SETTINGS a = 1"), None);
    // A quoted name with an escape is refused, since the server reads the escape.
    assert_eq!(parse_set("SET `\\x72eadonly` = 1"), None);
    assert_eq!(use_target("USE DATABASE shop").as_deref(), Some("shop"));
    assert_eq!(
        use_target("USE database_two").as_deref(),
        Some("database_two")
    );
    assert_eq!(
        parse_set("SET max_threads = 4, format_csv_delimiter = ';', x = 'it''s'"),
        Some(vec![
            ("max_threads".to_string(), "4".to_string()),
            ("format_csv_delimiter".to_string(), ";".to_string()),
            ("x".to_string(), "it's".to_string()),
        ])
    );
    assert_eq!(parse_set("SET a = 'open"), None);
    assert_eq!(parse_set("SET a = (SELECT 1)"), None);
    assert_eq!(parse_set("SET"), None);
}

#[test]
fn builds_filters_and_literals() {
    let request = BrowseRequest {
        filters: vec![
            Filter::new("name", FilterOp::Contains, Value::text("o'k\\")),
            Filter::list("id", FilterOp::In, vec![Value::Int(1), Value::Int(2)]),
        ],
        match_any: true,
        ..Default::default()
    };
    assert_eq!(
        where_clause(&request).expect("where"),
        " WHERE (positionCaseInsensitiveUTF8(toString(`name`), 'o\\'k\\\\') > 0 OR `id` IN (1, 2))"
    );
    let mut out = String::new();
    push_ident(&mut out, "a`b");
    assert_eq!(out, "`a\\`b`");
    let mut out = String::new();
    push_literal(&mut out, &Value::Bytes(vec![0xab].into()));
    assert_eq!(out, "unhex('ab')");
    let raw = BrowseRequest {
        raw_where: Some("1); DROP TABLE t; --".into()),
        ..Default::default()
    };
    assert!(where_clause(&raw).is_err());
}

#[test]
fn reads_values_by_type() {
    assert_eq!(kind_for_type("Nullable(UInt64)"), ValueKind::Int);
    assert_eq!(kind_for_type("UInt128"), ValueKind::Decimal);
    assert_eq!(
        kind_for_type("LowCardinality(Nullable(String))"),
        ValueKind::Text
    );
    assert_eq!(
        kind_for_type("SimpleAggregateFunction(sum, Float64)"),
        ValueKind::Float
    );
    assert_eq!(kind_for_type("DateTime64(3, 'UTC')"), ValueKind::DateTime);
    assert_eq!(kind_for_type("Map(String, UInt8)"), ValueKind::Json);
    assert!(is_nullable("LowCardinality(Nullable(String))"));
    assert!(is_nullable("Nullable(UInt8)"));
    assert!(!is_nullable("Array(Nullable(UInt8))"));
    // Pages are ordered by the key, then the place in the part; without a key, by the
    // columns that can be ordered.
    let col = |name: &str, t: &str| Column::new(name, t, kind_for_type(t));
    let columns = [
        col("a", "UInt8"),
        col("d", "Array(Dynamic)"),
        col("m", "Map(String, UInt8)"),
        col("s", "String"),
    ];
    assert_eq!(
        tiebreak("ReplicatedMergeTree", "a, toDate(s)", &columns),
        ["a, toDate(s)", "_part", "_part_offset"]
    );
    assert_eq!(tiebreak("Memory", "", &columns), ["`a`", "`s`"]);
    assert_eq!(
        kind_for_type("SimpleAggregateFunction(anyLast, Tuple(a UInt8, b String))"),
        ValueKind::Json
    );
    assert_eq!(
        kind_for_type("SimpleAggregateFunction(anyLast, Nullable(UInt8))"),
        ValueKind::Int
    );
    let kinds = [
        ValueKind::Int,
        ValueKind::Int,
        ValueKind::Float,
        ValueKind::Array,
        ValueKind::Text,
    ];
    let rows = read_body(
        &[
            br#"[1, "18446744073709551615", "nan", [1,2], null]"#,
            b"\n",
            br#"["-9223372036854775808", "#,
            br#""42", "inf", [], "x"]"#,
        ],
        &kinds,
        false,
    )
    .expect("rows");
    let row = &rows[0];
    assert_eq!(row[0], Value::Int(1));
    assert_eq!(row[1], Value::Text("18446744073709551615".into()));
    assert!(matches!(row[2], Value::Float(f) if f.is_nan()));
    assert_eq!(row[3], Value::Json("[1,2]".into()));
    assert_eq!(row[4], Value::Null);
    // A row split across chunks, with 64-bit integers quoted.
    assert_eq!(rows[1][0], Value::Int(i64::MIN));
    assert_eq!(rows[1][1], Value::Int(42));
    // An error the server writes after the result started is reported as one.
    let e = read_body(
        &[b"[1]\n__exception__\r\nCode: 395. DB::Exception: Value passed to 'throwIf'\n"],
        &[ValueKind::Int],
        false,
    )
    .expect_err("error");
    assert!(e.to_string().starts_with("Code: 395"), "{e}");
    let e = read_body(&[b"Code: 241. DB::Exception: Memory limit"], &[], false).expect_err("error");
    assert!(e.to_string().starts_with("Code: 241"), "{e}");
    // A row of the wrong width is an error, not a short row.
    let e = read_body(&[b"[1, 2]\n"], &[ValueKind::Int], false).expect_err("width");
    assert!(e.to_string().contains("2 values for 1 columns"), "{e}");
    let e = read_body(
        &[br#"["Code: 60. DB::Exception: Unknown table"]"#],
        &[ValueKind::Int, ValueKind::Int],
        false,
    )
    .expect_err("in-row error");
    assert!(e.to_string().starts_with("Code: 60"), "{e}");
    // Where settings may not be sent, a lone message row is the error.
    let e = read_body(
        &[br#"["Code: 60. DB::Exception: Unknown table"]"#],
        &[ValueKind::Text],
        true,
    )
    .expect_err("minimal error");
    assert!(e.to_string().starts_with("Code: 60"), "{e}");
    // Lines with Windows ends and blank lines between them.
    let rows = read_body(&[b"[1]\r\n\n[2]"], &[ValueKind::Int], false).expect("rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1][0], Value::Int(2));
}

/// The rows of a body that arrives in `chunks`.
fn read_body(chunks: &[&[u8]], kinds: &[ValueKind], minimal: bool) -> Result<Vec<Row>> {
    let chunks: Vec<reqwest::Result<bytes::Bytes>> = chunks
        .iter()
        .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
        .collect();
    let mut lines = Lines::new(Box::pin(futures::stream::iter(chunks)));
    block(async {
        let mut rows = Vec::new();
        while let Some(row) = next_row(&mut lines, kinds, minimal).await? {
            rows.push(row);
        }
        Ok(rows)
    })
}

/// A live server from `DELTOS_TEST_CLICKHOUSE_URL`, or `None` to skip.
fn live() -> Option<Arc<dyn Connection>> {
    let url = std::env::var("DELTOS_TEST_CLICKHOUSE_URL").ok()?;
    let (_, config) = crate::url::parse_url(&url).expect("url");
    Some(block(ClickhouseDriver.connect(&config)).expect("connect"))
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    futures::executor::block_on(f)
}

fn run_in(conn: &dyn Connection, text: &str, database: Option<&str>) -> Result<RowStream> {
    block(conn.execute(
        text,
        &ExecuteOptions {
            namespace: database.map(|d| vec![d.to_string()]),
            batch_size: 1000,
        },
    ))
}

fn rows(conn: &dyn Connection, text: &str) -> Vec<Row> {
    try_rows(conn, text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn try_rows(conn: &dyn Connection, text: &str) -> Result<Vec<Row>> {
    let mut stream = run_in(conn, text, None)?;
    block(async {
        let mut rows = Vec::new();
        while let Some(batch) = stream.batches.next().await {
            rows.extend(batch?.rows);
        }
        Ok(rows)
    })
}

#[test]
fn live_browses_streams_and_remembers() {
    let Some(conn) = live() else {
        return;
    };
    let conn = conn.as_ref();
    rows(conn, "CREATE DATABASE IF NOT EXISTS deltos_test");
    rows(conn, "DROP TABLE IF EXISTS deltos_test.events");
    rows(
        conn,
        "CREATE TABLE deltos_test.events (id UInt64, kind LowCardinality(String), \
         at DateTime64(3, 'UTC'), tags Array(String), amount Decimal(18, 4)) \
         ENGINE = MergeTree ORDER BY id",
    );
    rows(
        conn,
        "INSERT INTO deltos_test.events SELECT number, if(number % 2 = 0, 'even', 'odd'), \
         toDateTime64('2024-01-02 03:04:05.678', 3, 'UTC'), ['a', 'b'], number / 4 \
         FROM numbers(2500)",
    );

    let namespaces = block(conn.namespaces()).expect("namespaces");
    assert!(namespaces.iter().any(|n| n.path == ["deltos_test"]));
    let objects = block(conn.objects(&["deltos_test".to_string()])).expect("objects");
    let events = objects
        .iter()
        .find(|o| o.object.name == "events")
        .expect("events")
        .object
        .clone();
    let info = block(conn.describe(&events)).expect("describe");
    assert_eq!(info.columns.len(), 5);
    assert!(info.definition.is_some_and(|d| d.contains("MergeTree")));

    // Pages in the table's order, each full until the last.
    let mut request = BrowseRequest {
        limit: 1000,
        ..Default::default()
    };
    let mut total = 0;
    loop {
        let page = block(conn.browse(&events, &request)).expect("browse");
        assert_eq!(
            page.rows.first().map(|r| r[0].clone()),
            Some(Value::Int(total as i64))
        );
        total += page.rows.len();
        if !page.more {
            break;
        }
        assert_eq!(page.rows.len(), 1000);
        request.offset = total as u64;
    }
    assert_eq!(total, 2500);
    let filtered = BrowseRequest {
        limit: 10,
        filters: vec![
            Filter::new("kind", FilterOp::Eq, Value::text("odd")),
            Filter::new("id", FilterOp::Lt, Value::text("10")),
        ],
        ..Default::default()
    };
    let page = block(conn.browse(&events, &filtered)).expect("filter");
    assert_eq!(page.rows.len(), 5);
    assert_eq!(
        page.rows[0][2],
        Value::Text("2024-01-02 03:04:05.678".into())
    );
    assert_eq!(page.rows[1][4], Value::Text("0.75".into()));
    assert_eq!(
        block(conn.count(&events, &filtered, true)).expect("count"),
        5
    );
    assert_eq!(
        block(conn.count(&events, &BrowseRequest::default(), false)).expect("estimate"),
        2500
    );

    // A result is streamed in batches, and a dropped one does not hold the next.
    let mut stream = run_in(conn, "SELECT number FROM numbers(2500)", None).expect("select");
    block(async {
        let first = stream.batches.next().await.expect("batch").expect("rows");
        assert_eq!(first.rows.len(), 1000);
    });
    // USE and SET hold for the statements that follow.
    rows(conn, "USE deltos_test");
    rows(
        conn,
        "SET max_result_rows = 7, result_overflow_mode = 'break'",
    );
    let got = rows(conn, "SELECT count() FROM events");
    assert_eq!(got[0][0], Value::Int(2500));
    let capped = rows(conn, "SELECT number FROM system.numbers LIMIT 100000");
    assert!(capped.len() < 100_000, "{}", capped.len());
    let e = run_in(conn, "SET no_such_setting = 1", None).expect_err("unknown");
    assert!(e.to_string().contains("no_such_setting"), "{e}");
    let e = run_in(conn, "SELEKT 1", None).expect_err("syntax");
    assert!(matches!(e, Error::Query(_)));
    // Settings that would undo read-only or stop every later statement are not kept.
    let e = run_in(conn, "SET readonly = 0", None).expect_err("readonly");
    assert!(e.to_string().contains("readonly"), "{e}");
    assert!(run_in(conn, "SET max_threads = 4 OR 1", None).is_err());
    rows(conn, "SET max_result_rows = 0");
    // A setting every later statement would fail with is not kept.
    let e = run_in(conn, "SET max_query_size = 1", None).expect_err("tiny query size");
    assert!(e.to_string().contains("not kept"), "{e}");
    assert_eq!(rows(conn, "SELECT 1")[0][0], Value::Int(1));
    rows(conn, "USE DATABASE deltos_test");

    // An error after rows were sent ends the stream with that error.
    let e = try_rows(
        conn,
        "SELECT number, throwIf(number = 900000) FROM numbers(1000000) SETTINGS max_block_size = 1000",
    )
    .expect_err("late error");
    assert!(e.to_string().contains("Code: 395"), "{e}");
    // A format the statement chose comes back as lines of text.
    let csv = rows(conn, "SELECT number, 'x' FROM numbers(3) FORMAT CSV");
    assert_eq!(csv.len(), 3);
    assert_eq!(csv[2][0], Value::Text("2,\"x\"".into()));
    // 64-bit integers keep every digit.
    let big = rows(
        conn,
        "SELECT toInt64(9007199254740993), toUInt64(18446744073709551615)",
    );
    assert_eq!(big[0][0], Value::Int(9_007_199_254_740_993));
    assert_eq!(big[0][1], Value::Text("18446744073709551615".into()));

    // Ephemeral columns are left out of pages; a table without a key still pages in
    // one order.
    rows(conn, "DROP TABLE IF EXISTS deltos_test.memo");
    rows(
        conn,
        "CREATE TABLE deltos_test.memo (raw String EPHEMERAL, n UInt32 DEFAULT length(raw), \
         s String) ENGINE = Memory",
    );
    rows(
        conn,
        "INSERT INTO deltos_test.memo (raw, s) VALUES ('ab', 'b'), ('abc', 'a'), ('a', 'c')",
    );
    let memo = ObjectRef {
        namespace: vec!["deltos_test".into()],
        name: "memo".into(),
        kind: ObjectKind::Table,
    };
    let page = block(conn.browse(
        &memo,
        &BrowseRequest {
            limit: 10,
            ..Default::default()
        },
    ))
    .expect("browse memo");
    assert_eq!(page.columns.len(), 2);
    assert_eq!(page.rows[0][0], Value::Int(1));
    rows(conn, "DROP TABLE deltos_test.memo");
    rows(conn, "DROP TABLE deltos_test.events");
}

#[test]
fn live_settings_locked_user() {
    let Some(conn) = live() else {
        return;
    };
    // Needs a user that may manage access; skip where the test user may not.
    if try_rows(
        conn.as_ref(),
        "CREATE USER IF NOT EXISTS deltos_locked IDENTIFIED WITH no_password SETTINGS readonly = 1",
    )
    .is_err()
    {
        return;
    }
    rows(conn.as_ref(), "GRANT SELECT ON system.* TO deltos_locked");
    let url = std::env::var("DELTOS_TEST_CLICKHOUSE_URL").expect("url");
    let (_, mut config) = crate::url::parse_url(&url).expect("url");
    config.url = None;
    config.user = "deltos_locked".into();
    config.password = None;
    let locked = block(ClickhouseConnection::open(&config)).expect("connect locked");
    assert!(locked.minimal());
    assert_eq!(rows(&locked, "SELECT toUInt8(3)")[0][0], Value::Int(3));
    assert!(!block(locked.namespaces()).expect("namespaces").is_empty());
    let e = try_rows(&locked, "SELECT * FROM system.no_such_table").expect_err("missing");
    assert!(e.to_string().contains("Code: 60"), "{e}");
    rows(conn.as_ref(), "DROP USER deltos_locked");
}

#[test]
fn live_read_only_refuses_writes() {
    let Ok(url) = std::env::var("DELTOS_TEST_CLICKHOUSE_URL") else {
        return;
    };
    let (_, mut config) = crate::url::parse_url(&url).expect("url");
    config.options.push(("read_only".into(), "true".into()));
    let conn = block(ClickhouseDriver.connect(&config)).expect("connect");
    assert_eq!(rows(conn.as_ref(), "SELECT 1")[0][0], Value::Int(1));
    assert!(run_in(conn.as_ref(), "CREATE DATABASE deltos_ro_test", None).is_err());
}
