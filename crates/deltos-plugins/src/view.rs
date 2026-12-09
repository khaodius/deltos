//! What a panel plugin draws: a small tree of layout and controls the app renders in its
//! own style, so a plugin panel looks like every other panel and runs no code in the UI.
//!
//! A panel answers `{"method": "render", "context": {...}}` with a [`View`], and
//! `{"method": "event", "id": "...", "value": ...}` with a new one after a click or an edit.

use serde::{Deserialize, Serialize};

/// Most nodes one view may hold; deeper or bigger trees are cut.
pub const MAX_NODES: usize = 5_000;
/// Most rows a table node shows.
pub const MAX_TABLE_ROWS: usize = 1_000;
/// Longest text in a node, in characters.
pub const MAX_TEXT: usize = 10_000;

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

impl View {
    /// Parses a plugin's answer, cut to the limits above.
    pub fn parse(v: serde_json::Value) -> Result<View, String> {
        let mut view: View = serde_json::from_value(v).map_err(|e| format!("not a view: {e}"))?;
        let mut budget = MAX_NODES;
        view.bound(&mut budget, 0);
        Ok(view)
    }

    fn bound(&mut self, budget: &mut usize, depth: usize) {
        *budget = budget.saturating_sub(1);
        let cut = |s: &mut String| {
            if let Some((i, _)) = s.char_indices().nth(MAX_TEXT) {
                s.truncate(i);
            }
        };
        match self {
            View::Column { children } | View::Row { children } => {
                if depth >= 32 {
                    children.clear();
                }
                children.truncate(*budget);
                for c in children.iter_mut() {
                    c.bound(budget, depth + 1);
                }
            }
            View::Heading { text } | View::Text { text, .. } => cut(text),
            View::Button { label, .. } => cut(label),
            View::Input {
                value, placeholder, ..
            } => {
                cut(value);
                cut(placeholder);
            }
            View::Table { columns, rows } => {
                columns.truncate(200);
                rows.truncate(MAX_TABLE_ROWS);
                for r in rows.iter_mut() {
                    r.truncate(columns.len());
                    r.iter_mut().for_each(&cut);
                }
                columns.iter_mut().for_each(cut);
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
        assert!(View::parse(deep).is_ok());
        let wide =
            json!({"type": "row", "children": vec![json!({"type": "divider"}); MAX_NODES * 2]});
        let View::Row { children } = View::parse(wide).unwrap() else {
            panic!()
        };
        assert!(children.len() < MAX_NODES);
        let long = "é".repeat(MAX_TEXT + 10);
        let View::Text { text, .. } = View::parse(json!({"type": "text", "text": long})).unwrap()
        else {
            panic!()
        };
        assert_eq!(text.chars().count(), MAX_TEXT);
    }
}
