//! A panel a plugin draws. The plugin runs on a thread of its own and answers with a
//! small view tree (`deltos_plugins::view`), which this panel draws in the app's own
//! style; clicks and Enter in a field go back to it as events. Like any panel it docks,
//! tabs and pops out into its own window.

use std::collections::HashMap;
use std::sync::Arc;

use deltos_plugins::host::PluginHost;
use deltos_plugins::view::{TextStyle, View};
use deltos_plugins::worker::Worker;
use deltos_plugins::{Manifest, PluginKind};
use gpui::{
    AnyElement, Context, Entity, FontWeight, IntoElement, Render, SharedString, Subscription,
    Window, div, prelude::*, px,
};
use serde_json::{Value as Json, json};

use crate::net::Net;
use crate::plugins::{self, QueryTarget};
use crate::state::{AppState, StateEvent};
use crate::theme::{Theme, theme};
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{ButtonStyle, button, empty_state, field};

/// The largest answer a panel plugin may give: far more than any view it can draw.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

pub struct PluginPanel {
    state: Entity<AppState>,
    id: String,
    title: SharedString,
    worker: Option<Worker>,
    target: QueryTarget,
    /// The connection the plugin last saw, to draw again when it changes.
    seen: Option<String>,
    view: Option<View>,
    error: Option<SharedString>,
    status: Option<&'static str>,
    inputs: HashMap<String, (Entity<TextInput>, Subscription)>,
    /// Bumped when the plugin stops, so answers from a stopped run are dropped.
    run: u64,
    /// Whether a run was started while the plugin was on, whether or not it came up.
    active: bool,
    _subs: Vec<Subscription>,
}

impl PluginPanel {
    pub fn new(state: Entity<AppState>, id: String, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.subscribe(&state, |this, _, e, cx| match e {
            StateEvent::Sessions | StateEvent::ActiveSession => this.follow_connection(cx),
            StateEvent::Settings => this.follow_switch(cx),
            _ => {}
        })];
        let mut this = Self {
            state,
            title: id.clone().into(),
            id,
            worker: None,
            target: QueryTarget::default(),
            seen: None,
            view: None,
            error: None,
            status: None,
            inputs: HashMap::new(),
            run: 0,
            active: false,
            _subs: subs,
        };
        this.start(cx);
        this
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let Some(installed) = plugins::find(&self.id, cx).cloned() else {
            self.error = Some(format!("The plugin {} is not installed.", self.id).into());
            return;
        };
        self.title = installed.manifest.name.clone().into();
        if installed.manifest.kind != PluginKind::Panel {
            self.error = Some(format!("{} is not a panel.", installed.manifest.name).into());
            return;
        }
        if !plugins::is_on(&self.state.read(cx).settings.plugins, &installed) {
            self.error = Some(
                format!(
                    "{} is off, or changed since it was turned on. Turn it on in Settings, Plugins.",
                    self.title
                )
                .into(),
            );
            return;
        }
        self.active = true;
        // Each run gets its own target, so one that was stopped can never reach a
        // connection again, whatever it still holds.
        self.target = QueryTarget::default();
        self.update_target(cx);
        let host = PluginHost::new(
            installed.manifest.permissions.clone(),
            Some(plugins::query_fn(
                self.target.clone(),
                cx.global::<Net>().handle(),
            )),
        );
        let manifest: Arc<Manifest> = installed.manifest.clone();
        self.status = Some("Starting…");
        // Reading and compiling the module takes a moment: off the UI thread.
        let job = cx.background_executor().spawn(async move {
            let wasm = installed.module()?;
            Worker::start(wasm, &manifest.id, Box::new(host), MAX_ANSWER).await
        });
        let run = self.run;
        cx.spawn(async move |this, cx| {
            let result = job.await;
            this.update(cx, |this, cx| {
                if this.run != run {
                    if let Ok(w) = result {
                        w.stop();
                    }
                    return;
                }
                this.status = None;
                match result {
                    Ok(worker) => {
                        this.worker = Some(worker);
                        this.send(json!({"method": "render"}), cx);
                    }
                    Err(e) => this.error = Some(e.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Stops the plugin when it is turned off, and starts it when turned back on. A run
    /// that failed to start is not retried on every settings change, only after the
    /// switch goes off and on.
    fn follow_switch(&mut self, cx: &mut Context<Self>) {
        let on = plugins::find(&self.id, cx)
            .is_some_and(|p| plugins::is_on(&self.state.read(cx).settings.plugins, p));
        if on && !self.active {
            self.error = None;
            self.view = None;
            self.start(cx);
            cx.notify();
        } else if !on && self.active {
            self.stop();
            self.start(cx);
            cx.notify();
        }
    }

    fn stop(&mut self) {
        self.run += 1;
        self.active = false;
        if let Some(w) = self.worker.take() {
            w.stop();
        }
        self.target.lock().revoke();
        self.seen = None;
        self.view = None;
        self.inputs.clear();
        self.status = None;
    }

    /// Points queries at the active connection. Says whether it changed.
    fn update_target(&mut self, cx: &mut Context<Self>) -> bool {
        let s = self.state.read(cx);
        let active = s.active_session();
        let id = active.map(|s| s.id.clone());
        self.target
            .lock()
            .point(active.map(plugins::TargetSession::new));
        let changed = id != self.seen;
        self.seen = id;
        changed
    }

    fn follow_connection(&mut self, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        if self.update_target(cx) && self.worker.is_some() {
            self.send(json!({"method": "render"}), cx);
        }
    }

    fn context(&self, cx: &Context<Self>) -> Json {
        let s = self.state.read(cx);
        match s.active_session() {
            Some(a) => json!({"connection": {"name": a.name, "kind": a.kind.label()}}),
            None => json!({"connection": null}),
        }
    }

    /// Sends `request` with the context and the fields' text, and draws the answer.
    fn send(&mut self, mut request: Json, cx: &mut Context<Self>) {
        let Some(worker) = self.worker.clone() else {
            return;
        };
        let inputs: serde_json::Map<String, Json> = self
            .inputs
            .iter()
            .map(|(id, (input, _))| (id.clone(), json!(input.read(cx).text())))
            .collect();
        if let Some(o) = request.as_object_mut() {
            o.insert("context".into(), self.context(cx));
            o.insert("inputs".into(), Json::Object(inputs));
        }
        self.status = Some("Working…");
        cx.notify();
        let run = self.run;
        cx.spawn(async move |this, cx| {
            let answer = worker.request(request).await;
            // Checking and cutting a big answer stays off the UI thread too.
            let parsed = cx
                .background_executor()
                .spawn(async move { answer.map_err(|e| e.to_string()).and_then(View::parse) })
                .await;
            this.update(cx, |this, cx| {
                if this.run != run {
                    return;
                }
                this.status = None;
                match parsed {
                    Ok(view) => {
                        this.error = None;
                        this.sync_inputs(&view, cx);
                        this.view = Some(view);
                    }
                    Err(e) => this.error = Some(e.into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Makes a field for each input the view has, keeping what was typed in the ones it
    /// had before, and drops the rest.
    fn sync_inputs(&mut self, view: &View, cx: &mut Context<Self>) {
        let mut wanted: Vec<(String, String, String)> = Vec::new();
        collect_inputs(view, &mut wanted);
        self.inputs
            .retain(|id, _| wanted.iter().any(|(w, _, _)| w == id));
        for (id, value, placeholder) in wanted {
            if self.inputs.contains_key(&id) {
                continue;
            }
            let input = cx.new(|cx| {
                let mut i = TextInput::new(placeholder, cx);
                i.set_text(value, cx);
                i
            });
            let event_id = id.clone();
            let sub = cx.subscribe(&input, move |this, input, e: &InputEvent, cx| {
                if let InputEvent::Submit = e {
                    let value = input.read(cx).text().to_owned();
                    this.send(
                        json!({"method": "event", "id": event_id, "value": value}),
                        cx,
                    );
                }
            });
            self.inputs.insert(id, (input, sub));
        }
    }

    fn node(&self, v: &View, t: &Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        match v {
            View::Column { children } => div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(8.))
                .children(children.iter().map(|c| self.node(c, t, window, cx)))
                .into_any_element(),
            View::Row { children } => div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .children(children.iter().map(|c| self.node(c, t, window, cx)))
                .into_any_element(),
            View::Heading { text } => div()
                .text_size(t.s(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.text)
                .child(text.clone())
                .into_any_element(),
            View::Text { text, style } => {
                let el = div()
                    .w_full()
                    .text_size(t.ui_size)
                    .whitespace_normal()
                    .child(text.clone());
                match style {
                    TextStyle::Normal => el.text_color(t.text),
                    TextStyle::Muted => el.text_color(t.text_muted),
                    TextStyle::Strong => el.text_color(t.text).font_weight(FontWeight::SEMIBOLD),
                    TextStyle::Code => el.text_color(t.text).font_family(t.mono_font.clone()),
                    TextStyle::Error => el.text_color(t.danger),
                }
                .into_any_element()
            }
            View::Button { id, label, primary } => {
                let event = id.clone();
                button(
                    SharedString::from(format!("plugin-button-{id}")),
                    label.clone(),
                    if *primary {
                        ButtonStyle::Primary
                    } else {
                        ButtonStyle::Secondary
                    },
                    t,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.send(json!({"method": "event", "id": event}), cx)
                }))
                .into_any_element()
            }
            View::Input { id, .. } => match self.inputs.get(id) {
                Some((input, _)) => div()
                    .min_w(px(160.))
                    .flex_1()
                    .child(field(input, t, window, cx))
                    .into_any_element(),
                None => div().into_any_element(),
            },
            View::Table { columns, rows } => {
                let cell = |text: String, head: bool| {
                    div()
                        .flex_1()
                        .min_w(px(60.))
                        .px(px(8.))
                        .py(px(3.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(t.small_size)
                        .font_family(if head {
                            t.ui_font.clone()
                        } else {
                            t.grid_font.clone()
                        })
                        .text_color(if head { t.text_muted } else { t.text })
                        .when(head, |el| el.font_weight(FontWeight::MEDIUM))
                        .child(text)
                };
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .rounded(t.radius_small)
                    .border_1()
                    .border_color(t.border)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .bg(t.grid_header)
                            .border_b_1()
                            .border_color(t.border)
                            .children(columns.iter().map(|c| cell(c.clone(), true))),
                    )
                    .children(rows.iter().map(|r| {
                        div()
                            .w_full()
                            .flex()
                            .border_b_1()
                            .border_color(t.grid_line)
                            .children(r.iter().map(|c| cell(c.clone(), false)))
                    }))
                    .into_any_element()
            }
            View::Divider => div().w_full().h(px(1.)).bg(t.border).into_any_element(),
        }
    }
}

fn collect_inputs(v: &View, out: &mut Vec<(String, String, String)>) {
    match v {
        View::Column { children } | View::Row { children } => {
            children.iter().for_each(|c| collect_inputs(c, out))
        }
        View::Input {
            id,
            value,
            placeholder,
        } => out.push((id.clone(), value.clone(), placeholder.clone())),
        _ => {}
    }
}

impl Drop for PluginPanel {
    /// A closed panel stops its plugin at once rather than when its last call returns.
    fn drop(&mut self) {
        if let Some(w) = &self.worker {
            w.stop();
        }
        self.target.lock().revoke();
    }
}

impl Render for PluginPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        if self.view.is_none() {
            let detail = self
                .error
                .clone()
                .or_else(|| self.status.map(SharedString::from));
            return div()
                .size_full()
                .bg(t.surface)
                .child(empty_state(self.title.clone(), detail, &t))
                .into_any_element();
        }
        let body = self.view.as_ref().map(|v| self.node(v, &t, window, cx));
        div()
            .id("plugin-panel")
            .size_full()
            .bg(t.surface)
            .overflow_y_scroll()
            .child(
                div()
                    .p(px(16.))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .children(body)
                    .children(self.error.clone().map(|e| {
                        div()
                            .text_size(t.small_size)
                            .text_color(t.danger)
                            .whitespace_normal()
                            .child(e)
                    }))
                    .children(self.status.map(|s| {
                        div()
                            .text_size(t.small_size)
                            .text_color(t.text_faint)
                            .child(s)
                    })),
            )
            .into_any_element()
    }
}
