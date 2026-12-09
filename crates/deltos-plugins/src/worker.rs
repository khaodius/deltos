//! A plugin instance on a thread of its own, so a slow or blocking plugin never holds the
//! UI or the async runtime. Requests queue and run one at a time.

use std::sync::Arc;
use std::sync::mpsc;

use futures::channel::oneshot;
use serde_json::Value as Json;

use crate::Error;
use crate::runtime::{Host, Sandbox};

type Job = (Json, oneshot::Sender<Result<Json, Error>>);

/// A handle to a running plugin instance. Dropping every handle stops its thread once the
/// call in progress returns.
#[derive(Debug, Clone)]
pub struct Worker {
    tx: mpsc::Sender<Job>,
    plugin: Arc<str>,
}

impl Worker {
    /// Starts `wasm` on a new thread, with `host` answering it.
    pub fn start(wasm: Arc<[u8]>, plugin: &str, host: Box<dyn Host>) -> Result<Self, Error> {
        let (tx, rx) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), Error>>();
        let name = plugin.to_owned();
        std::thread::Builder::new()
            .name(format!("plugin {plugin}"))
            .spawn(move || {
                let mut sandbox = match Sandbox::new(&wasm, &name, host) {
                    Ok(s) => {
                        ready_tx.send(Ok(())).ok();
                        s
                    }
                    Err(e) => {
                        ready_tx.send(Err(e)).ok();
                        return;
                    }
                };
                drop(wasm);
                while let Ok((request, answer)) = rx.recv() {
                    answer.send(sandbox.call(&request)).ok();
                }
            })
            .map_err(|e| Error::Module(format!("could not start the plugin: {e}")))?;
        ready_rx
            .recv()
            .map_err(|_| Error::Module("the plugin stopped while starting".into()))??;
        Ok(Self {
            tx,
            plugin: plugin.into(),
        })
    }

    pub fn plugin(&self) -> &str {
        &self.plugin
    }

    /// Sends `request` and waits for the answer without blocking the caller's thread.
    pub async fn request(&self, request: Json) -> Result<Json, Error> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send((request, tx))
            .map_err(|_| Error::Plugin("the plugin has stopped".into()))?;
        rx.await
            .map_err(|_| Error::Plugin("the plugin has stopped".into()))?
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::runtime::tests::{ECHO_HOST, Echo};

    #[test]
    fn answers_from_its_own_thread() {
        let w = Worker::start(Arc::from(ECHO_HOST.as_bytes()), "echo", Box::new(Echo)).unwrap();
        let a = futures::executor::block_on(w.request(json!({}))).unwrap();
        assert_eq!(a["op"], json!("echo"));
        let other = w.clone();
        let b = std::thread::spawn(move || futures::executor::block_on(other.request(json!({}))))
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(a, b);
        assert!(Worker::start(Arc::from(&b"nope"[..]), "bad", Box::new(Echo)).is_err());
    }
}
