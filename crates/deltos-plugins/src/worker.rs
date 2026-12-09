//! A plugin instance on a thread of its own, so a slow or blocking plugin never holds the
//! UI or the async runtime. Requests queue and run one at a time.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use futures::channel::oneshot;
use serde_json::Value as Json;

use crate::Error;
use crate::runtime::{Host, Sandbox};

type Job = (Json, oneshot::Sender<Result<Json, Error>>);

/// A handle to a running plugin instance. Dropping every handle stops its thread once the
/// call in progress returns; [`Worker::stop`] also fails that call's next host call.
#[derive(Debug, Clone)]
pub struct Worker {
    tx: mpsc::Sender<Job>,
    plugin: Arc<str>,
    stop: Arc<AtomicBool>,
}

impl Worker {
    /// Starts `wasm` on a new thread, with `host` answering it and responses capped at
    /// `max_response` bytes. Compiling happens on that thread; this waits for it without
    /// blocking the caller's.
    pub async fn start(
        wasm: Arc<[u8]>,
        plugin: &str,
        host: Box<dyn Host>,
        max_response: usize,
    ) -> Result<Self, Error> {
        let (tx, rx) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), Error>>();
        let stop = Arc::new(AtomicBool::new(false));
        let name = plugin.to_owned();
        let flag = stop.clone();
        std::thread::Builder::new()
            .name(format!("plugin {plugin}"))
            .spawn(move || {
                let mut sandbox = match Sandbox::with_stop(&wasm, &name, host, flag.clone()) {
                    Ok(s) => {
                        ready_tx.send(Ok(())).ok();
                        s
                    }
                    Err(e) => {
                        ready_tx.send(Err(e)).ok();
                        return;
                    }
                };
                sandbox.set_max_response(max_response);
                drop(wasm);
                while let Ok((request, answer)) = rx.recv() {
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    answer.send(sandbox.call(&request)).ok();
                }
            })
            .map_err(|e| Error::Module(format!("could not start the plugin: {e}")))?;
        ready_rx
            .await
            .map_err(|_| Error::Module("the plugin stopped while starting".into()))??;
        Ok(Self {
            tx,
            plugin: plugin.into(),
            stop,
        })
    }

    pub fn plugin(&self) -> &str {
        &self.plugin
    }

    /// Stops the plugin for every handle: queued requests fail, and the call in progress
    /// fails at its next host call.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Sends `request` and waits for the answer without blocking the caller's thread.
    pub async fn request(&self, request: Json) -> Result<Json, Error> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(Error::Plugin("the plugin has stopped".into()));
        }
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
        let start = |wasm: &[u8]| {
            futures::executor::block_on(Worker::start(
                Arc::from(wasm),
                "echo",
                Box::new(Echo),
                1 << 20,
            ))
        };
        let w = start(ECHO_HOST.as_bytes()).unwrap();
        let a = futures::executor::block_on(w.request(json!({}))).unwrap();
        assert_eq!(a["op"], json!("echo"));
        let other = w.clone();
        let b = std::thread::spawn(move || futures::executor::block_on(other.request(json!({}))))
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(a, b);
        assert!(start(b"nope").is_err());
        w.stop();
        assert!(futures::executor::block_on(w.request(json!({}))).is_err());
    }
}
