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
//! 1. foreign keys that go away (PostgreSQL and MySQL), so no column or table is still
//!    referenced when it is dropped;
//! 2. new tables, a table before the tables whose keys refer to it;
//! 3. changes to existing tables;
//! 4. foreign keys between new tables that refer to each other in a cycle;
//! 5. tables only in the target, when [`CompareOptions::drop_missing`] asks for it.
//!
//! What is compared but not scripted is said in notes: a changed primary key, view
//! definitions, and anything between two different kinds of database.

use std::collections::BTreeSet;

use deltos_data::{ObjectKind, ObjectRef};
use deltos_drivers::ddl::{
    self, ColumnDef, Draft, Flavor, ForeignKeyDef, IndexDef, Plan, Staged, TableDef,
};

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
    for t in removed {
        diff.objects.push(ctx.removed(t, options, &mut phases));
    }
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
        let mut def = TableDef::from_info(flavor, &object, &s.info);
        for key in &mut def.foreign_keys {
            if key.target.namespace == self.source.namespace {
                key.target.namespace = self.target.namespace.clone();
            }
        }
        def
    }

    fn table_pair(
        &self,
        s: &SnapshotObject,
        t: &SnapshotObject,
        out: &mut ObjectDiff,
        phases: &mut Phases,
    ) {
        let flavor = self.flavor.unwrap_or(self.names);
        let current = TableDef::from_info(flavor, &t.object, &t.info);
        let wanted = self.wanted(flavor, s);
        let names = self.names;
        let schemas = (
            schema_of(&self.source.namespace),
            schema_of(&self.target.namespace),
        );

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
                        let same = same_column(flavor, c, w, schemas);
                        let mut def = if same { c.clone() } else { w.clone() };
                        // The name as the target has it: a case change alone is no change.
                        def.name = c.name.clone();
                        def.primary_key = c.primary_key;
                        if !same {
                            out.details.push(Detail {
                                change: Change::Changed,
                                part: Part::Column,
                                name: c.name.clone(),
                                before: Some(describe_column(c)),
                                after: Some(describe_column(w)),
                            });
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
                        let mut def = w.clone();
                        if !key_same {
                            def.primary_key = None;
                        }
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

        // Indexes, matched by what they cover. The primary key's own index stays.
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
        for w in wanted
            .indexes
            .iter()
            .filter(|w| !w.primary && !is_mongo_id(flavor, w))
        {
            let found = current
                .indexes
                .iter()
                .enumerate()
                .find(|(i, c)| !taken[*i] && same_index(names, c, w));
            match found {
                Some((i, c)) => {
                    taken[i] = true;
                    indexes.push(Staged {
                        from: Some(i),
                        def: c.clone(),
                    });
                }
                None => new_indexes.push(w),
            }
        }
        for (i, c) in current.indexes.iter().enumerate() {
            if !taken[i] {
                out.details.push(Detail {
                    change: Change::Removed,
                    part: Part::Index,
                    name: c.name.clone(),
                    before: Some(describe_index(c)),
                    after: None,
                });
            }
        }
        for w in new_indexes {
            let mut def = IndexDef {
                sql: None,
                constraint: false,
                ..w.clone()
            };
            let clash = |name: &str| indexes.iter().any(|k| names.same_name(&k.def.name, name));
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
            indexes.push(Staged { from: None, def });
        }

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
        let draft = Draft {
            columns,
            indexes,
            foreign_keys: keys,
        };
        // Keys that go away are dropped first, in a plan of their own, where ALTER TABLE
        // can drop them without touching the rest of the table.
        let early = matches!(flavor, Flavor::Postgres | Flavor::Mysql) && taken.iter().any(|t| !t);
        let result = if early {
            split_key_drops(flavor, &current, &draft, &taken)
        } else {
            ddl::plan(flavor, &current, &draft).map(|p| (Plan::default(), p))
        };
        match result {
            Ok((drops, main)) => {
                out.statements.extend(drops.statements.iter().cloned());
                out.statements.extend(main.statements.iter().cloned());
                phases.drop_keys.extend(drops.statements);
                phases.alter.extend(main.statements);
                out.notes.extend(main.notes);
            }
            Err(e) => out
                .notes
                .push(format!("{}: not scripted. {e}", t.object.name)),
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
        let (order, cyclic) = creation_order(self.names, &self.target.namespace, &defs);
        let mut done = vec![false; defs.len()];
        for i in order {
            let mut def = defs[i].clone();
            let mut late = Vec::new();
            if cyclic.contains(&i) {
                // Keys to new tables not made yet are added once every table exists.
                def.foreign_keys.retain(|k| {
                    let pending = defs.iter().enumerate().any(|(j, d)| {
                        !done[j]
                            && k.target.namespace == self.target.namespace
                            && self.names.same_name(&d.name, &k.target.name)
                    });
                    if pending {
                        late.push(k.clone());
                    }
                    !pending
                });
            }
            done[i] = true;
            let out = &mut tables[i].1;
            let created = if flavor == Flavor::Mongo {
                mongo_create(&def)
            } else {
                ddl::create_table(flavor, &def)
            };
            match created {
                Ok(plan) => {
                    out.statements.extend(plan.statements.iter().cloned());
                    phases.create.extend(plan.statements);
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

    fn removed(
        &self,
        t: &SnapshotObject,
        options: CompareOptions,
        phases: &mut Phases,
    ) -> ObjectDiff {
        let mut out = object_diff(&t.object.name, t.object.kind, Change::Removed);
        if let Some(flavor) = self.flavor {
            if options.drop_missing {
                let statement = ddl::drop_table(flavor, &t.object);
                out.statements.push(statement.clone());
                phases.drop.push(statement);
            } else {
                out.notes.push(format!(
                    "{} is only in the target and is kept. Turn on dropping to remove it.",
                    t.object.name
                ));
            }
        }
        out
    }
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
    ty(a) == ty(b)
        && a.nullable == b.nullable
        && default(a, schemas.1) == default(b, schemas.0)
        && (!flavor.comments() || comment(a) == comment(b))
}

/// `nextval('app.items_id_seq'::regclass)` as `nextval('items_id_seq'::regclass)`, so two
/// schemas made from the same migrations compare equal.
fn unqualify(default: &str, schema: Option<&str>) -> String {
    match schema {
        Some(s) if !s.is_empty() => default
            .replace(&format!("'{s}."), "'")
            .replace(&format!("'\"{s}\"."), "'"),
        _ => default.to_owned(),
    }
}

fn same_names(flavor: Flavor, a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| flavor.same_name(x, y))
}

fn same_index(flavor: Flavor, a: &IndexDef, b: &IndexDef) -> bool {
    a.unique == b.unique && a.primary == b.primary && same_names(flavor, &a.columns, &b.columns)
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
