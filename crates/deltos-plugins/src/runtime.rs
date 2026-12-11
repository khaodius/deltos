//! The sandbox a plugin runs in: a WebAssembly interpreter with bounded memory and a fuel
//! budget per call, and nothing from the host but what [`Host`] answers.
//!
//! # The interface, version 1
//!
//! A plugin module exports:
//!
//! - `memory`;
//! - `deltos_alloc(len: i32) -> i32`, a buffer of `len` bytes the host may write;
//! - `deltos_call(ptr: i32, len: i32) -> i64`, which reads a JSON request from the
//!   buffer and returns the address and length of its JSON response, packed as
//!   `ptr << 32 | len`. The host frees the request and the response with
//! - `deltos_free(ptr: i32, len: i32)`, when exported.
//!
//! It may import from the module `deltos`:
//!
//! - `log(level: i32, ptr: i32, len: i32)`: 0 debug, 1 info, 2 warning, 3 error;
//! - `host_call(ptr: i32, len: i32) -> i32`: sends a JSON request (`{"op": ..., ...}`)
//!   to the host and returns the length of the JSON answer, which
//! - `host_read(ptr: i32)` copies into a buffer the plugin allocated.
//!
//! Every response, both ways, is `{"ok": value}` or `{"error": "message"}`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value as Json, json};
use wasmi::{
    Caller, Config, Engine, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder,
    TypedFunc,
};

use crate::Error;

/// Linear memory a plugin may grow to.
pub const MAX_MEMORY: usize = 256 * 1024 * 1024;
/// Interpreter fuel for one call, roughly one unit per instruction: a few seconds of
/// work. A plugin that loops forever fails its call instead of hanging the app.
pub const FUEL_PER_CALL: u64 = 1_000_000_000;
/// Longest one call may take, counting the time host calls wait. Checked at each host
/// call, since fuel only counts the plugin's own instructions.
pub const CALL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);
/// Fuel a host call costs: a fixed part and one unit per byte either way, so a plugin
/// cannot make the host do unbounded work for free.
const HOST_CALL_FUEL: u64 = 100_000;
/// Most log lines one call may write; the rest are dropped.
const LOGS_PER_CALL: u32 = 100;
/// The largest request or response that crosses the boundary.
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;
/// Plugin modules larger than this are refused.
pub const MAX_MODULE: u64 = 64 * 1024 * 1024;

/// What a plugin may ask the host for. Each plugin gets its own, built from what its
/// manifest declares and the person granted.
pub trait Host: Send {
    /// Answers request `op` with `args` (the request without `op`).
    fn call(&mut self, op: &str, args: &Json) -> Result<Json, String>;
}

/// A host that refuses everything.
#[derive(Debug, Default)]
pub struct NoHost;

impl Host for NoHost {
    fn call(&mut self, op: &str, _: &Json) -> Result<Json, String> {
        Err(format!("{op} is not available to this plugin"))
    }
}

struct State {
    host: Box<dyn Host>,
    limits: StoreLimits,
    /// The host's answer waiting for `host_read`.
    pending: Vec<u8>,
    plugin: String,
    /// When the call in progress must end.
    deadline: std::time::Instant,
    /// Set from outside to refuse every later host call.
    stop: Arc<AtomicBool>,
    logs: u32,
    /// The plugin's exported memory, kept here once it is instantiated so that host calls
    /// need no export lookup through the caller, which faults on Windows in some builds.
    memory: Option<Memory>,
}

impl State {
    /// Fails the host call when the plugin was stopped or its call ran out of time.
    fn check(&self) -> Result<(), wasmi::Error> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(trap("the plugin was stopped"));
        }
        if std::time::Instant::now() > self.deadline {
            return Err(trap("the plugin ran too long"));
        }
        Ok(())
    }
}

/// Takes `cost` fuel from the call in progress, failing it when too little is left.
fn charge(caller: &mut Caller<'_, State>, cost: u64) -> Result<(), wasmi::Error> {
    let left = caller.get_fuel().unwrap_or(0);
    if left < cost {
        return Err(trap("the plugin ran too long"));
    }
    caller.set_fuel(left - cost)
}

/// One running instance of a plugin module.
pub struct Sandbox {
    store: Store<State>,
    memory: Memory,
    alloc: TypedFunc<i32, i32>,
    call: TypedFunc<(i32, i32), i64>,
    free: Option<TypedFunc<(i32, i32), ()>>,
    max_response: usize,
}

impl std::fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sandbox")
            .field("plugin", &self.store.data().plugin)
            .finish_non_exhaustive()
    }
}

fn trap(message: impl Into<String>) -> wasmi::Error {
    wasmi::Error::new(message.into())
}

fn memory_of(caller: &Caller<'_, State>) -> Result<Memory, wasmi::Error> {
    caller
        .data()
        .memory
        .ok_or_else(|| trap("the plugin's memory is not ready"))
}

fn read_bytes(caller: &Caller<'_, State>, ptr: i32, len: i32) -> Result<Vec<u8>, wasmi::Error> {
    let len = usize::try_from(len).map_err(|_| trap("negative length"))?;
    if len > MAX_MESSAGE {
        return Err(trap("message too large"));
    }
    let memory = memory_of(caller)?;
    let mut buf = vec![0u8; len];
    memory
        .read(caller, ptr as u32 as usize, &mut buf)
        .map_err(|_| trap("read outside the plugin's memory"))?;
    Ok(buf)
}

impl Sandbox {
    /// Compiles and starts `wasm`. `plugin` names it in logs.
    pub fn new(wasm: &[u8], plugin: &str, host: Box<dyn Host>) -> Result<Self, Error> {
        Self::with_stop(wasm, plugin, host, Arc::default())
    }

    /// As [`Sandbox::new`], with a flag that, once set, fails every later host call.
    pub fn with_stop(
        wasm: &[u8],
        plugin: &str,
        host: Box<dyn Host>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, Error> {
        if wasm.len() as u64 > MAX_MODULE {
            return Err(Error::Module("the module is too large".into()));
        }
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, wasm).map_err(|e| Error::Module(e.to_string()))?;
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_MEMORY)
            .memories(1)
            .instances(1)
            .tables(4)
            .table_elements(100_000)
            .build();
        let mut store = Store::new(
            &engine,
            State {
                host,
                limits,
                pending: Vec::new(),
                plugin: plugin.to_owned(),
                deadline: std::time::Instant::now() + CALL_DEADLINE,
                stop,
                logs: 0,
                memory: None,
            },
        );
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(FUEL_PER_CALL)
            .map_err(|e| Error::Module(e.to_string()))?;
        let mut linker = Linker::<State>::new(&engine);
        let wrap = |e: wasmi::errors::LinkerError| Error::Module(e.to_string());
        linker
            .func_wrap(
                "deltos",
                "log",
                |mut caller: Caller<'_, State>, level: i32, ptr: i32, len: i32| {
                    caller.data().check()?;
                    caller.data_mut().logs += 1;
                    if caller.data().logs > LOGS_PER_CALL {
                        return Ok(());
                    }
                    let text = read_bytes(&caller, ptr, len.clamp(0, 16 * 1024))?;
                    charge(&mut caller, HOST_CALL_FUEL + text.len() as u64)?;
                    // One line each, so a plugin cannot forge other entries.
                    let text: String = String::from_utf8_lossy(&text)
                        .chars()
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect();
                    let plugin = &caller.data().plugin;
                    match level {
                        3 => tracing::error!(plugin, "{text}"),
                        2 => tracing::warn!(plugin, "{text}"),
                        1 => tracing::info!(plugin, "{text}"),
                        _ => tracing::debug!(plugin, "{text}"),
                    }
                    Ok(())
                },
            )
            .map_err(wrap)?;
        linker
            .func_wrap(
                "deltos",
                "host_call",
                |mut caller: Caller<'_, State>, ptr: i32, len: i32| -> Result<i32, wasmi::Error> {
                    caller.data().check()?;
                    let bytes = read_bytes(&caller, ptr, len)?;
                    charge(&mut caller, HOST_CALL_FUEL + bytes.len() as u64)?;
                    let answer = match serde_json::from_slice::<Json>(&bytes) {
                        Ok(mut request) => {
                            let op = request
                                .get("op")
                                .and_then(Json::as_str)
                                .unwrap_or("")
                                .to_owned();
                            if let Some(o) = request.as_object_mut() {
                                o.remove("op");
                            }
                            match caller.data_mut().host.call(&op, &request) {
                                Ok(v) => json!({ "ok": v }),
                                Err(e) => json!({ "error": e }),
                            }
                        }
                        Err(e) => json!({ "error": format!("not JSON: {e}") }),
                    };
                    let encoded = serde_json::to_vec(&answer).unwrap_or_default();
                    if encoded.len() > MAX_MESSAGE {
                        return Err(trap("answer too large"));
                    }
                    charge(&mut caller, encoded.len() as u64)?;
                    caller.data().check()?;
                    let n = encoded.len() as i32;
                    caller.data_mut().pending = encoded;
                    Ok(n)
                },
            )
            .map_err(wrap)?;
        linker
            .func_wrap(
                "deltos",
                "host_read",
                |mut caller: Caller<'_, State>, ptr: i32| -> Result<(), wasmi::Error> {
                    let pending = std::mem::take(&mut caller.data_mut().pending);
                    let memory = memory_of(&caller)?;
                    memory
                        .write(&mut caller, ptr as u32 as usize, &pending)
                        .map_err(|_| trap("write outside the plugin's memory"))
                },
            )
            .map_err(wrap)?;
        let instance = linker
            .instantiate_and_start(&mut store, &module)
            .map_err(|e| Error::Module(e.to_string()))?;
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| Error::Module("the module exports no memory".into()))?;
        store.data_mut().memory = Some(memory);
        let alloc = instance
            .get_typed_func::<i32, i32>(&store, "deltos_alloc")
            .map_err(|_| Error::Module("the module exports no deltos_alloc".into()))?;
        let call = instance
            .get_typed_func::<(i32, i32), i64>(&store, "deltos_call")
            .map_err(|_| Error::Module("the module exports no deltos_call".into()))?;
        let free = instance
            .get_typed_func::<(i32, i32), ()>(&store, "deltos_free")
            .ok();
        Ok(Self {
            store,
            memory,
            alloc,
            call,
            free,
            max_response: MAX_MESSAGE,
        })
    }

    /// Caps the responses this instance may give, below [`MAX_MESSAGE`].
    pub fn set_max_response(&mut self, max: usize) {
        self.max_response = max.min(MAX_MESSAGE);
    }

    /// Sends `request` and returns the plugin's answer: the `ok` value, or its error.
    pub fn call(&mut self, request: &Json) -> Result<Json, Error> {
        self.store
            .set_fuel(FUEL_PER_CALL)
            .map_err(|e| Error::Plugin(e.to_string()))?;
        let state = self.store.data_mut();
        state.deadline = std::time::Instant::now() + CALL_DEADLINE;
        state.logs = 0;
        state.pending = Vec::new();
        let bytes = serde_json::to_vec(request).map_err(|e| Error::Plugin(e.to_string()))?;
        if bytes.len() > MAX_MESSAGE {
            return Err(Error::Plugin("request too large".into()));
        }
        let len = bytes.len() as i32;
        let ptr = self.alloc.call(&mut self.store, len).map_err(trapped)?;
        self.memory
            .write(&mut self.store, ptr as u32 as usize, &bytes)
            .map_err(|_| Error::Plugin("deltos_alloc returned a bad buffer".into()))?;
        let packed = self
            .call
            .call(&mut self.store, (ptr, len))
            .map_err(trapped)?;
        if let Some(free) = &self.free {
            free.call(&mut self.store, (ptr, len)).map_err(trapped)?;
        }
        let packed = packed as u64;
        let (rptr, rlen) = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
        let rlen = rlen as usize;
        if rlen > self.max_response {
            return Err(Error::Plugin("response too large".into()));
        }
        let mut out = vec![0u8; rlen];
        self.memory
            .read(&self.store, rptr as usize, &mut out)
            .map_err(|_| Error::Plugin("the response is outside the plugin's memory".into()))?;
        if let Some(free) = &self.free {
            free.call(&mut self.store, (rptr as i32, rlen as i32))
                .map_err(trapped)?;
        }
        let answer: Json = serde_json::from_slice(&out)
            .map_err(|e| Error::Plugin(format!("the response is not JSON: {e}")))?;
        match answer {
            Json::Object(mut o) => {
                if let Some(e) = o.remove("error") {
                    return Err(Error::Plugin(match e {
                        Json::String(s) => s,
                        other => other.to_string(),
                    }));
                }
                o.remove("ok")
                    .ok_or_else(|| Error::Plugin("the response has neither ok nor error".into()))
            }
            _ => Err(Error::Plugin("the response is not an object".into())),
        }
    }
}

fn trapped(e: wasmi::Error) -> Error {
    if e.as_trap_code() == Some(wasmi::TrapCode::OutOfFuel) {
        Error::Plugin("the plugin ran too long".into())
    } else {
        Error::Plugin(format!("the plugin failed: {e}"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A module that answers every call with what the host says to `{"op":"echo"}`,
    /// written in the text format. It keeps one bump allocator and never frees.
    pub(crate) const ECHO_HOST: &str = r#"
(module
  (import "deltos" "host_call" (func $host_call (param i32 i32) (result i32)))
  (import "deltos" "host_read" (func $host_read (param i32)))
  (import "deltos" "log" (func $log (param i32 i32 i32)))
  (memory (export "memory") 2)
  (global $next (mut i32) (i32.const 1024))
  (data (i32.const 0) "{\"op\":\"echo\",\"x\":1}")
  (data (i32.const 64) "hello")
  (func $alloc (export "deltos_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $next))
    (global.set $next (i32.add (global.get $next) (local.get $len)))
    (local.get $p))
  (func (export "deltos_call") (param $ptr i32) (param $len i32) (result i64)
    (local $n i32) (local $buf i32)
    (call $log (i32.const 1) (i32.const 64) (i32.const 5))
    (local.set $n (call $host_call (i32.const 0) (i32.const 19)))
    (local.set $buf (call $alloc (local.get $n)))
    (call $host_read (local.get $buf))
    (i64.or
      (i64.shl (i64.extend_i32_u (local.get $buf)) (i64.const 32))
      (i64.extend_i32_u (local.get $n)))))
"#;

    pub(crate) struct Echo;

    impl Host for Echo {
        fn call(&mut self, op: &str, args: &Json) -> Result<Json, String> {
            Ok(json!({ "op": op, "args": args }))
        }
    }

    #[test]
    fn calls_round_trip_through_the_host() {
        let mut s = Sandbox::new(ECHO_HOST.as_bytes(), "echo", Box::new(Echo)).unwrap();
        let answer = s.call(&json!({"method": "anything"})).unwrap();
        assert_eq!(answer, json!({"op": "echo", "args": {"x": 1}}));
        // The host refusing comes back as the plugin's error.
        let mut s = Sandbox::new(ECHO_HOST.as_bytes(), "echo", Box::new(NoHost)).unwrap();
        let e = s.call(&json!({})).unwrap_err();
        assert_eq!(e.to_string(), "echo is not available to this plugin");
    }

    #[test]
    fn endless_loops_run_out_of_fuel() {
        let wasm = r#"
(module
  (memory (export "memory") 1)
  (func (export "deltos_alloc") (param i32) (result i32) (i32.const 0))
  (func (export "deltos_call") (param i32 i32) (result i64)
    (loop $l (br $l))
    (i64.const 0)))
"#;
        let mut s = Sandbox::new(wasm.as_bytes(), "loop", Box::new(NoHost)).unwrap();
        let e = s.call(&json!({})).unwrap_err();
        assert_eq!(e.to_string(), "the plugin ran too long");
    }

    #[test]
    fn memory_growth_is_capped() {
        let wasm = r#"
(module
  (memory (export "memory") 1)
  (func (export "deltos_alloc") (param i32) (result i32) (i32.const 0))
  (func (export "deltos_call") (param i32 i32) (result i64)
    ;; 5000 pages is about 312 MiB, over the cap: growth fails and returns -1.
    (if (i32.eq (memory.grow (i32.const 5000)) (i32.const -1))
      (then (unreachable)))
    (i64.const 0)))
"#;
        let mut s = Sandbox::new(wasm.as_bytes(), "grow", Box::new(NoHost)).unwrap();
        assert!(s.call(&json!({})).is_err());
    }

    #[test]
    fn bad_modules_and_responses_are_errors() {
        assert!(Sandbox::new(b"\0asm garbage", "x", Box::new(NoHost)).is_err());
        let no_exports = "(module (memory (export \"memory\") 1))";
        assert!(Sandbox::new(no_exports.as_bytes(), "x", Box::new(NoHost)).is_err());
        // A response pointing past the end of memory.
        let wasm = r#"
(module
  (memory (export "memory") 1)
  (func (export "deltos_alloc") (param i32) (result i32) (i32.const 0))
  (func (export "deltos_call") (param i32 i32) (result i64)
    (i64.const 0x7FFFFFF000000010)))
"#;
        let mut s = Sandbox::new(wasm.as_bytes(), "x", Box::new(NoHost)).unwrap();
        assert!(s.call(&json!({})).is_err());
        // An allocator returning a buffer outside memory.
        let wasm = r#"
(module
  (memory (export "memory") 1)
  (func (export "deltos_alloc") (param i32) (result i32) (i32.const -16))
  (func (export "deltos_call") (param i32 i32) (result i64) (i64.const 0)))
"#;
        let mut s = Sandbox::new(wasm.as_bytes(), "x", Box::new(NoHost)).unwrap();
        assert!(s.call(&json!({"a": 1})).is_err());
    }
}
