//! The Compare panel: two schemas, or the rows of two tables, side by side.
//!
//! Each side is a connection that is open, a namespace on it, and for rows a table or
//! collection; a schema side can also be a snapshot file saved earlier. The source is how
//! things should be and the target is what changes: a schema comparison writes the
//! migration that turns the target into the source, and a data comparison the statements
//! that make the target's rows match. Both open in a query tab, save to a file or copy;
//! a migration can also be applied to the target from here, through the same review the
//! structure editor uses.
//!
//! The comparisons themselves are in `deltos-diff` and run on the network runtime. This
//! panel only picks the sides, starts and stops the work and shows what came back.

mod data_mode;
mod schema_mode;
pub mod sync;

use std::path::PathBuf;

use deltos_data::{NamespaceKind, ObjectKind};
use gpui::{
    App, AppContext, Context, ElementId, Entity, FocusHandle, Focusable, FontWeight, IntoElement,
    Render, SharedString, Subscription, Window, div, prelude::*, px,
};

use crate::state::AppState;
use crate::theme::{Theme, theme};
use crate::ui::icons::{Icon, icon};
use crate::ui::text_input::TextInput;
use crate::ui::{MenuItem, Tooltip, icon_button, menu, segmented};

pub use data_mode::DataRun;
pub use schema_mode::SchemaRun;

/// What the panel compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Schema,
    Data,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    Source,
    Target,
}

impl Which {
    fn label(self) -> &'static str {
        match self {
            Which::Source => "Source",
            Which::Target => "Target",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Picker {
    Connection,
    Namespace,
    Object,
}

/// One side: where on an open connection, or a snapshot file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Side {
    pub connection: Option<String>,
    pub namespace: Option<Vec<String>>,
    /// For rows: the table or collection.
    pub object: Option<String>,
    /// For schemas: a snapshot file in place of a connection.
    pub file: Option<PathBuf>,
}

impl Side {
    pub fn at(connection: String, namespace: Vec<String>, object: Option<String>) -> Self {
        Self {
            connection: Some(connection),
            namespace: Some(namespace),
            object,
            file: None,
        }
    }
}

pub struct ComparePanel {
    state: Entity<AppState>,
    focus: FocusHandle,
    mode: Mode,
    source: Side,
    target: Side,
    open_menu: Option<(Which, Picker)>,
    schema: SchemaRun,
    data: DataRun,
    key: Entity<TextInput>,
    ignore: Entity<TextInput>,
    filter: Entity<TextInput>,
    _subs: Vec<Subscription>,
}

impl ComparePanel {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let subs = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            // Closing the panel stops what it runs, ends their tasks and removes the
            // temporary sync script.
            cx.on_release(|this, cx| {
                this.schema.stop(cx);
                this.data.clear(cx);
            }),
        ];
        Self {
            state,
            focus: cx.focus_handle(),
            mode: Mode::Schema,
            source: Side::default(),
            target: Side::default(),
            open_menu: None,
            schema: SchemaRun::default(),
            data: DataRun::default(),
            key: cx.new(|cx| TextInput::new("Primary key", cx)),
            ignore: cx.new(|cx| TextInput::new("None", cx)),
            filter: cx.new(|cx| TextInput::new("All rows", cx)),
            _subs: subs,
        }
    }

    /// Shows `mode`, with `source` as the source side when given. The target starts on
    /// the same connection, so only what differs needs picking.
    pub fn start(&mut self, mode: Mode, source: Option<Side>, cx: &mut Context<Self>) {
        self.mode = mode;
        if let Some(side) = source {
            if self.target == Side::default() {
                self.target = Side {
                    object: side.object.clone(),
                    ..side.clone()
                };
                if mode == Mode::Schema {
                    self.target.namespace = None;
                }
            }
            self.source = side;
            self.cleared(cx);
        }
        cx.notify();
    }

    fn side(&self, which: Which) -> &Side {
        match which {
            Which::Source => &self.source,
            Which::Target => &self.target,
        }
    }

    fn side_mut(&mut self, which: Which) -> &mut Side {
        match which {
            Which::Source => &mut self.source,
            Which::Target => &mut self.target,
        }
    }

    /// The sides changed: earlier results no longer say anything about them.
    fn cleared(&mut self, cx: &mut Context<Self>) {
        self.schema.clear(cx);
        self.data.clear(cx);
        cx.notify();
    }

    fn swap(&mut self, cx: &mut Context<Self>) {
        std::mem::swap(&mut self.source, &mut self.target);
        let target = self.live(Which::Target);
        if self.mode == Mode::Schema && self.schema.swap(target) {
            cx.notify();
            return;
        }
        self.cleared(cx);
    }

    fn connection_name(&self, id: &str, cx: &App) -> String {
        self.state
            .read(cx)
            .session(id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| id.to_owned())
    }

    /// How a side reads in messages and script headers: `prod · app.public · users`.
    pub fn side_label(&self, which: Which, cx: &App) -> String {
        let side = self.side(which);
        if let Some(file) = &side.file {
            return file.file_name().map_or_else(
                || file.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
        }
        let mut parts = Vec::new();
        if let Some(id) = &side.connection {
            parts.push(self.connection_name(id, cx));
        }
        if let Some(ns) = &side.namespace {
            parts.push(ns.join("."));
        }
        if self.mode == Mode::Data
            && let Some(o) = &side.object
        {
            parts.push(o.clone());
        }
        parts.join(" · ")
    }

    /// Namespaces worth comparing on a connection: PostgreSQL's schemas rather than its
    /// databases, which hold no tables of their own.
    fn namespaces(&self, id: &str, cx: &App) -> Vec<Vec<String>> {
        let Some(session) = self.state.read(cx).session(id) else {
            return Vec::new();
        };
        let schemas = session
            .namespaces
            .iter()
            .any(|n| n.namespace.kind == NamespaceKind::Schema);
        session
            .namespaces
            .iter()
            .filter(|n| !schemas || n.namespace.kind == NamespaceKind::Schema)
            .map(|n| n.namespace.path.clone())
            .collect()
    }

    /// The objects with rows in a side's namespace, or `None` while they are listed.
    fn objects(
        &mut self,
        which: Which,
        cx: &mut Context<Self>,
    ) -> Option<Vec<(String, ObjectKind)>> {
        let side = self.side(which).clone();
        let (Some(id), Some(ns)) = (side.connection, side.namespace) else {
            return Some(Vec::new());
        };
        let node = self
            .state
            .read(cx)
            .session(&id)?
            .namespaces
            .iter()
            .find(|n| n.namespace.path == ns)
            .map(|n| (n.objects.clone(), n.loading));
        match node {
            Some((Some(objects), _)) => Some(
                objects
                    .into_iter()
                    .filter(|o| o.object.kind.has_rows())
                    .map(|o| (o.object.name, o.object.kind))
                    .collect(),
            ),
            Some((None, loading)) => {
                if !loading {
                    self.state.update(cx, |s, cx| s.load_objects(&id, &ns, cx));
                }
                None
            }
            None => Some(Vec::new()),
        }
    }

    fn pick_connection(&mut self, which: Which, id: String, cx: &mut Context<Self>) {
        let namespaces = self.namespaces(&id, cx);
        let side = self.side_mut(which);
        let keep = side.connection.as_deref() == Some(id.as_str());
        side.connection = Some(id);
        side.file = None;
        if !keep {
            side.namespace = (namespaces.len() == 1).then(|| namespaces[0].clone());
            side.object = None;
        }
        self.cleared(cx);
    }

    fn pick_namespace(&mut self, which: Which, ns: Vec<String>, cx: &mut Context<Self>) {
        let side = self.side_mut(which);
        if side.namespace.as_ref() != Some(&ns) {
            side.object = None;
        }
        side.namespace = Some(ns);
        self.cleared(cx);
    }

    fn pick_object(&mut self, which: Which, name: String, cx: &mut Context<Self>) {
        let other = match which {
            Which::Source => Which::Target,
            Which::Target => Which::Source,
        };
        // The other side usually has a table of the same name; take it when it is unset.
        if self.side(other).object.is_none() && self.side(other).namespace.is_some() {
            self.side_mut(other).object = Some(name.clone());
        }
        self.side_mut(which).object = Some(name);
        if which == Which::Source {
            self.key.update(cx, |k, cx| k.set_text(String::new(), cx));
        }
        self.cleared(cx);
    }

    fn pick_file(&mut self, which: Which, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Compare this snapshot".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| {
                let side = this.side_mut(which);
                *side = Side {
                    file: Some(path),
                    ..Side::default()
                };
                this.cleared(cx);
            })
            .ok();
        })
        .detach();
    }

    fn toggle_menu(&mut self, which: Which, picker: Picker, cx: &mut Context<Self>) {
        self.open_menu = match self.open_menu {
            Some(open) if open == (which, picker) => None,
            _ => Some((which, picker)),
        };
        cx.notify();
    }

    fn menu_items(
        &mut self,
        which: Which,
        picker: Picker,
        cx: &mut Context<Self>,
    ) -> Vec<MenuItem> {
        let weak = cx.entity().downgrade();
        let side = self.side(which).clone();
        let mut items = Vec::new();
        match picker {
            Picker::Connection => {
                let sessions: Vec<(String, String, &'static str)> = self
                    .state
                    .read(cx)
                    .sessions
                    .iter()
                    .map(|s| (s.id.clone(), s.name.clone(), s.kind.label()))
                    .collect();
                if sessions.is_empty() {
                    items.push(
                        MenuItem::new("Connect to a database first", |_, _| {}).enabled(false),
                    );
                }
                for (id, name, kind) in sessions {
                    let checked =
                        side.file.is_none() && side.connection.as_deref() == Some(id.as_str());
                    let weak = weak.clone();
                    items.push(
                        MenuItem::new(name, move |_, cx| {
                            let id = id.clone();
                            weak.update(cx, |this, cx| this.pick_connection(which, id, cx))
                                .ok();
                        })
                        .detail(kind)
                        .checked(checked),
                    );
                }
                if self.mode == Mode::Schema {
                    items.push(MenuItem::separator());
                    let weak = weak.clone();
                    items.push(
                        MenuItem::new("Snapshot file…", move |_, cx| {
                            weak.update(cx, |this, cx| this.pick_file(which, cx)).ok();
                        })
                        .checked(side.file.is_some()),
                    );
                }
            }
            Picker::Namespace => {
                let namespaces = side
                    .connection
                    .as_deref()
                    .map(|id| self.namespaces(id, cx))
                    .unwrap_or_default();
                if namespaces.is_empty() {
                    items.push(MenuItem::new("Nothing to pick", |_, _| {}).enabled(false));
                }
                for ns in namespaces {
                    let checked = side.namespace.as_ref() == Some(&ns);
                    let weak = weak.clone();
                    items.push(
                        MenuItem::new(ns.join("."), move |_, cx| {
                            let ns = ns.clone();
                            weak.update(cx, |this, cx| this.pick_namespace(which, ns, cx))
                                .ok();
                        })
                        .checked(checked),
                    );
                }
            }
            Picker::Object => match self.objects(which, cx) {
                None => items.push(MenuItem::new("Listing…", |_, _| {}).enabled(false)),
                Some(objects) if objects.is_empty() => {
                    items.push(MenuItem::new("No tables here", |_, _| {}).enabled(false))
                }
                Some(objects) => {
                    for (name, kind) in objects {
                        let checked = side.object.as_deref() == Some(name.as_str());
                        let weak = weak.clone();
                        let detail = match kind {
                            ObjectKind::View => "view",
                            ObjectKind::MaterializedView => "materialized view",
                            ObjectKind::Collection => "collection",
                            _ => "table",
                        };
                        items.push(
                            MenuItem::new(name.clone(), move |_, cx| {
                                let name = name.clone();
                                weak.update(cx, |this, cx| this.pick_object(which, name, cx))
                                    .ok();
                            })
                            .detail(detail)
                            .checked(checked),
                        );
                    }
                }
            },
        }
        items
    }

    fn picker_button(
        &mut self,
        which: Which,
        picker: Picker,
        label: String,
        placeholder: &'static str,
        enabled: bool,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let open = self.open_menu == Some((which, picker));
        let id = ElementId::Name(format!("compare-{which:?}-{picker:?}").into());
        let empty = label.is_empty();
        let mut el = div().relative().flex_none().child(
            div()
                .id(id.clone())
                .h(t.s(24.))
                .max_w(px(260.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(t.radius_small)
                .bg(t.input)
                .border_1()
                .border_color(if open { t.accent } else { t.border_strong })
                .text_size(t.ui_size)
                .text_color(if empty || !enabled {
                    t.text_faint
                } else {
                    t.text
                })
                .when(enabled, |el| {
                    el.cursor_pointer().hover(|s| s.bg(t.hover)).on_click(
                        cx.listener(move |this, _, _, cx| this.toggle_menu(which, picker, cx)),
                    )
                })
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(if empty { placeholder.to_owned() } else { label }),
                )
                .child(
                    icon(Icon::ChevronDown)
                        .size(px(10.))
                        .text_color(t.text_faint),
                ),
        );
        if open {
            let items = self.menu_items(which, picker, cx);
            let weak = cx.entity().downgrade();
            el = el.child(menu(
                id,
                items,
                200.,
                move |_, cx| {
                    weak.update(cx, |this, cx| {
                        this.open_menu = None;
                        cx.notify();
                    })
                    .ok();
                },
                t,
            ));
        }
        el
    }

    fn side_row(
        &mut self,
        which: Which,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let side = self.side(which).clone();
        let mode = self.mode;
        let connection = match (&side.file, &side.connection) {
            (Some(path), _) => path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            (None, Some(id)) => self.connection_name(id, cx),
            _ => String::new(),
        };
        let live = side.file.is_none() && side.connection.is_some();
        let namespace = side
            .namespace
            .as_ref()
            .map(|n| n.join("."))
            .unwrap_or_default();
        let object = side.object.clone().unwrap_or_default();
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .w(t.s(52.))
                    .flex_none()
                    .text_size(t.small_size)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text_muted)
                    .child(which.label()),
            )
            .child(self.picker_button(
                which,
                Picker::Connection,
                connection,
                "Connection",
                true,
                t,
                cx,
            ));
        if side.file.is_none() {
            row = row.child(self.picker_button(
                which,
                Picker::Namespace,
                namespace,
                "Schema",
                live,
                t,
                cx,
            ));
        }
        if mode == Mode::Data {
            row = row.child(self.picker_button(
                which,
                Picker::Object,
                object,
                "Table",
                side.namespace.is_some(),
                t,
                cx,
            ));
        }
        if mode == Mode::Schema && self.schema.snapshot(which).is_some() {
            row = row.child(
                icon_button(
                    ElementId::Name(format!("save-snapshot-{which:?}").into()),
                    Icon::Export,
                    t,
                )
                .tooltip(|_, cx| Tooltip::view("Save this side as a snapshot file", cx))
                .on_click(cx.listener(move |this, _, _, cx| this.save_snapshot(which, cx))),
            );
        }
        row
    }

    fn header(&mut self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let weak = cx.entity().downgrade();
        let mode = self.mode;
        let source = self.side_row(Which::Source, t, cx);
        let target = self.side_row(Which::Target, t, cx);
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .border_b_1()
            .border_color(t.border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(segmented(
                        "compare-mode",
                        &[("Schema", Mode::Schema), ("Data", Mode::Data)],
                        mode,
                        move |m, _, cx| {
                            weak.update(cx, |this, cx| {
                                this.mode = m;
                                this.open_menu = None;
                                cx.notify();
                            })
                            .ok();
                        },
                        t,
                    ))
                    .child(div().flex_1())
                    .child(note(
                        match mode {
                            Mode::Schema => "Turns the target's structure into the source's",
                            Mode::Data => "Makes the target's rows match the source's",
                        },
                        t,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(source)
                            .child(target),
                    )
                    .child(
                        icon_button("compare-swap", Icon::Refresh, t)
                            .tooltip(|_, cx| Tooltip::view("Swap source and target", cx))
                            .on_click(cx.listener(|this, _, _, cx| this.swap(cx))),
                    ),
            )
    }

    /// Opens `text` in a new query tab on `connection`.
    fn open_in_query(&self, connection: Option<String>, text: String, cx: &mut Context<Self>) {
        let kind = deltos_settings::PanelKind::Query { connection, text };
        self.state.update(cx, |s, cx| s.open(kind, true, cx));
    }
}

/// A short line in the faint color, for hints and statuses.
fn note(text: impl Into<SharedString>, t: &Theme) -> gpui::Div {
    div()
        .text_size(t.small_size)
        .text_color(t.text_muted)
        .child(text.into())
}

/// A count with its word: `1 table`, `3 tables`.
fn count(n: u64, one: &str, many: &str) -> String {
    format!(
        "{} {}",
        crate::ui::thousands(n),
        if n == 1 { one } else { many }
    )
}

/// The color of a change's sign.
fn change_color(change: deltos_diff::Change, t: &Theme) -> gpui::Hsla {
    match change {
        deltos_diff::Change::Added => t.success,
        deltos_diff::Change::Removed => t.danger,
        deltos_diff::Change::Changed => t.warning,
        deltos_diff::Change::Same => t.text_faint,
    }
}

impl Focusable for ComparePanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ComparePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let header = self.header(&t, cx);
        let body = match self.mode {
            Mode::Schema => self.render_schema(&t, cx).into_any_element(),
            Mode::Data => self.render_data(&t, window, cx).into_any_element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(t.base)
            .font_family(t.ui_font.clone())
            .text_color(t.text)
            .key_context("ComparePanel")
            .track_focus(&self.focus)
            .child(header)
            .child(body)
    }
}

impl Drop for ComparePanel {
    /// A backstop for the release hook: the script holds row data.
    fn drop(&mut self) {
        self.data.remove_script();
    }
}
