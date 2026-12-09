//! A panel that writes a query from a question in plain language. It reads the schema
//! of the active connection when asked, sends that and the question to the model set in
//! Settings, and shows the query it gets back. The query is never run here: it opens in a
//! query tab, where the usual checks apply when the person runs it.

use std::sync::Arc;

use deltos_assist::Provider;
use deltos_settings::PanelKind;
use gpui::{
    ClipboardItem, Context, Entity, FontWeight, IntoElement, Render, SharedString, Subscription,
    Task, WeakEntity, Window, div, prelude::*, px,
};

use crate::net::Net;
use crate::state::{AppState, StateEvent};
use crate::theme::theme;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::workspace::Workspace;
use crate::ui::{ButtonStyle, button, empty_state, field};

/// What the panel got back for the last question.
struct Answer {
    connection: String,
    query: String,
    /// The schema text the model was given, to show on request.
    sent: String,
}

pub struct AssistPanel {
    state: Entity<AppState>,
    workspace: WeakEntity<Workspace>,
    question: Entity<TextInput>,
    status: Option<&'static str>,
    error: Option<SharedString>,
    answer: Option<Answer>,
    show_sent: bool,
    job: Option<Task<()>>,
    /// Stops the work on the runtime, so a stopped question is not sent.
    abort: Option<tokio::task::AbortHandle>,
    _subs: Vec<Subscription>,
}

impl AssistPanel {
    pub fn new(
        state: Entity<AppState>,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let question =
            cx.new(|cx| TextInput::new("Ask for data, such as: orders per country last month", cx));
        let subs = vec![
            cx.subscribe(&question, |this, _, e: &InputEvent, cx| {
                if let InputEvent::Submit = e {
                    this.ask(cx);
                }
            }),
            cx.subscribe(&state, |this, state, e, cx| {
                if matches!(
                    e,
                    StateEvent::Settings | StateEvent::ActiveSession | StateEvent::Sessions
                ) {
                    if !state.read(cx).settings.assist.enabled {
                        // Turned off: stop the request in flight and forget what came back.
                        this.cancel();
                        this.answer = None;
                        this.error = None;
                    }
                    cx.notify();
                }
            }),
        ];
        Self {
            state,
            workspace,
            question,
            status: None,
            error: None,
            answer: None,
            show_sent: false,
            job: None,
            abort: None,
            _subs: subs,
        }
    }

    fn ask(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        let question = self.question.read(cx).text().trim().to_owned();
        if question.is_empty() {
            return;
        }
        let s = self.state.read(cx);
        let settings = s.settings.assist.clone();
        if !settings.enabled {
            return;
        }
        let Some(session) = s.active_session() else {
            self.error = Some("Open a connection first.".into());
            cx.notify();
            return;
        };
        let conn = session.conn.clone();
        let kind = session.kind;
        let connection = session.id.clone();
        let dialect = crate::assist::dialect(session.kind, &session.version);
        let net = cx.global::<Net>();
        // The keychain is only asked when a key was saved: a local model needs none, and
        // a system without a keychain should not stand in its way.
        let saved = settings.key_origin.is_some();
        let key = net.run_blocking(move || {
            if saved {
                deltos_settings::secrets::assist_key()
            } else {
                Ok(None)
            }
        });
        let max_tables = settings.max_tables as usize;
        let work = async move {
            let key = match key.await {
                Some(Ok(k)) => k,
                Some(Err(e)) => {
                    return Err(format!(
                        "The API key could not be read from the keychain: {e}"
                    ));
                }
                None => None,
            };
            // A key goes only to the endpoint it was saved for.
            if key.is_some()
                && settings.key_origin.as_deref()
                    != deltos_assist::client::origin(&settings.endpoint).as_deref()
            {
                return Err("The saved API key belongs to another endpoint. Save it again for this one in Settings > Editor.".to_owned());
            }
            let provider = Provider {
                endpoint: settings.endpoint,
                model: settings.model,
                api_key: key,
            };
            provider.url().map_err(|e| e.to_string())?;
            let (tables, others) =
                crate::assist::gather(Arc::clone(&conn), kind, question.clone(), max_tables)
                    .await?;
            let sent = deltos_assist::context::render(&tables, &others);
            let messages = deltos_assist::messages(&question, &dialect, &tables, &others);
            let reply = provider
                .complete(messages)
                .await
                .map_err(|e| e.to_string())?;
            let query = deltos_assist::extract(&reply);
            if query.is_empty() {
                return Err("The model's answer held no query.".to_owned());
            }
            Ok(Answer {
                connection,
                query,
                sent,
            })
        };
        let (tx, rx) = futures::channel::oneshot::channel();
        let handle = net.handle().spawn(async move {
            let _ = tx.send(work.await);
        });
        self.abort = Some(handle.abort_handle());
        let work = async move { rx.await.ok() };
        self.status = Some("Reading the schema and asking the model…");
        self.error = None;
        self.job = Some(cx.spawn(async move |this, cx| {
            let result = work
                .await
                .unwrap_or_else(|| Err("The request stopped.".to_owned()));
            this.update(cx, |this, cx| {
                this.job = None;
                this.abort = None;
                this.status = None;
                match result {
                    Ok(a) => {
                        this.answer = Some(a);
                        this.show_sent = false;
                    }
                    Err(e) => {
                        let e: String = e.chars().take(500).collect();
                        this.error = Some(e.into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Stops the question in flight: the schema read and the request end where they are.
    fn cancel(&mut self) {
        if let Some(a) = self.abort.take() {
            a.abort();
        }
        self.job = None;
        self.status = None;
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.cancel();
        cx.notify();
    }

    fn open_in_query(&mut self, cx: &mut Context<Self>) {
        let Some(a) = &self.answer else {
            return;
        };
        let kind = PanelKind::Query {
            connection: Some(a.connection.clone()),
            text: a.query.clone(),
        };
        self.workspace
            .update(cx, |w, cx| w.open(kind, true, cx))
            .ok();
    }
}

impl Drop for AssistPanel {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Render for AssistPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let s = self.state.read(cx);
        let settings = s.settings.assist.clone();
        if !settings.enabled {
            return div().size_full().bg(t.surface).child(empty_state(
                "Plain-language queries are off",
                Some("Turn them on in Settings > Editor.".into()),
                &t,
            ));
        }
        let session = s
            .active_session()
            .map(|a| (a.name.clone(), crate::assist::dialect(a.kind, "").name));
        let host = Provider {
            endpoint: settings.endpoint.clone(),
            model: settings.model.clone(),
            api_key: None,
        }
        .host()
        .unwrap_or_else(|| "the model".into());
        let model = if settings.model.trim().is_empty() {
            "no model chosen".to_owned()
        } else {
            settings.model.trim().to_owned()
        };
        let busy = self.job.is_some();
        let mut body = div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(14.))
            .bg(t.surface)
            .text_size(t.ui_size)
            .text_color(t.text)
            .child(
                div()
                    .text_size(t.small_size)
                    .text_color(t.text_muted)
                    .child(match &session {
                        Some((name, dialect)) => {
                            format!("Writes {dialect} for {name} with {model} at {host}.")
                        }
                        None => "Open a connection to ask about its data.".to_owned(),
                    }),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(div().flex_1().child(field(&self.question, &t, window, cx)))
                    .child(if busy {
                        button("assist-stop", "Stop", ButtonStyle::Secondary, &t)
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                    } else {
                        button("assist-ask", "Write query", ButtonStyle::Primary, &t)
                            .on_click(cx.listener(|this, _, _, cx| this.ask(cx)))
                    }),
            );
        if let Some(status) = self.status {
            body = body.child(
                div()
                    .text_size(t.small_size)
                    .text_color(t.text_muted)
                    .child(status),
            );
        }
        if let Some(e) = &self.error {
            body = body.child(
                div()
                    .text_size(t.small_size)
                    .text_color(t.danger)
                    .child(e.clone()),
            );
        }
        if let Some(a) = &self.answer {
            let query = a.query.clone();
            body = body
                .child(
                    div()
                        .id("assist-query")
                        .max_h(px(360.))
                        .overflow_y_scroll()
                        .p(px(10.))
                        .rounded(t.radius_small)
                        .bg(t.input)
                        .border_1()
                        .border_color(t.border)
                        .font_family(t.mono_font.clone())
                        .text_size(t.small_size)
                        .whitespace_normal()
                        .child(a.query.clone()),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            button(
                                "assist-open",
                                "Open in a query tab",
                                ButtonStyle::Primary,
                                &t,
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.open_in_query(cx))),
                        )
                        .child(
                            button("assist-copy", "Copy", ButtonStyle::Secondary, &t).on_click(
                                move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(query.clone()))
                                },
                            ),
                        )
                        .child(
                            button(
                                "assist-sent",
                                if self.show_sent {
                                    "Hide what was sent"
                                } else {
                                    "Show what was sent"
                                },
                                ButtonStyle::Ghost,
                                &t,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_sent = !this.show_sent;
                                cx.notify();
                            })),
                        ),
                );
            if self.show_sent {
                body = body.child(
                    div()
                        .id("assist-sent-text")
                        .max_h(px(300.))
                        .overflow_y_scroll()
                        .p(px(10.))
                        .rounded(t.radius_small)
                        .bg(t.base)
                        .border_1()
                        .border_color(t.border)
                        .font_family(t.mono_font.clone())
                        .text_size(t.small_size)
                        .text_color(t.text_muted)
                        .whitespace_normal()
                        .child(a.sent.clone()),
                );
            }
        }
        body.child(div().flex_1()).child(
            div()
                .text_size(t.small_size)
                .text_color(t.text_faint)
                .font_weight(FontWeight::NORMAL)
                .child(format!(
                    "Only table and column names, types, keys and indexes go to {host}, never rows. \
                     Queries open in a query tab and run only when you run them."
                )),
        )
    }
}
