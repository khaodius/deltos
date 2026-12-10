//! The watch panel: one read statement run again on an interval, its first value shown
//! large with a sparkline of the recent ones. For a queue's depth, an error count or a
//! replication lag, kept in view while working elsewhere or in a window of its own.
//!
//! Only reads are watched: a statement [`classify`] does not know to be a read is not
//! run, and the watch runs on a connection of its own that the server keeps read-only
//! (see [`crate::ui::aside`]), so neither the person's query tabs nor their transactions
//! are touched. Each run reads the first batch of the result and drops the rest, and a
//! run still going when the next is due makes that one wait (up to [`RUN_LIMIT`]), so a
//! slow server is never sent a pile of statements. Samples live in memory, at most
//! [`SAMPLES`] of them.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use deltos_data::{ExecuteOptions, Value};
use deltos_drivers::classify::{self, Risk};
use deltos_settings::{WATCH_INTERVALS, watch_interval};
use futures::StreamExt;
use gpui::{
    App, Bounds, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla, IntoElement,
    PathBuilder, Pixels, Render, SharedString, Subscription, Window, canvas, div, point,
    prelude::*, px,
};

use crate::net::Net;
use crate::state::{AppState, StateEvent};
use crate::theme::{Theme, theme};
use crate::ui::aside::{Aside, HasAside, Ready};
use crate::ui::icons::{Icon, icon};
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{MenuItem, Tooltip, caption, dot, field, icon_button, menu, thousands};

/// How many samples the sparkline keeps.
pub const SAMPLES: usize = 240;
/// How long one run may take before it is given up and the next one goes.
pub const RUN_LIMIT: Duration = Duration::from_secs(30);

/// One run's outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// The first value of the first row, as text.
    pub text: SharedString,
    /// That value as a number, when it is one.
    pub number: Option<f64>,
}

/// A value as a number for the sparkline: numbers, numeric text (decimals arrive as
/// text) and booleans.
pub fn as_number(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Int(i) => *i as f64,
        Value::Float(f) => *f,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Text(t) => t.trim().parse().ok()?,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

/// `1234567` as `1,234,567`, a whole float without its `.0`, anything else as it is.
fn show(v: &Value) -> SharedString {
    match v {
        Value::Int(i) if *i >= 0 => thousands(i.unsigned_abs()).into(),
        Value::Int(i) => format!("-{}", thousands(i.unsigned_abs())).into(),
        Value::Float(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 => {
            show(&Value::Int(*f as i64))
        }
        Value::Null => "NULL".into(),
        other => other.preview(80).into(),
    }
}

/// Why `statement` cannot be watched on a server of `kind`, or `None` when it can.
pub fn refusal(statement: &str, kind: deltos_data::DriverKind) -> Option<&'static str> {
    if statement.trim().is_empty() {
        return Some("Type a statement that returns a number, such as a count.");
    }
    (classify::assess(statement, kind).risk != Risk::Read)
        .then_some("A watch runs only reads; this statement may change data.")
}

/// The y of each sample in `0.0..=1.0`, low values at the bottom. A flat series sits in
/// the middle. Gaps (values that were not numbers) are `None`.
pub fn normalize(values: &[Option<f64>]) -> Vec<Option<f32>> {
    let (lo, hi) = values
        .iter()
        .flatten()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(*v), hi.max(*v))
        });
    values
        .iter()
        .map(|v| {
            v.map(|v| {
                let y = ((v - lo) / (hi - lo)) as f32;
                if hi > lo && y.is_finite() { y } else { 0.5 }
            })
        })
        .collect()
}

/// "5 s", "1 min".
pub fn interval_label(secs: u32) -> String {
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

pub struct WatchPanel {
    state: Entity<AppState>,
    connection: Option<String>,
    statement: Entity<TextInput>,
    /// The statement that runs: what was in the field when Enter was last pressed.
    running_statement: String,
    interval: u32,
    paused: bool,
    /// The generation of the run in flight.
    in_flight: Option<u64>,
    aside: Aside,
    samples: VecDeque<Sample>,
    /// The first column's name, for the caption.
    column: Option<SharedString>,
    last_took: Option<Duration>,
    error: Option<SharedString>,
    picker_open: bool,
    /// Changes when the interval or statement does, so an old timer loop stops.
    generation: u64,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl WatchPanel {
    pub fn new(
        state: Entity<AppState>,
        connection: Option<String>,
        statement: String,
        interval: u32,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            let mut i = TextInput::new("SELECT count(*) FROM jobs WHERE state = 'queued'", cx);
            i.set_text(statement.clone(), cx);
            i
        });
        let subs = vec![
            cx.subscribe(&input, |this, _, e, cx| {
                if let InputEvent::Submit = e {
                    this.apply_statement(cx);
                }
            }),
            cx.subscribe(&state, |this, _, e, cx| {
                // A connection that opens starts the watch at once.
                if matches!(e, StateEvent::Sessions) {
                    let gone = this
                        .connection
                        .as_ref()
                        .is_none_or(|id| this.state.read(cx).session(id).is_none());
                    if gone {
                        this.aside.release(cx);
                    } else if this.samples.is_empty() && this.in_flight.is_none() {
                        this.run(cx);
                    }
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            state,
            connection,
            statement: input,
            running_statement: statement,
            interval: watch_interval(interval),
            paused: false,
            in_flight: None,
            aside: Aside::default(),
            samples: VecDeque::new(),
            column: None,
            last_took: None,
            error: None,
            picker_open: false,
            generation: 0,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        this.restart(cx);
        this
    }

    pub fn title(&self) -> SharedString {
        let first = self
            .running_statement
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty());
        match first {
            Some(line) => {
                let mut t: String = line.chars().take(28).collect();
                if line.chars().count() > 28 {
                    t.push('…');
                }
                format!("Watch: {t}").into()
            }
            None => "Watch".into(),
        }
    }

    pub fn connection_id(&self) -> Option<&str> {
        self.connection.as_deref()
    }

    /// What the layout keeps of the panel: its connection, statement and interval.
    pub fn config(&self) -> (Option<String>, &str, u32) {
        (
            self.connection.clone(),
            self.running_statement.as_str(),
            self.interval,
        )
    }

    pub fn focus_statement(&self, window: &mut Window, cx: &App) {
        window.focus(&self.statement.focus_handle(cx));
    }

    fn apply_statement(&mut self, cx: &mut Context<Self>) {
        let text = self.statement.read(cx).text().trim().to_owned();
        if text != self.running_statement {
            self.running_statement = text;
            self.samples.clear();
            self.column = None;
        }
        self.paused = false;
        self.restart(cx);
        // The tab title follows the statement.
        cx.refresh_windows();
    }

    fn set_connection(&mut self, id: String, cx: &mut Context<Self>) {
        if self.connection.as_deref() != Some(id.as_str()) {
            self.connection = Some(id);
            self.samples.clear();
            self.column = None;
        }
        self.picker_open = false;
        self.restart(cx);
        cx.refresh_windows();
    }

    fn set_interval(&mut self, secs: u32, cx: &mut Context<Self>) {
        self.interval = watch_interval(secs);
        self.restart(cx);
    }

    fn opened(&mut self, cx: &mut Context<Self>) {
        self.run(cx);
        cx.notify();
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        self.paused = !self.paused;
        if !self.paused {
            self.restart(cx);
        }
        cx.notify();
    }

    /// Runs now, then every interval, until the interval, statement or connection
    /// changes again or the panel closes.
    fn restart(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        // A run of the old statement still going no longer holds the new one back; its
        // result is dropped when it comes.
        self.in_flight = None;
        self.aside.retry();
        self.run(cx);
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(interval) = this.read_with(cx, |this, _| this.interval) else {
                    break;
                };
                cx.background_executor()
                    .timer(Duration::from_secs(u64::from(interval)))
                    .await;
                let go_on = this
                    .update(cx, |this, cx| {
                        if this.generation != generation {
                            return false;
                        }
                        this.run(cx);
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

    /// One run, unless paused, one is in flight or there is nothing to run.
    fn run(&mut self, cx: &mut Context<Self>) {
        if self.paused || self.in_flight.is_some() {
            return;
        }
        let Some(id) = self.connection.clone() else {
            self.error = None;
            return;
        };
        let Some(kind) = self.state.read(cx).session(&id).map(|s| s.kind) else {
            self.aside.release(cx);
            return;
        };
        let statement = self.running_statement.clone();
        if let Some(why) = refusal(&statement, kind) {
            self.error = (!statement.is_empty()).then(|| why.into());
            cx.notify();
            return;
        }
        let conn = match self.aside.get(&self.state, &id, Self::opened, cx) {
            Ready::Conn(c) => c,
            Ready::Opening | Ready::NoSession => return,
            Ready::Failed(e) => {
                self.error = Some(format!("Could not open the watch's connection: {e}").into());
                cx.notify();
                return;
            }
        };
        // MongoDB has no read-only session, and the demo shares the session's
        // connection: the client-side guard refuses writes there too.
        let conn = crate::safety::guard(conn, true);
        let cancel = conn.cancel_handle();
        let started = Instant::now();
        let generation = self.generation;
        self.in_flight = Some(generation);
        let job = cx.global::<Net>().run(async move {
            let run = tokio::time::timeout(RUN_LIMIT, async move {
                let options = ExecuteOptions {
                    batch_size: 1,
                    namespace: None,
                };
                let mut stream = conn
                    .execute(&statement, &options)
                    .await
                    .map_err(|e| e.to_string())?;
                let column = stream.columns.first().map(|c| c.name.clone());
                // Only the first row matters; the rest of the result is dropped unread.
                let first = match stream.batches.next().await {
                    Some(Ok(batch)) => batch.rows.into_iter().next(),
                    Some(Err(e)) => return Err(e.to_string()),
                    None => None,
                };
                let value = first.and_then(|r| r.first().cloned());
                Ok((column, value))
            })
            .await;
            match run {
                Ok(result) => result,
                Err(_) => {
                    // Stop it on the server too, so the next run does not queue behind it.
                    if let Some(c) = cancel {
                        let _ = c.cancel().await;
                    }
                    Err(format!(
                        "No answer within {} s; trying again.",
                        RUN_LIMIT.as_secs()
                    ))
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            this.update(cx, |this, cx| {
                if this.in_flight == Some(generation) {
                    this.in_flight = None;
                }
                if this.generation != generation {
                    // The statement or connection changed while it ran: its result is
                    // stale.
                    return;
                }
                this.last_took = Some(started.elapsed());
                match result {
                    None => this.error = Some("The run stopped unexpectedly.".into()),
                    Some(Err(e)) => this.error = Some(e.into()),
                    Some(Ok((column, value))) => {
                        this.error = None;
                        this.column = column.map(Into::into);
                        let sample = match value {
                            Some(v) => Sample {
                                number: as_number(&v),
                                text: show(&v),
                            },
                            None => Sample {
                                text: "No rows".into(),
                                number: None,
                            },
                        };
                        if this.samples.len() == SAMPLES {
                            this.samples.pop_front();
                        }
                        this.samples.push_back(sample);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn connection_name(&self, cx: &App) -> Option<String> {
        let id = self.connection.as_ref()?;
        let s = self.state.read(cx);
        s.session(id)
            .map(|x| x.name.clone())
            .or_else(|| s.saved_or_unsaved(id).map(|c| c.name.clone()))
    }

    fn picker(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = self.state.read(cx);
        let open = self
            .connection
            .as_ref()
            .is_some_and(|id| s.session(id).is_some());
        let color = self
            .connection
            .as_ref()
            .and_then(|id| s.session(id).and_then(|x| x.tag.color()))
            .map_or(t.accent, crate::theme::color);
        let name = self.connection_name(cx);
        let mut el = div()
            .id("watch-connection")
            .relative()
            .flex_none()
            .h(t.s(24.))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded(t.radius_small)
            .border_1()
            .border_color(t.border)
            .bg(t.input)
            .cursor_pointer()
            .hover(|s| s.bg(t.hover))
            .text_size(t.small_size)
            .child(dot(if open { color } else { t.text_faint }, 7.))
            .child(
                div()
                    .text_color(if name.is_some() { t.text } else { t.text_faint })
                    .child(name.unwrap_or_else(|| "No connection".into())),
            )
            .child(
                icon(Icon::ChevronDown)
                    .size(px(11.))
                    .text_color(t.text_faint),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.picker_open = !this.picker_open;
                cx.notify();
            }));
        if self.picker_open {
            let weak = cx.entity().downgrade();
            let s = self.state.read(cx);
            let mut items: Vec<MenuItem> = Vec::new();
            let mut seen: Vec<String> = Vec::new();
            for session in &s.sessions {
                seen.push(session.id.clone());
                let (w, id) = (weak.clone(), session.id.clone());
                items.push(
                    MenuItem::new(session.name.clone(), move |_, cx| {
                        w.update(cx, |this, cx| this.set_connection(id.clone(), cx))
                            .ok();
                    })
                    .detail("open")
                    .checked(self.connection.as_deref() == Some(session.id.as_str())),
                );
            }
            for saved in s
                .settings
                .connections
                .iter()
                .filter(|c| !seen.contains(&c.id))
            {
                let (w, id) = (weak.clone(), saved.id.clone());
                items.push(
                    MenuItem::new(saved.name.clone(), move |_, cx| {
                        w.update(cx, |this, cx| {
                            this.set_connection(id.clone(), cx);
                            this.state.update(cx, |s, cx| s.connect(&id, cx));
                        })
                        .ok();
                    })
                    .checked(self.connection.as_deref() == Some(saved.id.as_str())),
                );
            }
            if items.is_empty() {
                items.push(MenuItem::new("No connections", |_, _| {}).enabled(false));
            }
            el = el.child(div().absolute().top_full().left_0().child(menu(
                "watch-connection-menu",
                items,
                200.,
                move |_, cx| {
                    weak.update(cx, |this, cx| {
                        this.picker_open = false;
                        cx.notify();
                    })
                    .ok();
                },
                t,
            )));
        }
        el.into_any_element()
    }

    fn intervals(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let mut row = div()
            .flex()
            .flex_none()
            .p(px(2.))
            .gap(px(2.))
            .rounded(t.radius_small)
            .bg(t.base)
            .border_1()
            .border_color(t.border);
        for secs in WATCH_INTERVALS {
            let selected = secs == self.interval;
            row = row.child(
                div()
                    .id(("watch-interval", secs as usize))
                    .h(t.s(20.))
                    .px(px(7.))
                    .flex()
                    .items_center()
                    .rounded(t.radius_small)
                    .text_size(t.small_size)
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .when(selected, |el| {
                        el.bg(t.surface).text_color(t.text).shadow_sm()
                    })
                    .when(!selected, |el| {
                        el.text_color(t.text_muted).hover(|s| s.text_color(t.text))
                    })
                    .child(interval_label(secs))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_interval(secs, cx))),
            );
        }
        row
    }

    /// The line under the value: the column, how long the last run took, the range.
    fn detail(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(c) = &self.column {
            parts.push(c.to_string());
        }
        parts.push(format!("every {}", interval_label(self.interval)));
        if let Some(took) = self.last_took {
            parts.push(format!("{} ms", took.as_millis()));
        }
        let numbers: Vec<f64> = self.samples.iter().filter_map(|s| s.number).collect();
        if numbers.len() > 1 {
            let lo = numbers.iter().copied().fold(f64::INFINITY, f64::min);
            let hi = numbers.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            parts.push(format!(
                "low {} · high {}",
                show(&Value::Float(lo)),
                show(&Value::Float(hi))
            ));
        }
        if self.paused {
            parts.push("paused".into());
        }
        parts.join(" · ")
    }
}

impl HasAside for WatchPanel {
    fn aside(&mut self) -> &mut Aside {
        &mut self.aside
    }
}

impl Focusable for WatchPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The sparkline: a line through the samples, with a dot on the newest.
fn sparkline(values: Vec<Option<f32>>, color: Hsla, grid: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, window, _| {
            let pad = px(4.);
            let w = bounds.size.width - pad * 2.;
            let h = bounds.size.height - pad * 2.;
            if w <= px(4.) || h <= px(4.) {
                return;
            }
            // A base line, so an empty or flat chart still reads as a chart.
            let mut base = PathBuilder::stroke(px(1.));
            let y0 = bounds.origin.y + bounds.size.height - pad;
            base.move_to(point(bounds.origin.x + pad, y0));
            base.line_to(point(bounds.origin.x + pad + w, y0));
            if let Ok(p) = base.build() {
                window.paint_path(p, grid);
            }
            let n = values.len();
            if n == 0 {
                return;
            }
            let step = if n > 1 { w / (n - 1) as f32 } else { px(0.) };
            let at = |i: usize, v: f32| {
                point(
                    bounds.origin.x + pad + step * i as f32,
                    bounds.origin.y + pad + h * (1.0 - v),
                )
            };
            let mut line = PathBuilder::stroke(px(1.5));
            let mut drawing = false;
            let mut any = false;
            for (i, v) in values.iter().enumerate() {
                match v {
                    Some(v) => {
                        if drawing {
                            line.line_to(at(i, *v));
                            any = true;
                        } else {
                            line.move_to(at(i, *v));
                            drawing = true;
                        }
                    }
                    None => drawing = false,
                }
            }
            if any && let Ok(p) = line.build() {
                window.paint_path(p, color);
            }
            if let Some(Some(v)) = values.last() {
                let c = at(n - 1, *v);
                let r = px(2.5);
                window.paint_quad(
                    gpui::fill(
                        Bounds::new(point(c.x - r, c.y - r), gpui::size(r * 2., r * 2.)),
                        color,
                    )
                    .corner_radii(r),
                );
            }
        },
    )
    .size_full()
}

impl Render for WatchPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let connected = self
            .connection
            .as_ref()
            .is_some_and(|id| self.state.read(cx).session(id).is_some());
        let pause = icon_button(
            "watch-pause",
            if self.paused { Icon::Play } else { Icon::Stop },
            &t,
        )
        .tooltip({
            let paused = self.paused;
            move |_, cx| Tooltip::view(if paused { "Resume" } else { "Pause" }, cx)
        })
        .on_click(cx.listener(|this, _, _, cx| this.toggle_pause(cx)));
        let toolbar = div()
            .flex_none()
            .px(px(10.))
            .py(px(8.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .border_b_1()
            .border_color(t.border)
            .child(self.picker(&t, cx))
            // Narrow, the intervals wrap under the statement rather than squeeze it.
            .child(
                field(&self.statement, &t, window, cx)
                    .flex_1()
                    .min_w(px(220.)),
            )
            .child(self.intervals(&t, cx))
            .child(pause);
        let latest = self.samples.back().cloned();
        let values: Vec<Option<f64>> = self.samples.iter().map(|s| s.number).collect();
        let has_numbers = values.iter().any(Option::is_some);
        let headline = match (&latest, connected, self.connection.is_some()) {
            (Some(s), _, _) => s.text.clone(),
            (None, _, false) => "Pick a connection".into(),
            (None, false, true) => "Not connected".into(),
            (None, true, true) if self.running_statement.is_empty() => {
                "Type a statement and press Enter".into()
            }
            (None, true, true) => "…".into(),
        };
        let big = latest.is_some();
        // The last value stays, dimmed, while the watch cannot refresh it.
        let stale = self.error.is_some() || !connected || self.paused;
        let body = div()
            .flex_1()
            .min_h_0()
            .p(px(14.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(caption(
                self.column.clone().unwrap_or_else(|| "Value".into()),
                &t,
            ))
            .child(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .when(big, |el| {
                        el.font_family(t.mono_font.clone())
                            .text_size(t.s(30.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if stale { t.text_muted } else { t.text })
                    })
                    .when(!big, |el| el.text_size(t.ui_size).text_color(t.text_muted))
                    .child(headline),
            )
            .child(
                div()
                    .text_size(t.small_size)
                    .text_color(t.text_faint)
                    .child(self.detail()),
            )
            .children(
                self.error
                    .clone()
                    .map(|e| div().text_size(t.small_size).text_color(t.danger).child(e)),
            )
            .child(div().flex_1().min_h(px(40.)).when(has_numbers, |el| {
                el.child(sparkline(normalize(&values), t.accent, t.grid_line))
            }));
        div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(t.surface)
            .child(toolbar)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deltos_data::DriverKind;

    #[test]
    fn reads_numbers_from_any_numeric_value() {
        assert_eq!(as_number(&Value::Int(-3)), Some(-3.0));
        assert_eq!(as_number(&Value::Float(2.5)), Some(2.5));
        assert_eq!(as_number(&Value::text(" 12.50 ")), Some(12.5));
        assert_eq!(as_number(&Value::Bool(true)), Some(1.0));
        assert_eq!(as_number(&Value::text("queued")), None);
        assert_eq!(as_number(&Value::Float(f64::NAN)), None);
        assert_eq!(as_number(&Value::Null), None);
    }

    #[test]
    fn shows_values_for_reading() {
        assert_eq!(show(&Value::Int(1_234_567)), "1,234,567");
        assert_eq!(show(&Value::Int(-1_000)), "-1,000");
        assert_eq!(show(&Value::Float(42.0)), "42");
        assert_eq!(show(&Value::Null), "NULL");
    }

    #[test]
    fn watches_only_reads() {
        let pg = DriverKind::Postgres;
        assert_eq!(refusal("SELECT count(*) FROM jobs", pg), None);
        assert!(refusal("DELETE FROM jobs", pg).is_some());
        assert!(refusal("SELECT 1; DELETE FROM jobs", pg).is_some());
        assert!(refusal("   ", pg).is_some());
    }

    #[test]
    fn normalizes_between_low_and_high() {
        let n = normalize(&[Some(10.0), None, Some(20.0), Some(15.0)]);
        assert_eq!(n, [Some(0.0), None, Some(1.0), Some(0.5)]);
        // A flat line sits in the middle.
        assert_eq!(normalize(&[Some(3.0), Some(3.0)]), [Some(0.5), Some(0.5)]);
        assert!(normalize(&[]).is_empty());
    }

    #[test]
    fn labels_intervals() {
        assert_eq!(interval_label(5), "5 s");
        assert_eq!(interval_label(60), "1 min");
        assert_eq!(interval_label(300), "5 min");
    }
}
