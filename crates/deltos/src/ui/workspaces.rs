//! Saved workspaces: whole sessions kept by name, opened from the title bar's layout
//! menu, the command palette or the Workspace page of Settings.
//!
//! Opening one puts its tabs, query text and panel windows in place of what is open, at
//! the places they were saved (a panel window on a second monitor goes back to it, or to
//! the main screen when that monitor is gone), and opens its connections. Nothing the
//! person typed or staged is lost this way: a table with staged changes, and a query tab
//! with text the workspace does not have, stay open beside the workspace's tabs.

use deltos_dock::{DropTarget, Edge, TreeId, Zone};
use deltos_settings::{
    PanelKind, SavedPanel, SavedWorkspace, Settings, WORKSPACE_LIMIT, unique_name,
};
use gpui::{App, Entity};

use crate::state::{AppState, ConnectState, DEMO_ID};
use crate::ui::icons::Icon;
use crate::ui::palette::providers::{Kind, PaletteItem, Sources};
use crate::ui::workspace::{PanelView, Workspace};

pub fn all(settings: &Settings) -> &[SavedWorkspace] {
    &settings.workspaces
}

/// "4 tabs · 1 window · Orders DB, Analytics".
pub fn summary(w: &SavedWorkspace, state: &AppState) -> String {
    let mut parts = Vec::new();
    let tabs = w.documents();
    parts.push(format!("{tabs} {}", if tabs == 1 { "tab" } else { "tabs" }));
    match w.windows() {
        0 => {}
        1 => parts.push("1 window".into()),
        n => parts.push(format!("{n} windows")),
    }
    let names: Vec<String> = w
        .connections
        .iter()
        .map(|id| {
            state
                .settings
                .connection(id)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| {
                    if id == DEMO_ID {
                        "Demo".into()
                    } else {
                        id.clone()
                    }
                })
        })
        .collect();
    if !names.is_empty() {
        parts.push(names.join(", "));
    }
    parts.join(" · ")
}

/// The open connections a workspace reopens: saved ones and the demo, active first.
fn open_connections(state: &AppState) -> (Vec<String>, Option<String>) {
    let mut ids: Vec<String> = Vec::new();
    for s in &state.sessions {
        let keep = s.id == DEMO_ID || state.settings.connection(&s.id).is_some();
        if keep && !ids.contains(&s.id) {
            ids.push(s.id.clone());
        }
    }
    let active = state.active.clone().filter(|a| ids.contains(a));
    (ids, active)
}

fn capture(workspace: &Entity<Workspace>, name: &str, cx: &mut App) -> SavedWorkspace {
    workspace.update(cx, |w, cx| {
        w.sync_query_text(cx);
    });
    let layout = workspace.read(cx).layout.clone();
    let state = workspace.read(cx).state.read(cx);
    let (connections, active) = open_connections(state);
    SavedWorkspace::capture(name, &layout, connections, active)
}

/// Saves what is open as a workspace. The name gets a number when it is taken; the
/// result is the name it was saved under.
pub fn save_current(
    workspace: &Entity<Workspace>,
    name: &str,
    cx: &mut App,
) -> Result<String, &'static str> {
    let state = workspace.read(cx).state.clone();
    if state.read(cx).settings.workspaces.len() >= WORKSPACE_LIMIT {
        return Err("That is as many workspaces as can be kept; delete one first.");
    }
    let name = {
        let s = state.read(cx);
        let taken: Vec<&str> = s
            .settings
            .workspaces
            .iter()
            .map(|w| w.name.as_str())
            .collect();
        let base = if name.trim().is_empty() {
            "Workspace"
        } else {
            name
        };
        unique_name(base, &taken)
    };
    let saved = capture(workspace, &name, cx);
    state.update(cx, |s, cx| {
        s.update_settings(cx, |st| st.workspaces.push(saved))
    });
    Ok(name)
}

/// Puts what is open into workspace `name`.
pub fn update(workspace: &Entity<Workspace>, name: &str, cx: &mut App) {
    let saved = capture(workspace, name, cx);
    let state = workspace.read(cx).state.clone();
    let name = name.to_owned();
    state.update(cx, |s, cx| {
        s.update_settings(cx, |st| {
            if let Some(w) = st.workspaces.iter_mut().find(|w| w.name == name) {
                *w = saved;
            }
        })
    });
}

/// Renames workspace `old`. A name another has gets a number.
pub fn rename(state: &Entity<AppState>, old: &str, new: &str, cx: &mut App) {
    if new.trim().is_empty() {
        return;
    }
    let new = {
        let s = state.read(cx);
        let taken: Vec<&str> = s
            .settings
            .workspaces
            .iter()
            .map(|w| w.name.as_str())
            .filter(|n| *n != old)
            .collect();
        unique_name(new, &taken)
    };
    let old = old.to_owned();
    state.update(cx, |s, cx| {
        s.update_settings(cx, |st| {
            if let Some(w) = st.workspaces.iter_mut().find(|w| w.name == old) {
                w.name = new;
            }
        })
    });
}

pub fn delete(state: &Entity<AppState>, name: &str, cx: &mut App) {
    let name = name.to_owned();
    state.update(cx, |s, cx| {
        s.update_settings(cx, |st| st.workspaces.retain(|w| w.name != name))
    });
}

/// Opens workspace `name` in place of what is open.
pub fn open(workspace: &Entity<Workspace>, name: &str, cx: &mut App) {
    let state = workspace.read(cx).state.clone();
    let Some(saved) = state
        .read(cx)
        .settings
        .workspaces
        .iter()
        .find(|w| w.name == name)
        .cloned()
    else {
        return;
    };
    workspace.update(cx, |w, cx| {
        w.sync_query_text(cx);
        let mut layout = saved.arrange(&w.layout);
        // Tables with staged changes, query tabs with text that no saved workspace has
        // (so switching between workspaces does not pile up their queries), and
        // Settings when it is open (a workspace may be opened from there) stay, with the
        // workspace's documents.
        let saved_queries: Vec<PanelKind> = state
            .read(cx)
            .settings
            .workspaces
            .iter()
            .flat_map(|s| s.layout.panels.iter())
            .filter(|p| matches!(p.kind, PanelKind::Query { .. }))
            .map(|p| p.kind.clone())
            .collect();
        let staged: Vec<SavedPanel> = w
            .layout
            .panels
            .iter()
            .filter(|p| !layout.dock.contains(p.id))
            .filter(|p| match (&p.kind, w.view(p.id)) {
                (_, Some(PanelView::Table(t))) => t.read(cx).pending_count(cx) > 0,
                (PanelKind::Query { text, .. }, _) => {
                    !text.trim().is_empty() && !saved_queries.contains(&p.kind)
                }
                (PanelKind::Settings, _) => true,
                _ => false,
            })
            .cloned()
            .collect();
        for p in staged {
            let anchor = layout
                .dock
                .main
                .panels()
                .into_iter()
                .find(|id| layout.kind(*id).is_some_and(|k| k.is_document()));
            let target = match anchor {
                Some(anchor) => DropTarget::Stack {
                    anchor,
                    zone: Zone::Center,
                },
                None => DropTarget::Root {
                    tree: TreeId::Main,
                    zone: Zone::Edge(Edge::Right),
                },
            };
            if layout.dock.insert(p.id, target).is_ok() {
                layout.panels.push(p);
            }
        }
        w.replace_layout(layout, cx);
    });
    let mut wanted = saved.connections.clone();
    {
        let s = state.read(cx);
        wanted.retain(|id| id == DEMO_ID || s.settings.connection(id).is_some());
    }
    for id in &wanted {
        let s = state.read(cx);
        let open =
            s.session(id).is_some() || s.connecting.get(id) == Some(&ConnectState::Connecting);
        if !open {
            state.update(cx, |s, cx| s.connect(id, cx));
        }
    }
    if let Some(active) = saved.active.filter(|a| wanted.contains(a)) {
        if state.read(cx).session(&active).is_some() {
            state.update(cx, |s, cx| s.set_active(&active, cx));
        }
        crate::session::keep_active(&state, wanted, active, cx);
    }
}

/// The palette's workspace items: each workspace, and saving what is open.
pub fn provider(s: &Sources, out: &mut Vec<PaletteItem>) {
    let state = s.app_state();
    for w in all(&state.settings) {
        let ws = s.workspace.clone();
        let name = w.name.clone();
        out.push(
            PaletteItem::new(
                format!("workspace:{name}"),
                Kind::Layout,
                Icon::Columns,
                format!("Workspace: {name}"),
                move |_, cx| open(&ws, &name, cx),
            )
            .detail(summary(w, state))
            .search("session restore windows monitors"),
        );
    }
    let ws = s.workspace.clone();
    out.push(
        PaletteItem::new(
            "workspace-save",
            Kind::Layout,
            Icon::Columns,
            "Save the current workspace…",
            move |window, cx| crate::ui::layouts::manage_workspaces(&ws, window, cx),
        )
        .search("session windows monitors new"),
    );
}
