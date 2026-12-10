//! A connection of a panel's own, beside a session's.
//!
//! The watch and the monitor run statements on a timer. On the session's own connection
//! each run would retire whatever the person is running or scrolling through in a query
//! tab (drivers run one statement at a time per session), and would run inside any
//! transaction the person opened there. So each of these panels opens its own connection
//! to the same server, through the session's SSH tunnel when it has one, and drops it
//! when it closes or the session goes away.
//!
//! The connection is opened read-only on the server (PostgreSQL and MySQL make every
//! transaction read-only, SQLite opens the file read-only), so a statement the
//! classifier takes for a read but that writes is refused there too. Stopping another
//! session is not a write, and still works on it.

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use deltos_data::Connection;
use gpui::{Context, Entity};

use crate::state::{AppState, DEMO_ID};

/// How long after a failed opening the next one is tried.
const RETRY_AFTER: Duration = Duration::from_secs(15);

/// What [`Aside::get`] has.
pub enum Ready {
    Conn(Arc<dyn Connection>),
    /// Opening; the owner hears through the callback given to [`Aside::get`].
    Opening,
    /// The session is not open.
    NoSession,
    Failed(String),
}

#[derive(Default)]
pub struct Aside {
    /// The session the connection belongs to: its id, and its connection, which changes
    /// when it reconnects.
    of: Option<(String, Weak<dyn Connection>)>,
    conn: Option<Arc<dyn Connection>>,
    opening: bool,
    /// The last opening's failure, and when it happened.
    error: Option<(String, Instant)>,
}

impl Aside {
    /// The panel's connection to session `id`, opening it when there is none yet or the
    /// session reconnected since. `ready` runs on the owner once an opening finishes.
    pub fn get<T: HasAside + 'static>(
        &mut self,
        state: &Entity<AppState>,
        id: &str,
        ready: fn(&mut T, &mut Context<T>),
        cx: &mut Context<T>,
    ) -> Ready {
        let Some((base, kind, config)) = state
            .read(cx)
            .session(id)
            .map(|s| (s.conn.clone(), s.kind, s.config.clone()))
        else {
            self.release(cx);
            return Ready::NoSession;
        };
        let same = self
            .of
            .as_ref()
            .is_some_and(|(i, w)| i == id && w.upgrade().is_some_and(|b| Arc::ptr_eq(&b, &base)));
        if !same {
            self.drop_conn(cx);
            self.error = None;
            self.opening = false;
            self.of = Some((id.to_owned(), Arc::downgrade(&base)));
        }
        if let Some(c) = &self.conn {
            return Ready::Conn(c.clone());
        }
        // A failure (the server full, the network down a moment) is tried again after a
        // while, so the panel recovers by itself.
        match &self.error {
            Some((e, at)) if at.elapsed() < RETRY_AFTER => return Ready::Failed(e.clone()),
            Some(_) => self.error = None,
            None => {}
        }
        // The demo runs in the app: it has no server to open a second connection to.
        if id == DEMO_ID {
            self.conn = Some(base.clone());
            return Ready::Conn(base);
        }
        if self.opening {
            return Ready::Opening;
        }
        self.opening = true;
        let config = crate::safety::read_only_config(config, true);
        let job = crate::state::connect_driver(kind, config, cx);
        let expected = Arc::downgrade(&base);
        cx.spawn(async move |this, cx| {
            let result = job.await;
            // A panel closed meanwhile drops the connection with this future.
            this.update(cx, |owner, cx| {
                let aside = owner.aside();
                let current = aside
                    .of
                    .as_ref()
                    .is_some_and(|(_, w)| Weak::ptr_eq(w, &expected));
                if !current {
                    return;
                }
                aside.opening = false;
                match result {
                    Ok(conn) => aside.conn = Some(conn),
                    Err(e) => aside.error = Some((e, Instant::now())),
                }
                ready(owner, cx);
            })
            .ok();
        })
        .detach();
        Ready::Opening
    }

    /// Forgets a failure, so the next [`Aside::get`] tries again.
    pub fn retry(&mut self) {
        self.error = None;
    }

    /// Closes the connection, for a session that went away.
    pub fn release<T>(&mut self, cx: &mut Context<T>) {
        self.drop_conn(cx);
        self.of = None;
        self.opening = false;
    }

    fn drop_conn<T>(&mut self, cx: &mut Context<T>) {
        if let Some(c) = self.conn.take() {
            close(c, cx);
        }
    }
}

/// Closes `conn` on the runtime, unless it is the session's own (the demo's).
fn close<T>(conn: Arc<dyn Connection>, cx: &mut Context<T>) {
    if Arc::strong_count(&conn) > 1 {
        // Still in use elsewhere (a run in flight, or the demo session): dropping it is
        // enough, and the last holder closes it.
        return;
    }
    cx.global::<crate::net::Net>().spawn(async move {
        conn.close().await;
    });
}

/// The owner's [`Aside`]. Panels that use one implement this.
pub trait HasAside {
    fn aside(&mut self) -> &mut Aside;
}
