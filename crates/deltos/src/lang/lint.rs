//! Checks on the SQL in the editor while it is typed: strings, comments and brackets left
//! open, `UPDATE` and `DELETE` that would touch every row, comparisons with `NULL`, and
//! tables and columns the connection does not have.
//!
//! The checks read only the text and what the caller already knows about the schema. A
//! name is reported missing only when the caller is sure of it, so a schema that has not
//! loaded yet never produces a warning.

use std::collections::HashSet;
use std::ops::Range;

use super::Dialect;
use super::complete::{self, TableRef, TableSpan};
use super::lex::{self, Kind, Token};

/// Texts longer than this are not checked as they are typed.
pub const MAX_TEXT: usize = 256 * 1024;
/// At most this many findings are kept, so a pasted dump stays cheap to draw.
pub const MAX_FINDINGS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Byte range in the checked text.
    pub range: Range<usize>,
    pub severity: Severity,
    pub message: String,
    /// It is about a table or column name, which the editor hides while the cursor is at
    /// its end: the name may still be being typed.
    pub name: bool,
}

/// What the connection has, as far as the caller knows.
pub trait Catalog {
    /// `Some(true)` when the table or view exists, `Some(false)` when every place it could
    /// be is loaded and it is in none of them, `None` when that cannot be told yet.
    fn has_table(&self, schema: Option<&str>, name: &str) -> Option<bool>;
    /// Whether the table has the column, or `None` while that is not known.
    fn has_column(&self, schema: Option<&str>, table: &str, column: &str) -> Option<bool>;
}

/// A catalog that knows nothing, for text without a connection.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCatalog;

impl Catalog for NoCatalog {
    fn has_table(&self, _: Option<&str>, _: &str) -> Option<bool> {
        None
    }
    fn has_column(&self, _: Option<&str>, _: &str, _: &str) -> Option<bool> {
        None
    }
}

/// Checks every statement of `text`. `statements` are their byte ranges, as the editor
/// keeps them.
pub fn lint_sql(
    text: &str,
    dialect: Dialect,
    statements: &[Range<usize>],
    catalog: &dyn Catalog,
) -> Vec<Diagnostic> {
    if text.len() > MAX_TEXT {
        return Vec::new();
    }
    let created = created_names(text, dialect);
    let mut out = Vec::new();
    for range in statements {
        let Some(statement) = text.get(range.clone()) else {
            continue;
        };
        lint_statement(statement, range.start, dialect, catalog, &created, &mut out);
        if out.len() >= MAX_FINDINGS {
            out.truncate(MAX_FINDINGS);
            break;
        }
    }
    out
}

fn lower(text: &str, t: &Token) -> String {
    t.text(text).to_ascii_lowercase()
}

fn is_name(t: &Token) -> bool {
    matches!(t.kind, Kind::Word | Kind::Quoted)
}

/// Tables and views the script itself creates, so later statements may use them.
fn created_names(text: &str, dialect: Dialect) -> HashSet<String> {
    let tokens = lex::tokens(text, dialect);
    let code: Vec<&Token> = tokens.iter().filter(|t| t.is_code()).collect();
    let mut out = HashSet::new();
    let mut i = 0;
    while i < code.len() {
        if lower(text, code[i]) != "create" {
            i += 1;
            continue;
        }
        i += 1;
        const SKIP: &[&str] = &[
            "or",
            "replace",
            "temp",
            "temporary",
            "unlogged",
            "global",
            "local",
            "materialized",
            "virtual",
        ];
        while code
            .get(i)
            .is_some_and(|t| SKIP.contains(&lower(text, t).as_str()))
        {
            i += 1;
        }
        if !code
            .get(i)
            .is_some_and(|t| matches!(lower(text, t).as_str(), "table" | "view"))
        {
            continue;
        }
        i += 1;
        if code.get(i).is_some_and(|t| lower(text, t) == "if") {
            i += 3;
        }
        // The last part of a dotted name.
        let mut name = None;
        while let Some(t) = code.get(i).filter(|t| is_name(t)) {
            name = Some(lex::unquote(t.text(text)).to_lowercase());
            if code.get(i + 1).is_some_and(|d| d.text(text) == ".") {
                i += 2;
            } else {
                i += 1;
                break;
            }
        }
        out.extend(name);
    }
    out
}

/// Names a `WITH` gives: `name AS (` and `name (columns) AS (`.
fn cte_names(text: &str, code: &[&Token]) -> HashSet<String> {
    // Where each opening bracket closes, found once.
    let mut closes = vec![None; code.len()];
    let mut open = Vec::new();
    for (k, t) in code.iter().enumerate() {
        match t.text(text) {
            "(" => open.push(k),
            ")" => {
                if let Some(o) = open.pop() {
                    closes[o] = Some(k);
                }
            }
            _ => {}
        }
    }
    let mut out = HashSet::new();
    for i in 0..code.len() {
        if !is_name(code[i]) {
            continue;
        }
        let mut j = i + 1;
        if code.get(j).is_some_and(|t| t.text(text) == "(") {
            match closes[j] {
                Some(c) => j = c + 1,
                None => continue,
            }
        }
        let is_as = code.get(j).is_some_and(|t| lower(text, t) == "as");
        // `materialized` and `not materialized` may sit between AS and the bracket.
        let then = code.get(j + 1).map(|t| lower(text, t));
        if is_as && matches!(then.as_deref(), Some("(" | "materialized" | "not")) {
            out.insert(lex::unquote(code[i].text(text)).to_lowercase());
        }
    }
    out
}

/// Columns every table has without listing them.
fn system_column(dialect: Dialect, column: &str) -> bool {
    let c = column.to_ascii_lowercase();
    match dialect {
        Dialect::Postgres => matches!(
            c.as_str(),
            "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid" | "oid"
        ),
        Dialect::Sqlite => matches!(c.as_str(), "rowid" | "oid" | "_rowid_"),
        Dialect::Mysql => false,
    }
}

/// Names that exist without being listed in a schema: catalogs every database keeps.
fn built_in(dialect: Dialect, table: &TableRef) -> bool {
    let name = table.name.to_ascii_lowercase();
    let schema = table.schema.as_deref().map(str::to_ascii_lowercase);
    if matches!(
        schema.as_deref(),
        Some(
            "information_schema"
                | "pg_catalog"
                | "pg_toast"
                | "mysql"
                | "performance_schema"
                | "sys"
                | "sqlite_temp_master"
                | "temp"
        )
    ) {
        return true;
    }
    match dialect {
        Dialect::Postgres => name.starts_with("pg_"),
        Dialect::Mysql => name == "dual",
        Dialect::Sqlite => {
            name.starts_with("sqlite_") || name.starts_with("pragma_") || name.starts_with("json_")
        }
    }
}

fn push(out: &mut Vec<Diagnostic>, range: Range<usize>, severity: Severity, message: String) {
    out.push(Diagnostic {
        range,
        severity,
        message,
        name: false,
    });
}

/// Marks the last finding as one about a name.
fn mark_name(out: &mut [Diagnostic]) {
    if let Some(d) = out.last_mut() {
        d.name = true;
    }
}

fn lint_statement(
    text: &str,
    base: usize,
    dialect: Dialect,
    catalog: &dyn Catalog,
    created: &HashSet<String>,
    out: &mut Vec<Diagnostic>,
) {
    let tokens = lex::tokens(text, dialect);
    let at = |r: &Range<usize>| base + r.start..base + r.end;

    // Strings, names and comments that never end.
    for t in tokens.iter().filter(|t| t.open) {
        let what = match t.kind {
            Kind::String => "This string is never closed",
            Kind::Quoted => "This quoted name is never closed",
            Kind::BlockComment => "This comment is never closed",
            _ => continue,
        };
        let end = text[t.range.start..]
            .char_indices()
            .nth(1)
            .map_or(t.range.end, |(i, _)| t.range.start + i);
        push(out, at(&(t.range.start..end)), Severity::Error, what.into());
    }

    let code: Vec<&Token> = tokens.iter().filter(|t| t.is_code()).collect();

    // Brackets.
    let mut open: Vec<&Token> = Vec::new();
    for t in &code {
        if t.kind != Kind::Punct {
            continue;
        }
        match t.text(text) {
            "(" => open.push(t),
            ")" if open.pop().is_none() => push(
                out,
                at(&t.range),
                Severity::Error,
                "Nothing opens this bracket".into(),
            ),
            _ => {}
        }
    }
    for t in open {
        push(
            out,
            at(&t.range),
            Severity::Error,
            "This bracket is never closed".into(),
        );
    }

    let Some(first) = code.first() else { return };
    let verb = lower(text, first);

    // UPDATE and DELETE without WHERE.
    if matches!(verb.as_str(), "update" | "delete") {
        let mut depth = 0i32;
        let mut has_where = false;
        for t in &code {
            match t.text(text) {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ if depth == 0 && lower(text, t) == "where" => has_where = true,
                _ => {}
            }
        }
        // MySQL's `DELETE ... LIMIT n` and `UPDATE ... LIMIT n` touch at most n rows, and
        // its `UPDATE a JOIN b ON ...` only the rows that join.
        let limited = dialect == Dialect::Mysql
            && code
                .iter()
                .any(|t| matches!(lower(text, t).as_str(), "limit" | "join"));
        if !has_where && !limited {
            let message = if verb == "update" {
                "UPDATE without WHERE changes every row"
            } else {
                "DELETE without WHERE removes every row"
            };
            push(out, at(&first.range), Severity::Warning, message.into());
        }
    }

    // Comparisons with NULL, outside SET lists and DDL.
    if !matches!(verb.as_str(), "create" | "alter") {
        for (i, t) in code.iter().enumerate() {
            let op = t.text(text);
            if t.kind != Kind::Punct || !matches!(op, "=" | "<>" | "!=") {
                continue;
            }
            if !code
                .get(i + 1)
                .is_some_and(|n| n.kind == Kind::Word && lower(text, n) == "null")
            {
                continue;
            }
            // Assignments: `SET a = NULL`, and MySQL's `ON DUPLICATE KEY UPDATE a = NULL`.
            if matches!(
                complete::clause_of(text, &code[..i]),
                Some("set" | "update")
            ) {
                continue;
            }
            let null = code[i + 1];
            let fix = if op == "=" { "IS NULL" } else { "IS NOT NULL" };
            push(
                out,
                base + t.range.start..base + null.range.end,
                Severity::Warning,
                format!("A comparison with NULL is never true; use {fix}"),
            );
        }
    }

    // Tables and columns.
    // Statements whose FROM and INTO name files, roles or streams rather than tables.
    if matches!(
        verb.as_str(),
        "copy" | "grant" | "revoke" | "load" | "fetch" | "move" | "declare" | "comment"
    ) {
        return;
    }
    let spans = complete::table_spans(text, &code, &(0..0));
    let ctes = cte_names(text, &code);
    for span in &spans {
        let t = &span.table;
        let lname = t.name.to_lowercase();
        if span.call || ctes.contains(&lname) || created.contains(&lname) || built_in(dialect, t) {
            continue;
        }
        if catalog.has_table(t.schema.as_deref(), &t.name) == Some(false) {
            push(
                out,
                at(&span.range),
                Severity::Warning,
                format!("No table or view named {}", t.name),
            );
            mark_name(out);
        }
    }
    let tables: Vec<TableRef> = spans
        .iter()
        .filter(|s| !s.call)
        .map(|s| s.table.clone())
        .collect();
    let inside_span = |r: &Range<usize>| {
        spans
            .iter()
            .any(|s: &TableSpan| s.range.start <= r.start && r.end <= s.range.end)
    };
    for i in 0..code.len() {
        let (q, dot, c) = match (code.get(i), code.get(i + 1), code.get(i + 2)) {
            (Some(q), Some(d), Some(c)) if d.text(text) == "." && is_name(q) && is_name(c) => {
                (q, d, c)
            }
            _ => continue,
        };
        // Only `q.c` written tight, with nothing dotted before or after it, and not a
        // call such as `schema.function(`.
        if q.range.end != dot.range.start || dot.range.end != c.range.start {
            continue;
        }
        if i > 0 && code[i - 1].text(text) == "." {
            continue;
        }
        if code
            .get(i + 3)
            .is_some_and(|n| matches!(n.text(text), "." | "("))
        {
            continue;
        }
        if inside_span(&q.range) || c.open || q.open {
            continue;
        }
        let qualifier = lex::unquote(q.text(text));
        let same = tables
            .iter()
            .filter(|t| {
                t.alias
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(&qualifier))
                    || (t.alias.is_none() && t.name.eq_ignore_ascii_case(&qualifier))
            })
            .count();
        if same != 1 {
            continue;
        }
        let Some(table) = complete::resolve(&tables, std::slice::from_ref(&qualifier)) else {
            continue;
        };
        if ctes.contains(&table.name.to_lowercase()) {
            continue;
        }
        let column = lex::unquote(c.text(text));
        if system_column(dialect, &column) {
            continue;
        }
        if catalog.has_column(table.schema.as_deref(), &table.name, &column) == Some(false) {
            push(
                out,
                at(&c.range),
                Severity::Warning,
                format!("{} has no column {column}", table.name),
            );
            mark_name(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::lang::{Language, split};

    #[derive(Default)]
    struct Fake {
        tables: HashMap<String, Vec<String>>,
        complete: bool,
    }

    impl Fake {
        fn with(tables: &[(&str, &[&str])]) -> Self {
            Self {
                tables: tables
                    .iter()
                    .map(|(t, c)| (t.to_string(), c.iter().map(|c| c.to_string()).collect()))
                    .collect(),
                complete: true,
            }
        }
    }

    impl Catalog for Fake {
        fn has_table(&self, _: Option<&str>, name: &str) -> Option<bool> {
            if !self.complete {
                return None;
            }
            Some(self.tables.keys().any(|t| t.eq_ignore_ascii_case(name)))
        }
        fn has_column(&self, _: Option<&str>, name: &str, column: &str) -> Option<bool> {
            self.tables
                .iter()
                .find(|(t, _)| t.eq_ignore_ascii_case(name))
                .map(|(_, c)| c.iter().any(|k| k.eq_ignore_ascii_case(column)))
        }
    }

    fn lint_with(text: &str, catalog: &dyn Catalog) -> Vec<(String, String)> {
        let ranges = split::statement_ranges(text, Language::Sql(Dialect::Postgres));
        lint_sql(text, Dialect::Postgres, &ranges, catalog)
            .into_iter()
            .map(|d| (text[d.range].to_owned(), d.message))
            .collect()
    }

    fn lint(text: &str) -> Vec<(String, String)> {
        lint_with(text, &NoCatalog)
    }

    #[test]
    fn clean_sql_has_no_findings() {
        assert!(
            lint("select * from users where id = 1; update t set a = null where id = 2").is_empty()
        );
        assert!(lint("").is_empty());
    }

    #[test]
    fn updates_and_deletes_without_where() {
        let found = lint("update users set name = 'x';\ndelete from users");
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].0, "update");
        assert!(found[0].1.contains("every row"));
        assert_eq!(found[1].0, "delete");
        // WHERE inside a subquery does not count.
        let found = lint(
            "delete from t where id in (select 1); delete from t using (select 1 where true) s",
        );
        assert_eq!(found.len(), 1);
        // MySQL's LIMIT bounds it.
        let text = "delete from t limit 10";
        let ranges = split::statement_ranges(text, Language::Sql(Dialect::Mysql));
        assert!(lint_sql(text, Dialect::Mysql, &ranges, &NoCatalog).is_empty());
    }

    #[test]
    fn null_comparisons() {
        let found = lint("select * from t where a = null or b <> NULL");
        assert_eq!(
            found,
            vec![
                (
                    "= null".into(),
                    "A comparison with NULL is never true; use IS NULL".into()
                ),
                (
                    "<> NULL".into(),
                    "A comparison with NULL is never true; use IS NOT NULL".into()
                ),
            ]
        );
        assert!(lint("update t set a = null, b = null where c is null").is_empty());
        assert!(lint("alter table t alter column a set default null").is_empty());
    }

    #[test]
    fn unclosed_strings_comments_and_brackets() {
        let found = lint("select 'abc from t");
        assert_eq!(
            found,
            vec![("'".into(), "This string is never closed".into())]
        );
        let found = lint("select (1 + (2) from t");
        assert_eq!(
            found,
            vec![("(".into(), "This bracket is never closed".into())]
        );
        let found = lint("select 1) from t");
        assert_eq!(
            found,
            vec![(")".into(), "Nothing opens this bracket".into())]
        );
        let found = lint("select 1 /* note");
        assert_eq!(found[0].1, "This comment is never closed");
        // A multi-byte character right after the quote.
        let found = lint("select 'é");
        assert_eq!(found[0].0, "'");
    }

    #[test]
    fn unknown_tables_only_when_sure() {
        let cat = Fake::with(&[("users", &["id", "name"]), ("orders", &["id", "user_id"])]);
        let found = lint_with("select * from users u join nope n on n.id = u.id", &cat);
        assert_eq!(
            found,
            vec![("nope".into(), "No table or view named nope".into())]
        );
        // A catalog that has not loaded says nothing.
        let unsure = Fake {
            complete: false,
            ..Fake::default()
        };
        assert!(lint_with("select * from nope", &unsure).is_empty());
        // CTEs, tables made earlier in the script, functions and catalogs are known.
        assert!(
            lint_with(
                "with recent as (select * from orders) select * from recent;\n\
                 create table scratch (id int); insert into scratch values (1);\n\
                 select * from generate_series(1, 3) g, pg_class, information_schema.tables;\n\
                 select id into backup from users where id = 1",
                &cat
            )
            .is_empty()
        );
        let found = lint_with("select * from public.nope", &cat);
        assert_eq!(found[0].0, "public.nope");
    }

    #[test]
    fn unknown_columns_on_known_tables() {
        let cat = Fake::with(&[("users", &["id", "name"]), ("orders", &["id", "user_id"])]);
        let found = lint_with(
            "select u.nam, o.user_id, users.id from users u join orders o on o.usr = u.id",
            &cat,
        );
        let cols: Vec<&str> = found.iter().map(|f| f.0.as_str()).collect();
        // `users.id` names the table under its alias, which is left to the server.
        assert_eq!(cols, vec!["nam", "usr"]);
        assert_eq!(found[0].1, "users has no column nam");
        // Quoted names, stars, calls and three-part names are left alone.
        assert!(
            lint_with(
                "select u.\"Name\", u.*, u.id, pg_catalog.now(), a.b.c from users u",
                &Fake::with(&[("users", &["id", "Name"])])
            )
            .is_empty()
        );
        // An alias used twice is ambiguous and skipped.
        assert!(
            lint_with(
                "select x.zzz from users x where exists (select 1 from orders x)",
                &cat
            )
            .is_empty()
        );
    }

    #[test]
    fn keywords_that_look_like_table_words() {
        let cat = Fake::with(&[("users", &["id", "name", "created"]), ("orders", &["id"])]);
        assert!(
            lint_with(
                "select extract(year from u.created), trim(both ' ' from u.name) from users u \
                 where u.id is distinct from 1 for update skip locked;\n\
                 select * from only users;\n\
                 copy users from stdin;\n\
                 revoke select on users from reporting;\n\
                 with t as (select 1) select * into backup from t;\n\
                 select u.ctid, u.xmin from users u where u.id = 1",
                &cat
            )
            .is_empty()
        );
        let text = "insert into orders (id) values (1) on duplicate key update id = null;\n\
                    update orders o join users u on u.id = o.id set o.id = 1";
        let ranges = split::statement_ranges(text, Language::Sql(Dialect::Mysql));
        assert!(lint_sql(text, Dialect::Mysql, &ranges, &cat).is_empty());
        // A real table after a function's FROM is still checked.
        let found = lint_with("select extract(year from now()) from nope", &cat);
        assert_eq!(found[0].0, "nope");
    }

    #[test]
    fn findings_are_capped_and_big_texts_skipped() {
        let text = "delete from t;".repeat(MAX_FINDINGS + 50);
        assert_eq!(lint(&text).len(), MAX_FINDINGS);
        let big = "x".repeat(MAX_TEXT + 1);
        assert!(lint(&big).is_empty());
    }
}
