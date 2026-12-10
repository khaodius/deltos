//! The saved connections a DuckDB query reaches with `deltos('name', 'statement')`.
//!
//! A name is a saved connection's id, or its name ignoring case. The connection opens
//! read-only, with its keychain passwords and SSH tunnel. An SSH server whose key is not
//! in `known_hosts` is refused, as there is nobody to ask in the middle of a query.

use std::sync::{Arc, Mutex, OnceLock};

use deltos_drivers::federation::{self, Found, Remote, Resolve};
use deltos_settings::SavedConnection;
use futures::future::BoxFuture;
use tokio::runtime::Handle;

use crate::safety;

struct Saved {
    connections: Mutex<Vec<SavedConnection>>,
    handle: Handle,
}

static INSTALLED: OnceLock<Arc<Saved>> = OnceLock::new();

/// Lets DuckDB queries reach `connections`, opening them on `handle`'s runtime. Later
/// calls only update the list.
pub fn install(handle: Handle, connections: &[SavedConnection]) {
    let saved = INSTALLED.get_or_init(|| {
        let saved = Arc::new(Saved {
            connections: Mutex::new(connections.to_vec()),
            handle,
        });
        federation::set_resolver(saved.clone());
        saved
    });
    update(saved, connections);
}

/// Takes the saved connections as they are now. A changed list closes what was opened
/// from the old one, so a changed password or host takes effect.
pub fn connections_changed(connections: &[SavedConnection]) {
    if let Some(saved) = INSTALLED.get() {
        update(saved, connections);
    }
}

fn update(saved: &Saved, connections: &[SavedConnection]) {
    let Ok(mut list) = saved.connections.lock() else {
        return;
    };
    if *list != connections {
        *list = connections.to_vec();
        drop(list);
        federation::forget_all();
    }
}

/// The saved connection `name` names: by id, then by name ignoring case.
fn find(connections: &[SavedConnection], name: &str) -> Option<SavedConnection> {
    connections
        .iter()
        .find(|c| c.id == name)
        .or_else(|| {
            connections
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(name))
        })
        .cloned()
}

impl Resolve for Saved {
    fn find(&self, name: &str) -> Result<Found, String> {
        self.connections
            .lock()
            .ok()
            .and_then(|list| find(&list, name))
            .map(|c| Found {
                key: c.id,
                kind: c.kind,
            })
            .ok_or_else(|| format!("there is no saved connection named {name}"))
    }

    fn open(&self, key: &str) -> BoxFuture<'static, Result<Remote, String>> {
        let found = self
            .connections
            .lock()
            .ok()
            .and_then(|list| list.iter().find(|c| c.id == key).cloned());
        let Some(saved) = found else {
            let message = "the saved connection was removed".to_string();
            return Box::pin(async move { Err(message) });
        };
        let task = self.handle.spawn(open(saved));
        Box::pin(async move {
            task.await
                .unwrap_or_else(|_| Err("the connection attempt stopped".into()))
        })
    }
}

async fn open(saved: SavedConnection) -> Result<Remote, String> {
    let mut config = saved.config.clone();
    if saved.save_password {
        let id = saved.id.clone();
        let need_db = config.password.is_none();
        let need_ssh = config.ssh.enabled
            && config.ssh.auth != deltos_data::SshAuth::Agent
            && config.ssh.secret.is_none();
        let read = tokio::task::spawn_blocking(move || {
            use deltos_settings::secrets;
            let db = need_db.then(|| secrets::password(&id));
            let ssh = need_ssh.then(|| secrets::ssh_secret(&id));
            (db, ssh)
        })
        .await
        .unwrap_or((None, None));
        match read.0 {
            Some(Ok(p)) => config.password = p,
            Some(Err(e)) => tracing::warn!("could not read the keychain: {e}"),
            None => {}
        }
        match read.1 {
            Some(Ok(s)) => config.ssh.secret = s,
            Some(Err(e)) => tracing::warn!("could not read the keychain: {e}"),
            None => {}
        }
    }
    let config = safety::read_only_config(config, true);
    let host = saved.name.clone();
    let ask: deltos_ssh::AskHostKey = Arc::new(move |q: deltos_ssh::UnknownHost| {
        tracing::warn!(
            "{host}: {}:{} is not in known_hosts; connect to it once from the connection list to trust its key",
            q.host,
            q.port
        );
        Box::pin(async { false })
    });
    let opened = crate::state::open_on_runtime(saved.kind, config, ask).await?;
    Ok(Remote {
        conn: safety::guard(opened.conn, true),
        keep_alive: opened
            .tunnel
            .map(|t| Box::new(t) as Box<dyn std::any::Any + Send>),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_by_id_then_name() {
        let a = SavedConnection {
            id: "a1".into(),
            name: "Shop".into(),
            ..SavedConnection::default()
        };
        let b = SavedConnection {
            id: "b2".into(),
            name: "a1".into(),
            ..SavedConnection::default()
        };
        let list = vec![a, b];
        assert_eq!(find(&list, "a1").map(|c| c.id), Some("a1".into()));
        assert_eq!(find(&list, "shop").map(|c| c.id), Some("a1".into()));
        assert_eq!(find(&list, "b2").map(|c| c.id), Some("b2".into()));
        assert!(find(&list, "Orders").is_none());
    }
}
