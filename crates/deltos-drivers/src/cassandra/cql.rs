//! Where the statements of CQL text are. CQL is close enough to SQL that the editor's
//! highlighting and completion apply, but it splits differently: `//` starts a comment,
//! and a `BEGIN BATCH ... APPLY BATCH` block holds statements of its own, each ending in
//! a semicolon, that must reach the server as one.
//!
//! [`for_assessment`] gives the classifier text it can read with SQL's rules, and
//! [`use_target`] finds the keyspace a `USE` statement names.
//!
//! The splitter works on bytes and never fails: an unterminated string or comment runs to
//! the end of the text.

use std::ops::Range;

/// Byte ranges of the statements in `text`, trimmed, without their terminators. Pieces
/// that hold only whitespace and comments are left out.
pub fn statement_ranges(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    // Words of the current statement read so far, upper-cased, while they can still
    // start or end a batch.
    let mut words: Vec<String> = Vec::new();
    let mut in_batch = false;
    // The last word read, to find `APPLY BATCH`.
    let mut previous: Option<String> = None;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' => i = skip_quoted(bytes, i),
            b'$' if bytes.get(i + 1) == Some(&b'$') => {
                i = find(bytes, i + 2, b"$$").map_or(bytes.len(), |end| end + 2);
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => i = line_end(bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'/') => i = line_end(bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = find(bytes, i + 2, b"*/").map_or(bytes.len(), |end| end + 2);
            }
            b';' => {
                if !in_batch {
                    push(text, start..i, &mut out);
                    start = i + 1;
                    words.clear();
                }
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let end = bytes[i..]
                    .iter()
                    .position(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
                    .map_or(bytes.len(), |n| i + n);
                let word = text[i..end].to_ascii_uppercase();
                if in_batch {
                    // Statements inside a batch may leave out their semicolons, so the
                    // end is found wherever it falls.
                    if previous.as_deref() == Some("APPLY") && word == "BATCH" {
                        in_batch = false;
                    }
                } else if words.len() < 3 {
                    words.push(word.clone());
                    if starts_batch(&words) {
                        in_batch = true;
                    }
                }
                previous = Some(word);
                i = end;
            }
            _ => i += 1,
        }
    }
    push(text, start..bytes.len(), &mut out);
    out
}

/// Whether the words read are `BEGIN BATCH`, `BEGIN UNLOGGED BATCH` or
/// `BEGIN COUNTER BATCH`.
fn starts_batch(words: &[String]) -> bool {
    match words {
        [begin, batch] => begin == "BEGIN" && batch == "BATCH",
        [begin, kind, batch] => {
            begin == "BEGIN" && (kind == "UNLOGGED" || kind == "COUNTER") && batch == "BATCH"
        }
        _ => false,
    }
}

/// The end of a quoted string or name starting at `at`. A doubled quote stands for one.
fn skip_quoted(bytes: &[u8], at: usize) -> usize {
    let quote = bytes[at];
    let mut i = at + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

/// Where a `--` or `//` comment ends: CQL ends one at a carriage return as well as at
/// a line feed.
fn line_end(bytes: &[u8], at: usize) -> usize {
    bytes[at..]
        .iter()
        .position(|b| *b == b'\n' || *b == b'\r')
        .map_or(bytes.len(), |n| at + n)
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|n| from + n)
}

/// Adds `range` trimmed, unless it holds only whitespace and comments.
fn push(text: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    let piece = &text[range.clone()];
    let start = range.start + (piece.len() - piece.trim_start().len());
    let end = range.end - (piece.len() - piece.trim_end().len());
    if start < end && has_code(&text.as_bytes()[start..end]) {
        out.push(start..end);
    }
}

/// Whether `bytes` holds anything besides whitespace and comments.
fn has_code(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'-' if bytes.get(i + 1) == Some(&b'-') => i = line_end(bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'/') => i = line_end(bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = find(bytes, i + 2, b"*/").map_or(bytes.len(), |end| end + 2);
            }
            c if c.is_ascii_whitespace() => i += 1,
            _ => return true,
        }
    }
    false
}

/// `text` with what CQL reads differently from PostgreSQL's SQL taken out, for the
/// classifier: comments become spaces (CQL's block comments do not nest, and `//` starts
/// one), strings and `$$` bodies become `''`, and a lone `$` becomes a space so nothing
/// reads as PostgreSQL's `$tag$` quoting. Quoted names are kept as they are.
pub fn for_assessment(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let next = match bytes[i] {
            b'\'' => {
                out.push_str("''");
                skip_quoted(bytes, i)
            }
            b'"' => {
                let end = skip_quoted(bytes, i);
                out.push_str(&text[i..end]);
                end
            }
            b'$' if bytes.get(i + 1) == Some(&b'$') => {
                out.push_str("''");
                find(bytes, i + 2, b"$$").map_or(bytes.len(), |end| end + 2)
            }
            b'$' => {
                out.push(' ');
                i + 1
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                out.push(' ');
                line_end(bytes, i)
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                out.push(' ');
                line_end(bytes, i)
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out.push(' ');
                find(bytes, i + 2, b"*/").map_or(bytes.len(), |end| end + 2)
            }
            _ => {
                // One whole character, which may be several bytes.
                let len = text[i..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&text[i..i + len]);
                i + len
            }
        };
        i = next;
    }
    out
}

/// The keyspace a `USE` statement switches to, as the server names it: a quoted name
/// as written, an unquoted one in lower case. `None` for any other statement.
pub fn use_target(statement: &str) -> Option<String> {
    let text = for_assessment(statement);
    let rest = text.trim_start();
    let (word, rest) = rest.split_at(rest.find(|c: char| !c.is_ascii_alphabetic())?);
    if !word.eq_ignore_ascii_case("USE") {
        return None;
    }
    let rest = rest.trim();
    // `for_assessment` keeps quoted names whole, so the original text is not needed.
    let name = if let Some(quoted) = rest.strip_prefix('"') {
        let mut name = String::new();
        let mut chars = quoted.chars().peekable();
        loop {
            match chars.next()? {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    name.push('"');
                }
                '"' => break,
                c => name.push(c),
            }
        }
        if !chars.all(|c| c.is_whitespace() || c == ';') {
            return None;
        }
        name
    } else {
        let name = rest.trim_end_matches(';').trim();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        name.to_ascii_lowercase()
    };
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pieces(text: &str) -> Vec<&str> {
        statement_ranges(text)
            .into_iter()
            .map(|r| &text[r])
            .collect()
    }

    #[test]
    fn splits_at_semicolons_outside_strings_and_comments() {
        assert_eq!(
            pieces("SELECT 'a;b' FROM t; -- c;\n// d;\n/* e; */ SELECT \"x;y\" FROM u"),
            vec![
                "SELECT 'a;b' FROM t",
                "-- c;\n// d;\n/* e; */ SELECT \"x;y\" FROM u"
            ]
        );
        assert_eq!(
            pieces("SELECT 'it''s;' FROM t;"),
            vec!["SELECT 'it''s;' FROM t"]
        );
        assert_eq!(
            pieces("CREATE FUNCTION f() RETURNS int LANGUAGE java AS $$ return 1; $$;"),
            vec!["CREATE FUNCTION f() RETURNS int LANGUAGE java AS $$ return 1; $$"]
        );
    }

    #[test]
    fn keeps_batches_whole() {
        let text = "begin unlogged batch\n  INSERT INTO t (k) VALUES (1);\n  \
                    DELETE FROM t WHERE k = 2;\napply batch;\nSELECT * FROM t;";
        assert_eq!(
            pieces(text),
            vec![
                "begin unlogged batch\n  INSERT INTO t (k) VALUES (1);\n  \
                 DELETE FROM t WHERE k = 2;\napply batch",
                "SELECT * FROM t"
            ]
        );
        assert_eq!(
            pieces("BEGIN BATCH INSERT INTO t (k) VALUES (1); APPLY BATCH"),
            vec!["BEGIN BATCH INSERT INTO t (k) VALUES (1); APPLY BATCH"]
        );
    }

    #[test]
    fn ends_batches_without_inner_semicolons() {
        assert_eq!(
            pieces("BEGIN BATCH INSERT INTO t (k) VALUES (1) APPLY BATCH; DROP TABLE t; SELECT 1"),
            vec![
                "BEGIN BATCH INSERT INTO t (k) VALUES (1) APPLY BATCH",
                "DROP TABLE t",
                "SELECT 1"
            ]
        );
        assert_eq!(
            pieces(
                "BEGIN BATCH INSERT INTO t (k) VALUES (1); DELETE FROM t WHERE k = 2 APPLY BATCH; SELECT 1"
            ),
            vec![
                "BEGIN BATCH INSERT INTO t (k) VALUES (1); DELETE FROM t WHERE k = 2 APPLY BATCH",
                "SELECT 1"
            ]
        );
    }

    #[test]
    fn prepares_text_for_the_classifier() {
        assert_eq!(for_assessment("/* /* */ DROP TABLE t"), "  DROP TABLE t");
        assert_eq!(
            for_assessment("/* c *///x\nDROP TABLE t"),
            "  \nDROP TABLE t"
        );
        assert_eq!(
            for_assessment("SELECT 'a--b', $$x$$, \"q\"\"\" FROM t"),
            "SELECT '', '', \"q\"\"\" FROM t"
        );
        assert_eq!(for_assessment("SELECT $a$ FROM t"), "SELECT  a  FROM t");
        assert_eq!(
            for_assessment("SELECT 'é' FROM \"é\""),
            "SELECT '' FROM \"é\""
        );
    }

    #[test]
    fn ends_line_comments_at_carriage_returns() {
        assert_eq!(for_assessment("-- x\rTRUNCATE t"), " \rTRUNCATE t");
        assert_eq!(
            pieces("SELECT 1 -- x\rFROM t; DROP TABLE t"),
            vec!["SELECT 1 -- x\rFROM t", "DROP TABLE t"]
        );
    }

    #[test]
    fn finds_use_targets() {
        assert_eq!(use_target("USE shop").as_deref(), Some("shop"));
        assert_eq!(use_target("-- c\n use Shop ;").as_deref(), Some("shop"));
        assert_eq!(use_target("USE \"My\"\"Ks\"").as_deref(), Some("My\"Ks"));
        assert_eq!(use_target("USE"), None);
        assert_eq!(use_target("USE a b"), None);
        assert_eq!(use_target("USER x"), None);
        assert_eq!(use_target("SELECT 1"), None);
        assert_eq!(use_target("USE \"open"), None);
    }

    #[test]
    fn leaves_out_empty_pieces() {
        assert!(pieces(" ; -- only a comment\n;").is_empty());
        assert_eq!(pieces("SELECT 1 FROM t"), vec!["SELECT 1 FROM t"]);
        // Unterminated strings and comments run to the end without a panic.
        assert_eq!(pieces("SELECT 'open"), vec!["SELECT 'open"]);
        assert_eq!(pieces("SELECT 1 /* open"), vec!["SELECT 1 /* open"]);
    }
}
