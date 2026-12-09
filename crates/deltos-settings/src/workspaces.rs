//! Saved workspaces: whole sessions kept by name.
//!
//! A layout preset only places panels and keeps every open tab. A workspace is the whole
//! arrangement: which tables, queries, watches and monitors are open, the query text,
//! every panel window with where it was on screen (so a window on a second monitor goes
//! back there), and the connections to open with it. Opening one puts all of that in
//! place of what is open.

use deltos_dock::{PanelId, WindowId};
use serde::{Deserialize, Serialize};

use crate::layout::{PanelKind, SavedLayout};

/// How many workspaces are kept.
pub const WORKSPACE_LIMIT: usize = 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedWorkspace {
    pub name: String,
    /// The saved connections to open with it, by id.
    #[serde(default)]
    pub connections: Vec<String>,
    /// The one to make active.
    #[serde(default)]
    pub active: Option<String>,
    pub layout: SavedLayout,
}

impl SavedWorkspace {
    /// What is open now, under `name`. The main window's place is not part of a
    /// workspace: it stays where the person has it. Settings is left out: it is where a
    /// workspace is saved from, not part of the work.
    pub fn capture(
        name: impl Into<String>,
        layout: &SavedLayout,
        connections: Vec<String>,
        active: Option<String>,
    ) -> Self {
        let mut layout = layout.clone();
        layout.main_window = None;
        layout.panels.retain(|p| p.kind != PanelKind::Settings);
        layout.sanitize();
        let mut out = Self {
            name: name.into(),
            connections,
            active,
            layout,
        };
        out.tidy();
        out
    }

    /// How many panel windows it opens.
    pub fn windows(&self) -> usize {
        self.layout.dock.floating.len()
    }

    /// How many tables, queries, watches, monitors and graphs it opens.
    pub fn documents(&self) -> usize {
        self.layout
            .panels
            .iter()
            .filter(|p| p.kind.is_document() && p.kind != PanelKind::Connections)
            .count()
    }

    /// The layout to put in place of `current`. A panel `current` has open with the
    /// same content keeps its id, so the app keeps that panel as it is (its loaded rows,
    /// scroll position and staged edits); every other panel and every panel window gets
    /// an id `current` does not use. Query tabs always come back with their saved text.
    /// The main window stays where it is.
    pub fn arrange(&self, current: &SavedLayout) -> SavedLayout {
        let mut out = self.layout.clone();
        let mut next = current.next_id().0.max(out.next_id().0);
        let mut claimed: Vec<PanelId> = Vec::new();
        let mut map: Vec<(PanelId, PanelId)> = Vec::new();
        for p in &mut out.panels {
            let keep = (!matches!(p.kind, PanelKind::Query { .. }))
                .then(|| {
                    current
                        .panels
                        .iter()
                        .find(|c| c.kind == p.kind && !claimed.contains(&c.id))
                        .map(|c| c.id)
                })
                .flatten();
            let id = keep.unwrap_or_else(|| {
                let id = PanelId(next);
                next = next.saturating_add(1);
                id
            });
            claimed.push(id);
            map.push((p.id, id));
            p.id = id;
        }
        let first_window = WindowId(
            current
                .dock
                .next_window_id()
                .0
                .max(out.dock.next_window_id().0),
        );
        out.dock.renumber(
            |id| {
                map.iter()
                    .find(|(from, _)| *from == id)
                    .map_or(PanelId(u64::MAX - id.0), |(_, to)| *to)
            },
            first_window,
        );
        out.main_window = current.main_window;
        out.sanitize();
        out
    }

    /// Trims the name, and keeps each connection once with the active one among them.
    fn tidy(&mut self) {
        self.name = self.name.trim().to_owned();
        let mut seen: Vec<String> = Vec::new();
        self.connections.retain(|c| {
            let new = !c.trim().is_empty() && !seen.contains(c);
            if new {
                seen.push(c.clone());
            }
            new
        });
        if self
            .active
            .as_ref()
            .is_some_and(|a| !self.connections.contains(a))
        {
            self.active = None;
        }
    }
}

/// Drops workspaces without a name or with a repeated one, repairs their layouts, and
/// keeps at most [`WORKSPACE_LIMIT`].
pub(crate) fn sanitize(list: &mut Vec<SavedWorkspace>) {
    let mut seen: Vec<String> = Vec::new();
    list.retain_mut(|w| {
        w.tidy();
        let key = w.name.to_lowercase();
        if w.name.is_empty() || seen.contains(&key) {
            return false;
        }
        w.layout.main_window = None;
        w.layout.sanitize();
        seen.push(key);
        true
    });
    list.truncate(WORKSPACE_LIMIT);
}

/// Reads the workspaces of the settings file, skipping any that do not parse, so one
/// written by a newer version leaves the rest of the file loading.
pub(crate) fn lenient<'de, D>(deserializer: D) -> Result<Vec<SavedWorkspace>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry {
        Workspace(SavedWorkspace),
        Unreadable(serde::de::IgnoredAny),
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum List {
        Entries(Vec<Entry>),
        Unreadable(serde::de::IgnoredAny),
    }
    Ok(match List::deserialize(deserializer)? {
        List::Entries(entries) => entries
            .into_iter()
            .filter_map(|e| match e {
                Entry::Workspace(w) => Some(w),
                Entry::Unreadable(_) => None,
            })
            .collect(),
        List::Unreadable(_) => Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Settings;
    use crate::layout::{CONNECTIONS_PANEL, OBJECTS_PANEL, SavedPanel, WindowPlacement};
    use deltos_data::{ObjectKind, ObjectRef};
    use deltos_dock::{DropTarget, Rect, TreeId, Zone};

    fn table(name: &str) -> PanelKind {
        PanelKind::Table {
            connection: "prod".into(),
            object: ObjectRef {
                namespace: vec!["public".into()],
                name: name.into(),
                kind: ObjectKind::Table,
            },
        }
    }

    fn add(layout: &mut SavedLayout, kind: PanelKind) -> PanelId {
        let id = layout.next_id();
        layout.panels.push(SavedPanel { id, kind });
        layout
            .dock
            .insert(
                id,
                DropTarget::Stack {
                    anchor: CONNECTIONS_PANEL,
                    zone: Zone::Center,
                },
            )
            .unwrap();
        id
    }

    /// Two tables and a query, with the monitor in a window on a second screen.
    fn saved() -> (SavedWorkspace, Rect) {
        let mut l = SavedLayout::default();
        add(&mut l, table("orders"));
        add(&mut l, table("users"));
        add(
            &mut l,
            PanelKind::Query {
                connection: Some("prod".into()),
                text: "SELECT 1".into(),
            },
        );
        let monitor = add(
            &mut l,
            PanelKind::Monitor {
                connection: "prod".into(),
            },
        );
        let bounds = Rect {
            x: 2560.0,
            y: 120.0,
            w: 900.0,
            h: 600.0,
        };
        l.dock.detach(monitor, Some(bounds)).unwrap();
        l.main_window = Some(WindowPlacement {
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                w: 1400.0,
                h: 900.0,
            },
            maximized: false,
        });
        let settings = add(&mut l, PanelKind::Settings);
        let w = SavedWorkspace::capture(
            "  Incident  ",
            &l,
            vec!["prod".into(), "prod".into(), "".into()],
            Some("gone".into()),
        );
        assert!(w.layout.kind(settings).is_none(), "Settings is not saved");
        (w, bounds)
    }

    #[test]
    fn capture_keeps_everything_but_the_main_window() {
        let (w, bounds) = saved();
        assert_eq!(w.name, "Incident");
        assert_eq!(w.connections, ["prod"]);
        assert_eq!(w.active, None);
        assert_eq!(w.layout.main_window, None);
        assert_eq!(w.windows(), 1);
        assert_eq!(w.layout.dock.floating[0].bounds, Some(bounds));
        // Four tabs; the connection list, the objects and the inspector do not count.
        assert_eq!(w.documents(), 4);
    }

    #[test]
    fn arrange_keeps_open_panels_and_moves_the_rest_out_of_the_way() {
        let (w, bounds) = saved();
        // What is open now: the default panels, the users table, a table the workspace
        // does not have, and a panel window of its own.
        let mut current = SavedLayout::default();
        let users = add(&mut current, table("users"));
        let other = add(&mut current, table("other"));
        current.dock.detach(other, None).unwrap();
        current.main_window = Some(WindowPlacement {
            bounds: Rect {
                x: 10.0,
                y: 10.0,
                w: 1000.0,
                h: 700.0,
            },
            maximized: true,
        });
        let out = w.arrange(&current);
        out.dock.validate().unwrap();
        assert_eq!(out.panels.len(), w.layout.panels.len());
        // The same table, the objects panel and the connection list keep their ids.
        let id_of = |k: &PanelKind| out.panels.iter().find(|p| p.kind == *k).unwrap().id;
        assert_eq!(id_of(&table("users")), users);
        assert_eq!(id_of(&PanelKind::Objects), OBJECTS_PANEL);
        assert_eq!(id_of(&PanelKind::Connections), CONNECTIONS_PANEL);
        // Nothing else takes an id that is in use.
        let orders = id_of(&table("orders"));
        assert!(current.kind(orders).is_none());
        assert_ne!(orders, other);
        // The query comes back with its own text.
        assert!(out.panels.iter().any(|p| matches!(
            &p.kind,
            PanelKind::Query { text, .. } if text == "SELECT 1"
        )));
        // The monitor's window opens where it was, under an id no open window has.
        let window = &out.dock.floating[0];
        assert_eq!(window.bounds, Some(bounds));
        assert!(current.dock.window(window.id).is_none());
        let monitor = id_of(&PanelKind::Monitor {
            connection: "prod".into(),
        });
        assert_eq!(
            out.dock.find(monitor).unwrap().tree,
            TreeId::Floating(window.id)
        );
        // The main window stays where the person has it.
        assert_eq!(out.main_window, current.main_window);
    }

    #[test]
    fn a_saved_query_is_never_taken_for_an_open_one() {
        let (w, _) = saved();
        let mut current = SavedLayout::default();
        let open = add(
            &mut current,
            PanelKind::Query {
                connection: Some("prod".into()),
                text: "SELECT 1".into(),
            },
        );
        let out = w.arrange(&current);
        assert!(out.kind(open).is_none());
    }

    #[test]
    fn settings_keep_workspaces_and_skip_unreadable_ones() {
        let (w, _) = saved();
        let mut s = Settings {
            workspaces: vec![w.clone(), w.clone()],
            ..Default::default()
        };
        s.workspaces[1].name = "incident".into();
        let text = s.to_toml().unwrap();
        let back = Settings::from_toml(&text).unwrap();
        // The second has the same name in other letters.
        assert_eq!(back.workspaces, std::slice::from_ref(&w));
        // One a newer version wrote, with a panel this one does not know, is skipped and
        // the others still load.
        let mut other = w.clone();
        other.name = "Other".into();
        s.workspaces = vec![w.clone(), other.clone()];
        let text = s.to_toml().unwrap();
        assert!(text.contains("type = \"monitor\""), "{text}");
        let text = text.replacen("type = \"monitor\"", "type = \"hologram\"", 1);
        let back = Settings::from_toml(&text).unwrap();
        assert_eq!(back.workspaces, [other]);
        // Files from before workspaces load with none.
        assert!(Settings::from_toml("").unwrap().workspaces.is_empty());
    }
}
