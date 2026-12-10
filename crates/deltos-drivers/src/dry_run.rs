//! Dry runs: a read that counts the rows an `UPDATE` or `DELETE` would touch, or the
//! documents a MongoDB update, replace or delete would, so the person can see it before
//! the write runs.
//!
//! The count is capped at [`CAP`] rows, so it scans no more than the write would to find
//! its rows, and often far less. It is built only for statements this module fully
//! understands: one statement, one table, a plain `WHERE` that calls only built-in
//! functions without side effects. Anything else (joins, `UPDATE ... FROM`, `WITH`,
//! `WHERE CURRENT OF`, `nextval` or a function of the database's own, MySQL's `/*! */`
//! code comments) gets no count rather than a wrong one, or one with side effects.
//! Every count is checked with [`classify`](crate::classify) to be a read before it is
//! offered.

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
        // Their SQL differs (no `LIMIT` in SQL Server) or has no such writes; a DuckDB
        // write may reach files and other connections, and a plugin's language is its own.
        DriverKind::Cassandra
        | DriverKind::Redis
        | DriverKind::Clickhouse
        | DriverKind::Mssql
        | DriverKind::Duckdb
        | DriverKind::Plugin => {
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
    let parts = parts(text, piece, dialect)?;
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

/// Words that end the table of an `UPDATE` or `DELETE`, or its condition. `RETURNING`
/// is one only where it is a reserved word; MySQL takes it for a column name, and a
/// MariaDB statement that returns rows gets no count.
fn tail_words(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        Dialect::Mysql => &["WHERE", "ORDER", "LIMIT"],
        Dialect::Postgres | Dialect::Sqlite => &["WHERE", "RETURNING", "ORDER", "LIMIT"],
    }
}

/// Functions a condition may call: built-ins that only compute a value. A condition
/// that calls anything else (a function of the database's own, `nextval`, `pg_sleep`,
/// an advisory lock) gets no count, because the count would run it before the person
/// confirmed anything. Keywords that may stand before a parenthesis are listed too.
const PURE_CALLS: &[&str] = &[
    // Keywords.
    "div",
    "escape",
    "glob",
    "group",
    "ilike",
    "interval",
    "limit",
    "offset",
    "regexp",
    "rlike",
    "using",
    "xor",
    // Type names in casts.
    "char",
    "decimal",
    "numeric",
    "varchar",
    // More built-ins that only compute.
    "age",
    "array_length",
    "btrim",
    "curdate",
    "current_timestamp",
    "date_add",
    "date_sub",
    "datediff",
    "day",
    "from_unixtime",
    "if",
    "instr",
    "md5",
    "month",
    "regexp_replace",
    "split_part",
    "strpos",
    "typeof",
    "unix_timestamp",
    "year",
    "all",
    "and",
    "any",
    "as",
    "between",
    "by",
    "case",
    "distinct",
    "else",
    "except",
    "exists",
    "filter",
    "from",
    "having",
    "in",
    "intersect",
    "is",
    "join",
    "like",
    "not",
    "on",
    "or",
    "over",
    "select",
    "some",
    "then",
    "union",
    "values",
    "when",
    "where",
    // Built-in functions without side effects.
    "abs",
    "array",
    "avg",
    "cast",
    "ceil",
    "ceiling",
    "char_length",
    "coalesce",
    "concat",
    "count",
    "date",
    "date_part",
    "date_trunc",
    "datetime",
    "extract",
    "floor",
    "greatest",
    "ifnull",
    "isnull",
    "json_extract",
    "json_extract_path_text",
    "jsonb_extract_path_text",
    "julianday",
    "least",
    "left",
    "length",
    "lower",
    "ltrim",
    "max",
    "min",
    "mod",
    "now",
    "nullif",
    "octet_length",
    "position",
    "power",
    "replace",
    "right",
    "round",
    "row",
    "rtrim",
    "sqrt",
    "strftime",
    "substr",
    "substring",
    "sum",
    "time",
    "to_char",
    "to_date",
    "to_timestamp",
    "trim",
    "unixepoch",
    "upper",
];

/// Whether every call in `tokens` is one of [`PURE_CALLS`], and nothing else in them
/// changes state. A quoted name before a parenthesis, or a name qualified with a schema
/// (`app.lower(x)`), is a call of something else. MySQL's `:=` and `@variables` change
/// session variables.
///
/// What this cannot see: PostgreSQL's `t.func` written as a column, user-defined
/// operators and casts, and a function of the database's own that is named like a
/// keyword in the list. Those run in the count as they would in the write.
fn only_pure_calls(tokens: &[Token], dialect: Dialect) -> bool {
    let assigns = tokens
        .windows(2)
        .any(|w| w[0].text == ":" && w[1].kind == Kind::Equals);
    let variables = dialect == Dialect::Mysql && tokens.iter().any(|x| x.text.starts_with('@'));
    if assigns || variables {
        return false;
    }
    tokens.iter().enumerate().all(|(i, x)| {
        if !tokens.get(i + 1).is_some_and(|n| n.kind == Kind::Open) {
            return true;
        }
        let qualified = i > 0 && tokens[i - 1].text == ".";
        match x.kind {
            Kind::Word => !qualified && PURE_CALLS.iter().any(|f| x.text.eq_ignore_ascii_case(f)),
            Kind::Other => !x.text.starts_with(['"', '`', '[']),
            _ => true,
        }
    })
}

/// Whether the parentheses in `tokens` pair up. The tokenizer does not go below depth
/// 0, so a stray `)` would otherwise end the condition early in the count.
fn balanced(tokens: &[Token]) -> bool {
    let mut open = 0i64;
    for x in tokens {
        match x.kind {
            Kind::Open => open += 1,
            Kind::Close => {
                open -= 1;
                if open < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    open == 0
}

fn parts<'a>(text: &'a str, t: &[Token<'a>], dialect: Dialect) -> Option<Parts<'a>> {
    let head = t.first()?;
    if head.kind != Kind::Word {
        return None;
    }
    let depth = head.depth;
    if !balanced(t) {
        return None;
    }
    let tails = tail_words(dialect);
    if dialect == Dialect::Mysql && t.iter().any(|x| x.depth == depth && x.is("RETURNING")) {
        return None;
    }
    let top = |i: usize, words: &[&str]| {
        t.get(i)
            .is_some_and(|x| x.depth == depth && words.iter().any(|w| x.is(w)))
    };
    let mut i = 1;
    let (start, end, rest);
    if head.is("DELETE") {
        while top(i, &["LOW_PRIORITY", "QUICK", "IGNORE"]) {
            i += 1;
        }
        if !top(i, &["FROM"]) {
            return None;
        }
        i += 1;
        start = i;
        while i < t.len() && !top(i, tails) {
            i += 1;
        }
        end = i;
        rest = i;
    } else if head.is("UPDATE") {
        while top(i, &["LOW_PRIORITY", "IGNORE"]) {
            i += 1;
        }
        // SQLite's `UPDATE OR REPLACE` and the like.
        if dialect == Dialect::Sqlite && top(i, &["OR"]) {
            i += 2;
        }
        start = i;
        while i < t.len() && !top(i, &["SET"]) {
            i += 1;
        }
        end = i;
        // Past the assignments, to what follows them.
        let mut j = i + 1;
        while j < t.len() && !top(j, tails) {
            if top(j, &["FROM"]) {
                return None;
            }
            j += 1;
        }
        rest = j;
    } else {
        return None;
    }
    let target_tokens = t.get(start..end)?;
    if !plain_target(target_tokens, dialect) {
        return None;
    }
    let target = span(text, target_tokens)?;
    tail(text, t, rest, depth, dialect, target)
}

/// Whether the tokens name one table, in the shapes an `UPDATE` or `DELETE` of one table
/// takes: `[ONLY] name[.name…] [*] [[AS] alias]`, with MySQL's `PARTITION (…)` and
/// SQLite's `[NOT] INDEXED [BY index]`. Anything more (a join, a list) is refused.
fn plain_target(t: &[Token], dialect: Dialect) -> bool {
    let is_name = |x: Option<&Token>| {
        x.is_some_and(|x| match x.kind {
            Kind::Word => !["PARTITION", "INDEXED", "NOT", "AS", "ONLY"]
                .iter()
                .any(|w| x.is(w)),
            Kind::Other => x.text.starts_with(['"', '`', '[']),
            _ => false,
        })
    };
    let mut i = 0;
    if dialect == Dialect::Postgres && t.first().is_some_and(|x| x.is("ONLY")) {
        i += 1;
    }
    if !is_name(t.get(i)) {
        return false;
    }
    i += 1;
    while t.get(i).is_some_and(|x| x.text == ".") {
        if !is_name(t.get(i + 1)) {
            return false;
        }
        i += 2;
    }
    if dialect == Dialect::Postgres && t.get(i).is_some_and(|x| x.text == "*") {
        i += 1;
    }
    let (mut alias, mut partition, mut indexed) = (false, false, false);
    while i < t.len() {
        if !alias && t[i].is("AS") && is_name(t.get(i + 1)) {
            alias = true;
            i += 2;
        } else if !alias && is_name(t.get(i)) {
            alias = true;
            i += 1;
        } else if dialect == Dialect::Mysql
            && !partition
            && t[i].is("PARTITION")
            && t.get(i + 1).is_some_and(|x| x.kind == Kind::Open)
        {
            // Partition names and commas up to the closing parenthesis.
            let mut j = i + 2;
            while t
                .get(j)
                .is_some_and(|x| matches!(x.kind, Kind::Word | Kind::Comma))
            {
                j += 1;
            }
            if !t.get(j).is_some_and(|x| x.kind == Kind::Close) {
                return false;
            }
            partition = true;
            i = j + 1;
        } else if dialect == Dialect::Sqlite && !indexed && t[i].is("NOT") {
            if !t.get(i + 1).is_some_and(|x| x.is("INDEXED")) {
                return false;
            }
            indexed = true;
            i += 2;
        } else if dialect == Dialect::Sqlite && !indexed && t[i].is("INDEXED") {
            if !t.get(i + 1).is_some_and(|x| x.is("BY")) || !is_name(t.get(i + 2)) {
                return false;
            }
            indexed = true;
            i += 3;
        } else {
            return false;
        }
    }
    true
}

/// `WHERE`, `ORDER BY`, `LIMIT` and `RETURNING` from `i` on.
fn tail<'a>(
    text: &'a str,
    t: &[Token<'a>],
    mut i: usize,
    depth: u32,
    dialect: Dialect,
    target: &'a str,
) -> Option<Parts<'a>> {
    let top = |i: usize, words: &[&str]| {
        t.get(i)
            .is_some_and(|x| x.depth == depth && words.iter().any(|w| x.is(w)))
    };
    let after_condition: &[&str] = match dialect {
        Dialect::Mysql => &["ORDER", "LIMIT"],
        _ => &["RETURNING", "ORDER", "LIMIT"],
    };
    let mut condition = None;
    if top(i, &["WHERE"]) {
        i += 1;
        if top(i, &["CURRENT"]) {
            return None;
        }
        let start = i;
        while i < t.len() && !top(i, after_condition) {
            i += 1;
        }
        let tokens = t.get(start..i)?;
        if !only_pure_calls(tokens, dialect) {
            return None;
        }
        condition = Some(span(text, tokens)?);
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
    if i < t.len() {
        // Only `RETURNING`, which does not change what is counted, may follow, and
        // nothing that would have been part of the statement's own clauses after it.
        if dialect == Dialect::Mysql
            || !top(i, &["RETURNING"])
            || (i + 1..t.len()).any(|j| top(j, &["WHERE", "ORDER", "LIMIT", "SET", "FROM"]))
        {
            return None;
        }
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
    let mut start = (first.text.as_ptr() as usize).checked_sub(base)?;
    let end = (last.text.as_ptr() as usize)
        .checked_sub(base)?
        .checked_add(last.text.len())?;
    // The tokenizer folds PostgreSQL's `E` prefix into the string after it; it belongs
    // to the text, or `E'a\\b'` would read as another value.
    let bytes = text.as_bytes();
    if first.text.starts_with('\'')
        && start > 0
        && matches!(bytes[start - 1], b'e' | b'E')
        && (start < 2 || !(bytes[start - 2].is_ascii_alphanumeric() || bytes[start - 2] == b'_'))
    {
        start -= 1;
    }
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
    fn findings_from_review() {
        // The `E` of an escape string stays with it.
        assert_eq!(
            pg("DELETE FROM t WHERE E'a\\\\b' = col").as_deref(),
            Some(count("t WHERE (E'a\\\\b' = col)", CAP + 1).as_str())
        );
        let my = |sql: &str| dry_run(sql, DriverKind::Mysql).map(|d| d.statement);
        // Joins of any spelling are refused.
        assert!(my("UPDATE a STRAIGHT_JOIN b ON a.id = b.id SET a.x = 1 WHERE b.y = 2").is_none());
        assert!(my("UPDATE a NATURAL JOIN b SET a.x = 1").is_none());
        assert!(pg("UPDATE a LEFT JOIN b ON a.id = b.id SET x = 1").is_none());
        // `returning` is a column name in MySQL, and the WHERE after it is kept.
        assert!(my("UPDATE t SET returning = 1 WHERE id = 2").is_none());
        assert!(pg("UPDATE t SET a = 1 RETURNING a WHERE id = 2").is_none());
        // Calls with side effects are never made by a count.
        for sql in [
            "DELETE FROM t WHERE id = nextval('s')",
            "DELETE FROM t WHERE process_job(id)",
            "DELETE FROM t WHERE pg_advisory_lock(1) IS NOT NULL",
            "DELETE FROM t WHERE id IN (SELECT id FROM u WHERE pg_sleep(100) IS NULL)",
            "DELETE FROM t WHERE \"f\"(id)",
        ] {
            assert!(pg(sql).is_none(), "{sql}");
        }
        assert!(my("DELETE FROM t WHERE sleep(100) = 0").is_none());
        // Second round: qualified calls, assignments and stray parentheses.
        assert!(pg("DELETE FROM t WHERE myschema.lower(x) = 'a'").is_none());
        assert!(my("DELETE FROM t WHERE app.replace(x) = 'a'").is_none());
        assert!(my("DELETE FROM t WHERE (@a := @a + 1) > 0").is_none());
        assert!(my("DELETE FROM t WHERE @limit > 0").is_none());
        assert!(pg("DELETE FROM t WHERE a = 1) UNION ALL (SELECT 1 FROM big").is_none());
        assert!(pg("DELETE FROM t WHERE (a = 1").is_none());
        // Common conditions that compute only.
        assert!(my("DELETE FROM logs WHERE at < DATE_SUB(NOW(), INTERVAL 30 DAY)").is_some());
        assert!(pg("DELETE FROM t WHERE x::numeric(10,2) > 1 AND a ILIKE ('%' || b)").is_some());
        // PostgreSQL's `@` is an operator, not a variable.
        assert!(pg("DELETE FROM t WHERE @ a > 1").is_some());
        // Built-ins that only compute are fine.
        assert!(
            pg("DELETE FROM t WHERE lower(name) IN (SELECT lower(n) FROM u WHERE EXISTS (SELECT 1)) AND at < now()")
                .is_some()
        );
        // Shapes of one table that are allowed.
        assert!(pg("DELETE FROM ONLY s.t * AS x WHERE x.a = 1").is_some());
        assert!(my("DELETE FROM t PARTITION (p0, p1) WHERE a = 1").is_some());
        assert!(my("DELETE FROM `db`.`t` AS x WHERE x.a = 1").is_some());
        assert!(dry_run("DELETE FROM t INDEXED BY i WHERE a = 1", DriverKind::Sqlite).is_some());
        assert!(dry_run("UPDATE t NOT INDEXED SET a = 1", DriverKind::Sqlite).is_some());
        assert!(pg("DELETE FROM t x y WHERE a = 1").is_none());
        assert!(pg("DELETE FROM 'x' WHERE a = 1").is_none());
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
