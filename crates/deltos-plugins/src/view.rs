//! What a panel plugin draws: a small tree of layout and controls the app renders in its
//! own style, so a plugin panel looks like every other panel and runs no code in the UI.
//!
//! A panel answers `{"method": "render", "context": {...}}` with a [`View`], and
//! `{"method": "event", "id": "...", "value": ...}` with a new one after a click or an edit.

use serde::{Deserialize, Serialize};

/// Most nodes one view may hold; bigger trees are cut.
pub const MAX_NODES: usize = 5_000;
/// Most levels of rows and columns; children below are dropped.
pub const MAX_DEPTH: usize = 16;
/// Most levels of JSON a view may nest once its children are cut to [`MAX_DEPTH`]. Reading
/// a view recurses once per level, so this keeps it well inside a small thread stack.
const MAX_JSON_DEPTH: usize = 2 * MAX_DEPTH + 8;
/// Most rows a table node shows.
pub const MAX_TABLE_ROWS: usize = 1_000;
/// Longest text in a node, in characters.
pub const MAX_TEXT: usize = 10_000;
/// Longest id of a button or field, in bytes.
pub const MAX_ID: usize = 256;
/// Most table cells one view may hold, across all its tables.
pub const MAX_CELLS: usize = 50_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextStyle {
    #[default]
    Normal,
    Muted,
    Strong,
    Code,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum View {
    /// Children one under another.
    Column {
        #[serde(default)]
        children: Vec<View>,
    },
    /// Children side by side.
    Row {
        #[serde(default)]
        children: Vec<View>,
    },
    Heading {
        text: String,
    },
    Text {
        text: String,
        #[serde(default)]
        style: TextStyle,
    },
    Button {
        id: String,
        label: String,
        #[serde(default)]
        primary: bool,
    },
    /// A one-line text field; each edit is an event with the new text.
    Input {
        id: String,
        #[serde(default)]
        value: String,
        #[serde(default)]
        placeholder: String,
    },
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Divider,
}

/// Cuts `s` to at most `max` bytes, at a character boundary.
fn cut_bytes(s: &mut String, max: usize) {
    if s.len() > max {
        let mut at = max;
        while !s.is_char_boundary(at) {
            at -= 1;
        }
        s.truncate(at);
    }
}

/// Drops the children of rows and columns more than [`MAX_DEPTH`] levels down, without
/// recursing, so a deep answer cannot exhaust the stack.
fn cut_children(v: &mut serde_json::Value) {
    let mut stack = vec![(v, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        if let Some(serde_json::Value::Array(children)) = node.get_mut("children") {
            if depth >= MAX_DEPTH {
                children.clear();
            } else {
                stack.extend(children.iter_mut().map(|c| (c, depth + 1)));
            }
        }
    }
}

/// How many levels of arrays and objects `v` nests, counted without recursing.
fn json_depth(v: &serde_json::Value) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(v, 1usize)];
    while let Some((node, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        match node {
            serde_json::Value::Array(items) => stack.extend(items.iter().map(|i| (i, depth + 1))),
            serde_json::Value::Object(map) => stack.extend(map.values().map(|i| (i, depth + 1))),
            _ => {}
        }
    }
    deepest
}

impl View {
    /// Parses a plugin's answer, cut to the limits above.
    pub fn parse(mut v: serde_json::Value) -> Result<View, String> {
        cut_children(&mut v);
        if json_depth(&v) > MAX_JSON_DEPTH {
            return Err("not a view: it is nested too deeply".into());
        }
        let mut view: View = serde_json::from_value(v).map_err(|e| format!("not a view: {e}"))?;
        let (mut nodes, mut cells) = (MAX_NODES, MAX_CELLS);
        view.bound(&mut nodes, &mut cells, 0);
        Ok(view)
    }

    fn bound(&mut self, budget: &mut usize, cells: &mut usize, depth: usize) {
        *budget = budget.saturating_sub(1);
        let cut = |s: &mut String| {
            if let Some((i, _)) = s.char_indices().nth(MAX_TEXT) {
                s.truncate(i);
            }
        };
        match self {
            View::Column { children } | View::Row { children } => {
                if depth >= MAX_DEPTH {
                    children.clear();
                }
                children.truncate(*budget);
                for c in children.iter_mut() {
                    c.bound(budget, cells, depth + 1);
                }
            }
            View::Heading { text } | View::Text { text, .. } => cut(text),
            View::Button { id, label, .. } => {
                cut_bytes(id, MAX_ID);
                cut(label);
            }
            View::Input {
                id,
                value,
                placeholder,
            } => {
                cut_bytes(id, MAX_ID);
                cut(value);
                cut(placeholder);
            }
            View::Table { columns, rows } => {
                columns.truncate(200);
                columns.iter_mut().for_each(&cut);
                // Every cell counts against the view's budget, so many tables cannot
                // add up to more than one would.
                let width = columns.len().max(1);
                let allowed = (*cells / width).min(MAX_TABLE_ROWS);
                rows.truncate(allowed);
                for r in rows.iter_mut() {
                    r.truncate(columns.len());
                    r.iter_mut().for_each(&cut);
                }
                *cells = cells.saturating_sub(rows.len() * width);
            }
            View::Divider => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_and_bounds_views() {
        let v = View::parse(json!({
            "type": "column",
            "children": [
                {"type": "heading", "text": "Queue"},
                {"type": "button", "id": "refresh", "label": "Refresh", "primary": true},
                {"type": "table", "columns": ["a"], "rows": [["1", "extra"]]},
                {"type": "divider"}
            ]
        }))
        .unwrap();
        let View::Column { children } = v else {
            panic!("not a column")
        };
        assert_eq!(children.len(), 4);
        assert_eq!(
            children[2],
            View::Table {
                columns: vec!["a".into()],
                rows: vec![vec!["1".into()]]
            }
        );
        assert!(View::parse(json!({"type": "script"})).is_err());
        assert!(View::parse(json!("text")).is_err());
    }

    #[test]
    fn huge_trees_are_cut() {
        let mut deep = json!({"type": "divider"});
        for _ in 0..100 {
            deep = json!({"type": "column", "children": [deep]});
        }
        let mut levels = 0;
        let mut node = View::parse(deep).unwrap();
        while let View::Column { mut children } = node {
            levels += 1;
            node = children.pop().unwrap_or(View::Divider);
        }
        assert_eq!(levels, MAX_DEPTH + 1);
        // Deep JSON anywhere else is refused before it is read.
        let mut nested = json!("x");
        for _ in 0..100 {
            nested = json!([nested]);
        }
        assert!(View::parse(json!({"type": "text", "text": "a", "extra": nested})).is_err());
        let wide =
            json!({"type": "row", "children": vec![json!({"type": "divider"}); MAX_NODES * 2]});
        let View::Row { children } = View::parse(wide).unwrap() else {
            panic!()
        };
        assert!(children.len() < MAX_NODES);
        let row = vec![json!("x"); 100];
        let table =
            json!({"type": "table", "columns": vec![json!("c"); 100], "rows": vec![row; 1000]});
        let many = View::parse(json!({"type": "column", "children": vec![table; 20]})).unwrap();
        let View::Column { children } = many else {
            panic!("not a column")
        };
        let total: usize = children
            .iter()
            .map(|c| match c {
                View::Table { rows, columns } => rows.len() * columns.len(),
                _ => 0,
            })
            .sum();
        assert!(total <= MAX_CELLS);
        let long =
            View::parse(json!({"type": "button", "id": "é".repeat(500), "label": "x"})).unwrap();
        let View::Button { id, .. } = long else {
            panic!("not a button")
        };
        assert!(id.len() <= MAX_ID);
        let long = "é".repeat(MAX_TEXT + 10);
        let View::Text { text, .. } = View::parse(json!({"type": "text", "text": long})).unwrap()
        else {
            panic!()
        };
        assert_eq!(text.chars().count(), MAX_TEXT);
    }
}
