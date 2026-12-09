use deltos_data::{
    Column, DriverKind, ForeignKey, ForeignKeyAction, Index, ObjectInfo, ObjectKind, ObjectRef,
    ValueKind,
};

use super::*;
use crate::snapshot::{SchemaSnapshot, SnapshotObject};

fn ns(schema: &str) -> Vec<String> {
    vec!["app".into(), schema.into()]
}

fn col(name: &str, ty: &str) -> Column {
    Column {
        nullable: Some(true),
        ..Column::new(name, ty, ValueKind::Text)
    }
}

fn id() -> Column {
    Column {
        primary_key: Some(0),
        nullable: Some(false),
        ..Column::new("id", "integer", ValueKind::Int)
    }
}

fn pk_index(table: &str) -> Index {
    Index {
        name: format!("{table}_pkey"),
        columns: vec!["id".into()],
        unique: true,
        primary: true,
        method: None,
        constraint: true,
    }
}

fn index(name: &str, columns: &[&str], unique: bool) -> Index {
    Index {
        name: name.into(),
        columns: columns.iter().map(|c| c.to_string()).collect(),
        unique,
        primary: false,
        method: None,
        constraint: false,
    }
}

fn fk(name: &str, column: &str, namespace: &[String], target: &str) -> ForeignKey {
    ForeignKey {
        name: name.into(),
        columns: vec![column.into()],
        target: ObjectRef {
            namespace: namespace.to_vec(),
            name: target.into(),
            kind: ObjectKind::Table,
        },
        target_columns: vec!["id".into()],
        on_delete: ForeignKeyAction::NoAction,
        on_update: ForeignKeyAction::NoAction,
    }
}

struct Side {
    snapshot: SchemaSnapshot,
}

impl Side {
    fn new(kind: DriverKind, namespace: Vec<String>) -> Self {
        let version = match kind {
            DriverKind::Sqlite => "SQLite 3.45.1",
            DriverKind::Mysql => "8.4.0",
            _ => "PostgreSQL 16.2",
        };
        Self {
            snapshot: SchemaSnapshot::new(kind, version, "side", &namespace),
        }
    }

    fn pg(schema: &str) -> Self {
        Self::new(DriverKind::Postgres, ns(schema))
    }

    fn table(
        mut self,
        name: &str,
        columns: Vec<Column>,
        indexes: Vec<Index>,
        keys: Vec<ForeignKey>,
    ) -> Self {
        let mut all = vec![pk_index(name)];
        all.extend(indexes);
        self.snapshot.objects.push(SnapshotObject {
            object: ObjectRef {
                namespace: self.snapshot.namespace.clone(),
                name: name.into(),
                kind: ObjectKind::Table,
            },
            info: ObjectInfo {
                columns,
                indexes: all,
                foreign_keys: keys,
                ..Default::default()
            },
        });
        self
    }

    fn object(mut self, name: &str, kind: ObjectKind, info: ObjectInfo) -> Self {
        self.snapshot.objects.push(SnapshotObject {
            object: ObjectRef {
                namespace: self.snapshot.namespace.clone(),
                name: name.into(),
                kind,
            },
            info,
        });
        self
    }
}

fn run(source: &Side, target: &Side) -> SchemaDiff {
    compare(
        &source.snapshot,
        &target.snapshot,
        CompareOptions::default(),
    )
}

fn position(diff: &SchemaDiff, needle: &str) -> usize {
    diff.statements
        .iter()
        .position(|s| s.contains(needle))
        .unwrap_or_else(|| panic!("no statement with {needle:?} in {:#?}", diff.statements))
}

#[test]
fn the_same_schema_has_nothing_to_do() {
    let make = |schema: &str| {
        Side::pg(schema).table(
            "users",
            vec![id(), col("email", "text")],
            vec![index("users_email_key", &["email"], true)],
            vec![],
        )
    };
    let diff = run(&make("public"), &make("public"));
    assert!(diff.is_same(), "{diff:#?}");
    assert!(diff.statements.is_empty());
    assert_eq!(diff.objects.len(), 1);
}

#[test]
fn columns_are_added_changed_and_dropped() {
    let source = Side::pg("public").table(
        "users",
        vec![id(), col("email", "varchar(255)"), col("name", "text")],
        vec![],
        vec![],
    );
    let target = Side::pg("public").table(
        "users",
        vec![id(), col("email", "varchar(100)"), col("legacy", "text")],
        vec![],
        vec![],
    );
    let diff = run(&source, &target);
    let users = &diff.objects[0];
    assert_eq!(users.change, Change::Changed);
    let parts: Vec<(Change, &str)> = users
        .details
        .iter()
        .map(|d| (d.change, d.name.as_str()))
        .collect();
    assert!(parts.contains(&(Change::Changed, "email")), "{parts:?}");
    assert!(parts.contains(&(Change::Added, "name")), "{parts:?}");
    assert!(parts.contains(&(Change::Removed, "legacy")), "{parts:?}");
    let script = diff.script("dev", "prod");
    assert!(script.contains("ADD COLUMN \"name\" text"), "{script}");
    assert!(script.contains("DROP COLUMN \"legacy\""), "{script}");
    assert!(script.contains("varchar(255)"), "{script}");
    assert!(script.starts_with("-- Turns prod into dev."), "{script}");
}

#[test]
fn indexes_match_by_columns_not_names() {
    let source = Side::pg("public").table(
        "t",
        vec![id(), col("a", "text"), col("b", "text")],
        vec![index("ix_a", &["a"], false), index("t_b_key", &["b"], true)],
        vec![],
    );
    let target = Side::pg("public").table(
        "t",
        vec![id(), col("a", "text"), col("b", "text")],
        vec![
            index("t_a_idx", &["a"], false),
            index("t_b_idx", &["b"], false),
        ],
        vec![],
    );
    let diff = run(&source, &target);
    let names: Vec<(Change, &str)> = diff.objects[0]
        .details
        .iter()
        .map(|d| (d.change, d.name.as_str()))
        .collect();
    // `a` is covered under another name; `b` turned unique.
    assert_eq!(
        names,
        vec![(Change::Removed, "t_b_idx"), (Change::Added, "t_b_key")]
    );
    assert!(position(&diff, "DROP INDEX") < position(&diff, "CREATE UNIQUE INDEX"));
}

#[test]
fn new_tables_come_before_the_tables_that_refer_to_them() {
    let source = Side::pg("public")
        .table(
            "orders",
            vec![id(), col("user_id", "integer")],
            vec![],
            vec![fk("orders_user_id_fkey", "user_id", &ns("public"), "users")],
        )
        .table("users", vec![id()], vec![], vec![]);
    let target = Side::pg("public");
    let diff = run(&source, &target);
    assert!(
        position(&diff, "CREATE TABLE \"public\".\"users\"")
            < position(&diff, "CREATE TABLE \"public\".\"orders\"")
    );
    assert!(diff.objects.iter().all(|o| o.change == Change::Added));
}

#[test]
fn a_cycle_of_new_tables_adds_its_keys_last() {
    let source = Side::pg("public")
        .table(
            "a",
            vec![id(), col("b_id", "integer")],
            vec![],
            vec![fk("a_b_id_fkey", "b_id", &ns("public"), "b")],
        )
        .table(
            "b",
            vec![id(), col("a_id", "integer")],
            vec![],
            vec![fk("b_a_id_fkey", "a_id", &ns("public"), "a")],
        );
    let diff = run(&source, &Side::pg("public"));
    let creates = diff
        .statements
        .iter()
        .filter(|s| s.starts_with("CREATE TABLE"))
        .count();
    assert_eq!(creates, 2, "{:#?}", diff.statements);
    let key = position(&diff, "a_b_id_fkey");
    assert!(
        key > position(&diff, "CREATE TABLE \"public\".\"b\""),
        "{:#?}",
        diff.statements
    );
    assert!(
        diff.statements[key].starts_with("ALTER TABLE"),
        "{:#?}",
        diff.statements
    );
}

#[test]
fn keys_that_go_away_are_dropped_before_anything_else() {
    let source = Side::pg("public")
        .table("orders", vec![id(), col("note", "text")], vec![], vec![])
        .table("users", vec![id()], vec![], vec![]);
    let target = Side::pg("public")
        .table(
            "orders",
            vec![id(), col("note", "text"), col("user_id", "integer")],
            vec![],
            vec![fk("orders_user_id_fkey", "user_id", &ns("public"), "users")],
        )
        .table("users", vec![id()], vec![], vec![]);
    let diff = run(&source, &target);
    let drop_key = position(&diff, "DROP CONSTRAINT");
    let drop_column = position(&diff, "DROP COLUMN \"user_id\"");
    assert!(drop_key < drop_column, "{:#?}", diff.statements);
    assert_eq!(
        diff.statements
            .iter()
            .filter(|s| s.contains("orders_user_id_fkey"))
            .count(),
        1,
        "{:#?}",
        diff.statements
    );
}

#[test]
fn tables_only_in_the_target_are_kept_unless_asked() {
    let source = Side::pg("public");
    let target = Side::pg("public").table("old", vec![id()], vec![], vec![]);
    let diff = run(&source, &target);
    assert!(diff.statements.is_empty());
    assert_eq!(diff.objects[0].change, Change::Removed);
    assert!(diff.objects[0].notes[0].contains("kept"));
    let diff = compare(
        &source.snapshot,
        &target.snapshot,
        CompareOptions { drop_missing: true },
    );
    assert_eq!(
        diff.statements,
        vec!["DROP TABLE \"public\".\"old\"".to_string()]
    );
}

#[test]
fn statements_name_the_target_schema() {
    let source = Side::pg("dev")
        .table(
            "orders",
            vec![id(), col("user_id", "integer")],
            vec![],
            vec![fk("orders_user_id_fkey", "user_id", &ns("dev"), "users")],
        )
        .table("users", vec![id()], vec![], vec![]);
    let target = Side::pg("prod").table("users", vec![id()], vec![], vec![]);
    let diff = run(&source, &target);
    let script = diff.script("dev", "prod");
    assert!(!script.contains("\"dev\""), "{script}");
    assert!(script.contains("\"prod\".\"orders\""), "{script}");
    assert!(script.contains("REFERENCES \"prod\".\"users\""), "{script}");
}

#[test]
fn sequence_defaults_in_other_schemas_are_the_same() {
    let serial = |schema: &str| Column {
        default: Some(format!("nextval('{schema}.t_id_seq'::regclass)")),
        ..id()
    };
    let source = Side::pg("dev").table("t", vec![serial("dev")], vec![], vec![]);
    let target = Side::pg("prod").table("t", vec![serial("prod")], vec![], vec![]);
    assert!(run(&source, &target).is_same());
}

#[test]
fn a_changed_primary_key_is_reported_not_scripted() {
    let source = Side::pg("public").table(
        "t",
        vec![
            Column {
                primary_key: None,
                ..id()
            },
            Column {
                primary_key: Some(0),
                nullable: Some(false),
                ..col("code", "text")
            },
            col("extra", "text"),
        ],
        vec![],
        vec![],
    );
    let target = Side::pg("public").table("t", vec![id(), col("code", "text")], vec![], vec![]);
    let diff = run(&source, &target);
    let t = &diff.objects[0];
    assert!(t.details.iter().any(|d| d.part == Part::PrimaryKey));
    assert!(t.notes.iter().any(|n| n.contains("primary key")), "{t:#?}");
    // The rest still goes through.
    assert!(
        diff.statements
            .iter()
            .any(|s| s.contains("ADD COLUMN \"extra\"")),
        "{diff:#?}"
    );
}

#[test]
fn different_databases_compare_without_a_script() {
    let source = Side::new(DriverKind::Mysql, vec!["app".into()]).table(
        "t",
        vec![id(), col("n", "int")],
        vec![],
        vec![],
    );
    let target = Side::pg("public").table("t", vec![id()], vec![], vec![]);
    let diff = run(&source, &target);
    assert!(diff.flavor.is_none());
    assert!(diff.statements.is_empty());
    assert_eq!(diff.objects[0].change, Change::Changed);
    assert!(diff.notes[0].contains("No script"), "{:?}", diff.notes);
}

#[test]
fn views_are_compared_but_not_scripted() {
    let view = |sql: &str| ObjectInfo {
        definition: Some(sql.into()),
        ..Default::default()
    };
    let source = Side::pg("public")
        .object(
            "active",
            ObjectKind::View,
            view("SELECT  id FROM users WHERE active"),
        )
        .object("fresh", ObjectKind::View, view("SELECT 1"));
    let target = Side::pg("public").object(
        "active",
        ObjectKind::View,
        view("SELECT id\nFROM users WHERE active;"),
    );
    let diff = run(&source, &target);
    let active = diff.objects.iter().find(|o| o.name == "active").unwrap();
    assert_eq!(active.change, Change::Same);
    let fresh = diff.objects.iter().find(|o| o.name == "fresh").unwrap();
    assert_eq!(fresh.change, Change::Added);
    assert!(diff.statements.is_empty());
}

#[test]
fn sqlite_columns_are_added_in_place() {
    let side = || Side::new(DriverKind::Sqlite, vec!["main".into()]);
    let source = side().table(
        "t",
        vec![id(), col("a", "TEXT"), col("b", "TEXT")],
        vec![],
        vec![],
    );
    let target = side().table("t", vec![id(), col("a", "TEXT")], vec![], vec![]);
    let diff = run(&source, &target);
    assert_eq!(
        diff.statements,
        vec!["ALTER TABLE \"t\" ADD COLUMN \"b\" TEXT".to_string()]
    );
}

#[test]
fn mongo_compares_indexes_and_creates_collections() {
    let side = || Side::new(DriverKind::Mongodb, vec!["shop".into()]);
    let id_index = Index {
        name: "_id_".into(),
        columns: vec!["_id".into()],
        unique: true,
        primary: false,
        method: None,
        constraint: false,
    };
    let info = |indexes: Vec<Index>| ObjectInfo {
        indexes,
        ..Default::default()
    };
    let source = side()
        .object(
            "people",
            ObjectKind::Collection,
            info(vec![id_index.clone(), index("email_1", &["email"], true)]),
        )
        .object(
            "logs",
            ObjectKind::Collection,
            info(vec![id_index.clone(), index("at_1", &["at"], false)]),
        );
    let target = side().object(
        "people",
        ObjectKind::Collection,
        info(vec![id_index, index("name_1", &["name"], false)]),
    );
    let diff = run(&source, &target);
    let script = diff.script("a", "b");
    assert!(script.starts_with("//"), "{script}");
    assert!(script.contains("db.createCollection(\"logs\")"), "{script}");
    assert!(script.contains("createIndexes: \"logs\""), "{script}");
    assert!(script.contains("createIndexes: \"people\""), "{script}");
    assert!(
        script.contains("dropIndexes: \"people\", index: \"name_1\""),
        "{script}"
    );
    assert!(!script.contains("_id_"), "{script}");
}

#[test]
fn mysql_names_match_without_case() {
    let side = || Side::new(DriverKind::Mysql, vec!["app".into()]);
    let source = side().table(
        "Users",
        vec![id(), col("Email", "varchar(10)")],
        vec![],
        vec![],
    );
    let target = side().table(
        "users",
        vec![id(), col("email", "varchar(10)")],
        vec![],
        vec![],
    );
    assert!(run(&source, &target).is_same());
}

#[test]
fn new_tables_filled_from_a_sequence_are_serial_in_the_target_schema() {
    let source = Side::pg("dev").table(
        "t",
        vec![
            Column {
                default: Some("nextval('dev.t_id_seq'::regclass)".into()),
                ..id()
            },
            Column {
                default: Some("'open'::dev.state".into()),
                ..col("state", "dev.state")
            },
        ],
        vec![],
        vec![],
    );
    let diff = run(&source, &Side::pg("prod"));
    let script = diff.script("dev", "prod");
    assert!(script.contains("\"id\" serial NOT NULL"), "{script}");
    assert!(!script.contains("nextval"), "{script}");
    assert!(script.contains("prod.state"), "{script}");
    assert!(
        !script.contains("dev.state") && !script.contains("dev.t_id"),
        "{script}"
    );
    assert!(
        diff.objects[0]
            .notes
            .iter()
            .any(|n| n.contains("must exist in the target")),
        "{:#?}",
        diff.objects[0].notes
    );
}

#[test]
fn dropped_tables_go_after_the_tables_that_refer_to_them() {
    let source = Side::pg("public");
    let target = Side::pg("public")
        .table("a_users", vec![id()], vec![], vec![])
        .table(
            "b_orders",
            vec![id(), col("user_id", "integer")],
            vec![],
            vec![fk(
                "b_orders_user_id_fkey",
                "user_id",
                &ns("public"),
                "a_users",
            )],
        )
        .object(
            "z_report",
            ObjectKind::View,
            ObjectInfo {
                definition: Some("SELECT 1".into()),
                ..Default::default()
            },
        );
    let diff = compare(
        &source.snapshot,
        &target.snapshot,
        CompareOptions { drop_missing: true },
    );
    let drop_key = position(&diff, "DROP CONSTRAINT \"b_orders_user_id_fkey\"");
    let view = position(&diff, "DROP VIEW");
    let orders = position(&diff, "DROP TABLE \"public\".\"b_orders\"");
    let users = position(&diff, "DROP TABLE \"public\".\"a_users\"");
    assert!(
        drop_key < view && view < orders && orders < users,
        "{:#?}",
        diff.statements
    );
}

#[test]
fn dropped_tables_in_a_cycle_lose_their_keys_first() {
    let target = Side::pg("public")
        .table(
            "a",
            vec![id(), col("b_id", "integer")],
            vec![],
            vec![fk("a_b_id_fkey", "b_id", &ns("public"), "b")],
        )
        .table(
            "b",
            vec![id(), col("a_id", "integer")],
            vec![],
            vec![fk("b_a_id_fkey", "a_id", &ns("public"), "a")],
        );
    let diff = compare(
        &Side::pg("public").snapshot,
        &target.snapshot,
        CompareOptions { drop_missing: true },
    );
    let first_drop = position(&diff, "DROP TABLE");
    assert!(position(&diff, "DROP CONSTRAINT \"a_b_id_fkey\"") < first_drop);
    assert!(position(&diff, "DROP CONSTRAINT \"b_a_id_fkey\"") < first_drop);
}

#[test]
fn keys_existing_tables_gain_come_after_every_alter() {
    // `a` gains a key to a column `b` only gains further down the script.
    let source = Side::pg("public")
        .table(
            "a",
            vec![id(), col("code", "text")],
            vec![],
            vec![ForeignKey {
                target_columns: vec!["code".into()],
                ..fk("a_code_fkey", "code", &ns("public"), "b")
            }],
        )
        .table(
            "b",
            vec![id(), col("code", "text")],
            vec![index("b_code_key", &["code"], true)],
            vec![],
        );
    let target = Side::pg("public")
        .table("a", vec![id(), col("code", "text")], vec![], vec![])
        .table("b", vec![id()], vec![], vec![]);
    let diff = run(&source, &target);
    let key = position(&diff, "a_code_fkey");
    assert!(
        key > position(&diff, "ADD COLUMN \"code\""),
        "{:#?}",
        diff.statements
    );
    assert!(
        key > position(&diff, "b_code_key"),
        "{:#?}",
        diff.statements
    );
}

#[test]
fn new_sqlite_tables_are_made_from_their_definition() {
    let side = || Side::new(DriverKind::Sqlite, vec!["main".into()]);
    let definition = "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT CHECK (a <> ''), b TEXT UNIQUE);\n\n\
        CREATE INDEX t_a ON t (a) WHERE a IS NOT NULL;\n\n\
        CREATE TRIGGER t_touch AFTER UPDATE ON t BEGIN SELECT 1; END;";
    let source = side().object(
        "t",
        ObjectKind::Table,
        ObjectInfo {
            columns: vec![id(), col("a", "TEXT"), col("b", "TEXT")],
            indexes: vec![
                index("sqlite_autoindex_t_1", &["b"], true),
                index("t_a", &["a"], false),
            ],
            definition: Some(definition.into()),
            ..Default::default()
        },
    );
    let diff = run(&source, &side());
    assert_eq!(diff.statements.len(), 3, "{:#?}", diff.statements);
    assert!(diff.statements[0].contains("CHECK (a <> '')"));
    assert!(diff.statements[1].contains("WHERE a IS NOT NULL"));
    assert!(diff.statements[2].starts_with("CREATE TRIGGER"));
    assert!(
        !diff
            .statements
            .iter()
            .any(|s| s.contains("sqlite_autoindex"))
    );
}

#[test]
fn sqlite_never_names_a_new_index_as_its_own() {
    let side = || Side::new(DriverKind::Sqlite, vec!["main".into()]);
    let source = side().table(
        "t",
        vec![id(), col("b", "TEXT")],
        vec![index("sqlite_autoindex_t_1", &["b"], true)],
        vec![],
    );
    let target = side().table("t", vec![id(), col("b", "TEXT")], vec![], vec![]);
    let diff = run(&source, &target);
    assert!(!diff.statements.is_empty());
    assert!(
        !diff
            .statements
            .iter()
            .any(|s| s.contains("sqlite_autoindex")),
        "{:#?}",
        diff.statements
    );
}

#[test]
fn index_methods_and_partial_sqlite_indexes_differ() {
    let pg = |schema: &str, method: &str, definition: bool| {
        Side::pg(schema).object(
            "t",
            ObjectKind::Table,
            ObjectInfo {
                columns: vec![id(), col("tags", "jsonb")],
                indexes: vec![
                    pk_index("t"),
                    Index {
                        method: Some(method.into()),
                        ..index("t_tags_idx", &["tags"], false)
                    },
                ],
                definition: definition.then(|| {
                    format!(
                        "CREATE TABLE {schema}.t (\n    id integer NOT NULL\n);\n\n\
                         CREATE INDEX t_tags_idx ON {schema}.t USING {method} (tags jsonb_path_ops) WHERE (tags IS NOT NULL);"
                    )
                }),
                ..Default::default()
            },
        )
    };
    let diff = run(&pg("dev", "gin", true), &pg("prod", "btree", true));
    assert!(!diff.is_same());
    assert!(
        diff.statements.iter().any(|s| s
            == "CREATE INDEX \"t_tags_idx\" ON \"prod\".\"t\" USING gin (tags jsonb_path_ops) WHERE (tags IS NOT NULL)"),
        "{:#?}",
        diff.statements
    );
    // Once applied, the two compare the same.
    assert!(run(&pg("dev", "gin", true), &pg("prod", "gin", true)).is_same());
    // Without the statement, the target's index stays and a note says why.
    let diff = run(&pg("dev", "gin", false), &pg("prod", "btree", false));
    assert!(
        !diff.statements.iter().any(|s| s.contains("DROP INDEX")),
        "{:#?}",
        diff.statements
    );
    assert!(diff.objects[0].notes.iter().any(|n| n.contains("by hand")));

    let side = || Side::new(DriverKind::Sqlite, vec!["main".into()]);
    let with = |sql: &str| {
        side().object(
            "t",
            ObjectKind::Table,
            ObjectInfo {
                columns: vec![id(), col("a", "TEXT")],
                indexes: vec![index("t_a", &["a"], false)],
                definition: Some(format!(
                    "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT);\n\n{sql};"
                )),
                ..Default::default()
            },
        )
    };
    let partial = with("CREATE INDEX t_a ON t (a) WHERE a IS NOT NULL");
    let plain = with("CREATE INDEX t_a ON t (a)");
    let renamed = with("CREATE INDEX other ON t (a) WHERE a IS NOT NULL");
    assert!(!run(&partial, &plain).is_same());
    assert!(run(&partial, &renamed).is_same());
    let diff = run(&partial, &plain);
    assert!(
        diff.statements
            .iter()
            .any(|s| s.contains("WHERE a IS NOT NULL")),
        "{:#?}",
        diff.statements
    );
}

#[test]
fn a_new_not_null_column_without_a_default_is_flagged() {
    let source = Side::pg("public").table(
        "t",
        vec![
            id(),
            Column {
                nullable: Some(false),
                ..col("a", "text")
            },
        ],
        vec![],
        vec![],
    );
    let target = Side::pg("public").table("t", vec![id()], vec![], vec![]);
    let diff = run(&source, &target);
    assert!(
        diff.objects[0]
            .notes
            .iter()
            .any(|n| n.contains("NOT NULL without a default")),
        "{:#?}",
        diff.objects[0].notes
    );
}

#[test]
fn mysql_collation_changes_are_reported() {
    let side = |collation: &str| {
        Side::new(DriverKind::Mysql, vec!["app".into()]).object(
            "t",
            ObjectKind::Table,
            ObjectInfo {
                columns: vec![id(), col("a", "varchar(10)")],
                indexes: vec![pk_index("t")],
                definition: Some(format!(
                    "CREATE TABLE `t` (\n  `id` int NOT NULL,\n  `a` varchar(10) COLLATE {collation} DEFAULT NULL,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB"
                )),
                ..Default::default()
            },
        )
    };
    let diff = run(&side("utf8mb4_bin"), &side("utf8mb4_general_ci"));
    assert!(!diff.is_same());
    assert!(diff.statements.is_empty(), "{:#?}", diff.statements);
    assert!(
        diff.objects[0]
            .notes
            .iter()
            .any(|n| n.contains("collation"))
    );
}

#[test]
fn keys_of_new_tables_wait_for_columns_existing_tables_gain() {
    let source = Side::pg("public")
        .table(
            "a",
            vec![id(), col("code", "text")],
            vec![],
            vec![ForeignKey {
                target_columns: vec!["code".into()],
                ..fk("a_code_fkey", "code", &ns("public"), "b")
            }],
        )
        .table(
            "b",
            vec![id(), col("code", "text")],
            vec![index("b_code_key", &["code"], true)],
            vec![],
        );
    let target = Side::pg("public").table("b", vec![id()], vec![], vec![]);
    let diff = run(&source, &target);
    let create = position(&diff, "CREATE TABLE \"public\".\"a\"");
    assert!(!diff.statements[create].contains("REFERENCES"));
    let key = position(&diff, "a_code_fkey");
    assert!(
        key > position(&diff, "b_code_key"),
        "{:#?}",
        diff.statements
    );
}

#[test]
fn plain_text_defaults_keep_the_schema_name() {
    let source = Side::pg("app").table(
        "t",
        vec![
            id(),
            Column {
                default: Some("'app.example.com'::text".into()),
                ..col("host", "text")
            },
        ],
        vec![],
        vec![],
    );
    let diff = run(&source, &Side::pg("prod"));
    assert!(
        diff.script("app", "prod").contains("'app.example.com'"),
        "{:#?}",
        diff.statements
    );
}

#[test]
fn mysql_fulltext_and_mongo_text_indexes_keep_their_kind() {
    let mysql = |method: Option<&str>| {
        let mut side = Side::new(DriverKind::Mysql, vec!["app".into()]);
        if let Some(m) = method {
            side = side.table(
                "t",
                vec![id(), col("body", "text")],
                vec![Index {
                    method: Some(m.into()),
                    ..index("t_body", &["body"], false)
                }],
                vec![],
            );
        }
        side
    };
    let diff = run(&mysql(Some("FULLTEXT")), &mysql(None));
    assert!(
        diff.statements
            .iter()
            .any(|s| s.starts_with("CREATE FULLTEXT INDEX `t_body`")),
        "{:#?}",
        diff.statements
    );
    assert!(run(&mysql(Some("FULLTEXT")), &mysql(Some("FULLTEXT"))).is_same());
    assert!(run(&mysql(Some("BTREE")), &mysql(Some("BTREE"))).is_same());
}

#[test]
fn postgres_generated_columns_are_not_written_as_defaults() {
    let source = Side::pg("public").object(
        "t",
        ObjectKind::Table,
        ObjectInfo {
            columns: vec![
                id(),
                col("a", "integer"),
                Column {
                    default: Some("(a * 2)".into()),
                    ..col("b", "integer")
                },
            ],
            indexes: vec![pk_index("t")],
            definition: Some(
                "CREATE TABLE public.t (\n    id integer NOT NULL,\n    a integer,\n    b integer GENERATED ALWAYS AS ((a * 2)) STORED\n);"
                    .into(),
            ),
            ..Default::default()
        },
    );
    let diff = run(&source, &Side::pg("public"));
    assert!(diff.statements.is_empty(), "{:#?}", diff.statements);
    assert!(diff.objects[0].notes[0].contains("generated columns"));
    assert_eq!(
        postgres_generated("    \"we\"\"ird\" int GENERATED ALWAYS AS (1) STORED,"),
        ["we\"ird".to_string()].into_iter().collect()
    );
}

#[test]
fn mongo_text_indexes_over_several_keys_are_left_to_the_person() {
    let mongo = |method: Option<&str>, columns: &[&str]| {
        let mut side = Side::new(DriverKind::Mongodb, vec!["app".into()]);
        side.snapshot.objects.push(SnapshotObject {
            object: ObjectRef {
                namespace: vec!["app".into()],
                name: "c".into(),
                kind: ObjectKind::Collection,
            },
            info: ObjectInfo {
                indexes: method
                    .map(|m| Index {
                        method: Some(m.into()),
                        ..index("c_idx", columns, false)
                    })
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        });
        side
    };
    let diff = run(&mongo(Some("text"), &["_fts", "_ftsx"]), &mongo(None, &[]));
    assert!(diff.statements.is_empty(), "{:#?}", diff.statements);
    let diff = run(&mongo(Some("2dsphere"), &["loc"]), &mongo(None, &[]));
    assert!(
        diff.statements[0].contains("key: {\"loc\": \"2dsphere\"}"),
        "{:#?}",
        diff.statements
    );
}
