//! Schema mode: capture both sides, compare, show what differs and the migration.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use deltos_data::Connection;
use deltos_diff::schema::{self, CompareOptions, ObjectDiff};
use deltos_diff::{Change, SchemaDiff, SchemaSnapshot, snapshot};
use deltos_drivers::ddl::{Flavor, Plan};
use gpui::{
    App, ClipboardItem, Context, ElementId, FontWeight, IntoElement, SharedString, Window, div,
    prelude::*, px,
};

use super::{ComparePanel, Which, change_color, count, note};
use crate::net::Net;
use crate::safety::Environment;
use crate::tasks::{self, TaskId, TaskOutcome};
use crate::theme::Theme;
use crate::ui::icons::{Icon, icon};
use crate::ui::structure::{Review, review};
use crate::ui::{ButtonStyle, button, empty_state, switch};

/// What schema mode holds between frames.
pub struct SchemaRun {
    running: Option<Arc<AtomicBool>>,
    task: Option<TaskId>,
    /// Source, then target, as last captured.
    snapshots: Option<(Arc<SchemaSnapshot>, Arc<SchemaSnapshot>)>,
    labels: (String, String),
    /// The target's connection and namespace, when it is live, for applying.
    target: Option<(String, Vec<String>)>,
    diff: Option<SchemaDiff>,
    drop_missing: bool,
    only_differences: bool,
    selected: Option<String>,
    error: Option<String>,
    notice: Option<String>,
}

impl Default for SchemaRun {
    fn default() -> Self {
        Self {
            running: None,
            task: None,
            snapshots: None,
            labels: Default::default(),
            target: None,
            diff: None,
            drop_missing: false,
            only_differences: true,
            selected: None,
            error: None,
            notice: None,
        }
    }
}

impl SchemaRun {
    pub fn clear(&mut self) {
        if let Some(cancel) = self.running.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        // The run's own completion finishes its task, as cancelled.
        *self = Self {
            drop_missing: self.drop_missing,
            only_differences: self.only_differences,
            ..Self::default()
        };
    }

    /// Stops a running capture and ends its task.
    pub fn stop(&mut self, cx: &mut App) {
        if let Some(cancel) = self.running.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(task) = self.task.take() {
            tasks::finish(task, TaskOutcome::Cancelled, cx);
        }
    }

    /// Swaps the captured sides and compares again, without reading anything. Says
    /// whether there was something to swap.
    pub fn swap(&mut self, target: Option<(String, Vec<String>)>) -> bool {
        if self.running.is_some() {
            return false;
        }
        let Some((s, t)) = self.snapshots.take() else {
            return false;
        };
        self.snapshots = Some((t, s));
        self.labels = (self.labels.1.clone(), self.labels.0.clone());
        self.target = target;
        self.recompute();
        true
    }

    pub fn snapshot(&self, which: Which) -> Option<&Arc<SchemaSnapshot>> {
        let (s, t) = self.snapshots.as_ref()?;
        Some(match which {
            Which::Source => s,
            Which::Target => t,
        })
    }

    fn recompute(&mut self) {
        let Some((s, t)) = &self.snapshots else {
            return;
        };
        let diff = schema::compare(
            s,
            t,
            CompareOptions {
                drop_missing: self.drop_missing,
            },
        );
        let keep = self
            .selected
            .as_ref()
            .is_some_and(|name| diff.objects.iter().any(|o| &o.name == name));
        if !keep {
            self.selected = diff.differences().next().map(|o| o.name.clone());
        }
        self.diff = Some(diff);
    }
}

enum Fetch {
    File(PathBuf),
    Live {
        conn: Arc<dyn Connection>,
        label: String,
        namespace: Vec<String>,
    },
}

async fn fetch(fetch: Fetch, cancel: Arc<AtomicBool>) -> Result<SchemaSnapshot, String> {
    match fetch {
        Fetch::File(path) => {
            let read = tokio::task::spawn_blocking(move || {
                std::fs::read_to_string(&path)
                    .map_err(|e| format!("Could not read {}: {e}", path.display()))
            })
            .await
            .map_err(|e| e.to_string())??;
            SchemaSnapshot::from_json(&read).map_err(|e| e.to_string())
        }
        Fetch::Live {
            conn,
            label,
            namespace,
        } => snapshot::capture(conn.as_ref(), &label, &namespace, &cancel, &|_, _| {})
            .await
            .map_err(|e| e.to_string()),
    }
}

impl ComparePanel {
    /// A side's connection and namespace, when it is a live connection with both picked.
    pub(super) fn live(&self, which: Which) -> Option<(String, Vec<String>)> {
        let side = self.side(which);
        if side.file.is_some() {
            return None;
        }
        Some((side.connection.clone()?, side.namespace.clone()?))
    }

    fn fetch_for(&self, which: Which, cx: &App) -> Result<Fetch, String> {
        let side = self.side(which);
        if let Some(path) = &side.file {
            return Ok(Fetch::File(path.clone()));
        }
        let what = which.label().to_lowercase();
        let Some(id) = &side.connection else {
            return Err(format!(
                "Pick a connection or a snapshot file for the {what}."
            ));
        };
        let Some(namespace) = side.namespace.clone() else {
            return Err(format!("Pick a schema for the {what}."));
        };
        let Some(session) = self.state.read(cx).session(id) else {
            return Err(format!(
                "The {what}'s connection is closed. Connect to it again."
            ));
        };
        Ok(Fetch::Live {
            conn: session.conn.clone(),
            label: session.name.clone(),
            namespace,
        })
    }

    pub(super) fn run_schema(&mut self, cx: &mut Context<Self>) {
        if self.schema.running.is_some() {
            return;
        }
        let fetches = self
            .fetch_for(Which::Source, cx)
            .and_then(|s| Ok((s, self.fetch_for(Which::Target, cx)?)));
        let (source, target) = match fetches {
            Ok(f) => f,
            Err(e) => {
                self.schema.error = Some(e);
                cx.notify();
                return;
            }
        };
        let labels = (
            self.side_label(Which::Source, cx),
            self.side_label(Which::Target, cx),
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let task = tasks::start_task(
            format!("Compare {} with {}", labels.0, labels.1),
            None,
            Some(Rc::new(move |_| stop.store(true, Ordering::Relaxed))),
            cx,
        );
        self.schema.error = None;
        self.schema.notice = None;
        self.schema.running = Some(cancel.clone());
        self.schema.task = task;
        let live_target = self.live(Which::Target);
        // The run is known by its cancel flag: a stopped run that finishes after a new one
        // started must not take the new one's place.
        let token = cancel.clone();
        let job = cx.global::<Net>().run(async move {
            let s = fetch(source, cancel.clone()).await?;
            let t = fetch(target, cancel).await?;
            Ok::<_, String>((s, t))
        });
        cx.spawn(async move |this, cx| {
            let result = job
                .await
                .unwrap_or_else(|| Err("The comparison stopped.".into()));
            this.update(cx, |this, cx| {
                let current = this
                    .schema
                    .running
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &token));
                if current {
                    this.schema.running = None;
                    this.schema.task = None;
                }
                let cancelled = !current || token.load(Ordering::Relaxed);
                if let Some(task) = task {
                    let outcome = match (&result, cancelled) {
                        (_, true) => TaskOutcome::Cancelled,
                        (Ok(_), _) => TaskOutcome::Done,
                        (Err(e), _) => TaskOutcome::Failed(e.clone()),
                    };
                    // Does nothing when stopping already finished it.
                    tasks::finish(task, outcome, cx);
                }
                if cancelled {
                    return;
                }
                match result {
                    Ok((s, t)) => {
                        this.schema.snapshots = Some((Arc::new(s), Arc::new(t)));
                        this.schema.labels = labels;
                        this.schema.target = live_target;
                        this.schema.recompute();
                    }
                    Err(e) => this.schema.error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn stop_schema(&mut self, cx: &mut Context<Self>) {
        self.schema.stop(cx);
        cx.notify();
    }

    fn script_text(&self) -> Option<String> {
        let diff = self.schema.diff.as_ref()?;
        Some(diff.script(&self.schema.labels.0, &self.schema.labels.1))
    }

    pub(super) fn save_snapshot(&mut self, which: Which, cx: &mut Context<Self>) {
        let Some(snapshot) = self.schema.snapshot(which).cloned() else {
            return;
        };
        let name = format!(
            "{}.deltos-schema.json",
            safe_file_name(&format!(
                "{} {}",
                snapshot.label,
                snapshot.namespace.join(".")
            ))
        );
        let text = match snapshot.to_json() {
            Ok(t) => t,
            Err(e) => {
                self.schema.error = Some(e.to_string());
                cx.notify();
                return;
            }
        };
        self.save_text(name, text, "Saved the snapshot to", cx);
    }

    /// Asks where to save `text`, writes it there and says so.
    pub(super) fn save_text(
        &mut self,
        name: String,
        text: String,
        done: &'static str,
        cx: &mut Context<Self>,
    ) {
        let answer =
            cx.prompt_for_new_path(&crate::ui::transfer::export::default_dir(), Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = answer.await else {
                return;
            };
            let (path, written) = cx
                .background_spawn(async move {
                    let written = std::fs::write(&path, text);
                    (path, written)
                })
                .await;
            this.update(cx, |this, cx| {
                match written {
                    Ok(()) => this.schema.notice = Some(format!("{done} {}", path.display())),
                    Err(e) => {
                        this.schema.error = Some(format!("Could not write {}: {e}", path.display()))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn apply_schema(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(diff), Some((id, namespace))) = (&self.schema.diff, self.schema.target.clone())
        else {
            return;
        };
        let state = self.state.read(cx);
        let Some(session) = state.session(&id) else {
            self.schema.error =
                Some("The target's connection is closed. Connect to it again.".into());
            cx.notify();
            return;
        };
        let environment = Environment::of(state, &id);
        let confirm = environment
            .as_ref()
            .filter(|e| e.is_sensitive())
            .map(|e| e.name.clone());
        let mut notes = diff.notes.clone();
        notes.extend(diff.objects.iter().flat_map(|o| o.notes.iter().cloned()));
        notes.dedup();
        let statements = diff.statements.clone();
        let n = statements.len();
        let weak = cx.entity().downgrade();
        let state = self.state.clone();
        review(
            Review {
                title: format!("Migrate {}", self.schema.labels.1),
                subtitle: format!("to match {}", self.schema.labels.0),
                connection: session.conn.clone(),
                namespace,
                plan: Ok(Plan { statements, notes }),
                transactional: diff.flavor.is_some_and(Flavor::transactional),
                confirm,
                environment,
                schema: true,
                action: "Apply",
                back: None,
                on_done: Box::new(move |cx| {
                    state.update(cx, |s, cx| s.data_changed(&id, true, cx));
                    weak.update(cx, |this, cx| {
                        let done =
                            format!("Applied {}", count(n as u64, "statement", "statements"));
                        this.run_schema(cx);
                        this.schema.notice = Some(done);
                    })
                    .ok();
                }),
            },
            window,
            cx,
        );
    }

    pub(super) fn render_schema(
        &mut self,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let running = self.schema.running.is_some();
        let controls = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(12.))
            .px(px(12.))
            .py(px(8.))
            .border_b_1()
            .border_color(t.border)
            .child(if running {
                button("compare-stop", "Stop", ButtonStyle::Secondary, t)
                    .on_click(cx.listener(|this, _, _, cx| this.stop_schema(cx)))
            } else {
                button("compare-run", "Compare", ButtonStyle::Primary, t)
                    .on_click(cx.listener(|this, _, _, cx| this.run_schema(cx)))
            })
            .child(toggle(
                "compare-drop",
                "Drop what is only in the target",
                self.schema.drop_missing,
                t,
                cx.listener(|this, _, _, cx| {
                    this.schema.drop_missing = !this.schema.drop_missing;
                    this.schema.recompute();
                    cx.notify();
                }),
            ))
            .child(toggle(
                "compare-only",
                "Only differences",
                self.schema.only_differences,
                t,
                cx.listener(|this, _, _, cx| {
                    this.schema.only_differences = !this.schema.only_differences;
                    cx.notify();
                }),
            ))
            .child(div().flex_1())
            .when(running, |el| el.child(note("Reading both schemas…", t)))
            .when_some(self.schema.notice.clone(), |el, n| el.child(note(n, t)));
        let mut body = div().flex_1().min_h_0().flex().flex_col().child(controls);
        if let Some(e) = &self.schema.error {
            body = body.child(
                div()
                    .px(px(12.))
                    .py(px(6.))
                    .text_size(t.small_size)
                    .text_color(t.danger)
                    .child(e.clone()),
            );
        }
        let Some(diff) = &self.schema.diff else {
            return body.child(empty_state(
                "Compare two schemas",
                Some(
                    "Pick a source and a target, live or from a snapshot file, then Compare. \
                     The migration turns the target into the source."
                        .into(),
                ),
                t,
            ));
        };
        let summary = summary_line(diff);
        let notes: Vec<String> = diff.notes.clone();
        let objects: Vec<ObjectDiff> = diff
            .objects
            .iter()
            .filter(|o| !self.schema.only_differences || o.change != Change::Same)
            .cloned()
            .collect();
        let selected = self
            .schema
            .selected
            .as_ref()
            .and_then(|name| diff.objects.iter().find(|o| &o.name == name))
            .cloned();
        let statements = diff.statements.len();
        let can_apply = self.schema.target.is_some() && statements > 0 && !running;

        let mut list = div()
            .id("compare-objects")
            .w(px(260.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(t.border)
            .py(px(4.));
        if objects.is_empty() {
            list = list.child(
                div()
                    .p(px(12.))
                    .child(note("The two schemas are the same.", t)),
            );
        }
        for o in objects {
            let is_selected = self.schema.selected.as_deref() == Some(o.name.as_str());
            let name = o.name.clone();
            list = list.child(
                div()
                    .id(ElementId::Name(format!("compare-object-{}", o.name).into()))
                    .w_full()
                    .h(t.s(24.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .text_size(t.ui_size)
                    .when(is_selected, |el| el.bg(t.selected))
                    .when(!is_selected, |el| el.hover(|s| s.bg(t.hover)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.schema.selected = Some(name.clone());
                        cx.notify();
                    }))
                    .child(
                        div()
                            .w(px(10.))
                            .flex_none()
                            .font_family(t.mono_font.clone())
                            .text_color(change_color(o.change, t))
                            .child(o.change.sign()),
                    )
                    .child(
                        icon(match o.kind {
                            deltos_data::ObjectKind::View
                            | deltos_data::ObjectKind::MaterializedView => Icon::View,
                            deltos_data::ObjectKind::Collection => Icon::Collection,
                            _ => Icon::Table,
                        })
                        .size(px(12.))
                        .text_color(t.text_faint),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(o.name.clone()),
                    ),
            );
        }

        let detail = match selected {
            Some(o) => object_detail(&o, t).into_any_element(),
            None => empty_state("Nothing selected", None, t).into_any_element(),
        };

        let footer = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .py(px(8.))
            .border_t_1()
            .border_color(t.border)
            .child(note(
                if statements == 0 {
                    "No statements to run".to_owned()
                } else {
                    count(statements as u64, "statement", "statements")
                },
                t,
            ))
            .child(div().flex_1())
            .when(statements > 0, |el| {
                el.child(
                    button("compare-copy", "Copy", ButtonStyle::Ghost, t).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(text) = this.script_text() {
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                                this.schema.notice = Some("Copied the migration".into());
                                cx.notify();
                            }
                        },
                    )),
                )
                .child(
                    button("compare-save", "Save…", ButtonStyle::Ghost, t).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(text) = this.script_text() {
                                let ext = if this.schema.diff.as_ref().and_then(|d| d.flavor)
                                    == Some(Flavor::Mongo)
                                {
                                    "js"
                                } else {
                                    "sql"
                                };
                                this.save_text(
                                    format!("migration.{ext}"),
                                    text,
                                    "Saved the migration to",
                                    cx,
                                );
                            }
                        },
                    )),
                )
                .child(
                    button(
                        "compare-open",
                        "Open in query tab",
                        ButtonStyle::Secondary,
                        t,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(text) = this.script_text() {
                            let connection = this.schema.target.as_ref().map(|(id, _)| id.clone());
                            this.open_in_query(connection, text, cx);
                        }
                    })),
                )
            })
            .when(can_apply, |el| {
                el.child(
                    button("compare-apply", "Apply to target…", ButtonStyle::Primary, t)
                        .on_click(cx.listener(|this, _, window, cx| this.apply_schema(window, cx))),
                )
            });

        body.child(
            div()
                .px(px(12.))
                .py(px(6.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(t.ui_size)
                        .font_weight(FontWeight::MEDIUM)
                        .child(summary),
                )
                .children(
                    notes
                        .into_iter()
                        .map(|n| div().text_size(t.small_size).text_color(t.warning).child(n)),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .border_t_1()
                .border_color(t.border)
                .child(list)
                .child(div().flex_1().min_w_0().h_full().child(detail)),
        )
        .child(footer)
    }
}

/// `3 differ: 1 to create, 1 to change, 1 only in the target · 12 the same`.
fn summary_line(diff: &SchemaDiff) -> String {
    let n = |c: Change| diff.objects.iter().filter(|o| o.change == c).count() as u64;
    let (added, changed, removed, same) = (
        n(Change::Added),
        n(Change::Changed),
        n(Change::Removed),
        n(Change::Same),
    );
    if added + changed + removed == 0 {
        return format!("The same: {}", count(same, "object", "objects"));
    }
    let mut parts = Vec::new();
    if added > 0 {
        parts.push(format!("{added} only in the source"));
    }
    if changed > 0 {
        parts.push(format!("{changed} changed"));
    }
    if removed > 0 {
        parts.push(format!("{removed} only in the target"));
    }
    format!(
        "{} differ: {} · {same} the same",
        crate::ui::thousands(added + changed + removed),
        parts.join(", ")
    )
}

fn object_detail(o: &ObjectDiff, t: &Theme) -> impl IntoElement {
    let what = match o.change {
        Change::Added => "Only in the source",
        Change::Removed => "Only in the target",
        Change::Changed => "Changed",
        Change::Same => "The same",
    };
    let mut el = div()
        .id("compare-detail")
        .size_full()
        .overflow_y_scroll()
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_baseline()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(t.s(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(o.name.clone()),
                )
                .child(
                    div()
                        .text_size(t.small_size)
                        .text_color(change_color(o.change, t))
                        .child(what),
                ),
        );
    if !o.details.is_empty() {
        let mut rows = div().flex().flex_col().gap(px(2.));
        for d in &o.details {
            let text: SharedString = match (&d.before, &d.after) {
                (Some(b), Some(a)) => format!("{b}  →  {a}"),
                (Some(b), None) => b.clone(),
                (None, Some(a)) => a.clone(),
                (None, None) => String::new(),
            }
            .into();
            rows = rows.child(
                div()
                    .w_full()
                    .flex()
                    .gap(px(8.))
                    .text_size(t.small_size)
                    .child(
                        div()
                            .w(px(10.))
                            .flex_none()
                            .font_family(t.mono_font.clone())
                            .text_color(change_color(d.change, t))
                            .child(d.change.sign()),
                    )
                    .child(
                        div()
                            .w(px(80.))
                            .flex_none()
                            .text_color(t.text_faint)
                            .child(d.part.label()),
                    )
                    .child(
                        div()
                            .w(px(160.))
                            .flex_none()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(d.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(t.mono_font.clone())
                            .text_color(t.text_muted)
                            .child(text),
                    ),
            );
        }
        el = el.child(rows);
    }
    for n in &o.notes {
        el = el.child(
            div()
                .text_size(t.small_size)
                .text_color(t.warning)
                .child(n.clone()),
        );
    }
    if !o.statements.is_empty() {
        let mut code = div()
            .p(px(8.))
            .rounded(t.radius_small)
            .bg(t.surface)
            .border_1()
            .border_color(t.border)
            .font_family(t.mono_font.clone())
            .text_size(t.mono_size)
            .flex()
            .flex_col()
            .gap(px(4.));
        for s in &o.statements {
            code = code.child(div().w_full().child(format!("{s};")));
        }
        el = el.child(code);
    }
    el
}

fn toggle(
    id: &'static str,
    label: &'static str,
    on: bool,
    t: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(6.))
        .cursor_pointer()
        .on_click(on_click)
        .child(switch(SharedString::from(format!("{id}-switch")), on, t))
        .child(
            div()
                .text_size(t.small_size)
                .text_color(t.text_muted)
                .child(label),
        )
}

/// `prod app.public` as `prod-app.public`, safe in a file name on any system.
pub(super) fn safe_file_name(text: &str) -> String {
    let out: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let out = out.trim_matches('-').to_owned();
    if out.is_empty() { "schema".into() } else { out }
}
