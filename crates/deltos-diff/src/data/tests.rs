use super::*;

/// Rows served from memory in pages of a fixed size.
struct Memory {
    columns: Arc<[Column]>,
    rows: Vec<Row>,
    page: usize,
    at: usize,
}

impl Memory {
    fn new(columns: &[(&str, ValueKind)], rows: Vec<Vec<Value>>, page: usize) -> Self {
        Self {
            columns: columns
                .iter()
                .map(|(n, k)| Column::new(*n, "t", *k))
                .collect::<Vec<_>>()
                .into(),
            rows: rows.into_iter().map(Vec::into_boxed_slice).collect(),
            page,
            at: 0,
        }
    }
}

impl RowSource for Memory {
    fn next_page(&mut self) -> BoxFuture<'_, Result<Option<Page>>> {
        Box::pin(async move {
            if self.at >= self.rows.len() && self.at > 0 {
                return Ok(None);
            }
            let end = (self.at + self.page).min(self.rows.len());
            let rows = self.rows[self.at..end].to_vec();
            self.at = end.max(1);
            Ok(Some(Page {
                columns: self.columns.clone(),
                rows,
            }))
        })
    }
}

fn i(n: i64) -> Value {
    Value::Int(n)
}

fn t(s: &str) -> Value {
    Value::text(s)
}

const COLS: &[(&str, ValueKind)] = &[("id", ValueKind::Int), ("name", ValueKind::Text)];

fn options() -> DataDiffOptions {
    DataDiffOptions {
        key: vec!["id".into()],
        ignore: Vec::new(),
        documents: false,
    }
}

fn run(
    mut a: Memory,
    mut b: Memory,
    options: &DataDiffOptions,
) -> Result<(DataSummary, Vec<RowChange>)> {
    let mut changes = Vec::new();
    let summary = futures::executor::block_on(compare(
        &mut a,
        &mut b,
        options,
        &mut |c| {
            changes.push(c);
            Ok(())
        },
        &mut |_| true,
    ))?;
    Ok((summary, changes))
}

#[test]
fn finds_missing_extra_and_changed_rows_across_pages() {
    let source = Memory::new(
        COLS,
        vec![
            vec![i(1), t("a")],
            vec![i(2), t("b")],
            vec![i(4), t("d")],
            vec![i(5), t("e")],
            vec![i(7), t("g")],
        ],
        2,
    );
    let target = Memory::new(
        COLS,
        vec![
            vec![i(1), t("a")],
            vec![i(3), t("c")],
            vec![i(4), t("D")],
            vec![i(5), t("e")],
            vec![i(6), t("f")],
        ],
        3,
    );
    let (summary, changes) = run(source, target, &options()).unwrap();
    assert_eq!(
        (
            summary.same,
            summary.changed,
            summary.missing,
            summary.extra
        ),
        (2, 1, 2, 2)
    );
    assert_eq!((summary.source_rows, summary.target_rows), (5, 5));
    let keys: Vec<(char, i64)> = changes
        .iter()
        .map(|c| {
            let kind = match c {
                RowChange::Missing { .. } => '+',
                RowChange::Extra { .. } => '-',
                RowChange::Changed { .. } => '~',
            };
            let Value::Int(n) = c.key()[0].value else {
                panic!()
            };
            (kind, n)
        })
        .collect();
    assert_eq!(keys, [('+', 2), ('-', 3), ('~', 4), ('-', 6), ('+', 7)]);
    let RowChange::Changed {
        changes: cols,
        values,
        ..
    } = &changes[2]
    else {
        panic!()
    };
    assert_eq!(cols[0].column, "name");
    assert_eq!((&cols[0].before, &cols[0].after), (&t("D"), &t("d")));
    assert_eq!(
        (values[1].name.as_str(), &values[1].value),
        ("name", &t("d"))
    );
    let RowChange::Missing { values, .. } = &changes[0] else {
        panic!()
    };
    let values: Vec<(&str, &Value)> = values.iter().map(|f| (f.name.as_str(), &f.value)).collect();
    assert_eq!(values, [("id", &i(2)), ("name", &t("b"))]);
    assert_eq!(changes[0].key()[0].kind, ValueKind::Int);
}

#[test]
fn empty_sides() {
    let (summary, _) = run(
        Memory::new(COLS, vec![], 10),
        Memory::new(COLS, vec![], 10),
        &options(),
    )
    .unwrap();
    assert_eq!(summary.differences(), 0);
    let (summary, changes) = run(
        Memory::new(COLS, vec![vec![i(1), t("a")]], 10),
        Memory::new(&[], vec![], 10),
        &options(),
    )
    .unwrap();
    assert_eq!(summary.missing, 1);
    assert_eq!(changes.len(), 1);
}

#[test]
fn a_key_out_of_order_or_repeated_stops_the_comparison() {
    let source = Memory::new(COLS, vec![vec![i(2), t("a")], vec![i(1), t("b")]], 10);
    let err = run(source, Memory::new(COLS, vec![], 10), &options()).unwrap_err();
    assert!(err.to_string().contains("order"), "{err}");
    let source = Memory::new(COLS, vec![vec![i(1), t("a")], vec![i(1), t("b")]], 1);
    let err = run(source, Memory::new(COLS, vec![], 10), &options()).unwrap_err();
    assert!(err.to_string().contains("not unique"), "{err}");
    let err = run(
        Memory::new(COLS, vec![vec![i(1), t("a")]], 1),
        Memory::new(COLS, vec![], 1),
        &DataDiffOptions {
            key: vec!["nope".into()],
            ..options()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("no column nope"), "{err}");
}

#[test]
fn rows_without_a_key_are_counted_and_left_out() {
    let source = Memory::new(
        COLS,
        vec![vec![Value::Null, t("x")], vec![i(1), t("a")]],
        10,
    );
    let target = Memory::new(COLS, vec![vec![i(1), t("a")]], 10);
    let (summary, changes) = run(source, target, &options()).unwrap();
    assert_eq!(summary.null_keys, 1);
    assert_eq!(summary.same, 1);
    assert!(changes.is_empty());
}

#[test]
fn columns_on_one_side_are_listed_or_compared_as_null_for_documents() {
    let source = Memory::new(
        &[
            ("id", ValueKind::Int),
            ("a", ValueKind::Text),
            ("b", ValueKind::Text),
        ],
        vec![vec![i(1), t("x"), Value::Null]],
        10,
    );
    let target = Memory::new(
        &[
            ("id", ValueKind::Int),
            ("a", ValueKind::Text),
            ("c", ValueKind::Text),
        ],
        vec![vec![i(1), t("x"), t("z")]],
        10,
    );
    let (summary, _) = run(source, target, &options()).unwrap();
    assert_eq!(summary.same, 1);
    assert_eq!(summary.only_source.iter().collect::<Vec<_>>(), ["b"]);
    assert_eq!(summary.only_target.iter().collect::<Vec<_>>(), ["c"]);

    let source = Memory::new(
        &[("_id", ValueKind::ObjectId), ("a", ValueKind::Text)],
        vec![vec![t("01"), t("x")]],
        10,
    );
    let target = Memory::new(
        &[("_id", ValueKind::ObjectId), ("b", ValueKind::Text)],
        vec![vec![t("01"), t("y")]],
        10,
    );
    let docs = DataDiffOptions {
        key: vec!["_id".into()],
        ignore: Vec::new(),
        documents: true,
    };
    let (summary, changes) = run(source, target, &docs).unwrap();
    assert_eq!(summary.changed, 1);
    let RowChange::Changed { changes, .. } = &changes[0] else {
        panic!()
    };
    let cols: Vec<&str> = changes.iter().map(|c| c.column.as_str()).collect();
    assert_eq!(cols, ["a", "b"]);
}

#[test]
fn ignored_columns_and_composite_keys() {
    let cols = &[
        ("tenant", ValueKind::Text),
        ("n", ValueKind::Decimal),
        ("at", ValueKind::DateTime),
    ];
    let source = Memory::new(
        cols,
        vec![
            vec![t("a"), t("9"), t("2024")],
            vec![t("a"), t("10"), t("2024")],
            vec![t("b"), t("1"), t("2024")],
        ],
        2,
    );
    let target = Memory::new(
        cols,
        vec![
            vec![t("a"), t("9.0"), t("2025")],
            vec![t("a"), t("10"), t("2025")],
            vec![t("b"), t("1.00"), t("2025")],
        ],
        1,
    );
    let options = DataDiffOptions {
        key: vec!["tenant".into(), "n".into()],
        ignore: vec!["at".into()],
        documents: false,
    };
    let (summary, changes) = run(source, target, &options).unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(summary.same, 3);
    assert!(!summary.compared.contains("at"));
}

#[test]
fn progress_can_stop_it() {
    let rows: Vec<Vec<Value>> = (0..5000).map(|n| vec![i(n), t("x")]).collect();
    let mut a = Memory::new(COLS, rows.clone(), 500);
    let mut b = Memory::new(COLS, rows, 700);
    let mut calls = 0;
    let result = futures::executor::block_on(compare(
        &mut a,
        &mut b,
        &options(),
        &mut |_| Ok(()),
        &mut |_| {
            calls += 1;
            false
        },
    ));
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(calls, 1);
}
