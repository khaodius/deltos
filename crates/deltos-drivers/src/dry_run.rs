//! Dry runs: a read that counts the rows an `UPDATE` or `DELETE` would touch, or the
//! documents a MongoDB update, replace or delete would, so the person can see it before
//! the write runs.
//!
//! The count is capped at [`CAP`] rows, so it costs at most what the write would spend
//! finding its rows, and usually far less. It is built only for statements this module
//! fully understands: one statement, one table, a plain `WHERE`. Anything else (joins,
//! `UPDATE ... FROM`, `WITH`, `WHERE CURRENT OF`, MySQL's `/*! */` code comments) gets
//! no count rather than a wrong one. Every count is checked with
//! [`classify`](crate::classify) to be a read before it is offered.

use deltos_data::DriverKind;

use crate::classify::{self, Kind, Token};
use crate::sql::Dialect;

/// Rows counted at most. A count that reaches past it is shown as "more than".
pub const CAP: u64 = 100_000;

/// The statement that counts, and how to read its answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryRun {
    /// A read whose first cell is the count; no rows at all means 0.
    pub statement: String,
    /// When set, a count above it means "more than this many".
    pub cap: Option<u64>,
    /// The write changes only the first match (MongoDB's `updateOne`, `deleteOne`,
    /// `replaceOne`).
    pub first_only: bool,
    /// The write inserts a document when nothing matches.
    pub upsert: bool,
}

/// The count for `text`, a single write, on a database of `kind`. `None` when the
/// statement is not an `UPDATE` or `DELETE` this module can count safely.
pub fn dry_run(text: &str, kind: DriverKind) -> Option<DryRun> {
    let dry = match kind {
        DriverKind::Mongodb => mongo(text)?,
        DriverKind::Mysql => sql(text, Dialect::Mysql)?,
        DriverKind::Sqlite => sql(text, Dialect::Sqlite)?,
        DriverKind::Postgres => sql(text, Dialect::Postgres)?,
        // Their SQL differs (no `LIMIT` in SQL Server) or has no such writes.
        DriverKind::Cassandra | DriverKind::Redis | DriverKind::Clickhouse | DriverKind::Mssql => {
            return None;
        }
    };
    classify::assess(&dry.statement, kind)
        .is_read_only()
        .then_some(dry)
}

// ---- SQL ------------------------------------------------------------------------------

fn sql(text: &str, dialect: Dialect) -> Option<DryRun> {
    if dialect == Dialect::Mysql && (text.contains("/*!") || text.contains("/*M!")) {
        return None;
    }
    let usual = sql_reading(text, dialect, false)?;
    // Where a backslash may or may not escape, both readings must agree.
    if dialect != Dialect::Sqlite && text.contains('\\') {
        let other = sql_reading(text, dialect, true)?;
        if other != usual {
            return None;
        }
    }
    Some(usual)
}

/// The parts of a write that the count needs, as text from the statement.
struct Parts<'a> {
    target: &'a str,
    condition: Option<&'a str>,
    limit: Option<u64>,
}

fn sql_reading(text: &str, dialect: Dialect, other_escapes: bool) -> Option<DryRun> {
    let tokens = classify::tokenize(text, dialect, other_escapes);
    let mut pieces = tokens
        .split(|t| t.kind == Kind::Semi)
        .filter(|p| !p.is_empty());
    let piece = pieces.next()?;
    if pieces.next().is_some() {
        return None;
    }
    let parts = parts(text, piece)?;
    let (limit, cap) = match parts.limit {
        Some(n) if n <= CAP => (n, None),
        _ => (CAP + 1, Some(CAP)),
    };
    let condition = parts
        .condition
        .map(|c| format!(" WHERE ({c})"))
        .unwrap_or_default();
    Some(DryRun {
        statement: format!(
            "SELECT COUNT(*) FROM (SELECT 1 FROM {}{condition} LIMIT {limit}) AS deltos_dry_run",
            parts.target
        ),
        cap,
        first_only: false,
        upsert: false,
    })
}

/// Words that end the table name of an `UPDATE` or `DELETE`, or its condition.
const TAIL_WORDS: &[&str] = &["WHERE", "RETURNING", "ORDER", "LIMIT"];

fn parts<'a>(text: &'a str, t: &[Token<'a>]) -> Option<Parts<'a>> {
    let head = t.first()?;
    if head.kind != Kind::Word {
        return None;
    }
    let depth = head.depth;
    let top = |i: usize, words: &[&str]| {
        t.get(i)
            .is_some_and(|x| x.depth == depth && words.iter().any(|w| x.is(w)))
    };
    let mut i = 1;
    let target_end;
    if head.is("DELETE") {
        while top(i, &["LOW_PRIORITY", "QUICK", "IGNORE"]) {
            i += 1;
        }
        if !top(i, &["FROM"]) {
            return None;
        }
        i += 1;
        let start = i;
        while i < t.len() && !top(i, TAIL_WORDS) {
            if top(i, &["USING"]) {
                return None;
            }
            i += 1;
        }
        target_end = i;
        i = start;
    } else if head.is("UPDATE") {
        while top(i, &["LOW_PRIORITY", "IGNORE"]) {
            i += 1;
        }
        // SQLite's `UPDATE OR REPLACE` and the like.
        if top(i, &["OR"]) {
            i += 2;
        }
        let start = i;
        while i < t.len() && !top(i, &["SET"]) {
            i += 1;
        }
        target_end = i;
        // Past the assignments, to what follows them.
        let mut j = i + 1;
        while j < t.len() && !top(j, TAIL_WORDS) {
            if top(j, &["FROM"]) {
                return None;
            }
            j += 1;
        }
        let target = span(text, t.get(start..target_end)?)?;
        let target = check_target(t.get(start..target_end)?, depth).then_some(target)?;
        return tail(text, t, j, depth, target);
    } else {
        return None;
    }
    let target_tokens = t.get(i..target_end)?;
    let target = span(text, target_tokens)?;
    if !check_target(target_tokens, depth) {
        return None;
    }
    tail(text, t, target_end, depth, target)
}

/// A single table, perhaps with an alias: no list, no join.
fn check_target(tokens: &[Token], depth: u32) -> bool {
    !tokens.is_empty()
        && !tokens.iter().any(|x| {
            x.depth == depth
                && (x.kind == Kind::Comma
                    || x.is("JOIN")
                    || x.is("SET")
                    || x.is("FROM")
                    || x.is("USING"))
        })
        && tokens[0].kind != Kind::Open
}

/// `WHERE`, `ORDER BY`, `LIMIT` and `RETURNING` from `i` on.
fn tail<'a>(
    text: &'a str,
    t: &[Token<'a>],
    mut i: usize,
    depth: u32,
    target: &'a str,
) -> Option<Parts<'a>> {
    let top = |i: usize, words: &[&str]| {
        t.get(i)
            .is_some_and(|x| x.depth == depth && words.iter().any(|w| x.is(w)))
    };
    let mut condition = None;
    if top(i, &["WHERE"]) {
        i += 1;
        if top(i, &["CURRENT"]) {
            return None;
        }
        let start = i;
        while i < t.len() && !top(i, &["RETURNING", "ORDER", "LIMIT"]) {
            i += 1;
        }
        condition = Some(span(text, t.get(start..i)?)?);
    }
    if top(i, &["ORDER"]) {
        while i < t.len() && !top(i, &["RETURNING", "LIMIT"]) {
            i += 1;
        }
    }
    let mut limit = None;
    if top(i, &["LIMIT"]) {
        let n = t.get(i + 1)?;
        if n.kind != Kind::Other || !n.text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        limit = Some(n.text.parse::<u64>().ok()?);
        i += 2;
    }
    if i < t.len() && !top(i, &["RETURNING"]) {
        return None;
    }
    Some(Parts {
        target,
        condition,
        limit,
    })
}

/// The text from the first token's start to the last one's end, comments between them
/// included. `None` for no tokens, or tokens that are not slices of `text`.
fn span<'a>(text: &'a str, tokens: &[Token<'a>]) -> Option<&'a str> {
    let base = text.as_ptr() as usize;
    let first = tokens.first()?;
    let last = tokens.last()?;
    let start = (first.text.as_ptr() as usize).checked_sub(base)?;
    let end = (last.text.as_ptr() as usize)
        .checked_sub(base)?
        .checked_add(last.text.len())?;
    let out = text.get(start..end)?;
    (!out.trim().is_empty()).then_some(out)
}

// ---- MongoDB ---------------------------------------------------------------------------

#[cfg(feature = "mongodb")]
fn mongo(text: &str) -> Option<DryRun> {
    use crate::mongodb::print;
    use crate::mongodb::shell::{self, Command, Operation};
    use bson::Bson;

    let Ok(Command::Collection {
        database,
        collection,
        operation,
    }) = shell::parse(text)
    else {
        return None;
    };
    let (filter, first_only, upsert) = match operation {
        Operation::Update {
            filter,
            many,
            upsert,
            ..
        } => (filter, !many, upsert),
        Operation::Replace { filter, upsert, .. } => (filter, true, upsert),
        Operation::Delete { filter, many } => (filter, !many, false),
        _ => return None,
    };
    let quote = |s: &str| serde_json::to_string(s).ok();
    let db = match &database {
        Some(d) => format!("db.getSiblingDB({})", quote(d)?),
        None => "db".to_owned(),
    };
    let statement = format!(
        "{db}.getCollection({}).aggregate([{{$match: {}}}, {{$limit: {}}}, {{$count: \"n\"}}])",
        quote(&collection)?,
        print::compact(&Bson::Document(filter.clone())),
        CAP + 1
    );
    // The count must read back as the same collection and filter, or it is not offered.
    match shell::parse(&statement) {
        Ok(Command::Collection {
            database: d,
            collection: c,
            operation: Operation::Aggregate { pipeline, .. },
        }) if d == database
            && c == collection
            && pipeline
                .first()
                .and_then(|stage| stage.get_document("$match").ok())
                == Some(&filter) => {}
        _ => return None,
    }
    Some(DryRun {
        statement,
        cap: Some(CAP),
        first_only,
        upsert,
    })
}

#[cfg(not(feature = "mongodb"))]
fn mongo(_text: &str) -> Option<DryRun> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg(sql: &str) -> Option<String> {
        dry_run(sql, DriverKind::Postgres).map(|d| d.statement)
    }

    fn count(from: &str, limit: u64) -> String {
        format!("SELECT COUNT(*) FROM (SELECT 1 FROM {from} LIMIT {limit}) AS deltos_dry_run")
    }

    #[test]
    fn counts_deletes() {
        assert_eq!(
            pg("DELETE FROM orders WHERE status = 'void'").as_deref(),
            Some(count("orders WHERE (status = 'void')", CAP + 1).as_str())
        );
        assert_eq!(
            pg("delete from public.\"Order Items\" AS i where i.qty < 0 returning *;").as_deref(),
            Some(count("public.\"Order Items\" AS i WHERE (i.qty < 0)", CAP + 1).as_str())
        );
        assert_eq!(
            pg("DELETE FROM ONLY logs").as_deref(),
            Some(count("ONLY logs", CAP + 1).as_str())
        );
    }

    #[test]
    fn counts_updates() {
        assert_eq!(
            pg("UPDATE users SET name = 'x', note = (SELECT 'where') WHERE id IN (SELECT id FROM t)")
                .as_deref(),
            Some(count("users WHERE (id IN (SELECT id FROM t))", CAP + 1).as_str())
        );
        assert_eq!(
            pg("update t set a = 1").as_deref(),
            Some(count("t", CAP + 1).as_str())
        );
        // A line comment at the end of the condition can't swallow what follows it.
        assert_eq!(
            pg("UPDATE t SET a = 1 WHERE b = 2 -- why\n").as_deref(),
            Some(count("t WHERE (b = 2)", CAP + 1).as_str())
        );
        assert_eq!(
            pg("UPDATE t SET a = 1 WHERE b = 2 -- a\n OR c = 3").as_deref(),
            Some(count("t WHERE (b = 2 -- a\n OR c = 3)", CAP + 1).as_str())
        );
    }

    #[test]
    fn keeps_mysql_limits() {
        let my = |sql: &str| dry_run(sql, DriverKind::Mysql);
        let d = my("DELETE LOW_PRIORITY FROM t WHERE a = 1 ORDER BY id LIMIT 10").unwrap();
        assert_eq!(d.statement, count("t WHERE (a = 1)", 10));
        assert_eq!(d.cap, None);
        let d = my("UPDATE IGNORE t SET a = 2 ORDER BY b LIMIT 5000000").unwrap();
        assert_eq!(d.statement, count("t", CAP + 1));
        assert_eq!(d.cap, Some(CAP));
        assert!(my("DELETE FROM t LIMIT ?").is_none());
        assert!(my("/*!40000 DELETE FROM t */").is_none());
        // Read both ways, a backslash before a quote ends the string in different places.
        assert!(my("UPDATE t SET a = 'it\\'s' WHERE b = 1").is_none());
        assert!(my("UPDATE t SET a = 'C:\\dir' WHERE b = 1").is_some());
    }

    #[test]
    fn sqlite_or_clauses() {
        let d = dry_run(
            "UPDATE OR REPLACE t SET a = 1 WHERE rowid = 4",
            DriverKind::Sqlite,
        )
        .unwrap();
        assert_eq!(d.statement, count("t WHERE (rowid = 4)", CAP + 1));
    }

    #[test]
    fn refuses_what_it_cannot_count_exactly() {
        for sql in [
            "SELECT 1",
            "INSERT INTO t VALUES (1)",
            "DELETE FROM a USING b WHERE a.id = b.id",
            "UPDATE a SET x = b.x FROM b WHERE a.id = b.id",
            "UPDATE a JOIN b ON a.id = b.id SET a.x = 1",
            "UPDATE a, b SET a.x = 1 WHERE a.id = b.id",
            "DELETE a FROM a JOIN b ON a.id = b.id",
            "WITH d AS (SELECT 1) DELETE FROM t",
            "DELETE FROM t WHERE CURRENT OF c",
            "DELETE FROM t WHERE",
            "UPDATE t SET a = 1 WHERE b = 1; DELETE FROM t",
            "DELETE FROM t WHERE a = 1 LIMIT 5 OFFSET 2",
            "(DELETE FROM t)",
            "DELETE FROM t WHERE set_config('x', 'y', false) = 'y'",
            "",
            ";;",
        ] {
            assert!(pg(sql).is_none(), "{sql}");
        }
    }

    #[test]
    fn every_count_is_a_read() {
        for sql in [
            "DELETE FROM t WHERE a = 1",
            "UPDATE t SET a = 1",
            "DELETE FROM t WHERE x = 'a'' ) ; DROP TABLE t; --'",
        ] {
            let d = dry_run(sql, DriverKind::Postgres).unwrap();
            assert!(
                classify::assess(&d.statement, DriverKind::Postgres).is_read_only(),
                "{d:?}"
            );
        }
    }

    #[test]
    fn odd_text_does_not_panic() {
        for sql in [
            "UPDATE",
            "DELETE",
            "DELETE FROM",
            "UPDATE t SET",
            "UPDATE t",
            "é",
            "DELETE FROM é WHERE é",
            "UPDATE OR",
            "DELETE FROM t LIMIT",
            "DELETE FROM t WHERE (",
            "UPDATE t SET a = (",
        ] {
            for kind in [
                DriverKind::Postgres,
                DriverKind::Mysql,
                DriverKind::Sqlite,
                DriverKind::Mongodb,
            ] {
                let _ = dry_run(sql, kind);
            }
        }
    }

    #[cfg(feature = "mongodb")]
    #[test]
    fn counts_mongo_writes() {
        let m = |s: &str| dry_run(s, DriverKind::Mongodb);
        let d = m("db.orders.updateMany({status: 'new', at: {$lt: ISODate('2024-01-01T00:00:00Z')}}, {$set: {status: 'old'}})").unwrap();
        assert!(
            d.statement
                .starts_with("db.getCollection(\"orders\").aggregate([{$match: {")
        );
        assert!(d.statement.contains("{$limit: 100001}"));
        assert!(!d.first_only && !d.upsert);
        let d = m(
            "db.getSiblingDB('shop').orders.deleteOne({_id: ObjectId('64b7f0c2a1b2c3d4e5f60718')})",
        )
        .unwrap();
        assert!(
            d.statement
                .starts_with("db.getSiblingDB(\"shop\").getCollection(\"orders\")")
        );
        assert!(d.first_only);
        let d = m("db.orders.replaceOne({a: 1}, {a: 2}, {upsert: true})").unwrap();
        assert!(d.first_only && d.upsert);
        assert!(m("db.orders.deleteMany({})").is_some());
        assert!(m("db.orders.find({})").is_none());
        assert!(m("db.orders.insertOne({a: 1})").is_none());
        assert!(m("db.orders.drop()").is_none());
        assert!(m("not a statement").is_none());
    }

    #[test]
    fn other_databases_get_no_count() {
        assert!(dry_run("DELETE FROM t WHERE a = 1", DriverKind::Mssql).is_none());
        assert!(dry_run("DELETE FROM t WHERE a = 1", DriverKind::Clickhouse).is_none());
    }
}
