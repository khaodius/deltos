//! The schema a question is answered from: which tables to describe, and how they read
//! in the prompt.

use std::collections::HashSet;
use std::fmt::Write;

/// One table, view or collection as the prompt shows it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Table {
    /// The name as queries write it: `orders`, `sales.orders`, `shop.users`.
    pub name: String,
    /// `table`, `view`, `materialized view` or `collection`.
    pub kind: &'static str,
    pub comment: Option<String>,
    pub estimated_rows: Option<u64>,
    pub fields: Vec<Field>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Index descriptions: `orders_user_idx (user_id)`, `UNIQUE (email)`.
    pub indexes: Vec<String>,
}

/// A column, or a field path of a document collection.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Field {
    /// The column name, or the dotted path of a document field (`address.city`).
    pub name: String,
    /// The type as the database names it; for sampled fields, the types seen, most
    /// frequent first (`string|null`).
    pub type_name: String,
    pub primary_key: bool,
    pub nullable: Option<bool>,
    /// For sampled fields, how often it was there, from 0 to 1.
    pub share: Option<f32>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ForeignKey {
    pub columns: Vec<String>,
    /// The referenced table, written as in [`Table::name`].
    pub target: String,
    pub target_columns: Vec<String>,
}

/// Longest the schema part of a prompt may be, in bytes. Local models have small
/// context windows; fields past it are cut, and the cut is said.
pub const MAX_SCHEMA: usize = 48 * 1024;
/// Longest name of a table or field the prompt writes, in characters.
pub const MAX_NAME: usize = 128;
/// Most names of tables left out that the prompt still lists.
pub const MAX_OTHER_NAMES: usize = 300;

/// The words of `text`, lowercased, split at anything but letters and digits and at
/// `camelCase` humps, with a plural `s` taken off.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    let push = |w: &mut String, out: &mut Vec<String>| {
        if !w.is_empty() {
            let mut s = std::mem::take(w);
            if s.len() > 3 && s.ends_with("ies") {
                s.truncate(s.len() - 3);
                s.push('y');
            } else if s.len() > 3
                && s.ends_with('s')
                && !(s.ends_with("ss") || s.ends_with("us") || s.ends_with("is"))
            {
                s.pop();
            }
            out.push(s);
        }
    };
    for c in text.chars() {
        if c.is_alphanumeric() {
            if c.is_uppercase() && prev_lower {
                push(&mut current, &mut out);
            }
            prev_lower = c.is_lowercase() || c.is_ascii_digit();
            current.extend(c.to_lowercase());
        } else {
            prev_lower = false;
            push(&mut current, &mut out);
        }
    }
    push(&mut current, &mut out);
    out
}

/// Words too common in questions to say anything about a table.
const STOP: &[&str] = &[
    "a", "all", "an", "and", "are", "by", "can", "count", "data", "each", "every", "for", "from",
    "get", "give", "how", "in", "is", "it", "last", "list", "many", "me", "most", "of", "on", "or",
    "per", "show", "table", "than", "that", "the", "their", "them", "there", "to", "top", "was",
    "were", "what", "where", "which", "who", "with",
];

/// The objects to describe for `question`, at most `max`: first those whose name or
/// comment shares words with the question, best first, then the others as listed.
pub fn rank(question: &str, objects: &[(String, Option<String>)], max: usize) -> Vec<usize> {
    let asked: HashSet<String> = words(question)
        .into_iter()
        .filter(|w| !STOP.contains(&w.as_str()))
        .collect();
    let mut scored: Vec<(usize, u32)> = objects
        .iter()
        .enumerate()
        .map(|(i, (name, comment))| {
            let mut score = 0;
            let short = name.rsplit('.').next().unwrap_or(name);
            for w in words(short) {
                if asked.contains(&w) {
                    score += 4;
                } else if w.len() >= 4
                    && asked
                        .iter()
                        .any(|a| a.len() >= 4 && (a.starts_with(&w) || w.starts_with(a.as_str())))
                {
                    score += 2;
                }
            }
            if let Some(c) = comment {
                score += words(c)
                    .iter()
                    .filter(|w| asked.contains(*w))
                    .count()
                    .min(3) as u32;
            }
            (i, score)
        })
        .collect();
    // Best first, then the rest as listed, so a small database is described whole and a
    // join through a table the question does not name can still be written.
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.into_iter().take(max).map(|(i, _)| i).collect()
}

/// `tables` as the prompt shows them, in a compact DDL-like form, cut at
/// [`MAX_SCHEMA`]. `others` are the names of tables not described, listed so the model
/// knows they exist.
pub fn render(tables: &[Table], others: &[String]) -> String {
    let mut out = String::new();
    let mut cut = false;
    for t in tables {
        if out.len() >= MAX_SCHEMA {
            cut = true;
            break;
        }
        let _ = write!(out, "{} {}", t.kind, one_line(&t.name, MAX_NAME));
        if let Some(n) = t.estimated_rows {
            let _ = write!(out, " -- about {n} rows");
        }
        if let Some(c) = t.comment.as_deref().filter(|c| !c.trim().is_empty()) {
            let _ = write!(out, " -- {}", one_line(c, 200));
        }
        out.push_str(" (\n");
        for f in &t.fields {
            if out.len() >= MAX_SCHEMA {
                cut = true;
                break;
            }
            let _ = write!(
                out,
                "  {} {}",
                one_line(&f.name, MAX_NAME),
                one_line(&f.type_name, 80)
            );
            if f.primary_key {
                out.push_str(" PRIMARY KEY");
            }
            if f.nullable == Some(false) && !f.primary_key {
                out.push_str(" NOT NULL");
            }
            if let Some(s) = f.share.filter(|s| *s < 0.995) {
                let _ = write!(out, " -- in {:.0}% of documents", s * 100.0);
            }
            if let Some(c) = f.comment.as_deref().filter(|c| !c.trim().is_empty()) {
                let _ = write!(out, " -- {}", one_line(c, 120));
            }
            out.push('\n');
        }
        for fk in &t.foreign_keys {
            let _ = writeln!(
                out,
                "  FOREIGN KEY ({}) REFERENCES {} ({})",
                one_line(&fk.columns.join(", "), 400),
                one_line(&fk.target, MAX_NAME),
                one_line(&fk.target_columns.join(", "), 400)
            );
        }
        for ix in &t.indexes {
            let _ = writeln!(out, "  INDEX {}", one_line(ix, 200));
        }
        out.push_str(")\n\n");
    }
    if cut {
        out.push_str("-- (more of the schema was left out for length)\n");
    }
    if !others.is_empty() {
        out.push_str("-- Other tables, not described here: ");
        let mut listed = 0;
        for name in others.iter().take(MAX_OTHER_NAMES) {
            if out.len() >= MAX_SCHEMA + 8 * 1024 {
                break;
            }
            if listed > 0 {
                out.push_str(", ");
            }
            out.push_str(&one_line(name, MAX_NAME));
            listed += 1;
        }
        if others.len() > listed {
            let _ = write!(out, " and {} more", others.len() - listed);
        }
        out.push('\n');
    }
    out
}

/// `text` on one line, at most `max` characters.
fn one_line(text: &str, max: usize) -> String {
    let mut s: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect();
    if text.chars().count() > max {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(names: &[&str]) -> Vec<(String, Option<String>)> {
        names.iter().map(|n| ((*n).to_owned(), None)).collect()
    }

    #[test]
    fn splits_words() {
        assert_eq!(words("orderItems"), ["order", "item"]);
        assert_eq!(words("user_categories"), ["user", "category"]);
        assert_eq!(
            words("How many ORDERS, by status?"),
            ["how", "many", "order", "by", "status"]
        );
    }

    #[test]
    fn ranks_tables_by_the_question() {
        let objects = named(&["users", "orders", "order_items", "products", "audit_log"]);
        let picked = rank("total spent per user on orders last month", &objects, 3);
        assert_eq!(picked.len(), 3);
        assert!(picked.contains(&0) && picked.contains(&1) && picked.contains(&2));
        assert_eq!(rank("products", &objects, 2), [3, 0]);
        // Room for all: all, matches first.
        assert_eq!(rank("products", &objects, 10), [3, 0, 1, 2, 4]);
        assert!(picked.contains(&2));
        assert!(!picked.contains(&4));
        // Nothing matches: the first ones as listed.
        assert_eq!(rank("hello there", &objects, 2), [0, 1]);
        assert!(rank("anything", &[], 5).is_empty());
        let with_comment = vec![
            ("t0".to_owned(), None),
            ("t1".to_owned(), Some("customer invoices".to_owned())),
        ];
        assert_eq!(rank("unpaid invoices", &with_comment, 1), [1]);
    }

    #[test]
    fn renders_compact_ddl() {
        let t = Table {
            name: "orders".into(),
            kind: "table",
            estimated_rows: Some(50),
            fields: vec![
                Field {
                    name: "id".into(),
                    type_name: "int8".into(),
                    primary_key: true,
                    ..Field::default()
                },
                Field {
                    name: "user_id".into(),
                    type_name: "int8".into(),
                    nullable: Some(false),
                    ..Field::default()
                },
            ],
            foreign_keys: vec![ForeignKey {
                columns: vec!["user_id".into()],
                target: "users".into(),
                target_columns: vec!["id".into()],
            }],
            indexes: vec!["orders_user_idx (user_id)".into()],
            ..Table::default()
        };
        let text = render(&[t], &["audit_log".into()]);
        assert!(text.contains("table orders -- about 50 rows ("));
        assert!(text.contains("  id int8 PRIMARY KEY\n"));
        assert!(text.contains("  user_id int8 NOT NULL\n"));
        assert!(text.contains("FOREIGN KEY (user_id) REFERENCES users (id)"));
        assert!(text.contains("Other tables, not described here: audit_log"));
    }

    #[test]
    fn long_schemas_are_cut() {
        let field = Field {
            name: "c".repeat(60),
            type_name: "text".into(),
            ..Field::default()
        };
        let t = Table {
            name: "wide".into(),
            kind: "table",
            fields: vec![field; 5000],
            ..Table::default()
        };
        let text = render(&[t.clone(), t], &[]);
        assert!(text.len() < MAX_SCHEMA + 1024);
        assert!(text.contains("left out for length"));
        let odd = Table {
            name: "bad\nname".into(),
            kind: "table",
            ..Table::default()
        };
        let text = render(&[odd], &["x".repeat(10_000)]);
        assert!(text.starts_with("table bad name ("));
        assert!(text.len() < 1024);
    }
}
