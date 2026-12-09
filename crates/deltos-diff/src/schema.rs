//! Two snapshots compared object by object, and the statements that turn the target into
//! the source.
//!
//! Objects are matched by name. For a table in both, its columns are matched by name, and
//! its indexes and foreign keys by what they cover rather than by name, since databases
//! made from the same migrations often name them differently. The result is staged as a
//! [`Draft`] of the target table, exactly as the structure editor stages a hand edit, and
//! [`ddl::plan`] writes the statements; the editor's rules and limits therefore apply
//! here too.
//!
//! The script runs in phases, so each statement finds what it needs:
//!
//! 1. foreign keys that go away (PostgreSQL and MySQL), those of tables about to be
//!    dropped included, so no column or table is still referenced when it is dropped;
//! 2. new tables, a table before the tables whose keys refer to it;
//! 3. changes to existing tables;
//! 4. foreign keys that tables gain, new tables' included (PostgreSQL and MySQL), once
//!    every column and index they need is in place; and new SQLite tables' triggers;
//! 5. views, then tables only in the target, a table after the tables that refer to it,
//!    when [`CompareOptions::drop_missing`] asks for it.
//!
//! What is compared but not scripted is said in notes: a changed primary key, view
//! definitions, MySQL collations, generated columns and `ON UPDATE` clauses, and anything
//! between two different kinds of database. Indexes compare by their columns, uniqueness
//! and access method; in SQLite also by the statement that made them, so a partial or
//! expression index there differs from a plain one. In the other databases a partial or
//! expression index compares by its columns only.

use std::collections::BTreeSet;

use deltos_data::{ObjectKind, ObjectRef};
use deltos_drivers::ddl::{
    self, ColumnDef, Draft, Flavor, ForeignKeyDef, IndexDef, Plan, Staged, TableDef,
};

use deltos_drivers::sql::{Dialect, split_statements};

use crate::snapshot::{SchemaSnapshot, SnapshotObject};

/// How an object or part of one differs, seen from the target: `Added` is in the source
/// only and would be created, `Removed` is in the target only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Change {
    Added,
    Removed,
    Changed,
    Same,
}

impl Change {
    /// The sign shown in front of a line.
    pub fn sign(self) -> &'static str {
        match self {
            Change::Added => "+",
            Change::Removed => "-",
            Change::Changed => "~",
            Change::Same => " ",
        }
    }
}

/// Which part of an object a [`Detail`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part {
    Column,
    Index,
    ForeignKey,
    PrimaryKey,
    /// A view's query.
    Definition,
    /// The object is a table on one side and a view on the other.
    Kind,
}

impl Part {
    pub fn label(self) -> &'static str {
        match self {
            Part::Column => "column",
            Part::Index => "index",
            Part::ForeignKey => "foreign key",
            Part::PrimaryKey => "primary key",
            Part::Definition => "definition",
            Part::Kind => "kind",
        }
    }
}

/// One difference inside an object, with each side written out for reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detail {
    pub change: Change,
    pub part: Part,
    pub name: String,
    /// The target's version; `None` when it has none.
    pub before: Option<String>,
    /// The source's version; `None` when it has none.
    pub after: Option<String>,
}

/// How one object compares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectDiff {
    pub name: String,
    pub kind: ObjectKind,
    pub change: Change,
    pub details: Vec<Detail>,
    /// This object's statements, in the order they appear in the script.
    pub statements: Vec<String>,
    /// What the person should know: what was not scripted and why.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CompareOptions {
    /// Drop tables, views and collections that are only in the target. Off by default:
    /// a migration that deletes data should be asked for.
    pub drop_missing: bool,
}

/// The comparison of two snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SchemaDiff {
    /// Every object of either side, by name, the same ones included.
    pub objects: Vec<ObjectDiff>,
    /// The whole migration in the order it runs.
    pub statements: Vec<String>,
    /// Notes that concern the whole comparison.
    pub notes: Vec<String>,
    /// The flavor the statements are written for; `None` when none could be written.
    pub flavor: Option<Flavor>,
}

impl SchemaDiff {
    /// Objects that differ.
    pub fn differences(&self) -> impl Iterator<Item = &ObjectDiff> {
        self.objects.iter().filter(|o| o.change != Change::Same)
    }

    pub fn is_same(&self) -> bool {
        self.differences().next().is_none()
    }

    /// The migration as one script, each statement ended with a semicolon, with the notes
    /// as comments on top so they travel with it.
    pub fn script(&self, source: &str, target: &str) -> String {
        let comment = if self.flavor == Some(Flavor::Mongo) {
            "//"
        } else {
            "--"
        };
        let mut out = format!("{comment} Turns {target} into {source}.\n");
        let notes: Vec<&String> = self
            .notes
            .iter()
            .chain(self.objects.iter().flat_map(|o| &o.notes))
            .collect();
        let mut seen = BTreeSet::new();
        for note in notes {
            if seen.insert(note.as_str()) {
                out.push_str(&format!("{comment} {}\n", note.replace('\n', " ")));
            }
        }
        out.push('\n');
        for statement in &self.statements {
            out.push_str(statement);
            out.push_str(";\n");
        }
        out
    }
}

/// Compares `source`, the structure wanted, with `target`, the structure to change.
pub fn compare(
    source: &SchemaSnapshot,
    target: &SchemaSnapshot,
    options: CompareOptions,
) -> SchemaDiff {
    let mut diff = SchemaDiff::default();
    let flavor = target.flavor();
    let scriptable = match flavor {
        Some(_) if source.kind == target.kind => flavor,
        Some(_) => {
            diff.notes.push(format!(
                "No script: the source is {} and the target is {}. Structures are compared by name only.",
                source.kind.label(),
                target.kind.label()
            ));
            None
        }
        None => {
            diff.notes.push(format!(
                "Deltos does not write statements for {} yet.",
                target.kind.label()
            ));
            None
        }
    };
    diff.flavor = scriptable;
    let names = flavor.unwrap_or(Flavor::Postgres);
    let ctx = Ctx {
        flavor: scriptable,
        names,
        source,
        target,
    };

    let mut used = vec![false; target.objects.len()];
    let mut pairs = Vec::new();
    let mut added = Vec::new();
    for s in &source.objects {
        let found = target
            .objects
            .iter()
            .enumerate()
            .find(|(i, t)| !used[*i] && names.same_name(&t.object.name, &s.object.name));
        match found {
            Some((i, t)) => {
                used[i] = true;
                pairs.push((s, t));
            }
            None => added.push(s),
        }
    }
    let removed: Vec<&SnapshotObject> = target
        .objects
        .iter()
        .zip(&used)
        .filter(|(_, u)| !**u)
        .map(|(t, _)| t)
        .collect();

    let mut phases = Phases::default();
    for (s, t) in pairs {
        diff.objects.push(ctx.pair(s, t, &mut phases));
    }
    ctx.added(&added, &mut phases, &mut diff.objects);
    ctx.removed(&removed, options, &mut phases, &mut diff.objects);
    diff.objects.sort_by(|a, b| a.name.cmp(&b.name));
    diff.statements = phases.into_script();
    diff
}

#[derive(Default)]
struct Phases {
    drop_keys: Vec<String>,
    create: Vec<String>,
    alter: Vec<String>,
    late_keys: Vec<String>,
    drop: Vec<String>,
}

impl Phases {
    fn into_script(self) -> Vec<String> {
        let mut out = self.drop_keys;
        out.extend(self.create);
        out.extend(self.alter);
        out.extend(self.late_keys);
        out.extend(self.drop);
        out
    }
}

struct Ctx<'a> {
    /// Set when statements can be written.
    flavor: Option<Flavor>,
    /// How names match: the target's rules.
    names: Flavor,
    source: &'a SchemaSnapshot,
    target: &'a SchemaSnapshot,
}

fn is_view(kind: ObjectKind) -> bool {
    matches!(kind, ObjectKind::View | ObjectKind::MaterializedView)
}

fn object_diff(name: &str, kind: ObjectKind, change: Change) -> ObjectDiff {
    ObjectDiff {
        name: name.to_owned(),
        kind,
        change,
        details: Vec::new(),
        statements: Vec::new(),
        notes: Vec::new(),
    }
}

impl Ctx<'_> {
    fn pair(&self, s: &SnapshotObject, t: &SnapshotObject, phases: &mut Phases) -> ObjectDiff {
        let mut out = object_diff(&t.object.name, t.object.kind, Change::Same);
        let (sk, tk) = (s.object.kind, t.object.kind);
        if is_view(sk) != is_view(tk) {
            out.change = Change::Changed;
            out.details.push(Detail {
                change: Change::Changed,
                part: Part::Kind,
                name: t.object.name.clone(),
                before: Some(kind_label(tk).into()),
                after: Some(kind_label(sk).into()),
            });
            out.notes.push(format!(
                "{} is a {} in the target and a {} in the source; change it by hand.",
                t.object.name,
                kind_label(tk),
                kind_label(sk)
            ));
            return out;
        }
        if is_view(tk) {
            let (a, b) = (
                squash(s.info.definition.as_deref().unwrap_or("")),
                squash(t.info.definition.as_deref().unwrap_or("")),
            );
            if a != b {
                out.change = Change::Changed;
                out.details.push(Detail {
                    change: Change::Changed,
                    part: Part::Definition,
                    name: t.object.name.clone(),
                    before: Some(b),
                    after: Some(a),
                });
                out.notes.push(format!(
                    "View {} differs; views are compared but not scripted.",
                    t.object.name
                ));
            }
            return out;
        }
        self.table_pair(s, t, &mut out, phases);
        out
    }

    /// The source's structure for `s`, placed where the target keeps its tables, with keys
    /// that pointed into the source namespace pointing into the target's.
    fn wanted(&self, flavor: Flavor, s: &SnapshotObject) -> TableDef {
        let object = ObjectRef {
            namespace: self.target.namespace.clone(),
            ..s.object.clone()
        };
        let mut def = table_def(flavor, &object, &s.info);
        for key in &mut def.foreign_keys {
            if key.target.namespace == self.source.namespace {
                key.target.namespace = self.target.namespace.clone();
            }
        }
        // Defaults and types that name the source schema name the target's instead:
        // `nextval('src.items_id_seq')` becomes `nextval('tgt.items_id_seq')`.
        if flavor == Flavor::Postgres
            && let (Some(from), Some(to)) = (
                schema_of(&self.source.namespace),
                schema_of(&self.target.namespace),
            )
            && from != to
        {
            for c in &mut def.columns {
                c.type_name = requalify(&c.type_name, from, to, true);
                if let Some(d) = &mut c.default {
                    *d = requalify(d, from, to, false);
                }
            }
        }
        // SQLite reserves `sqlite_autoindex_` names for the indexes it makes itself.
        if matches!(flavor, Flavor::Sqlite { .. }) {
            for index in &mut def.indexes {
                if index
                    .name
                    .to_ascii_lowercase()
                    .starts_with("sqlite_autoindex_")
                {
                    index.name = ddl::index_name(flavor, &def.name, &index.columns, index.unique);
                    index.sql = None;
                }
            }
        }
        def
    }

    /// A PostgreSQL statement from the source with its casts and sequences naming the
    /// target schema; other statements as they are.
    fn requalified(&self, flavor: Flavor, statement: String) -> String {
        match (
            flavor,
            schema_of(&self.source.namespace),
            schema_of(&self.target.namespace),
        ) {
            (Flavor::Postgres, Some(from), Some(to)) if from != to => {
                requalify(&statement, from, to, false)
            }
            _ => statement,
        }
    }

    /// What the person should know about a column that is about to be created.
    fn column_notes(&self, table: &str, c: &ColumnDef, existing: bool, notes: &mut Vec<String>) {
        if let Some(to) = schema_of(&self.target.namespace)
            && named_in_schema(&c.type_name, to)
        {
            notes.push(format!(
                "{table}.{} uses the type {}, which must exist in the target first; types are not scripted.",
                c.name,
                c.type_name.trim()
            ));
        }
        if existing
            && !c.nullable
            && c.default.as_deref().is_none_or(|d| d.trim().is_empty())
            && !c.generated
            && !c.type_name.to_ascii_lowercase().ends_with("serial")
        {
            notes.push(if self.flavor == Some(Flavor::Mysql) {
                format!(
                    "{table}.{} is added as NOT NULL without a default; rows already in {table} get its type's implicit default.",
                    c.name
                )
            } else {
                format!(
                    "{table}.{} is added as NOT NULL without a default; adding it fails if {table} has rows.",
                    c.name
                )
            });
        }
    }

    fn table_pair(
        &self,
        s: &SnapshotObject,
        t: &SnapshotObject,
        out: &mut ObjectDiff,
        phases: &mut Phases,
    ) {
        let flavor = self.flavor.unwrap_or(self.names);
        let current = table_def(flavor, &t.object, &t.info);
        let wanted = self.wanted(flavor, s);
        let names = self.names;
        let schemas = (
            schema_of(&self.source.namespace),
            schema_of(&self.target.namespace),
        );
        let sqlite = matches!(flavor, Flavor::Sqlite { .. });

        // Columns. MongoDB's are a sample of fields, not a structure.
        let mut columns: Vec<Staged<ColumnDef>> = Vec::new();
        let mut taken = vec![false; current.columns.len()];
        let key_before = primary_key(&current.columns);
        let key_after = primary_key(&wanted.columns);
        let key_same = key_before.len() == key_after.len()
            && key_before
                .iter()
                .zip(&key_after)
                .all(|(a, b)| names.same_name(a, b));
        if flavor.columns() {
            for w in &wanted.columns {
                let found = current
                    .columns
                    .iter()
                    .enumerate()
                    .find(|(i, c)| !taken[*i] && names.same_name(&c.name, &w.name));
                match found {
                    Some((i, c)) => {
                        taken[i] = true;
                        let mut same = same_column(flavor, c, w, schemas);
                        let extras = if flavor == Flavor::Mysql {
                            mysql_extras(c, w)
                        } else {
                            None
                        };
                        let mut reported = extras.is_some();
                        if !same && (c.generated || w.generated) {
                            // The planner would write a plain column over the expression.
                            same = true;
                            reported = true;
                            out.notes.push(format!(
                                "{}.{} is a generated column; change it by hand.",
                                t.object.name, c.name
                            ));
                        }
                        if !same
                            && flavor == Flavor::Postgres
                            && w.default.as_deref().is_some_and(|d| d.contains("nextval("))
                            && w.default.as_deref().map(squash) != c.default.as_deref().map(squash)
                        {
                            out.notes.push(format!(
                                "{}.{} takes its default from a sequence, which must exist in the target first; sequences are not scripted.",
                                t.object.name, c.name
                            ));
                        }
                        let mut def = if same { c.clone() } else { w.clone() };
                        // The name as the target has it: a case change alone is no change.
                        def.name = c.name.clone();
                        def.primary_key = c.primary_key;
                        if !same || reported {
                            out.details.push(Detail {
                                change: Change::Changed,
                                part: Part::Column,
                                name: c.name.clone(),
                                before: Some(describe_column(c)),
                                after: Some(describe_column(w)),
                            });
                        }
                        if let Some(extras) = extras {
                            out.notes.push(format!(
                                "{}.{} differs in {extras}; that is reported, not scripted.",
                                t.object.name, c.name
                            ));
                        }
                        columns.push(Staged { from: Some(i), def });
                    }
                    None => {
                        out.details.push(Detail {
                            change: Change::Added,
                            part: Part::Column,
                            name: w.name.clone(),
                            before: None,
                            after: Some(describe_column(w)),
                        });
                        if w.generated {
                            out.notes.push(format!(
                                "{}.{} is a generated column; add it by hand.",
                                t.object.name, w.name
                            ));
                            continue;
                        }
                        let mut def = w.clone();
                        if !key_same {
                            def.primary_key = None;
                        }
                        if flavor == Flavor::Postgres {
                            as_serial(&mut def);
                        }
                        self.column_notes(&t.object.name, &def, true, &mut out.notes);
                        columns.push(Staged { from: None, def });
                    }
                }
            }
            for (i, c) in current.columns.iter().enumerate() {
                if taken[i] {
                    continue;
                }
                out.details.push(Detail {
                    change: Change::Removed,
                    part: Part::Column,
                    name: c.name.clone(),
                    before: Some(describe_column(c)),
                    after: None,
                });
                if c.primary_key.is_some() && !key_same {
                    // Kept: the planner does not change keys, and dropping a key column
                    // would.
                    columns.insert(
                        0,
                        Staged {
                            from: Some(i),
                            def: c.clone(),
                        },
                    );
                }
            }
            if !key_same {
                out.details.push(Detail {
                    change: Change::Changed,
                    part: Part::PrimaryKey,
                    name: "PRIMARY KEY".into(),
                    before: Some(format!("({})", key_before.join(", "))),
                    after: Some(format!("({})", key_after.join(", "))),
                });
                out.notes.push(format!(
                    "The primary key of {} differs, ({}) in the target and ({}) in the source; change it by hand. Its columns are kept.",
                    t.object.name,
                    key_before.join(", "),
                    key_after.join(", ")
                ));
            }
        } else {
            columns = current
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| Staged {
                    from: Some(i),
                    def: c.clone(),
                })
                .collect();
        }

        // Indexes, matched by what they cover and how. The primary key's own index stays.
        let method = |info: &deltos_data::ObjectInfo, i: usize| {
            info.indexes.get(i).and_then(|x| x.method.clone())
        };
        let mut indexes: Vec<Staged<IndexDef>> = Vec::new();
        let mut taken = vec![false; current.indexes.len()];
        for (i, index) in current.indexes.iter().enumerate() {
            if index.primary || is_mongo_id(flavor, index) {
                taken[i] = true;
                indexes.push(Staged {
                    from: Some(i),
                    def: index.clone(),
                });
            }
        }
        let mut new_indexes = Vec::new();
        for (j, w) in wanted
            .indexes
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.primary && !is_mongo_id(flavor, w))
        {
            let wanted_method = method(&s.info, j);
            let found = current.indexes.iter().enumerate().find(|(i, c)| {
                !taken[*i]
                    && same_index(names, c, w)
                    && same_method(method(&t.info, *i).as_deref(), wanted_method.as_deref())
            });
            match found {
                Some((i, c)) => {
                    taken[i] = true;
                    indexes.push(Staged {
                        from: Some(i),
                        def: c.clone(),
                    });
                }
                None => new_indexes.push((w, wanted_method)),
            }
        }
        // SQLite indexes made by a statement of their own are made by it again, so a
        // `WHERE`, an expression or a collation comes along, and an index with an access
        // method of its own (`gin`, `FULLTEXT`, `text`) is written with it. Those run
        // after the plan.
        let mut replayed = Vec::new();
        // Indexes that go away are listed before the ones that come.
        let removed_at = out.details.len();
        for (w, wanted_method) in new_indexes {
            let mut def = IndexDef {
                sql: None,
                constraint: false,
                ..w.clone()
            };
            let clash = |name: &str| indexes.iter().any(|k| names.same_name(&k.def.name, name));
            let replay = sqlite && current.qualifier.is_empty() && !clash(&def.name);
            if clash(&def.name) {
                let base = ddl::index_name(flavor, &current.name, &def.columns, def.unique);
                let mut name = base.clone();
                let mut n = 2;
                while clash(&name) {
                    name = format!("{base}{n}");
                    n += 1;
                }
                def.name = name;
            }
            out.details.push(Detail {
                change: Change::Added,
                part: Part::Index,
                name: def.name.clone(),
                before: None,
                after: Some(describe_index(&def)),
            });
            if let Some(f) = self.flavor {
                let definition = s.info.definition.as_deref();
                match index_statement(
                    f,
                    &current,
                    &def,
                    &w.name,
                    wanted_method.as_deref(),
                    definition,
                    &mut out.notes,
                ) {
                    IndexWrite::Plan => {}
                    IndexWrite::Write(statement) => {
                        replayed.push(self.requalified(f, statement));
                        continue;
                    }
                    IndexWrite::Skip => {
                        // The target's index on the same columns stays rather than
                        // going with nothing in its place.
                        if let Some(i) = (0..current.indexes.len())
                            .find(|&i| !taken[i] && same_index(names, &current.indexes[i], w))
                        {
                            taken[i] = true;
                            indexes.push(Staged {
                                from: Some(i),
                                def: current.indexes[i].clone(),
                            });
                        }
                        continue;
                    }
                }
            }

            match w.sql.as_deref().filter(|_| replay) {
                Some(sql) => replayed.push(sql.trim().trim_end_matches(';').to_owned()),
                None => indexes.push(Staged { from: None, def }),
            }
        }

        let gone: Vec<Detail> = current
            .indexes
            .iter()
            .enumerate()
            .filter(|(i, _)| !taken[*i])
            .map(|(_, c)| Detail {
                change: Change::Removed,
                part: Part::Index,
                name: c.name.clone(),
                before: Some(describe_index(c)),
                after: None,
            })
            .collect();
        out.details.splice(removed_at..removed_at, gone);

        // Foreign keys, matched by what they say.
        let mut keys: Vec<Staged<ForeignKeyDef>> = Vec::new();
        let mut taken = vec![false; current.foreign_keys.len()];
        if flavor.foreign_keys() {
            for w in &wanted.foreign_keys {
                let found = current
                    .foreign_keys
                    .iter()
                    .enumerate()
                    .find(|(i, c)| !taken[*i] && same_key(names, c, w));
                match found {
                    Some((i, c)) => {
                        taken[i] = true;
                        keys.push(Staged {
                            from: Some(i),
                            def: c.clone(),
                        });
                    }
                    None => {
                        let mut def = w.clone();
                        if flavor.named_foreign_keys() && def.name.trim().is_empty() {
                            def.name = ddl::foreign_key_name(&current.name, &def.columns);
                        }
                        out.details.push(Detail {
                            change: Change::Added,
                            part: Part::ForeignKey,
                            name: key_label(&def),
                            before: None,
                            after: Some(describe_key(&def)),
                        });
                        keys.push(Staged { from: None, def });
                    }
                }
            }
            for (i, c) in current.foreign_keys.iter().enumerate() {
                if !taken[i] {
                    out.details.push(Detail {
                        change: Change::Removed,
                        part: Part::ForeignKey,
                        name: key_label(c),
                        before: Some(describe_key(c)),
                        after: None,
                    });
                }
            }
        } else {
            keys = Draft::of(&current).foreign_keys;
            taken.fill(true);
        }

        if out.details.is_empty() {
            return;
        }
        out.change = Change::Changed;
        let Some(flavor) = self.flavor else {
            return;
        };
        // Keys this table gains wait until every table has its columns and indexes, since
        // they may refer to ones added further down the script. SQLite checks keys only
        // when rows change, and adding one there rebuilds the table, so it stays in one
        // plan.
        let separate = matches!(flavor, Flavor::Postgres | Flavor::Mysql);
        let gained: Vec<Staged<ForeignKeyDef>> = if separate {
            let (gained, kept) = keys.into_iter().partition(|k| k.from.is_none());
            keys = kept;
            gained
        } else {
            Vec::new()
        };
        let draft = Draft {
            columns,
            indexes,
            foreign_keys: keys,
        };
        // Keys that go away are dropped first, in a plan of their own, where ALTER TABLE
        // can drop them without touching the rest of the table.
        let early = separate && taken.iter().any(|t| !t);
        let result = if early {
            split_key_drops(flavor, &current, &draft, &taken)
        } else {
            ddl::plan(flavor, &current, &draft).map(|p| (Plan::default(), p))
        };
        match result {
            Ok((drops, main)) => {
                out.statements.extend(drops.statements.iter().cloned());
                out.statements.extend(main.statements.iter().cloned());
                out.statements.extend(replayed.iter().cloned());
                phases.drop_keys.extend(drops.statements);
                phases.alter.extend(main.statements);
                phases.alter.extend(replayed);
                out.notes.extend(main.notes);
            }
            Err(e) => {
                out.notes
                    .push(format!("{}: not scripted. {e}", t.object.name));
                return;
            }
        }
        if !gained.is_empty() {
            let after = TableDef {
                qualifier: current.qualifier.clone(),
                name: current.name.clone(),
                columns: draft.columns.iter().map(|c| c.def.clone()).collect(),
                indexes: draft.indexes.iter().map(|i| i.def.clone()).collect(),
                foreign_keys: draft.foreign_keys.iter().map(|k| k.def.clone()).collect(),
                rebuild: current.rebuild.clone(),
            };
            let mut late = Draft::of(&after);
            late.foreign_keys.extend(gained);
            match ddl::plan(flavor, &after, &late) {
                Ok(plan) => {
                    out.statements.extend(plan.statements.iter().cloned());
                    phases.late_keys.extend(plan.statements);
                    out.notes.extend(plan.notes);
                }
                Err(e) => out
                    .notes
                    .push(format!("{}: keys not scripted. {e}", t.object.name)),
            }
        }
    }

    fn added(&self, added: &[&SnapshotObject], phases: &mut Phases, objects: &mut Vec<ObjectDiff>) {
        let mut tables = Vec::new();
        for s in added {
            let mut out = object_diff(&s.object.name, s.object.kind, Change::Added);
            if is_view(s.object.kind) {
                out.notes.push(format!(
                    "View {} is only in the source; views are compared but not scripted.",
                    s.object.name
                ));
                objects.push(out);
            } else {
                tables.push((s, out));
            }
        }
        let Some(flavor) = self.flavor else {
            objects.extend(tables.into_iter().map(|(_, o)| o));
            return;
        };
        let defs: Vec<TableDef> = tables.iter().map(|(s, _)| self.wanted(flavor, s)).collect();
        let (order, _) = creation_order(self.names, &self.target.namespace, &defs);
        // PostgreSQL and MySQL check a key's target when the key is made, and the target
        // may be a new table, or a column or index an existing table only gains in the
        // alter phase; so every key of a new table is added once all of that is done.
        // SQLite checks keys when rows change, so its keys stay in the table.
        let keys_later = matches!(flavor, Flavor::Postgres | Flavor::Mysql);
        for i in order {
            let (s, out) = &mut tables[i];
            let mut def = defs[i].clone();
            if matches!(flavor, Flavor::Sqlite { .. })
                && let Some(replay) = sqlite_replay(&def, s.info.definition.as_deref())
            {
                out.statements.extend(replay.create.iter().cloned());
                out.statements.extend(replay.triggers.iter().cloned());
                phases.create.extend(replay.create);
                phases.late_keys.extend(replay.triggers);
                continue;
            }
            if def.columns.iter().any(|c| c.generated) {
                out.notes.push(format!(
                    "{}: not scripted. It has generated columns; create it from its definition.",
                    def.name
                ));
                continue;
            }
            if flavor == Flavor::Postgres {
                for c in &mut def.columns {
                    as_serial(c);
                }
            }
            for c in &def.columns {
                self.column_notes(&def.name, c, false, &mut out.notes);
            }
            if let Some(note) = not_carried(flavor, &def.name, s) {
                out.notes.push(note);
            }
            // Indexes with an access method of their own are written after the table.
            let mut with_method = Vec::new();
            let mut plain = Vec::new();
            for (j, index) in def.indexes.iter().enumerate() {
                if index.primary || is_mongo_id(flavor, index) {
                    plain.push(index.clone());
                    continue;
                }
                let m = s.info.indexes.get(j).and_then(|x| x.method.as_deref());
                match index_statement(
                    flavor,
                    &def,
                    index,
                    &index.name,
                    m,
                    s.info.definition.as_deref(),
                    &mut out.notes,
                ) {
                    IndexWrite::Plan => plain.push(index.clone()),
                    IndexWrite::Write(statement) => {
                        with_method.push(self.requalified(flavor, statement))
                    }
                    IndexWrite::Skip => {}
                }
            }
            def.indexes = plain;
            let late = if keys_later {
                std::mem::take(&mut def.foreign_keys)
            } else {
                Vec::new()
            };
            let created = if flavor == Flavor::Mongo {
                mongo_create(&def)
            } else {
                ddl::create_table(flavor, &def)
            };
            match created {
                Ok(plan) => {
                    out.statements.extend(plan.statements.iter().cloned());
                    out.statements.extend(with_method.iter().cloned());
                    phases.create.extend(plan.statements);
                    phases.create.extend(with_method);
                    out.notes.extend(plan.notes);
                }
                Err(e) => {
                    out.notes.push(format!("{}: not scripted. {e}", def.name));
                    continue;
                }
            }
            if !late.is_empty() {
                let draft = Draft {
                    foreign_keys: late
                        .into_iter()
                        .map(|def| Staged { from: None, def })
                        .collect(),
                    ..Draft::of(&def)
                };
                match ddl::plan(flavor, &def, &draft) {
                    Ok(plan) => {
                        out.statements.extend(plan.statements.iter().cloned());
                        phases.late_keys.extend(plan.statements);
                        out.notes.extend(plan.notes);
                    }
                    Err(e) => out
                        .notes
                        .push(format!("{}: keys not scripted. {e}", def.name)),
                }
            }
        }
        objects.extend(tables.into_iter().map(|(_, o)| o));
    }

    /// Objects only in the target: kept, or, when asked, dropped. Views go first, since
    /// they may read the tables; then tables, each after the tables that refer to it.
    fn removed(
        &self,
        removed: &[&SnapshotObject],
        options: CompareOptions,
        phases: &mut Phases,
        objects: &mut Vec<ObjectDiff>,
    ) {
        let mut outs: Vec<ObjectDiff> = removed
            .iter()
            .map(|t| object_diff(&t.object.name, t.object.kind, Change::Removed))
            .collect();
        let Some(flavor) = self.flavor else {
            objects.extend(outs);
            return;
        };
        if !options.drop_missing {
            for (t, out) in removed.iter().zip(&mut outs) {
                out.notes.push(format!(
                    "{} is only in the target and is kept. Turn on dropping to remove it.",
                    t.object.name
                ));
            }
            objects.extend(outs);
            return;
        }
        let drop = |i: usize, outs: &mut Vec<ObjectDiff>, phases: &mut Phases| {
            let statement = ddl::drop_table(flavor, &removed[i].object);
            outs[i].statements.push(statement.clone());
            phases.drop.push(statement);
        };
        let mut views: Vec<usize> = (0..removed.len())
            .filter(|&i| is_view(removed[i].object.kind))
            .collect();
        views.sort_by(|&a, &b| removed[a].object.name.cmp(&removed[b].object.name));
        for i in views {
            drop(i, &mut outs, phases);
        }
        let tables: Vec<usize> = (0..removed.len())
            .filter(|&i| !is_view(removed[i].object.kind))
            .collect();
        let defs: Vec<TableDef> = tables
            .iter()
            .map(|&i| TableDef::from_info(flavor, &removed[i].object, &removed[i].info))
            .collect();
        let (order, _) = creation_order(self.names, &self.target.namespace, &defs);
        if flavor.named_foreign_keys() {
            // Their keys go first, with the other keys that go away, so no drop and no
            // change to a kept table waits on a key of a table about to go.
            for (k, def) in defs.iter().enumerate() {
                if def.foreign_keys.is_empty() {
                    continue;
                }
                let draft = Draft {
                    foreign_keys: Vec::new(),
                    ..Draft::of(def)
                };
                match ddl::plan(flavor, def, &draft) {
                    Ok(plan) => {
                        outs[tables[k]]
                            .statements
                            .extend(plan.statements.iter().cloned());
                        phases.drop_keys.extend(plan.statements);
                    }
                    Err(e) => outs[tables[k]]
                        .notes
                        .push(format!("{}: keys not scripted. {e}", def.name)),
                }
            }
        }
        let views = removed.iter().filter(|t| is_view(t.object.kind)).count();
        if views > 1
            && flavor == Flavor::Postgres
            && let Some(first) = removed.iter().position(|t| is_view(t.object.kind))
        {
            outs[first].notes.push(
                "Views are dropped in name order. If one reads another, run their drops in the order they depend on."
                    .into(),
            );
        }
        for &k in order.iter().rev() {
            drop(tables[k], &mut outs, phases);
        }
        objects.extend(outs);
    }
}

/// A new SQLite table's own statements, from its definition: `CREATE TABLE` and
/// `CREATE INDEX` as written, and its triggers.
struct Replay {
    create: Vec<String>,
    triggers: Vec<String>,
}

/// `None` when the definition cannot be run as it is: missing, not a plain
/// `CREATE TABLE`, or for a table in an attached database, which it would not name.
fn sqlite_replay(def: &TableDef, definition: Option<&str>) -> Option<Replay> {
    let definition = definition?;
    if !def.qualifier.is_empty() {
        return None;
    }
    let mut replay = Replay {
        create: Vec::new(),
        triggers: Vec::new(),
    };
    for range in split_statements(definition, Dialect::Sqlite) {
        let statement = definition.get(range)?.trim().trim_end_matches(';').trim();
        if statement.is_empty() {
            continue;
        }
        let words: Vec<String> = statement
            .split_whitespace()
            .take(3)
            .map(str::to_ascii_uppercase)
            .collect();
        let starts = |w: &[&str]| {
            words
                .iter()
                .map(String::as_str)
                .take(w.len())
                .eq(w.iter().copied())
        };
        if replay.create.is_empty() {
            if !starts(&["CREATE", "TABLE"]) {
                return None;
            }
            replay.create.push(statement.to_owned());
        } else if starts(&["CREATE", "INDEX"]) || starts(&["CREATE", "UNIQUE", "INDEX"]) {
            replay.create.push(statement.to_owned());
        } else {
            replay.triggers.push(statement.to_owned());
        }
    }
    (!replay.create.is_empty()).then_some(replay)
}

/// How a new index is made.
enum IndexWrite {
    /// By the planner, from its columns.
    Plan,
    /// By this statement, which says more than the columns do.
    Write(String),
    /// Not at all: Deltos cannot write it. A note says so.
    Skip,
}

/// How to make a new index `index` on `table`, from the source's index named
/// `source_name`, with access method `method`, in a table whose definition is
/// `definition`.
///
/// - PostgreSQL: the source's own `CREATE INDEX`, moved to the target table, so a
///   method, operator class, expression or `WHERE` comes along.
/// - MySQL: `FULLTEXT`, `SPATIAL` and `USING HASH`, which the planner does not write.
/// - MongoDB: a single-field `text`, `2dsphere` or `hashed` key.
/// - SQLite: the planner, or the caller replays the index's own statement.
fn index_statement(
    flavor: Flavor,
    table: &TableDef,
    index: &IndexDef,
    source_name: &str,
    method: Option<&str>,
    definition: Option<&str>,
    notes: &mut Vec<String>,
) -> IndexWrite {
    let method = method.map(str::trim).filter(|m| !m.is_empty());
    let d = flavor.dialect();
    let name = d.quote_ident(&index.name);
    let on = d.qualified(&table.qualifier, &table.name);
    let columns = || {
        index
            .columns
            .iter()
            .map(|c| d.quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let unique = if index.unique { "UNIQUE " } else { "" };
    match flavor {
        Flavor::Postgres => {
            if let Some(statement) =
                definition.and_then(|def| postgres_index(def, source_name, &name, &on))
            {
                return IndexWrite::Write(statement);
            }
            match method {
                Some(m) if !m.eq_ignore_ascii_case("btree") => {
                    notes.push(format!(
                        "Index {} uses {m}, and its statement is not in the source's definition; create it by hand.",
                        index.name
                    ));
                    IndexWrite::Skip
                }
                _ => IndexWrite::Plan,
            }
        }
        Flavor::Mysql => match method.map(str::to_ascii_uppercase).as_deref() {
            None | Some("BTREE") => IndexWrite::Plan,
            Some(kind @ ("FULLTEXT" | "SPATIAL" | "RTREE")) => {
                let kind = if kind == "RTREE" { "SPATIAL" } else { kind };
                IndexWrite::Write(format!(
                    "CREATE {kind} INDEX {name} ON {on} ({})",
                    columns()
                ))
            }
            Some("HASH") => {
                notes.push(format!(
                    "Index {} is a HASH index, which only MEMORY tables keep; InnoDB makes it a BTREE.",
                    index.name
                ));
                IndexWrite::Write(format!(
                    "CREATE {unique}INDEX {name} ON {on} ({}) USING HASH",
                    columns()
                ))
            }
            Some(other) => {
                notes.push(format!(
                    "Index {} is of type {other}, which is not scripted; it is written as a plain index.",
                    index.name
                ));
                IndexWrite::Plan
            }
        },
        Flavor::Mongo => {
            let Some(m) = method.filter(|m| m.parse::<f64>().is_err()) else {
                return IndexWrite::Plan;
            };
            let single = match index.columns.as_slice() {
                [c] if !c.starts_with("_fts") => Some(c),
                _ => None,
            };
            let json = |t: &str| serde_json::to_string(t).ok();
            let statement = single.and_then(|c| {
                let unique = if index.unique { ", unique: true" } else { "" };
                Some(format!(
                    "db.runCommand({{createIndexes: {}, indexes: [{{key: {{{}: {}}}, name: {}{unique}}}]}})",
                    json(&table.name)?,
                    json(c)?,
                    json(m)?,
                    json(&index.name)?
                ))
            });
            match statement {
                Some(statement) => IndexWrite::Write(statement),
                None => {
                    notes.push(format!(
                        "Index {} is a {m} index over several keys; create it by hand.",
                        index.name
                    ));
                    IndexWrite::Skip
                }
            }
        }
        Flavor::Sqlite { .. } => IndexWrite::Plan,
    }
}

/// The source's `CREATE INDEX` for the index `source_name`, from a PostgreSQL table
/// definition, renamed to `name` (quoted) and put on the table `on` (quoted).
fn postgres_index(definition: &str, source_name: &str, name: &str, on: &str) -> Option<String> {
    for range in split_statements(definition, Dialect::Postgres) {
        let statement = definition.get(range)?.trim().trim_end_matches(';').trim();
        let head = if statement.starts_with("CREATE INDEX ") {
            "CREATE INDEX "
        } else if statement.starts_with("CREATE UNIQUE INDEX ") {
            "CREATE UNIQUE INDEX "
        } else {
            continue;
        };
        let rest = &statement[head.len()..];
        let Some(at) = rest.find(" ON ") else {
            continue;
        };
        let found = rest[..at].trim();
        let found = match found.strip_prefix('"').and_then(|f| f.strip_suffix('"')) {
            Some(quoted) => quoted.replace("\"\"", "\""),
            None => found.to_owned(),
        };
        if found != source_name {
            continue;
        }
        let after = &rest[at + 4..];
        let (only, after) = match after.strip_prefix("ONLY ") {
            Some(after) => ("ONLY ", after),
            None => ("", after),
        };
        let using = after.find(" USING ")?;
        return Some(format!("{head}{name} ON {only}{on}{}", &after[using..]));
    }
    None
}

/// What `CREATE TABLE` from columns, keys and indexes leaves out of a new table that its
/// definition has.
fn not_carried(flavor: Flavor, name: &str, s: &SnapshotObject) -> Option<String> {
    let definition = s.info.definition.as_deref()?.to_ascii_uppercase();
    let mut missing = Vec::new();
    if definition.contains("CHECK (") || definition.contains("CHECK(") {
        missing.push("CHECK constraints");
    }
    if flavor == Flavor::Postgres && definition.contains(" EXCLUDE ") {
        missing.push("exclusion constraints");
    }
    if flavor == Flavor::Mysql && definition.contains("ENGINE=") {
        missing.push("table options such as the engine and character set");
    }
    if flavor == Flavor::Postgres {
        missing.push("identity columns, collations and triggers");
    }
    (!missing.is_empty()).then(|| {
        format!(
            "{name} is created from its columns, keys and indexes; {} are not carried. Compare with its definition before running.",
            missing.join(", ")
        )
    })
}

/// Plans the removal of the keys not `kept` on their own, then the rest of the change from
/// the table as it is once they are gone.
fn split_key_drops(
    flavor: Flavor,
    current: &TableDef,
    draft: &Draft,
    kept: &[bool],
) -> Result<(Plan, Plan), String> {
    let mut only_drops = Draft::of(current);
    only_drops
        .foreign_keys
        .retain(|k| k.from.is_some_and(|i| kept[i]));
    let drops = ddl::plan(flavor, current, &only_drops)?;
    let mut remap = vec![None; kept.len()];
    let mut after = current.clone();
    after.foreign_keys.clear();
    for (i, key) in current.foreign_keys.iter().enumerate() {
        if kept[i] {
            remap[i] = Some(after.foreign_keys.len());
            after.foreign_keys.push(key.clone());
        }
    }
    let mut rest = draft.clone();
    for key in &mut rest.foreign_keys {
        key.from = key.from.and_then(|i| remap.get(i).copied().flatten());
    }
    let main = ddl::plan(flavor, &after, &rest)?;
    Ok((drops, main))
}

/// `db.createCollection` and the collection's indexes.
fn mongo_create(def: &TableDef) -> Result<Plan, String> {
    let empty = TableDef {
        name: def.name.clone(),
        ..Default::default()
    };
    let draft = Draft {
        indexes: def
            .indexes
            .iter()
            .filter(|i| !i.primary && !is_mongo_id(Flavor::Mongo, i))
            .map(|i| Staged {
                from: None,
                def: i.clone(),
            })
            .collect(),
        ..Default::default()
    };
    let mut plan = ddl::plan(Flavor::Mongo, &empty, &draft)?;
    let name = serde_json::to_string(&def.name).map_err(|e| e.to_string())?;
    plan.statements
        .insert(0, format!("db.createCollection({name})"));
    Ok(plan)
}

/// New tables in an order where every table comes after the new tables its keys refer to.
/// Tables caught in a cycle come last, in name order, and are returned as `cyclic`.
fn creation_order(
    names: Flavor,
    namespace: &[String],
    defs: &[TableDef],
) -> (Vec<usize>, BTreeSet<usize>) {
    let needs: Vec<BTreeSet<usize>> = defs
        .iter()
        .enumerate()
        .map(|(i, d)| {
            d.foreign_keys
                .iter()
                .filter(|k| k.target.namespace == namespace)
                .filter_map(|k| {
                    defs.iter()
                        .position(|other| names.same_name(&other.name, &k.target.name))
                })
                .filter(|&j| j != i)
                .collect()
        })
        .collect();
    let mut order = Vec::with_capacity(defs.len());
    let mut placed = vec![false; defs.len()];
    loop {
        let mut ready: Vec<usize> = (0..defs.len())
            .filter(|&i| !placed[i] && needs[i].iter().all(|&j| placed[j]))
            .collect();
        if ready.is_empty() {
            break;
        }
        ready.sort_by(|&a, &b| defs[a].name.cmp(&defs[b].name));
        for i in ready {
            placed[i] = true;
            order.push(i);
        }
    }
    let mut cyclic: Vec<usize> = (0..defs.len()).filter(|&i| !placed[i]).collect();
    cyclic.sort_by(|&a, &b| defs[a].name.cmp(&defs[b].name));
    order.extend(cyclic.iter().copied());
    (order, cyclic.into_iter().collect())
}

fn kind_label(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::View => "view",
        ObjectKind::MaterializedView => "materialized view",
        ObjectKind::Collection => "collection",
        _ => "table",
    }
}

/// A table's structure as the planner works with it. In PostgreSQL a generated column is
/// marked as such, from the definition, which writes it `GENERATED ALWAYS AS`; the
/// catalog gives its expression as its default.
fn table_def(flavor: Flavor, object: &ObjectRef, info: &deltos_data::ObjectInfo) -> TableDef {
    let mut def = TableDef::from_info(flavor, object, info);
    if flavor == Flavor::Postgres
        && let Some(definition) = info.definition.as_deref()
    {
        let generated = postgres_generated(definition);
        for c in &mut def.columns {
            if generated.contains(&c.name) {
                c.generated = true;
            }
        }
    }
    def
}

/// The columns a PostgreSQL `CREATE TABLE` writes as `GENERATED ALWAYS AS`.
fn postgres_generated(definition: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in definition.lines() {
        let line = line.trim();
        if !line.contains(" GENERATED ALWAYS AS (") {
            continue;
        }
        let name = match line.strip_prefix('"') {
            Some(rest) => {
                // A quoted name ends at a quote not doubled.
                let mut name = String::new();
                let mut chars = rest.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '"' {
                        if chars.peek() == Some(&'"') {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    name.push(c);
                }
                name
            }
            None => line.split_whitespace().next().unwrap_or("").to_owned(),
        };
        if !name.is_empty() {
            out.insert(name);
        }
    }
    out
}

/// Whitespace collapsed, for comparing statements written by different servers.
fn squash(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(';')
        .trim()
        .to_owned()
}

/// The PostgreSQL schema of a namespace, which defaults may name (`nextval('app.seq')`).
fn schema_of(namespace: &[String]) -> Option<&str> {
    namespace.get(1).map(String::as_str)
}

fn primary_key(columns: &[ColumnDef]) -> Vec<String> {
    let mut key: Vec<(u16, &str)> = columns
        .iter()
        .filter_map(|c| c.primary_key.map(|p| (p, c.name.as_str())))
        .collect();
    key.sort();
    key.into_iter().map(|(_, n)| n.to_owned()).collect()
}

fn same_column(
    flavor: Flavor,
    a: &ColumnDef,
    b: &ColumnDef,
    schemas: (Option<&str>, Option<&str>),
) -> bool {
    let ty = |c: &ColumnDef| squash(&c.type_name).to_lowercase();
    let default = |c: &ColumnDef, schema: Option<&str>| {
        c.default
            .as_deref()
            .map(|d| unqualify(&squash(d), schema))
            .filter(|d| !d.is_empty())
    };
    let comment = |c: &ColumnDef| c.comment.clone().filter(|c| !c.is_empty());
    let sequence_schema = schemas.1.filter(|_| flavor == Flavor::Postgres);
    ty(a) == ty(b)
        && a.nullable == b.nullable
        // Both sides name the target schema by now: see [`Ctx::wanted`].
        && default(a, sequence_schema) == default(b, sequence_schema)
        && (!flavor.comments() || comment(a) == comment(b))
}

/// MySQL clauses the planner keeps rather than changes: collation, `AUTO_INCREMENT`,
/// `ON UPDATE` and the like, and whether the column is generated. `None` when they agree.
fn mysql_extras(a: &ColumnDef, b: &ColumnDef) -> Option<String> {
    let norm = |t: &Option<String>| {
        t.as_deref()
            .map(|t| squash(t).to_ascii_lowercase())
            .filter(|t| !t.is_empty())
    };
    let mut parts = Vec::new();
    if norm(&a.collation) != norm(&b.collation) {
        parts.push("collation");
    }
    if norm(&a.extra) != norm(&b.extra) {
        parts.push("extra clauses");
    }
    if a.generated != b.generated {
        parts.push("generated");
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// `nextval('app.items_id_seq'::regclass)` as `nextval('items_id_seq'::regclass)`, so two
/// schemas made from the same migrations compare equal.
fn unqualify(default: &str, schema: Option<&str>) -> String {
    match schema {
        Some(s) if !s.is_empty() => default
            .replace(&format!("nextval('{s}."), "nextval('")
            .replace(&format!("nextval('{}.", quote(s)), "nextval('"),
        _ => default.to_owned(),
    }
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// PostgreSQL: `text` with the names it gives in the schema `from` moved to `to`. In a
/// default, only a sequence (`nextval('from.seq')`) and a cast (`::from.t`) are names;
/// any other text is data and stays. A type is a name when it starts with the schema.
fn requalify(text: &str, from: &str, to: &str, is_type: bool) -> String {
    if is_type {
        let trimmed = text.trim_start();
        for (a, b) in [
            (format!("{from}."), format!("{to}.")),
            (format!("{}.", quote(from)), format!("{}.", quote(to))),
        ] {
            if let Some(rest) = trimmed.strip_prefix(&a) {
                return format!("{b}{rest}");
            }
        }
        return text.to_owned();
    }
    let mut out = text.to_owned();
    for (a, b) in [
        (format!("nextval('{from}."), format!("nextval('{to}.")),
        (
            format!("nextval('{}.", quote(from)),
            format!("nextval('{}.", quote(to)),
        ),
        (format!("::{from}."), format!("::{to}.")),
        (format!("::{}.", quote(from)), format!("::{}.", quote(to))),
    ] {
        out = out.replace(&a, &b);
    }
    out
}

/// Whether a type name is qualified with `schema`, as a type of the database's own is.
fn named_in_schema(type_name: &str, schema: &str) -> bool {
    let t = type_name.trim();
    t.starts_with(&format!("{schema}."))
        || t.starts_with(&format!("\"{}\".", schema.replace('"', "\"\"")))
}

/// PostgreSQL: an integer column filled from a sequence is created as `serial`, which
/// makes the sequence with it; the source's sequence is not in the target.
fn as_serial(c: &mut ColumnDef) -> bool {
    let fills = c
        .default
        .as_deref()
        .is_some_and(|d| d.trim_start().to_ascii_lowercase().starts_with("nextval("));
    if !fills {
        return false;
    }
    let serial = match c.type_name.trim().to_ascii_lowercase().as_str() {
        "integer" | "int" | "int4" => "serial",
        "bigint" | "int8" => "bigserial",
        "smallint" | "int2" => "smallserial",
        _ => return false,
    };
    c.type_name = serial.into();
    c.default = None;
    true
}

fn same_names(flavor: Flavor, a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| flavor.same_name(x, y))
}

fn same_index(flavor: Flavor, a: &IndexDef, b: &IndexDef) -> bool {
    a.unique == b.unique
        && a.primary == b.primary
        && same_names(flavor, &a.columns, &b.columns)
        && match (a.sql.as_deref(), b.sql.as_deref()) {
            (Some(x), Some(y)) => index_body(x) == index_body(y),
            _ => true,
        }
}

/// A SQLite `CREATE INDEX` from `ON` on, so two indexes that differ only in name match.
fn index_body(sql: &str) -> String {
    let text = squash(sql).to_ascii_lowercase();
    match text.find(" on ") {
        Some(at) => text[at + 4..].replace(['"', '`', '[', ']'], ""),
        None => text,
    }
}

/// Access methods agree, or one side does not say.
fn same_method(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => true,
    }
}

fn same_key(flavor: Flavor, a: &ForeignKeyDef, b: &ForeignKeyDef) -> bool {
    same_names(flavor, &a.columns, &b.columns)
        && a.target.namespace == b.target.namespace
        && flavor.same_name(&a.target.name, &b.target.name)
        && same_names(flavor, &a.target_columns, &b.target_columns)
        && a.on_delete == b.on_delete
        && a.on_update == b.on_update
}

fn is_mongo_id(flavor: Flavor, index: &IndexDef) -> bool {
    flavor == Flavor::Mongo && index.name == "_id_"
}

fn describe_column(c: &ColumnDef) -> String {
    let mut out = c.type_name.trim().to_owned();
    if !c.nullable {
        out.push_str(" NOT NULL");
    }
    if let Some(d) = c.default.as_deref().filter(|d| !d.trim().is_empty()) {
        out.push_str(" DEFAULT ");
        out.push_str(d.trim());
    }
    if let Some(comment) = c.comment.as_deref().filter(|c| !c.is_empty()) {
        out.push_str(&format!(" -- {comment}"));
    }
    out
}

fn describe_index(i: &IndexDef) -> String {
    format!(
        "{}({})",
        if i.unique { "UNIQUE " } else { "" },
        i.columns.join(", ")
    )
}

fn key_label(k: &ForeignKeyDef) -> String {
    if k.name.is_empty() {
        format!("({})", k.columns.join(", "))
    } else {
        k.name.clone()
    }
}

fn describe_key(k: &ForeignKeyDef) -> String {
    let mut out = format!(
        "({}) → {}({})",
        k.columns.join(", "),
        k.target.name,
        k.target_columns.join(", ")
    );
    for (word, action) in [("DELETE", k.on_delete), ("UPDATE", k.on_update)] {
        if action != Default::default() {
            out.push_str(&format!(" ON {word} {}", action.sql()));
        }
    }
    out
}

#[cfg(test)]
mod tests;
