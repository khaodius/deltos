//! The server monitor: a connection's sessions, the sessions waiting on a lock, and the
//! statements running longer than a threshold, refreshed on an interval, with a way to
//! cancel a statement or end a session.
//!
//! What it asks each kind of server is in [`deltos_drivers::monitor`]. It runs on a
//! connection of its own ([`crate::ui::aside`]), so refreshing never touches what the
//! person runs in a query tab. Stopping always asks first, names the connection's
//! environment and the session's user and statement, and is off on read-only
//! connections.

use std::rc::Rc;
use std::time::{Duration, Instant};

use deltos_data::{DriverKind, ExecuteOptions, Value};
use deltos_drivers::monitor::{self, ROW_LIMIT, Stop, View};
use futures::StreamExt;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, IntoElement, Render,
    SharedString, Subscription, WeakEntity, Window, div, prelude::*, px, uniform_list,
};

use crate::net::Net;
use crate::safety::Environment;
use crate::state::{AppState, StateEvent};
use crate::theme::{Theme, theme};
use crate::ui::aside::{Aside, HasAside, Ready};
use crate::ui::icons::Icon;
use crate::ui::{ButtonStyle, Tooltip, button, dot, empty_state, icon_button, segmented};

/// How often the monitor refreshes, in seconds; 0 is by hand only.
const REFRESH: [(&str, u32); 4] = [("Off", 0), ("2 s", 2), ("5 s", 5), ("15 s", 15)];
/// What counts as long running, in seconds.
const SLOW: [(&str, u32); 4] = [("1 s", 1), ("5 s", 5), ("30 s", 30), ("1 min", 60)];
/// The widest a column gets, in characters.
const WIDEST: usize = 48;
/// How long a refresh or a stop may take before it is given up.
const RUN_LIMIT: Duration = Duration::from_secs(30);

/// One view's rows, as text, with the id each row's stop acts on.
#[derive(Debug, Default)]
pub struct Table {
    pub columns: Vec<SharedString>,
    pub rows: Vec<Vec<SharedString>>,
    pub ids: Vec<Value>,
    /// Each column's width in characters, from its name and values.
    pub widths: Vec<usize>,
}

impl Table {
    /// What row `ix` says about the session a stop acts on: its user and statement,
    /// from the columns the views name so.
    pub fn describe(&self, ix: usize, view: View) -> String {
        let Some(row) = self.rows.get(ix) else {
            return String::new();
        };
        let cell = |names: &[&str]| {
            names.iter().find_map(|n| {
                let i = self.columns.iter().position(|c| c.as_ref() == *n)?;
                row.get(i).filter(|v| !v.is_empty()).cloned()
            })
        };
        // In the lock view the id is the session holding the lock.
        let statement = match view {
            View::Locks => cell(&["blocking_query"]),
            _ => cell(&["query", "command", "desc"]),
        };
        let mut parts = Vec::new();
        if let Some(u) = cell(&["user", "client"]) {
            parts.push(u.to_string());
        }
        if let Some(q) = statement {
            let mut short: String = q.chars().take(80).collect();
            if q.chars().count() > 80 {
                short.push('…');
            }
            parts.push(format!("“{short}”"));
        }
        parts.join(", ")
    }

    pub fn new(columns: Vec<String>, rows: Vec<Box<[Value]>>) -> Self {
        let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
        let mut ids = Vec::with_capacity(rows.len());
        let mut text = Vec::with_capacity(rows.len());
        for row in rows {
            let cells: Vec<SharedString> = row
                .iter()
                .map(|v| match v {
                    Value::Null => SharedString::default(),
                    v => single_line(&v.preview(200)).into(),
                })
                .collect();
            for (w, c) in widths.iter_mut().zip(&cells) {
                *w = (*w).max(c.chars().count()).min(WIDEST);
            }
            ids.push(row.first().cloned().unwrap_or_default());
            text.push(cells);
        }
        Self {
            columns: columns.into_iter().map(Into::into).collect(),
            rows: text,
            ids,
            widths,
        }
    }
}

/// Statements over several lines shown on one.
fn single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A stop waiting for the person to confirm it.
#[derive(Debug, Clone)]
struct Pending {
    id: Value,
    stop: Stop,
    statement: String,
    /// The session's user and statement, so the person sees what they are stopping.
    who: String,
}

pub struct MonitorPanel {
    state: Entity<AppState>,
    connection: String,
    view: View,
    slow_after: u32,
    refresh: u32,
    table: Option<Rc<Table>>,
    error: Option<SharedString>,
    /// The generation of the refresh in flight.
    in_flight: Option<u64>,
    /// Whether a stop is running. Refreshes wait for it, since both use the panel's
    /// connection and a new statement there ends the one before.
    stopping: bool,
    /// Counts stops sent; a refresh that overlapped one is dropped.
    stops: u64,
    aside: Aside,
    took: Option<Duration>,
    pending: Option<Pending>,
    note: Option<SharedString>,
    generation: u64,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl MonitorPanel {
    pub fn new(state: Entity<AppState>, connection: String, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.subscribe(&state, |this, _, e, cx| {
            if matches!(e, StateEvent::Sessions) {
                if this.state.read(cx).session(&this.connection).is_none() {
                    // Its ids mean nothing once the connection is gone.
                    this.table = None;
                    this.pending = None;
                    this.aside.release(cx);
                } else if this.table.is_none() && this.in_flight.is_none() {
                    this.load(cx);
                }
                cx.notify();
            }
        })];
        let mut this = Self {
            state,
            connection,
            view: View::Sessions,
            slow_after: 5,
            refresh: 5,
            table: None,
            error: None,
            in_flight: None,
            stopping: false,
            stops: 0,
            aside: Aside::default(),
            took: None,
            pending: None,
            note: None,
            generation: 0,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        this.restart(cx);
        this
    }

    pub fn connection_id(&self) -> &str {
        &self.connection
    }

    pub fn title(&self, cx: &App) -> SharedString {
        let s = self.state.read(cx);
        let name = s
            .session(&self.connection)
            .map(|x| x.name.clone())
            .or_else(|| s.saved_or_unsaved(&self.connection).map(|c| c.name.clone()))
            .unwrap_or_else(|| self.connection.clone());
        format!("Monitor: {name}").into()
    }

    /// The open session's kind, version and whether it is read-only.
    fn session(&self, cx: &App) -> Option<(DriverKind, String, bool)> {
        self.state
            .read(cx)
            .session(&self.connection)
            .map(|s| (s.kind, s.version.clone(), s.read_only))
    }

    fn set_view(&mut self, view: View, cx: &mut Context<Self>) {
        if self.view != view {
            self.view = view;
            self.table = None;
            self.pending = None;
            self.restart(cx);
        }
    }

    fn set_slow(&mut self, secs: u32, cx: &mut Context<Self>) {
        self.slow_after = secs;
        if self.view == View::Slow {
            self.restart(cx);
        }
        cx.notify();
    }

    fn set_refresh(&mut self, secs: u32, cx: &mut Context<Self>) {
        self.refresh = secs;
        self.restart(cx);
    }

    /// Loads now, then on the refresh interval until something changes it.
    fn restart(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.in_flight = None;
        self.aside.retry();
        self.load(cx);
        if self.refresh == 0 {
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(every) = this.read_with(cx, |this, _| this.refresh) else {
                    break;
                };
                cx.background_executor()
                    .timer(Duration::from_secs(u64::from(every.max(1))))
                    .await;
                let go_on = this
                    .update(cx, |this, cx| {
                        if this.generation != generation {
                            return false;
                        }
                        // A stop being confirmed keeps the rows still under the pointer.
                        if this.pending.is_none() {
                            this.load(cx);
                        }
                        true
                    })
                    .unwrap_or(false);
                if !go_on {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn opened(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
        cx.notify();
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.is_some() || self.stopping {
            return;
        }
        let Some((kind, version, _)) = self.session(cx) else {
            self.aside.release(cx);
            return;
        };
        let Some(sql) = monitor::statement(kind, &version, self.view, self.slow_after) else {
            return;
        };
        let id = self.connection.clone();
        let conn = match self.aside.get(&self.state, &id, Self::opened, cx) {
            Ready::Conn(c) => c,
            Ready::Opening | Ready::NoSession => return,
            Ready::Failed(e) => {
                self.error = Some(format!("Could not open the monitor's connection: {e}").into());
                cx.notify();
                return;
            }
        };
        let generation = self.generation;
        let stops = self.stops;
        self.in_flight = Some(generation);
        let started = Instant::now();
        let cancel = conn.cancel_handle();
        let job = cx.global::<Net>().run(async move {
            let run = tokio::time::timeout(RUN_LIMIT, async move {
                let options = ExecuteOptions {
                    batch_size: ROW_LIMIT,
                    namespace: None,
                };
                let mut stream = conn
                    .execute(&sql, &options)
                    .await
                    .map_err(|e| e.to_string())?;
                let columns: Vec<String> = stream.columns.iter().map(|c| c.name.clone()).collect();
                let mut rows = Vec::new();
                while rows.len() < ROW_LIMIT as usize {
                    match stream.batches.next().await {
                        Some(Ok(batch)) => rows.extend(batch.rows),
                        Some(Err(e)) => return Err(e.to_string()),
                        None => break,
                    }
                }
                rows.truncate(ROW_LIMIT as usize);
                Ok(Table::new(columns, rows))
            })
            .await;
            match run {
                Ok(result) => result,
                Err(_) => {
                    // Stop it on the server too, so the next refresh does not queue
                    // behind it.
                    if let Some(c) = cancel {
                        let _ = c.cancel().await;
                    }
                    Err(format!("No answer within {} s.", RUN_LIMIT.as_secs()))
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            this.update(cx, |this, cx| {
                if this.in_flight == Some(generation) {
                    this.in_flight = None;
                }
                if this.generation != generation || this.stops != stops {
                    return;
                }
                this.took = Some(started.elapsed());
                match result {
                    Some(Ok(table)) => {
                        this.error = None;
                        this.table = Some(Rc::new(table));
                    }
                    Some(Err(e)) => this.error = Some(e.into()),
                    None => this.error = Some("The refresh stopped unexpectedly.".into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Asks to stop row `ix`'s statement or session.
    fn ask(&mut self, ix: usize, stop: Stop, cx: &mut Context<Self>) {
        let Some((kind, _, read_only)) = self.session(cx) else {
            return;
        };
        if read_only {
            return;
        }
        let Some(table) = self.table.clone() else {
            return;
        };
        let Some(id) = table.ids.get(ix).cloned() else {
            return;
        };
        match monitor::stop_statement(kind, &id, stop) {
            Some(statement) => {
                self.pending = Some(Pending {
                    id,
                    stop,
                    statement,
                    who: table.describe(ix, self.view),
                });
                self.note = None;
            }
            None => self.note = Some("That row has no id this server can stop.".into()),
        }
        cx.notify();
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.pending.take() else {
            return;
        };
        let read_only = self.session(cx).is_none_or(|(_, _, ro)| ro);
        let id = self.connection.clone();
        let conn = match self.aside.get(&self.state, &id, Self::opened, cx) {
            Ready::Conn(c) if !read_only => c,
            Ready::Opening => {
                // Kept, so the person can confirm again in a moment.
                self.pending = Some(p);
                self.note =
                    Some("Opening the monitor's connection; confirm again in a moment.".into());
                cx.notify();
                return;
            }
            Ready::Failed(e) => {
                self.note = Some(format!("Could not open the monitor's connection: {e}").into());
                cx.notify();
                return;
            }
            _ => {
                self.note = Some("The connection is not open.".into());
                cx.notify();
                return;
            }
        };
        self.stopping = true;
        self.stops = self.stops.wrapping_add(1);
        let what = match p.stop {
            Stop::Statement => "Cancel",
            Stop::Session => "End",
        };
        let id = p.id.preview(40);
        let statement = p.statement;
        let job = cx.global::<Net>().run(async move {
            let run = async move {
                let options = ExecuteOptions::default();
                let mut stream = conn
                    .execute(&statement, &options)
                    .await
                    .map_err(|e| e.to_string())?;
                // The answer is one row at most; read it so the server finishes. A
                // PostgreSQL stop answers false when the session had nothing to stop.
                let mut stopped = true;
                while let Some(batch) = stream.batches.next().await {
                    let batch = batch.map_err(|e| e.to_string())?;
                    if let Some(Value::Bool(false)) = batch.rows.first().and_then(|r| r.first()) {
                        stopped = false;
                    }
                }
                Ok::<bool, String>(stopped)
            };
            tokio::time::timeout(RUN_LIMIT, run)
                .await
                .unwrap_or_else(|_| Err(format!("no answer within {} s", RUN_LIMIT.as_secs())))
        });
        self.note = Some(format!("{what} {id}: sent…").into());
        cx.spawn(async move |this, cx| {
            let result = job.await;
            this.update(cx, |this, cx| {
                this.stopping = false;
                this.note = Some(match result {
                    Some(Ok(true)) => format!("{what} {id}: done.").into(),
                    Some(Ok(false)) => {
                        format!("{what} {id}: nothing to stop, it had already finished.").into()
                    }
                    Some(Err(e)) => format!("{what} {id} failed: {e}").into(),
                    None => format!("{what} {id} stopped unexpectedly.").into(),
                });
                this.load(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn toolbar(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let weak = cx.entity().downgrade();
        let views: Vec<(&'static str, View)> = View::ALL.iter().map(|v| (v.label(), *v)).collect();
        let w1 = weak.clone();
        let tabs = segmented(
            "monitor-view",
            &views,
            self.view,
            move |v, _, cx| {
                w1.update(cx, |this, cx| this.set_view(v, cx)).ok();
            },
            t,
        );
        let w2 = weak.clone();
        let refresh = segmented(
            "monitor-refresh",
            &REFRESH,
            self.refresh,
            move |v, _, cx| {
                w2.update(cx, |this, cx| this.set_refresh(v, cx)).ok();
            },
            t,
        );
        let slow = (self.view == View::Slow).then(|| {
            let w3 = weak.clone();
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(t.small_size)
                        .text_color(t.text_faint)
                        .child("over"),
                )
                .child(segmented(
                    "monitor-slow",
                    &SLOW,
                    self.slow_after,
                    move |v, _, cx| {
                        w3.update(cx, |this, cx| this.set_slow(v, cx)).ok();
                    },
                    t,
                ))
        });
        let reload = icon_button("monitor-reload", Icon::Refresh, t)
            .tooltip(|_, cx| Tooltip::view("Refresh now", cx))
            .on_click(cx.listener(|this, _, _, cx| {
                this.aside.retry();
                this.load(cx)
            }));
        div()
            .flex_none()
            .px(px(10.))
            .py(px(8.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(10.))
            .border_b_1()
            .border_color(t.border)
            .child(tabs)
            .children(slow)
            .child(div().flex_1())
            .child(
                div()
                    .text_size(t.small_size)
                    .text_color(t.text_faint)
                    .child("Refresh"),
            )
            .child(refresh)
            .child(reload)
    }

    /// The bar asking to confirm a stop, or the note on the last one.
    fn notice(&self, t: &Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if let Some(p) = &self.pending {
            let env = Environment::of(self.state.read(cx), &self.connection);
            let place = env
                .as_ref()
                .map(|e| {
                    if e.is_sensitive() {
                        format!("{} ({})", e.name, e.tag.label().to_lowercase())
                    } else {
                        e.name.clone()
                    }
                })
                .unwrap_or_else(|| self.connection.clone());
            let sensitive = env.as_ref().is_some_and(Environment::is_sensitive);
            let (question, action) = match p.stop {
                Stop::Statement => (
                    format!(
                        "Cancel the statement {} is running on {place}?",
                        p.id.preview(40)
                    ),
                    "Cancel statement",
                ),
                Stop::Session => (
                    format!(
                        "End session {} on {place}? Its open transaction rolls back.",
                        p.id.preview(40)
                    ),
                    "End session",
                ),
            };
            let question = if p.who.is_empty() {
                question
            } else {
                format!("{question} {}", p.who)
            };
            return Some(
                div()
                    .flex_none()
                    .px(px(10.))
                    .py(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .bg(t.surface_alt)
                    .border_b_1()
                    .border_color(if sensitive { t.danger } else { t.border })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(t.small_size)
                            .text_color(t.text)
                            .child(question),
                    )
                    .child(
                        button("monitor-keep", "Keep", ButtonStyle::Ghost, t)
                            .h(t.s(22.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pending = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        button("monitor-stop", action, ButtonStyle::Danger, t)
                            .h(t.s(22.))
                            .on_click(cx.listener(|this, _, _, cx| this.confirm(cx))),
                    ),
            );
        }
        self.note.clone().map(|n| {
            div()
                .flex_none()
                .px(px(10.))
                .py(px(5.))
                .border_b_1()
                .border_color(t.border)
                .text_size(t.small_size)
                .text_color(t.text_muted)
                .child(n)
        })
    }

    fn table(
        &self,
        table: Rc<Table>,
        can: (bool, bool),
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if table.rows.is_empty() {
            let (title, detail) = match self.view {
                View::Sessions => ("No other sessions", "Only this connection is open."),
                View::Locks => (
                    "Nothing is waiting on a lock",
                    "Blocked sessions show here.",
                ),
                View::Slow => (
                    "Nothing running long",
                    "Statements running past the threshold show here.",
                ),
            };
            return empty_state(title, Some(detail.into()), t).into_any_element();
        }
        let char_w = f32::from(t.small_size) * 0.62;
        let width = move |chars: usize| px((chars.max(4) as f32 * char_w + 16.).min(420.));
        let (can_cancel, can_end) = can;
        let header = {
            let mut h = div()
                .flex_none()
                .h(t.s(26.))
                .flex()
                .items_center()
                .bg(t.grid_header)
                .border_b_1()
                .border_color(t.border)
                .text_size(t.small_size)
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.text_muted);
            for (i, c) in table.columns.iter().enumerate() {
                let last = i + 1 == table.columns.len();
                h = h.child(
                    div()
                        .px(px(8.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .when(last, |el| el.flex_1().min_w(px(120.)))
                        .when(!last, |el| {
                            el.w(width(table.widths.get(i).copied().unwrap_or(8)))
                                .flex_none()
                        })
                        .child(c.clone()),
                );
            }
            h
        };
        let weak: WeakEntity<Self> = cx.entity().downgrade();
        let t2 = t.clone();
        let rows = table.clone();
        let list = uniform_list("monitor-rows", table.rows.len(), move |range, _, _| {
            let t = &t2;
            range
                .map(|ix| {
                    let mut row = div()
                        .id(("monitor-row", ix))
                        .group("monitor-row")
                        .relative()
                        .overflow_hidden()
                        .w_full()
                        .h(t.s(26.))
                        .flex()
                        .items_center()
                        .border_b_1()
                        .border_color(t.grid_line)
                        .text_size(t.small_size)
                        .text_color(t.text)
                        .hover(|s| s.bg(t.hover));
                    let cells = &rows.rows[ix];
                    for (i, c) in cells.iter().enumerate() {
                        let last = i + 1 == cells.len();
                        row = row.child(
                            div()
                                .px(px(8.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .when(i == 0, |el| el.font_family(t.mono_font.clone()))
                                .when(last, |el| {
                                    el.flex_1().min_w(px(120.)).text_color(t.text_muted)
                                })
                                .when(!last, |el| {
                                    el.w(width(rows.widths.get(i).copied().unwrap_or(8)))
                                        .flex_none()
                                })
                                .child(c.clone()),
                        );
                    }
                    // Over the row's right end on hover, so the buttons stay in reach
                    // however wide the columns are.
                    let mut actions = div()
                        .absolute()
                        .top_0()
                        .right_0()
                        .h_full()
                        .pl(px(10.))
                        .pr(px(6.))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .bg(t.surface)
                        .invisible()
                        .group_hover("monitor-row", |s| s.visible());
                    if can_cancel {
                        let w = weak.clone();
                        actions = actions.child(
                            button(("monitor-cancel", ix), "Cancel", ButtonStyle::Secondary, t)
                                .h(t.s(20.))
                                .px(px(7.))
                                .text_size(t.small_size)
                                .on_click(move |_, _, cx| {
                                    w.update(cx, |this, cx| this.ask(ix, Stop::Statement, cx))
                                        .ok();
                                }),
                        );
                    }
                    if can_end {
                        let w = weak.clone();
                        actions = actions.child(
                            button(("monitor-end", ix), "End", ButtonStyle::Danger, t)
                                .bg(t.input)
                                .h(t.s(20.))
                                .px(px(7.))
                                .text_size(t.small_size)
                                .on_click(move |_, _, cx| {
                                    w.update(cx, |this, cx| this.ask(ix, Stop::Session, cx))
                                        .ok();
                                }),
                        );
                    }
                    if can_cancel || can_end {
                        row = row.child(actions);
                    }
                    row
                })
                .collect()
        })
        .flex_1();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(list)
            .into_any_element()
    }

    /// The status line: rows, how long the refresh took, the row limit when reached.
    fn status(&self, read_only: bool, t: &Theme) -> gpui::Div {
        let mut parts: Vec<String> = Vec::new();
        if let Some(table) = &self.table {
            let n = table.rows.len();
            parts.push(format!("{n} {}", if n == 1 { "row" } else { "rows" }));
            if n >= ROW_LIMIT as usize {
                parts.push(format!("first {ROW_LIMIT}"));
            }
        }
        if let Some(took) = self.took {
            parts.push(format!("{} ms", took.as_millis()));
        }
        if self.in_flight.is_some() {
            parts.push("refreshing…".into());
        }
        if read_only {
            parts.push("read-only: stopping is off".into());
        }
        div()
            .flex_none()
            .h(t.s(24.))
            .px(px(10.))
            .flex()
            .items_center()
            .border_t_1()
            .border_color(t.border)
            .text_size(t.small_size)
            .text_color(t.text_faint)
            .child(parts.join(" · "))
    }
}

impl HasAside for MonitorPanel {
    fn aside(&mut self) -> &mut Aside {
        &mut self.aside
    }
}

impl Focusable for MonitorPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for MonitorPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let base = div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(t.surface);
        let Some((kind, _, read_only)) = self.session(cx) else {
            let known = self
                .state
                .read(cx)
                .saved_or_unsaved(&self.connection)
                .is_some();
            let connection = self.connection.clone();
            return base
                .child(
                    empty_state(
                        "Not connected",
                        Some("The monitor refreshes once the connection is open.".into()),
                        &t,
                    )
                    .when(known, |el| {
                        el.child(
                            div().pt(px(8.)).child(
                                button("monitor-connect", "Connect", ButtonStyle::Secondary, &t)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let id = connection.clone();
                                        this.state.update(cx, |s, cx| s.connect(&id, cx));
                                    })),
                            ),
                        )
                    }),
                )
                .into_any_element();
        };
        if !monitor::supports(kind) {
            return base
                .child(empty_state(
                    "Nothing to monitor",
                    Some(
                        format!(
                            "{} has no server sessions. The monitor works with PostgreSQL, \
                             MySQL, MariaDB and MongoDB.",
                            kind.label()
                        )
                        .into(),
                    ),
                    &t,
                ))
                .into_any_element();
        }
        let can = (
            !read_only && monitor::can_stop(kind, Stop::Statement),
            !read_only && monitor::can_stop(kind, Stop::Session),
        );
        let body = match (&self.table, &self.error) {
            (_, Some(e)) => div()
                .flex_1()
                .p(px(14.))
                .flex()
                .gap(px(8.))
                .child(dot(t.danger, 7.))
                .child(
                    div()
                        .flex_1()
                        .text_size(t.small_size)
                        .text_color(t.danger)
                        .child(e.clone()),
                )
                .into_any_element(),
            (Some(table), None) => self.table(table.clone(), can, &t, cx),
            (None, None) => empty_state("Loading…", None, &t).into_any_element(),
        };
        base.child(self.toolbar(&t, cx))
            .children(self.notice(&t, cx))
            .child(body)
            .child(self.status(read_only, &t))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_keep_ids_and_size_columns() {
        let rows: Vec<Box<[Value]>> = vec![
            vec![Value::Int(812), Value::text("SELECT\n  pg_sleep(30)")].into(),
            vec![Value::Int(9), Value::Null].into(),
        ];
        let t = Table::new(vec!["pid".into(), "query".into()], rows);
        assert_eq!(t.ids, [Value::Int(812), Value::Int(9)]);
        assert_eq!(t.rows[0][1], "SELECT pg_sleep(30)");
        assert_eq!(t.rows[1][1], "");
        assert_eq!(t.widths, [3, "SELECT pg_sleep(30)".len()]);
        let long = Table::new(
            vec!["q".into()],
            vec![vec![Value::text("x".repeat(500))].into()],
        );
        assert_eq!(long.widths, [WIDEST]);
        let t = Table::new(
            vec![
                "blocking_pid".into(),
                "user".into(),
                "query".into(),
                "blocking_query".into(),
            ],
            vec![
                vec![
                    Value::Int(7),
                    Value::text("app"),
                    Value::text("SELECT 1"),
                    Value::text("LOCK TABLE t"),
                ]
                .into(),
            ],
        );
        assert_eq!(t.describe(0, View::Locks), "app, “LOCK TABLE t”");
        assert_eq!(t.describe(0, View::Sessions), "app, “SELECT 1”");
        assert_eq!(t.describe(5, View::Sessions), "");
    }
}
