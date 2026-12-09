//! The request to the model, and the query taken out of its answer.

use serde_json::{Value as Json, json};

use crate::context::{Table, render};

/// The language the query is to be written in, named in the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialect {
    /// `PostgreSQL`, `MySQL`, `SQLite`, `MongoDB shell`.
    pub name: String,
    /// The server's version string, when known, so the model avoids newer syntax.
    pub version: Option<String>,
    /// Whether this is a document database queried with shell calls rather than SQL.
    pub documents: bool,
}

/// The chat messages for `question`, with `tables` described and `others` named.
pub fn messages(question: &str, dialect: &Dialect, tables: &[Table], others: &[String]) -> Json {
    let target = match &dialect.version {
        // Drivers often report the product with the version: say it once.
        Some(v) if v.trim().starts_with(dialect.name.as_str()) => v.trim().to_owned(),
        Some(v) if !v.trim().is_empty() => format!("{} ({})", dialect.name, v.trim()),
        _ => dialect.name.clone(),
    };
    let language = if dialect.documents {
        "a MongoDB shell command (mongosh syntax, such as db.collection.find(...) or db.collection.aggregate([...]))"
    } else {
        "one SQL statement"
    };
    let system = format!(
        "You write {language} for {target}. Use only the tables and columns in the schema \
         below, with their exact names and quoting rules for {name}. Write a query that \
         reads unless the request clearly asks to change data. Answer with the query alone \
         in one fenced code block, with a short comment above it only when an assumption \
         needed saying. If the schema cannot answer the request, answer with a comment \
         that says why.\n\nSchema:\n\n{schema}",
        name = dialect.name,
        schema = render(tables, others),
    );
    json!([
        {"role": "system", "content": system},
        {"role": "user", "content": question.trim()},
    ])
}

/// The query in a model's answer: the first fenced code block, or the whole answer when
/// it has none. Reasoning that some models wrap in `<think>` tags is dropped.
pub fn extract(answer: &str) -> String {
    let mut text = answer.to_owned();
    while let Some(start) = text.find("<think>") {
        match text[start..].find("</think>") {
            Some(end) => text.replace_range(start..start + end + "</think>".len(), ""),
            None => text.truncate(start),
        }
    }
    let Some(open) = text.find("```") else {
        return text.trim().to_owned();
    };
    let after = &text[open + 3..];
    // The language tag runs to the end of the fence's line.
    let body_start = after.find('\n').map_or(after.len(), |i| i + 1);
    let body = &after[body_start..];
    let body = body.find("```").map_or(body, |end| &body[..end]);
    body.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_query_out_of_the_answer() {
        assert_eq!(extract("```sql\nSELECT 1;\n```\nThat counts."), "SELECT 1;");
        assert_eq!(extract("Here:\n```\nselect 2\n```"), "select 2");
        assert_eq!(extract("  SELECT 3  "), "SELECT 3");
        assert_eq!(
            extract("<think>maybe users?</think>\n```sql\nSELECT 4\n```"),
            "SELECT 4"
        );
        assert_eq!(extract("<think>never closed"), "");
        assert_eq!(extract("```sql\nSELECT 5"), "SELECT 5");
        assert_eq!(extract("```"), "");
    }

    #[test]
    fn states_the_dialect_and_sends_no_rows() {
        let d = Dialect {
            name: "PostgreSQL".into(),
            version: Some("16.4".into()),
            documents: false,
        };
        let m = messages("  how many users?  ", &d, &[], &[]);
        let system = m[0]["content"].as_str().unwrap();
        assert!(system.contains("one SQL statement for PostgreSQL (16.4)"));
        assert_eq!(m[1]["content"], "how many users?");
        let mongo = Dialect {
            name: "MongoDB".into(),
            version: None,
            documents: true,
        };
        let m = messages("x", &mongo, &[], &[]);
        assert!(m[0]["content"].as_str().unwrap().contains("mongosh"));
    }
}
