//! Data mode: walk two tables by key, count what differs, keep a sample to show and write
//! the sync script to a temporary file as differences are found.
//!
//! The script can be as large as the difference, so it never lives in memory: it is
//! streamed to a file, which Save copies, and which opens in a query tab only when it is
//! small enough to edit there.

use std::collections::HashSet;
use std::io::BufWriter;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deltos_data::{DriverKind, Error, ObjectKind, ObjectRef, Value};
use deltos_diff::data::{self, BrowseSource, DataDiffOptions};
use deltos_diff::{DataSummary, RowChange};
use deltos_drivers::ddl::{self, Flavor};
use gpui::{
    ClipboardItem, Context, ElementId, FontWeight, IntoElement, SharedString, Window, div,
    prelude::*, px,
};

use super::schema_mode::safe_file_name;
use super::sync::SyncWriter;
use super::{ComparePanel, Which, count, note};
use crate::net::Net;
use crate::tasks::{self, TaskId, TaskOutcome};
use crate::theme::Theme;
use crate::ui::{ButtonStyle, button, caption, empty_state, field};

/// Differences kept to show; the counts and the script cover all of them.
const SAMPLE_LIMIT: usize = 500;
/// Rows read per page on each side.
const PAGE_ROWS: u32 = 2000;
/// The largest script opened in a query tab or copied; larger ones are saved.
const OPEN_LIMIT: u64 = 4 * 1024 * 1024;

/// What a running comparison shares with the panel.
#[derive(Default)]
struct Live {
    summary: DataSummary,
    samples: Vec<RowChange>,
    statements: u64,
}

struct Outcome {
    summary: DataSummary,
    samples: Vec<RowChange>,
    statements: u64,
    bytes: u64,
    key: Vec<String>,
    labels: (String, String),
    target: String,
    kind: DriverKind,
}

#[derive(Default)]
pub struct DataRun {
    running: Option<Arc<AtomicBool>>,
    task: Option<TaskId>,
    live: Option<Arc<Mutex<Live>>>,
    outcome: Option<Outcome>,
    error: Option<String>,
    notice: Option<String>,
    script: Option<PathBuf>,
}

impl DataRun {
    pub fn clear(&mut self, cx: &mut gpui::App) {
        if let Some(cancel) = self.running.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(task) = self.task.take() {
            tasks::finish(task, TaskOutcome::Cancelled, cx);
        }
        self.remove_script();
        self.live = None;
        self.outcome = None;
        self.error = None;
        self.notice = None;
    }

    pub fn remove_script(&mut self) {
        if let Some(path) = self.script.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A file name of its own for each script this process writes.
fn script_path(kind: DriverKind) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let ext = if kind == DriverKind::Mongodb {
        "js"
    } else {
        "sql"
    };
    std::env::temp_dir().join(format!("deltos-sync-{}-{n}.{ext}", std::process::id()))
}

fn names(text: &str) -> Vec<String> {
    text.split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

struct SideConn {
    conn: Arc<dyn deltos_data::Connection>,
    object: ObjectRef,
    kind: DriverKind,
}

impl ComparePanel {
    fn data_side(&self, which: Which, cx: &gpui::App) -> Result<SideConn, String> {
        let side = self.side(which);
        let what = which.label().to_lowercase();
        let (Some(id), Some(namespace), Some(name)) =
            (&side.connection, &side.namespace, &side.object)
        else {
            return Err(format!("Pick a table for the {what}."));
        };
        let Some(session) = self.state.read(cx).session(id) else {
            return Err(format!(
                "The {what}'s connection is closed. Connect to it again."
            ));
        };
        let kind = session
            .namespaces
            .iter()
            .find(|n| &n.namespace.path == namespace)
            .and_then(|n| n.objects.as_ref())
            .and_then(|objects| objects.iter().find(|o| &o.object.name == name))
            .map(|o| o.object.kind)
            .unwrap_or(if session.kind.is_document() {
                ObjectKind::Collection
            } else {
                ObjectKind::Table
            });
        Ok(SideConn {
            conn: session.conn.clone(),
            object: ObjectRef {
                namespace: namespace.clone(),
                name: name.clone(),
                kind,
            },
            kind: session.kind,
        })
    }

    pub(super) fn run_data(&mut self, cx: &mut Context<Self>) {
        if self.data.running.is_some() {
            return;
        }
        let sides = self
            .data_side(Which::Source, cx)
            .and_then(|s| Ok((s, self.data_side(Which::Target, cx)?)));
        let (source, target) = match sides {
            Ok(s) => s,
            Err(e) => {
                self.data.error = Some(e);
                cx.notify();
                return;
            }
        };
        if source.kind.is_document() != target.kind.is_document() {
            self.data.error =
                Some("Rows compare between two SQL databases or two document databases.".into());
            cx.notify();
            return;
        }
        self.data.clear(cx);
        let labels = (
            self.side_label(Which::Source, cx),
            self.side_label(Which::Target, cx),
        );
        let key = names(self.key.read(cx).text());
        let ignore = names(self.ignore.read(cx).text());
        let filter = Some(self.filter.read(cx).text().trim().to_owned()).filter(|f| !f.is_empty());
        let target_id = self.target.connection.clone().unwrap_or_default();
        let documents = source.kind.is_document();
        let target_kind = target.kind;
        let path = script_path(target_kind);
        self.data.script = Some(path.clone());

        let cancel = Arc::new(AtomicBool::new(false));
        let live = Arc::new(Mutex::new(Live::default()));
        let stop = cancel.clone();
        let task = tasks::start_task(
            format!("Compare rows of {} with {}", labels.0, labels.1),
            None,
            Some(Rc::new(move |_| stop.store(true, Ordering::Relaxed))),
            cx,
        );
        self.data.running = Some(cancel.clone());
        self.data.task = task;
        self.data.live = Some(live.clone());

        let job_labels = labels.clone();
        let job_live = live.clone();
        let job = cx.global::<Net>().run(async move {
            compare_tables(
                source, target, key, ignore, filter, documents, path, job_labels, job_live, cancel,
            )
            .await
        });

        // Shows the counts as they grow while the comparison runs.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let more = this
                    .update(cx, |this, cx| {
                        let Some(live) = &this.data.live else {
                            return false;
                        };
                        if let (Some(task), Ok(l)) = (this.data.task, live.lock()) {
                            let rows = l.summary.source_rows.max(l.summary.target_rows);
                            tasks::progress(task, rows, cx);
                        }
                        cx.notify();
                        this.data.running.is_some()
                    })
                    .unwrap_or(false);
                if !more {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let result = job
                .await
                .unwrap_or_else(|| Err(Error::Other("The comparison stopped.".into())));
            this.update(cx, |this, cx| {
                // A run cleared by new sides no longer owns the panel.
                if this
                    .data
                    .live
                    .as_ref()
                    .is_none_or(|l| !Arc::ptr_eq(l, &live))
                {
                    return;
                }
                this.data.running = None;
                let samples = live
                    .lock()
                    .map(|mut l| std::mem::take(&mut l.samples))
                    .unwrap_or_default();
                this.data.live = None;
                let outcome = match &result {
                    Ok(_) => TaskOutcome::Done,
                    Err(Error::Cancelled) => TaskOutcome::Cancelled,
                    Err(e) => TaskOutcome::Failed(e.to_string()),
                };
                if let Some(task) = this.data.task.take() {
                    tasks::finish(task, outcome, cx);
                }
                match result {
                    Ok((summary, key, statements, bytes)) => {
                        this.data.outcome = Some(Outcome {
                            summary,
                            samples,
                            statements,
                            bytes,
                            key,
                            labels,
                            target: target_id,
                            kind: target_kind,
                        });
                    }
                    Err(Error::Cancelled) => {
                        this.data.remove_script();
                        this.data.notice = Some("Stopped".into());
                    }
                    Err(e) => {
                        this.data.remove_script();
                        this.data.error = Some(e.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn stop_data(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.data.running {
            cancel.store(true, Ordering::Relaxed);
        }
        cx.notify();
    }

    fn script_contents(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let path = self.data.script.clone()?;
        match std::fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e) => {
                self.data.error = Some(format!("Could not read the sync script: {e}"));
                cx.notify();
                None
            }
        }
    }

    fn save_script(&mut self, cx: &mut Context<Self>) {
        let (Some(path), Some(outcome)) = (self.data.script.clone(), &self.data.outcome) else {
            return;
        };
        let ext = if outcome.kind == DriverKind::Mongodb {
            "js"
        } else {
            "sql"
        };
        let name = format!("sync-{}.{ext}", safe_file_name(&outcome.labels.1));
        let answer =
            cx.prompt_for_new_path(&crate::ui::transfer::export::default_dir(), Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(to))) = answer.await else {
                return;
            };
            let copied = std::fs::copy(&path, &to);
            this.update(cx, |this, cx| {
                match copied {
                    Ok(_) => {
                        this.data.notice =
                            Some(format!("Saved the sync script to {}", to.display()))
                    }
                    Err(e) => {
                        this.data.error = Some(format!("Could not write {}: {e}", to.display()))
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn render_data(
        &mut self,
        t: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let running = self.data.running.is_some();
        let input = |label: &'static str,
                     input: &gpui::Entity<crate::ui::text_input::TextInput>| {
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(caption(label, t))
                .child(field(input, t, window, cx))
        };
        let controls = div()
            .flex_none()
            .flex()
            .items_end()
            .gap(px(10.))
            .px(px(12.))
            .py(px(8.))
            .border_b_1()
            .border_color(t.border)
            .child(input("Key", &self.key).w(px(180.)))
            .child(input("Ignore columns", &self.ignore).w(px(180.)))
            .child(
                input("Where, on both sides", &self.filter)
                    .flex_1()
                    .min_w(px(160.)),
            )
            .child(if running {
                button("compare-data-stop", "Stop", ButtonStyle::Secondary, t)
                    .on_click(cx.listener(|this, _, _, cx| this.stop_data(cx)))
            } else {
                button("compare-data-run", "Compare", ButtonStyle::Primary, t)
                    .on_click(cx.listener(|this, _, _, cx| this.run_data(cx)))
            });
        let mut body = div().flex_1().min_h_0().flex().flex_col().child(controls);
        if let Some(e) = &self.data.error {
            body = body.child(
                div()
                    .px(px(12.))
                    .py(px(6.))
                    .text_size(t.small_size)
                    .text_color(t.danger)
                    .child(e.clone()),
            );
        }
        if let Some(n) = &self.data.notice {
            body = body.child(div().px(px(12.)).py(px(4.)).child(note(n.clone(), t)));
        }

        let (summary, samples, statements): (DataSummary, Vec<RowChange>, u64) =
            match (&self.data.live, &self.data.outcome) {
                (Some(live), _) => match live.lock() {
                    Ok(l) => (
                        l.summary.clone(),
                        l.samples.iter().take(100).cloned().collect(),
                        l.statements,
                    ),
                    Err(_) => return body.into_any_element(),
                },
                (None, Some(o)) => (o.summary.clone(), o.samples.clone(), o.statements),
                (None, None) => {
                    return body
                        .child(empty_state(
                            "Compare the rows of two tables",
                            Some(
                                "Pick a source and a target table. Rows are matched by the key, \
                                 the primary key unless you type columns. The sync script makes \
                                 the target's rows match the source's."
                                    .into(),
                            ),
                            t,
                        ))
                        .into_any_element();
                }
            };

        let mut stats = div()
            .px(px(12.))
            .py(px(8.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(16.))
            .child(stat("Source", summary.source_rows, t.text, t))
            .child(stat("Target", summary.target_rows, t.text, t))
            .child(stat("Same", summary.same, t.text_muted, t))
            .child(stat("Changed", summary.changed, t.warning, t))
            .child(stat("Only in source", summary.missing, t.success, t))
            .child(stat("Only in target", summary.extra, t.danger, t));
        if running {
            stats = stats.child(note("Comparing…", t));
        }
        let mut notes = Vec::new();
        if let Some(o) = &self.data.outcome {
            notes.push(format!("Matched on {}", o.key.join(", ")));
        }
        if !summary.only_source.is_empty() {
            notes.push(format!(
                "Only in the source, not compared: {}",
                summary
                    .only_source
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !summary.only_target.is_empty() {
            notes.push(format!(
                "Only in the target, not compared: {}",
                summary
                    .only_target
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if summary.null_keys > 0 {
            notes.push(format!(
                "{} left out for a null key",
                count(summary.null_keys, "row", "rows")
            ));
        }

        let mut list = div()
            .id("compare-rows")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .border_t_1()
            .border_color(t.border)
            .py(px(4.));
        for (i, change) in samples.iter().enumerate() {
            list = list.child(sample_row(i, change, t));
        }
        let shown = samples.len() as u64;
        let total = summary.differences();
        if total > shown && !running {
            list = list.child(div().px(px(12.)).py(px(6.)).child(note(
                format!(
                    "Showing the first {} of {}; the script has them all.",
                    crate::ui::thousands(shown),
                    crate::ui::thousands(total)
                ),
                t,
            )));
        }

        let outcome = self.data.outcome.as_ref();
        let small = outcome.is_some_and(|o| o.bytes <= OPEN_LIMIT);
        let has_script = outcome.is_some_and(|o| o.statements > 0);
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
                    "Nothing to sync".to_owned()
                } else {
                    format!(
                        "Sync script: {}",
                        count(statements, "statement", "statements")
                    )
                },
                t,
            ))
            .child(div().flex_1())
            .when(has_script && small, |el| {
                el.child(
                    button("compare-data-copy", "Copy", ButtonStyle::Ghost, t).on_click(
                        cx.listener(|this, _, _, cx| {
                            if let Some(text) = this.script_contents(cx) {
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                                this.data.notice = Some("Copied the sync script".into());
                                cx.notify();
                            }
                        }),
                    ),
                )
            })
            .when(has_script, |el| {
                el.child(
                    button("compare-data-save", "Save…", ButtonStyle::Ghost, t)
                        .on_click(cx.listener(|this, _, _, cx| this.save_script(cx))),
                )
            })
            .when(has_script && small, |el| {
                el.child(
                    button(
                        "compare-data-open",
                        "Open in query tab",
                        ButtonStyle::Secondary,
                        t,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let target = this.data.outcome.as_ref().map(|o| o.target.clone());
                        if let Some(text) = this.script_contents(cx) {
                            this.open_in_query(target, text, cx);
                        }
                    })),
                )
            })
            .when(has_script && !small, |el| {
                el.child(note(
                    "Too large to open here; save it and run it from a file.",
                    t,
                ))
            });

        body.child(stats)
            .children(notes.into_iter().map(|n| {
                div()
                    .px(px(12.))
                    .pb(px(4.))
                    .text_size(t.small_size)
                    .text_color(t.text_muted)
                    .child(n)
            }))
            .child(list)
            .child(footer)
            .into_any_element()
    }
}

#[allow(clippy::too_many_arguments)]
async fn compare_tables(
    source: SideConn,
    target: SideConn,
    key: Vec<String>,
    ignore: Vec<String>,
    filter: Option<String>,
    documents: bool,
    path: PathBuf,
    labels: (String, String),
    live: Arc<Mutex<Live>>,
    cancel: Arc<AtomicBool>,
) -> Result<(DataSummary, Vec<String>, u64, u64), Error> {
    let source_info = source.conn.describe(&source.object).await?;
    let target_info = target.conn.describe(&target.object).await?;
    let key = if !key.is_empty() {
        key
    } else if documents {
        vec!["_id".to_owned()]
    } else {
        source_info
            .primary_key()
            .into_iter()
            .map(|c| c.name.clone())
            .collect()
    };
    if key.is_empty() {
        return Err(Error::Other(format!(
            "{} has no primary key. Type the columns that identify a row under Key.",
            source.object.name
        )));
    }
    let columns: Option<HashSet<String>> = (!documents && !target_info.columns.is_empty())
        .then(|| target_info.columns.iter().map(|c| c.name.clone()).collect());
    let table = match Flavor::of(target.kind, &target.conn.server_version()) {
        Some(Flavor::Mongo) | None => crate::ui::transfer::sql::mongo_collection(
            target.object.namespace.first().map(String::as_str),
            &target.object.name,
        ),
        Some(flavor) => flavor.dialect().qualified(
            &ddl::qualifier(flavor, &target.object.namespace),
            &target.object.name,
        ),
    };
    let io = |e: std::io::Error| Error::Other(format!("Could not write the sync script: {e}"));
    let file = std::fs::File::create(&path).map_err(io)?;
    let mut writer = SyncWriter::new(target.kind, table, columns, BufWriter::new(file));
    writer.header(&labels.0, &labels.1).map_err(io)?;
    let options = DataDiffOptions {
        key: key.clone(),
        ignore,
        documents,
    };
    let mut a = BrowseSource::new(source.conn, source.object, &key, filter.clone(), PAGE_ROWS);
    let mut b = BrowseSource::new(target.conn, target.object, &key, filter, PAGE_ROWS);
    let summary = {
        let live_change = live.clone();
        let writer = &mut writer;
        let mut on_change = move |change: RowChange| -> Result<(), Error> {
            writer.write(&change).map_err(io)?;
            if let Ok(mut l) = live_change.lock() {
                l.statements = writer.statements;
                if l.samples.len() < SAMPLE_LIMIT {
                    l.samples.push(change);
                }
            }
            Ok(())
        };
        let mut progress = |s: &DataSummary| {
            if let Ok(mut l) = live.lock() {
                l.summary = s.clone();
            }
            !cancel.load(Ordering::Relaxed)
        };
        data::compare(&mut a, &mut b, &options, &mut on_change, &mut progress).await?
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    let statements = writer.statements;
    writer.finish().map_err(io)?;
    let bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
    Ok((summary, key, statements, bytes))
}

fn stat(label: &'static str, n: u64, color: gpui::Hsla, t: &Theme) -> impl IntoElement {
    div()
        .flex()
        .items_baseline()
        .gap(px(5.))
        .child(
            div()
                .text_size(t.ui_size)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .child(crate::ui::thousands(n)),
        )
        .child(
            div()
                .text_size(t.small_size)
                .text_color(t.text_faint)
                .child(label),
        )
}

fn show(v: &Value) -> String {
    match v {
        Value::Text(_) | Value::Json(_) => format!("'{}'", v.preview(40)),
        _ => v.preview(40),
    }
}

fn sample_row(i: usize, change: &RowChange, t: &Theme) -> impl IntoElement {
    let (sign, color, detail) = match change {
        RowChange::Missing { .. } => ("+", t.success, "only in the source".to_owned()),
        RowChange::Extra { .. } => ("-", t.danger, "only in the target".to_owned()),
        RowChange::Changed { changes, .. } => (
            "~",
            t.warning,
            changes
                .iter()
                .map(|c| format!("{}: {} → {}", c.column, show(&c.before), show(&c.after)))
                .collect::<Vec<_>>()
                .join(";  "),
        ),
    };
    let key: SharedString = change
        .key()
        .iter()
        .map(|f| format!("{} = {}", f.name, show(&f.value)))
        .collect::<Vec<_>>()
        .join(", ")
        .into();
    div()
        .id(ElementId::NamedInteger("compare-row".into(), i as u64))
        .w_full()
        .h(t.s(22.))
        .px(px(12.))
        .flex()
        .items_center()
        .gap(px(8.))
        .text_size(t.small_size)
        .hover(|s| s.bg(t.hover))
        .child(
            div()
                .w(px(10.))
                .flex_none()
                .font_family(t.mono_font.clone())
                .text_color(color)
                .child(sign),
        )
        .child(
            div()
                .w(px(220.))
                .flex_none()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font_family(t.mono_font.clone())
                .child(key),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(t.text_muted)
                .child(detail),
        )
}
