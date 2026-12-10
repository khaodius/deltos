use futures::StreamExt;

use super::*;

#[test]
fn builds_connection_info() {
    let config = ConnectionConfig {
        host: "cache.local".into(),
        port: Some(6380),
        user: "app".into(),
        password: Some("p@ss word".into()),
        database: "3".into(),
        tls: TlsMode::Require,
        ..Default::default()
    };
    let info = connection_info(&config, true, true).expect("info");
    assert!(matches!(
        info.addr(),
        rd::ConnectionAddr::TcpTls { host, port: 6380, insecure: true, .. } if host == "cache.local"
    ));
    assert_eq!(info.redis_settings().username(), Some("app"));
    assert_eq!(info.redis_settings().password(), Some("p@ss word"));
    assert_eq!(info.redis_settings().db(), 0);
    assert_eq!(first_database(&config), 3);
    assert_eq!(tls_attempts(&config), [true]);
    assert_eq!(tls_attempts(&ConnectionConfig::default()), [false, true]);

    // A URL keeps its address and database; the form's user, password and TLS fill gaps.
    let given = ConnectionConfig {
        url: Some("redis://cache:6379/2?x=1".into()),
        user: "app".into(),
        password: Some("pw".into()),
        tls: TlsMode::VerifyFull,
        ..Default::default()
    };
    let info = connection_info(&given, false, true).expect("info");
    assert!(matches!(
        info.addr(),
        rd::ConnectionAddr::TcpTls {
            insecure: false,
            ..
        }
    ));
    assert_eq!(info.redis_settings().password(), Some("pw"));
    assert_eq!(first_database(&given), 2);
    assert_eq!(tls_attempts(&given), [true]);
    let url_password = ConnectionConfig {
        url: Some("rediss://:secret@h:1/5".into()),
        password: Some("other".into()),
        ..Default::default()
    };
    let info = connection_info(&url_password, true, false).expect("info");
    assert_eq!(info.redis_settings().password(), Some("secret"));
    assert_eq!(tls_attempts(&url_password), [false]);
    assert!(matches!(info.addr(), rd::ConnectionAddr::TcpTls { .. }));
    // Unix sockets exist only on Unix; elsewhere the client refuses them.
    #[cfg(unix)]
    {
        let socket = ConnectionConfig {
            url: Some("redis+unix:///tmp/redis.sock".into()),
            ..Default::default()
        };
        let info = connection_info(&socket, true, false).expect("info");
        assert!(matches!(info.addr(), rd::ConnectionAddr::Unix(p) if p.ends_with("redis.sock")));
    }
    // The URL is not repeated in an error, since it can hold a password.
    let bad = ConnectionConfig {
        url: Some("redis://:hunter2@[bad".into()),
        ..Default::default()
    };
    let message = connection_info(&bad, true, false)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(!message.contains("hunter2"), "{message}");
}

#[test]
fn refuses_commands_that_wait_forever_or_take_the_connection() {
    let refused = |text: &str| {
        command::parse(text)
            .expect("parse")
            .iter()
            .find_map(refusal)
            .is_some()
    };
    for text in [
        "BLPOP q 0",
        "BRPOP a b 0",
        "BLMOVE a b LEFT RIGHT 0",
        "BLMPOP 0 1 q LEFT",
        "XREAD BLOCK 0 STREAMS s $",
        "WAIT 1 0",
        "SUBSCRIBE news",
        "MONITOR",
        "QUIT",
        "RESET",
        "HELLO 2",
        "CLIENT REPLY OFF",
        "GET a\nBLPOP q 0",
    ] {
        assert!(refused(text), "{text}");
    }
    for text in [
        "BLPOP q 5",
        "XREAD COUNT 10 STREAMS s 0",
        "XREAD BLOCK 100 STREAMS s $",
        "CLIENT LIST",
        "GET a",
    ] {
        assert!(!refused(text), "{text}");
    }
}

#[test]
fn previews_stay_small() {
    // A character cut at the end of the preview leaves text.
    let mut bytes = "a".repeat(10).into_bytes();
    bytes.extend_from_slice(&"é".as_bytes()[..1]);
    assert_eq!(string_preview(bytes), Value::text("aaaaaaaaaa"));
    assert!(matches!(
        string_preview(vec![0xff, 0x00, 0x41]),
        Value::Bytes(_)
    ));
    let big = rd::Value::Array(
        (0..50)
            .map(|_| rd::Value::BulkString(vec![b'x'; 10_000]))
            .collect(),
    );
    match preview("list", big) {
        Value::Text(t) => assert!(t.len() <= PREVIEW_BYTES + 4 && t.ends_with('…')),
        other => panic!("{other:?}"),
    }
    let many = rd::Value::Array((0..1000).map(rd::Value::Int).collect());
    match preview("list", many) {
        Value::Json(j) => assert_eq!(j.matches(',').count(), PREVIEW_ITEMS - 1),
        other => panic!("{other:?}"),
    }
    let rows: Vec<rd::Value> = (0..(MAX_REPLY_ROWS + 5) as i64)
        .map(rd::Value::Int)
        .collect();
    let stream = reply_stream(rd::Value::Array(rows), 1000);
    assert_eq!(stream.messages.len(), 1);
    let batches: Vec<_> = futures::executor::block_on(stream.batches.collect::<Vec<_>>());
    assert_eq!(batches.len(), MAX_REPLY_ROWS / 1000);
}

#[test]
fn resumes_after_the_last_key() {
    let keys: Vec<Vec<u8>> = ["a", "b", "c", "d"]
        .iter()
        .map(|k| k.as_bytes().to_vec())
        .collect();
    let at = |used, key: Option<&str>| Position {
        cursor: 7,
        used,
        key: key.map(|k| k.as_bytes().to_vec()),
    };
    assert_eq!(resume_at(&keys, &at(2, Some("b"))), 2);
    // "a" was deleted: the batch shifted, and the key still says where to go on.
    assert_eq!(resume_at(&keys[1..], &at(2, Some("b"))), 1);
    assert_eq!(resume_at(&keys, &at(9, None)), 4);
    // "b" itself is gone: resume at the first key after it.
    let without_b: Vec<Vec<u8>> = ["a", "c", "d"]
        .iter()
        .map(|k| k.as_bytes().to_vec())
        .collect();
    assert_eq!(resume_at(&without_b, &at(2, Some("b"))), 1);
    let p = at(3, Some("c"));
    assert_eq!(position(&Some(position_key(&p))), Some(p));
}

#[test]
fn escapes_globs_and_matches_like() {
    assert_eq!(escape_glob("a*b?[c]\\"), "a\\*b\\?\\[c\\]\\\\");
    assert!(like("user:42", "user:%"));
    assert!(like("abc", "a_c"));
    assert!(like("a%c", "a%c"));
    assert!(!like("abc", "a_"));
    assert!(like("", "%"));
}

#[test]
fn filters_keys() {
    let ttl = |op, v| Filter::new("ttl", op, v);
    assert!(passes(&ttl(FilterOp::Gt, Value::Int(9)), &Value::Int(10)));
    assert!(!passes(
        &ttl(FilterOp::Gt, Value::text("100")),
        &Value::Int(10)
    ));
    assert!(passes(
        &Filter::new("key", FilterOp::Contains, Value::text("USER")),
        &Value::text("app:user:1")
    ));
    assert!(passes(
        &Filter::new("ttl", FilterOp::IsNull, Value::Null),
        &Value::Null
    ));
    assert!(passes(
        &Filter::list(
            "type",
            FilterOp::In,
            vec![Value::text("hash"), Value::text("set")]
        ),
        &Value::text("set")
    ));
    assert!(check_filters(&[Filter::new("value", FilterOp::Eq, Value::Null)]).is_err());
}

#[test]
fn shapes_replies() {
    let map = rd::Value::Map(vec![(
        rd::Value::BulkString(b"f".to_vec()),
        rd::Value::Int(1),
    )]);
    assert_eq!(json(&map), "{\"f\":1}");
    assert_eq!(
        cell(&rd::Value::BulkString(vec![0xff, 0])),
        Value::Bytes(vec![0xff, 0].into())
    );
    let flat_hash = rd::Value::Array(vec![
        rd::Value::Int(0),
        rd::Value::Array(vec![
            rd::Value::BulkString(b"a".to_vec()),
            rd::Value::BulkString(b"1".to_vec()),
        ]),
    ]);
    assert_eq!(
        preview("hash", flat_hash),
        Value::Json("{\"a\":\"1\"}".into())
    );
    let stream = reply_stream(map, 100);
    assert_eq!(stream.columns.len(), 2);
}

/// A live server from `DELTOS_TEST_REDIS_URL`, or `None` to skip.
fn live() -> Option<RedisConnection> {
    let url = std::env::var("DELTOS_TEST_REDIS_URL").ok()?;
    let config = ConnectionConfig {
        url: Some(url),
        ..Default::default()
    };
    Some(futures::executor::block_on(RedisConnection::open(&config)).expect("connect"))
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    futures::executor::block_on(f)
}

fn run(conn: &RedisConnection, text: &str, db: i64) -> Vec<Row> {
    block(async {
        let options = ExecuteOptions {
            namespace: Some(vec![db.to_string()]),
            ..Default::default()
        };
        let mut stream = conn.execute(text, &options).await.expect(text);
        let mut rows = Vec::new();
        while let Some(batch) = stream.batches.next().await {
            rows.extend(batch.expect("batch").rows);
        }
        rows
    })
}

#[test]
fn live_browses_pages_and_edits() {
    let Some(conn) = live() else {
        return;
    };
    let db = 9;
    run(&conn, "FLUSHDB", db);
    let mut script = String::new();
    for i in 0..2500 {
        script.push_str(&format!("SET user:{i} \"name {i}\"\n"));
    }
    script.push_str("HSET cart:1 apples 3 pears 2\nRPUSH queue:jobs a b c\nEXPIRE user:7 1000\n");
    run(&conn, &script, db);

    let objects = block(conn.objects(&[db.to_string()])).expect("objects");
    let names: Vec<&str> = objects.iter().map(|o| o.object.name.as_str()).collect();
    assert_eq!(names, ["*", "cart:*", "queue:*", "user:*"]);
    assert_eq!(objects[0].estimated_rows, Some(2502));

    // Every key once, page by page.
    let users = ObjectRef {
        namespace: vec![db.to_string()],
        name: "user:*".into(),
        kind: ObjectKind::Collection,
    };
    let mut request = BrowseRequest {
        limit: 300,
        ..Default::default()
    };
    let mut seen = std::collections::HashSet::new();
    loop {
        let page = block(conn.browse(&users, &request)).expect("browse");
        for row in &page.rows {
            assert!(seen.insert(row[0].to_string()), "a key came twice");
        }
        if !page.more {
            break;
        }
        request.offset = seen.len() as u64;
        request.seek_after = page.last_key;
    }
    assert_eq!(seen.len(), 2500);

    // Filters on TTL; values of collections as JSON.
    let all = ObjectRef {
        name: "*".into(),
        ..users.clone()
    };
    let expiring = BrowseRequest {
        limit: 10,
        filters: vec![Filter::new("ttl", FilterOp::IsNotNull, Value::Null)],
        ..Default::default()
    };
    // A sparse filter can end a page short; the pages together hold the one match.
    let mut request = expiring.clone();
    let mut found = Vec::new();
    loop {
        let page = block(conn.browse(&all, &request)).expect("browse");
        found.extend(page.rows);
        if !page.more {
            break;
        }
        request.seek_after = page.last_key;
    }
    assert_eq!(found.len(), 1);
    assert_eq!(found[0][0], Value::text("user:7"));
    let cart = BrowseRequest {
        limit: 10,
        raw_where: Some("cart:*".into()),
        ..Default::default()
    };
    let page = block(conn.browse(&all, &cart)).expect("browse");
    assert_eq!(page.rows[0][1], Value::text("hash"));
    assert_eq!(page.rows[0][3], Value::Int(2));
    assert!(matches!(&page.rows[0][4], Value::Json(j) if j.contains("\"apples\":\"3\"")));
    assert_eq!(
        block(conn.count(&users, &BrowseRequest::default(), true)).expect("count"),
        2500
    );

    // Edits.
    let key = |k: &str| vec![("key".to_string(), Value::text(k))];
    let edits = [
        RowEdit::Update {
            key: key("user:1"),
            changes: vec![
                ("value".into(), Value::text("changed")),
                ("ttl".into(), Value::Int(500)),
            ],
        },
        RowEdit::Insert {
            values: vec![
                ("key".into(), Value::text("fresh")),
                ("value".into(), Value::text("v")),
            ],
        },
        RowEdit::Delete { key: key("user:2") },
    ];
    assert_eq!(block(conn.apply_edits(&all, &edits)).expect("edits"), 3);
    let rows = run(&conn, "GET user:1", db);
    assert_eq!(rows[0][0], Value::text("changed"));
    let rows = run(&conn, "EXISTS user:2 fresh", db);
    assert_eq!(rows[0][0], Value::Int(1));
    let bad = [RowEdit::Update {
        key: key("cart:1"),
        changes: vec![("value".into(), Value::text("x"))],
    }];
    assert!(block(conn.apply_edits(&all, &bad)).is_err());

    // Replies.
    let rows = run(&conn, "HGETALL cart:1", db);
    assert_eq!(rows.len(), 2);
    assert!(block(conn.execute("SUBSCRIBE x", &ExecuteOptions::default())).is_err());
    run(&conn, "FLUSHDB", db);
}

#[test]
fn live_keeps_edits_whole_and_the_session_in_step() {
    let Some(conn) = live() else {
        return;
    };
    let db = 10;
    run(&conn, "FLUSHDB", db);
    run(&conn, "SET a 1\nSET b 2\nSET kept v\nEXPIRE kept 900", db);
    let all = ObjectRef {
        namespace: vec![db.to_string()],
        name: ALL_KEYS.into(),
        kind: ObjectKind::Collection,
    };
    let key = |k: &str| vec![("key".to_string(), Value::text(k))];

    // A bad TTL on one key stops the whole set before anything changes.
    let mixed = [
        RowEdit::Update {
            key: key("a"),
            changes: vec![("value".into(), Value::text("changed"))],
        },
        RowEdit::Update {
            key: key("b"),
            changes: vec![("ttl".into(), Value::Int(-5))],
        },
    ];
    assert!(block(conn.apply_edits(&all, &mixed)).is_err());
    assert_eq!(run(&conn, "GET a", db)[0][0], Value::text("1"));
    // The same key twice, and a rename onto a key that exists, are refused.
    let twice = [
        RowEdit::Insert {
            values: vec![
                ("key".into(), Value::text("n")),
                ("value".into(), Value::text("1")),
            ],
        },
        RowEdit::Insert {
            values: vec![
                ("key".into(), Value::text("n")),
                ("value".into(), Value::text("2")),
            ],
        },
    ];
    assert!(block(conn.apply_edits(&all, &twice)).is_err());
    assert_eq!(run(&conn, "EXISTS n", db)[0][0], Value::Int(0));
    let onto = [RowEdit::Update {
        key: key("a"),
        changes: vec![("key".into(), Value::text("b"))],
    }];
    assert!(block(conn.apply_edits(&all, &onto)).is_err());
    // A new TTL and a new value in one row: the TTL wins.
    let both = [RowEdit::Update {
        key: key("b"),
        changes: vec![
            ("ttl".into(), Value::Int(300)),
            ("value".into(), Value::text("3")),
        ],
    }];
    assert_eq!(block(conn.apply_edits(&all, &both)).expect("edit"), 1);
    match &run(&conn, "TTL b", db)[0][0] {
        Value::Int(n) => assert!((250..=300).contains(n), "{n}"),
        other => panic!("{other:?}"),
    }
    let huge = [RowEdit::Update {
        key: key("b"),
        changes: vec![("ttl".into(), Value::Int(i64::MAX))],
    }];
    assert!(block(conn.apply_edits(&all, &huge)).is_err());
    // A new value keeps the key's TTL.
    let value = [RowEdit::Update {
        key: key("kept"),
        changes: vec![("value".into(), Value::text("w"))],
    }];
    assert_eq!(block(conn.apply_edits(&all, &value)).expect("edit"), 1);
    match &run(&conn, "TTL kept", db)[0][0] {
        Value::Int(n) => assert!(*n > 800, "{n}"),
        other => panic!("{other:?}"),
    }

    // A SELECT inside MULTI does not move later statements to another database, and a
    // MULTI left open is discarded rather than taking the next statement's SELECT.
    run(&conn, "MULTI\nSELECT 3\nDISCARD", db);
    run(&conn, "SET here 1", db);
    assert_eq!(run(&conn, "EXISTS here", db)[0][0], Value::Int(1));
    run(&conn, "MULTI", db);
    let options = ExecuteOptions {
        namespace: Some(vec![(db + 1).to_string()]),
        ..Default::default()
    };
    assert!(block(conn.execute("SET elsewhere 1", &options)).is_err());
    assert_eq!(run(&conn, "EXISTS elsewhere", db)[0][0], Value::Int(0));

    // Paging goes on correctly after a key of the last page is deleted.
    let mut script = String::new();
    for i in 0..3000 {
        script.push_str(&format!("SET page:{i} x\n"));
    }
    run(&conn, &script, db);
    let pages = ObjectRef {
        name: "page:*".into(),
        ..all.clone()
    };
    let mut request = BrowseRequest {
        limit: 250,
        ..Default::default()
    };
    let mut seen = std::collections::HashSet::new();
    let mut deleted = None;
    loop {
        let page = block(conn.browse(&pages, &request)).expect("browse");
        for row in &page.rows {
            seen.insert(row[0].to_string());
        }
        if deleted.is_none()
            && let Some(row) = page.rows.get(10)
        {
            let name = row[0].to_string();
            run(&conn, &format!("DEL {name}"), db);
            deleted = Some(name);
        }
        if !page.more {
            break;
        }
        request.seek_after = page.last_key;
    }
    assert_eq!(seen.len(), 3000, "every key once, the deleted one included");

    // Stop ends a command that waits, and the next statement runs on a new connection.
    let stop = conn.cancel_handle().expect("stop");
    let slow = std::thread::scope(|scope| {
        let running = scope.spawn(|| {
            let options = ExecuteOptions {
                namespace: Some(vec![db.to_string()]),
                ..Default::default()
            };
            block(conn.execute("BLPOP nothing 30", &options)).err()
        });
        std::thread::sleep(Duration::from_millis(300));
        block(stop.cancel()).expect("stop");
        running.join().ok().flatten()
    });
    assert!(matches!(slow, Some(Error::Cancelled)), "{slow:?}");
    assert_eq!(run(&conn, "PING", db)[0][0], Value::text("PONG"));
    // A Stop after the statement ended does not break the next one.
    block(stop.cancel()).expect("stop");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(run(&conn, "PING", db)[0][0], Value::text("PONG"));
    run(&conn, "FLUSHDB", db);
}

#[test]
fn live_takes_the_password_from_the_form() {
    let Some(url) = std::env::var("DELTOS_TEST_REDIS_URL").ok() else {
        return;
    };
    // Only on a server with no password of its own, where AUTH with an unknown user fails.
    let config = ConnectionConfig {
        url: Some(url),
        user: "nobody".into(),
        password: Some("wrong".into()),
        ..Default::default()
    };
    let result = block(RedisConnection::open(&config));
    assert!(
        result.is_err(),
        "the form's user and password were not sent"
    );

    // The form's fields with the default TLS setting open at once on a plain server.
    let Ok((_, fields)) = crate::parse_url(config.url.as_deref().unwrap_or_default()) else {
        panic!("test URL");
    };
    let fields = ConnectionConfig {
        url: None,
        database: String::new(),
        ..fields
    };
    let started = std::time::Instant::now();
    block(RedisConnection::open(&fields)).expect("open");
    assert!(started.elapsed() < Duration::from_secs(5));
}
