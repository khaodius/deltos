//! Connections that one database's queries can read from, by saved name.
//!
//! The app installs a [`Resolve`] with [`set_resolver`]; it looks up saved connections by
//! name or id and opens them with their passwords and SSH tunnels. A driver that reads
//! from other connections, such as DuckDB's `deltos()` table function, takes a [`Lease`]
//! with [`lease`]. Each lease has a session of its own, since most servers allow one open
//! result per session; a returned session waits for the next lease for [`IDLE`], then
//! closes.

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use deltos_data::{Connection, DriverKind};
use futures::future::BoxFuture;

/// How long a returned session is kept for the next lease.
pub const IDLE: Duration = Duration::from_secs(10 * 60);

/// The most idle sessions kept for one connection.
const MAX_IDLE: usize = 4;

/// An opened connection and whatever must live as long as it, such as its SSH tunnel.
pub struct Remote {
    pub conn: Arc<dyn Connection>,
    pub keep_alive: Option<Box<dyn Any + Send>>,
}

/// A saved connection a name refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Stable and unique: a saved connection's id.
    pub key: String,
    pub kind: DriverKind,
}

/// Turns a connection name into an open connection. The app's implementation finds the
/// saved connection by name or id and opens it read-only.
pub trait Resolve: Send + Sync {
    /// The connection `name` refers to. The message of an error is shown as it is.
    fn find(&self, name: &str) -> Result<Found, String>;

    /// Opens a new session to the connection `key` names.
    fn open(&self, key: &str) -> BoxFuture<'static, Result<Remote, String>>;
}

static RESOLVER: RwLock<Option<Arc<dyn Resolve>>> = RwLock::new(None);

/// Installs how connections are found, and forgets the sessions opened before.
pub fn set_resolver(resolver: Arc<dyn Resolve>) {
    if let Ok(mut slot) = RESOLVER.write() {
        *slot = Some(resolver);
    }
    forget_all();
}

fn resolver() -> Result<Arc<dyn Resolve>, String> {
    RESOLVER
        .read()
        .ok()
        .and_then(|r| r.clone())
        .ok_or_else(|| "no saved connections can be reached from here".to_string())
}

/// The connection `name` refers to, without opening it.
pub fn find(name: &str) -> Result<Found, String> {
    resolver()?.find(name.trim())
}

struct Idle {
    remote: Remote,
    since: Instant,
}

/// Sessions waiting for a lease, by key. Leased sessions are not here.
static POOL: Mutex<Option<HashMap<String, Vec<Idle>>>> = Mutex::new(None);

/// Bumped by [`forget_all`]: a session leased before it is closed when it comes back.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Whether the task that closes expired sessions runs.
static SWEEPING: AtomicBool = AtomicBool::new(false);

/// Closes every idle session, and every leased one once it is returned, so the next lease
/// opens afresh. The app calls this when saved connections change.
pub fn forget_all() {
    // Bumped under the pool's lock, so a lease returned at the same time either sees the
    // new generation or is in the pool this takes.
    let dropped: Vec<Remote> = match POOL.lock() {
        Ok(mut pool) => {
            GENERATION.fetch_add(1, Ordering::SeqCst);
            pool.take()
                .map(|m| m.into_values().flatten().map(|i| i.remote).collect())
                .unwrap_or_default()
        }
        Err(_) => {
            GENERATION.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        }
    };
    close(dropped);
}

/// Closes sessions on the runtime; their tunnels go once the close is done.
fn close(remotes: impl IntoIterator<Item = Remote>) {
    let Ok(handle) = crate::runtime::handle() else {
        return;
    };
    for remote in remotes {
        handle.spawn(async move {
            remote.conn.close().await;
            drop(remote.keep_alive);
        });
    }
}

/// Removes and closes the sessions idle for [`IDLE`] or longer. Returns whether any are
/// left.
fn sweep() -> bool {
    let now = Instant::now();
    let mut expired = Vec::new();
    let mut left = false;
    if let Ok(mut pool) = POOL.lock()
        && let Some(map) = pool.as_mut()
    {
        for list in map.values_mut() {
            let (old, keep): (Vec<Idle>, Vec<Idle>) = list
                .drain(..)
                .partition(|i| now.duration_since(i.since) >= IDLE);
            *list = keep;
            expired.extend(old.into_iter().map(|i| i.remote));
        }
        map.retain(|_, list| !list.is_empty());
        left = !map.is_empty();
    }
    close(expired);
    left
}

/// Starts the task that closes expired sessions, unless it runs. It ends once the pool
/// is empty.
fn start_sweeping() {
    if SWEEPING.swap(true, Ordering::SeqCst) {
        return;
    }
    match crate::runtime::handle() {
        Ok(handle) => {
            handle.spawn(async {
                loop {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    if !sweep() {
                        SWEEPING.store(false, Ordering::SeqCst);
                        // A session returned just now would wait for the next lease.
                        if sweep() && !SWEEPING.swap(true, Ordering::SeqCst) {
                            continue;
                        }
                        break;
                    }
                }
            });
        }
        Err(_) => SWEEPING.store(false, Ordering::SeqCst),
    }
}

/// A session to one connection, for one reader. Dropping it returns the session for the
/// next lease, unless it was [spoiled](Lease::spoil).
pub struct Lease {
    key: String,
    generation: u64,
    remote: Option<Remote>,
    spoiled: bool,
    reused: bool,
}

impl Lease {
    pub fn conn(&self) -> Option<&Arc<dyn Connection>> {
        self.remote.as_ref().map(|r| &r.conn)
    }

    /// Marks the session as not fit for reuse, such as after an error mid-read; it closes
    /// when the lease ends.
    pub fn spoil(&mut self) {
        self.spoiled = true;
    }

    /// Whether the session was kept from an earlier lease, rather than opened for this one.
    pub fn reused(&self) -> bool {
        self.reused
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(remote) = self.remote.take() else {
            return;
        };
        if self.spoiled {
            close([remote]);
            return;
        }
        let refused = match POOL.lock() {
            Ok(_) if self.generation != GENERATION.load(Ordering::SeqCst) => Some(remote),
            Ok(mut pool) => {
                let list = pool
                    .get_or_insert_with(HashMap::new)
                    .entry(self.key.clone())
                    .or_default();
                if list.len() < MAX_IDLE {
                    list.push(Idle {
                        remote,
                        since: Instant::now(),
                    });
                    None
                } else {
                    Some(remote)
                }
            }
            Err(_) => Some(remote),
        };
        close(refused);
    }
}

/// A session to the connection `found` names: an idle one, or with `fresh` always a new
/// one. It blocks, so it is for threads outside the async runtime, such as DuckDB's.
pub fn lease(found: &Found, fresh: bool) -> Result<Lease, String> {
    sweep();
    let (generation, idle) = match POOL.lock() {
        Ok(mut pool) => {
            let idle = if fresh {
                None
            } else {
                pool.as_mut()
                    .and_then(|m| m.get_mut(&found.key))
                    .and_then(Vec::pop)
            };
            (GENERATION.load(Ordering::SeqCst), idle)
        }
        Err(_) => (GENERATION.load(Ordering::SeqCst), None),
    };
    let reused = idle.is_some();
    let remote = match idle {
        Some(idle) => idle.remote,
        None => block_on(resolver()?.open(&found.key))?,
    };
    start_sweeping();
    Ok(Lease {
        key: found.key.clone(),
        generation,
        remote: Some(remote),
        spoiled: false,
        reused,
    })
}

/// Waits for `future` on this thread, inside the runtime's context so the drivers'
/// timers and sockets work.
pub(crate) fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    match crate::runtime::handle() {
        Ok(handle) => {
            let _context = handle.enter();
            futures::executor::block_on(future)
        }
        Err(_) => futures::executor::block_on(future),
    }
}
