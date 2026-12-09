//! Joins along foreign keys: after `JOIN`, the tables the statement's tables point at or
//! are pointed at by, each with the `ON` condition that joins it; after `ON`, the
//! conditions that join the newest table to the ones before it.
//!
//! Everything here works on what the caller has already read about each table, so it
//! never waits for the database.

use deltos_data::{ForeignKey, ObjectRef};

use super::Dialect;
use super::complete::{self, Item, ItemKind, TableRef, quote_if_needed};

/// A table of the statement, with the keys the database reported for it.
#[derive(Debug, Clone, Copy)]
pub struct Joined<'a> {
    /// As the statement writes it, with its alias.
    pub table: &'a TableRef,
    /// The object it resolved to in the connection's tree.
    pub object: &'a ObjectRef,
    pub foreign_keys: &'a [ForeignKey],
    /// Keys of other tables that point at this one, seen from this side (see
    /// [`deltos_data::ObjectInfo::referenced_by`]).
    pub referenced_by: &'a [ForeignKey],
}

/// Words that cannot stand as an alias without quoting, beyond the dialect's keywords.
const RESERVED: &[&str] = &[
    "div", "int", "mod", "xor", "sql", "ssl", "add", "key", "row", "rows", "char", "drop", "as",
    "at", "by", "do", "if", "in", "is", "no", "of", "on", "or", "to", "and", "asc", "all", "any",
    "end", "for", "key", "not", "set", "use", "desc", "from", "into", "join", "left", "like",
    "null", "full", "case", "cast", "else", "then", "true", "user", "when", "with",
];

/// The short alias for a table: the first letter of each part of its name (`order_items`
/// is `oi`, `OrderItems` is `oi`), with a number added while it is taken.
pub fn alias_for(dialect: Dialect, name: &str, taken: &[String]) -> String {
    let mut base = String::new();
    let mut prev: Option<char> = None;
    for c in name.chars() {
        let starts_part = match prev {
            None => true,
            Some(p) => {
                (!p.is_alphanumeric() && c.is_alphanumeric())
                    || (p.is_lowercase() && c.is_uppercase())
            }
        };
        if starts_part && c.is_alphabetic() {
            base.extend(c.to_lowercase());
        }
        prev = Some(c);
    }
    if base.is_empty() {
        base.push('t');
    }
    let keywords = complete::keywords(dialect);
    let free = |a: &str| {
        !RESERVED.contains(&a)
            && !keywords.iter().any(|k| k.eq_ignore_ascii_case(a))
            && !taken.iter().any(|t| t.eq_ignore_ascii_case(a))
    };
    if free(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}{n}"))
        .find(|a| free(a))
        .unwrap_or(base)
}

/// One way to join: `columns` of the new table equal `known_columns` of a known one.
#[derive(Debug, Clone, PartialEq)]
struct Path<'a> {
    target: &'a ObjectRef,
    columns: &'a [String],
    known: usize,
    known_columns: &'a [String],
    key: &'a str,
}

/// Every table a foreign key leads to from the known tables, in both directions.
fn paths<'a>(known: &[Joined<'a>]) -> Vec<Path<'a>> {
    let mut out = Vec::new();
    for (k, j) in known.iter().enumerate() {
        // This table's key points at the target: target.target_columns = this.columns.
        for fk in j.foreign_keys {
            if fk.columns.len() == fk.target_columns.len() && !fk.columns.is_empty() {
                out.push(Path {
                    target: &fk.target,
                    columns: &fk.target_columns,
                    known: k,
                    known_columns: &fk.columns,
                    key: &fk.name,
                });
            }
        }
        // The target's key points here: target.target_columns = this.columns.
        for fk in j.referenced_by {
            if fk.columns.len() == fk.target_columns.len() && !fk.columns.is_empty() {
                out.push(Path {
                    target: &fk.target,
                    columns: &fk.target_columns,
                    known: k,
                    known_columns: &fk.columns,
                    key: &fk.name,
                });
            }
        }
    }
    out
}

/// How a statement names its tables: by alias when any of them has one.
fn uses_aliases(known: &[Joined]) -> bool {
    known.iter().any(|j| j.table.alias.is_some())
}

/// What the statement calls a known table in a condition: exactly as it wrote it, so an
/// unquoted mixed-case name keeps folding the way it does there.
fn qualifier(dialect: Dialect, j: &Joined) -> String {
    if j.table.written.is_empty() {
        quote_if_needed(dialect, j.table.alias.as_deref().unwrap_or(&j.table.name))
    } else {
        j.table.written.clone()
    }
}

fn condition(
    dialect: Dialect,
    new_name: &str,
    columns: &[String],
    known: &str,
    known_columns: &[String],
) -> String {
    columns
        .iter()
        .zip(known_columns)
        .map(|(c, k)| {
            format!(
                "{new_name}.{} = {known}.{}",
                quote_if_needed(dialect, c),
                quote_if_needed(dialect, k)
            )
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// The items to offer after `JOIN`: each table a foreign key leads to, inserted with an
/// alias when the statement uses them (or when it joins a table to itself) and its `ON`
/// condition. `all` is every table the statement names, resolved or not, whose names and
/// aliases a new alias must not repeat.
pub fn join_items(dialect: Dialect, known: &[Joined], all: &[TableRef]) -> Vec<Item> {
    let aliased = uses_aliases(known);
    // Only one suggestion is ever inserted, so they may share an alias.
    let taken: Vec<String> = known
        .iter()
        .map(|j| j.table)
        .chain(all)
        .flat_map(|t| [Some(t.name.clone()), t.alias.clone()])
        .flatten()
        .collect();
    let mut out: Vec<Item> = Vec::new();
    for path in paths(known) {
        let from = &known[path.known];
        let target = path.target;
        let self_join = known
            .iter()
            .any(|j| j.table.name.eq_ignore_ascii_case(&target.name));
        // The schema is written when it differs from the known table's, or when the
        // statement wrote the known table's: the search path may not hold it.
        let schema = (target.namespace.last() != from.object.namespace.last()
            || from.table.schema.is_some())
        .then(|| target.namespace.last())
        .flatten();
        let mut written = String::new();
        if let Some(s) = schema {
            written.push_str(&quote_if_needed(dialect, s));
            written.push('.');
        }
        written.push_str(&quote_if_needed(dialect, &target.name));
        let alias = (aliased || self_join).then(|| alias_for(dialect, &target.name, &taken));
        let new_name = alias
            .as_deref()
            .map_or_else(|| quote_if_needed(dialect, &target.name), |a| a.to_owned());
        let on = condition(
            dialect,
            &new_name,
            path.columns,
            &qualifier(dialect, from),
            path.known_columns,
        );
        let insert = match &alias {
            Some(a) => format!("{written} {a} ON {on}"),
            None => format!("{written} ON {on}"),
        };
        if out.iter().any(|i| i.insert == insert) {
            continue;
        }
        let label = format!("{} ON {on}", target.name);
        out.push(
            Item::new(label, ItemKind::Join, 0)
                .detail(path.key.to_owned())
                .insert(insert),
        );
    }
    out
}

/// The conditions to offer after `ON`: those that join the last table of the statement to
/// any table before it.
pub fn condition_items(dialect: Dialect, known: &[Joined]) -> Vec<Item> {
    let Some((last, before)) = known.split_last() else {
        return Vec::new();
    };
    let mut out: Vec<Item> = Vec::new();
    let last_name = qualifier(dialect, last);
    let mut add = |on: String, key: &str| {
        if !out.iter().any(|i| i.insert == on) {
            out.push(
                Item::new(on.clone(), ItemKind::Join, 0)
                    .detail(key.to_owned())
                    .insert(on),
            );
        }
    };
    // Keys from the last table to one before it, and from one before it to the last.
    for j in before {
        let other = qualifier(dialect, j);
        let points_at = |fk: &ForeignKey, at: &ObjectRef| {
            fk.target.name.eq_ignore_ascii_case(&at.name)
                && (fk.target.namespace.last() == at.namespace.last()
                    || fk.target.namespace.is_empty()
                    || at.namespace.is_empty())
                && fk.columns.len() == fk.target_columns.len()
                && !fk.columns.is_empty()
        };
        for fk in last
            .foreign_keys
            .iter()
            .filter(|fk| points_at(fk, j.object))
        {
            add(
                condition(dialect, &last_name, &fk.columns, &other, &fk.target_columns),
                &fk.name,
            );
        }
        for fk in j
            .foreign_keys
            .iter()
            .filter(|fk| points_at(fk, last.object))
        {
            add(
                condition(dialect, &last_name, &fk.target_columns, &other, &fk.columns),
                &fk.name,
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use deltos_data::{ForeignKeyAction, ObjectKind};

    use super::*;

    fn object(name: &str) -> ObjectRef {
        ObjectRef {
            namespace: vec!["shop".into(), "public".into()],
            name: name.into(),
            kind: ObjectKind::Table,
        }
    }

    fn key(name: &str, columns: &[&str], target: &str, target_columns: &[&str]) -> ForeignKey {
        ForeignKey {
            name: name.into(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            target: object(target),
            target_columns: target_columns.iter().map(|c| c.to_string()).collect(),
            on_delete: ForeignKeyAction::NoAction,
            on_update: ForeignKeyAction::NoAction,
        }
    }

    fn table(name: &str, alias: Option<&str>) -> TableRef {
        TableRef {
            schema: None,
            name: name.into(),
            alias: alias.map(Into::into),
            written: alias.unwrap_or(name).into(),
        }
    }

    #[test]
    fn aliases_from_name_parts() {
        let pg = Dialect::Postgres;
        assert_eq!(alias_for(pg, "order_items", &[]), "oi");
        assert_eq!(alias_for(pg, "OrderItems", &[]), "oi");
        assert_eq!(alias_for(pg, "users", &[]), "u");
        assert_eq!(alias_for(pg, "users", &["u".into()]), "u2");
        assert_eq!(alias_for(pg, "users", &["u".into(), "U2".into()]), "u3");
        // Never a keyword.
        assert_eq!(alias_for(pg, "on_hand", &[]), "oh");
        assert_eq!(alias_for(pg, "o_n", &[]), "on2");
        assert_eq!(
            alias_for(Dialect::Mysql, "data_import_versions", &[]),
            "div2"
        );
        assert_eq!(alias_for(pg, "_", &[]), "t");
    }

    #[test]
    fn joins_along_keys_in_both_directions() {
        let orders = table("orders", Some("o"));
        let orders_obj = object("orders");
        let fks = [key("orders_user_fk", &["user_id"], "users", &["id"])];
        let refs = [key("items_order_fk", &["id"], "order_items", &["order_id"])];
        let known = [Joined {
            table: &orders,
            object: &orders_obj,
            foreign_keys: &fks,
            referenced_by: &refs,
        }];
        let items = join_items(Dialect::Postgres, &known, &[]);
        let inserts: Vec<&str> = items.iter().map(|i| i.insert.as_str()).collect();
        assert_eq!(
            inserts,
            vec![
                "users u ON u.id = o.user_id",
                "order_items oi ON oi.order_id = o.id"
            ]
        );
        assert_eq!(items[0].label, "users ON u.id = o.user_id");
        assert_eq!(items[0].detail.as_deref(), Some("orders_user_fk"));
        assert_eq!(items[0].kind, ItemKind::Join);
    }

    #[test]
    fn joins_without_aliases_name_tables() {
        let orders = table("orders", None);
        let orders_obj = object("orders");
        let fks = [key("fk", &["user_id", "org"], "users", &["id", "org"])];
        let known = [Joined {
            table: &orders,
            object: &orders_obj,
            foreign_keys: &fks,
            referenced_by: &[],
        }];
        let items = join_items(Dialect::Postgres, &known, &[]);
        assert_eq!(
            items[0].insert,
            "users ON users.id = orders.user_id AND users.org = orders.org"
        );
    }

    #[test]
    fn self_joins_get_an_alias_and_other_schemas_are_written() {
        let staff = table("staff", None);
        let staff_obj = object("staff");
        let mut boss = key("boss_fk", &["boss_id"], "staff", &["id"]);
        let mut audit = key("audit_fk", &["audit_id"], "log", &["id"]);
        audit.target.namespace = vec!["shop".into(), "audit".into()];
        boss.target.namespace = staff_obj.namespace.clone();
        let fks = [boss, audit];
        let known = [Joined {
            table: &staff,
            object: &staff_obj,
            foreign_keys: &fks,
            referenced_by: &[],
        }];
        let items = join_items(Dialect::Postgres, &known, &[]);
        assert_eq!(items[0].insert, "staff s ON s.id = staff.boss_id");
        assert_eq!(items[1].insert, "audit.log ON log.id = staff.audit_id");
    }

    #[test]
    fn keeps_qualifiers_as_written_and_avoids_every_name() {
        let mut t = table("orders", Some("O"));
        t.schema = Some("public".into());
        let obj = object("orders");
        let fks = [key("fk", &["user_id"], "users", &["id"])];
        let known = [Joined {
            table: &t,
            object: &obj,
            foreign_keys: &fks,
            referenced_by: &[],
        }];
        // A CTE named `u` that did not resolve still takes its name.
        let cte = table("u", None);
        let items = join_items(Dialect::Postgres, &known, &[cte]);
        assert_eq!(items[0].insert, "public.users u2 ON u2.id = O.user_id");
    }

    #[test]
    fn quotes_names_that_need_it() {
        let t = table("Order Lines", Some("ol"));
        let obj = object("Order Lines");
        let fks = [key("fk", &["Product Id"], "products", &["id"])];
        let known = [Joined {
            table: &t,
            object: &obj,
            foreign_keys: &fks,
            referenced_by: &[],
        }];
        let items = join_items(Dialect::Mysql, &known, &[]);
        assert_eq!(items[0].insert, "products p ON p.id = ol.`Product Id`");
    }

    #[test]
    fn conditions_after_on_join_the_last_table() {
        let orders = table("orders", Some("o"));
        let users = table("users", Some("u"));
        let (oo, uo) = (object("orders"), object("users"));
        let ofk = [key("orders_user_fk", &["user_id"], "users", &["id"])];
        let known = [
            Joined {
                table: &orders,
                object: &oo,
                foreign_keys: &ofk,
                referenced_by: &[],
            },
            Joined {
                table: &users,
                object: &uo,
                foreign_keys: &[],
                referenced_by: &[],
            },
        ];
        let items = condition_items(Dialect::Postgres, &known);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].insert, "u.id = o.user_id");
        // The other way round: the last table holds the key.
        let known = [known[1], known[0]];
        let items = condition_items(Dialect::Postgres, &known);
        assert_eq!(items[0].insert, "o.user_id = u.id");
        assert!(condition_items(Dialect::Postgres, &[]).is_empty());
    }

    #[test]
    fn skips_keys_with_mismatched_columns() {
        let t = table("a", None);
        let o = object("a");
        let fks = [
            key("bad", &["x", "y"], "b", &["id"]),
            key("none", &[], "c", &[]),
        ];
        let known = [Joined {
            table: &t,
            object: &o,
            foreign_keys: &fks,
            referenced_by: &[],
        }];
        assert!(join_items(Dialect::Postgres, &known, &[]).is_empty());
    }
}
