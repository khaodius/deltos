//! An example panel plugin: a field for a query, a Run button, and the first rows of
//! the answer. It shows the whole interface a panel uses: requests from the app, a view
//! tree back, and one host call.
//!
//! Build with `cargo build --release --target wasm32-unknown-unknown`, then copy
//! `target/wasm32-unknown-unknown/release/quick_peek.wasm` to `plugin.wasm` beside
//! `plugin.toml` in a folder under the app's plugins folder.

use serde_json::{Value, json};

#[link(wasm_import_module = "deltos")]
unsafe extern "C" {
    fn log(level: i32, ptr: *const u8, len: usize);
    fn host_call(ptr: *const u8, len: usize) -> i32;
    fn host_read(ptr: *mut u8);
}

/// Most rows this panel asks for.
const LIMIT: u64 = 200;

/// A buffer the app fills with a request.
#[unsafe(no_mangle)]
pub extern "C" fn deltos_alloc(len: usize) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(len);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// Gives back a buffer from [`deltos_alloc`] or a response from [`deltos_call`].
///
/// # Safety
/// `ptr` and `len` must name a buffer this module handed out and not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn deltos_free(ptr: *mut u8, len: usize) {
    // SAFETY: the app passes back exactly what this module allocated.
    unsafe { drop(Vec::from_raw_parts(ptr, 0, len)) };
}

/// Answers one request from the app.
///
/// # Safety
/// `ptr` and `len` must name a buffer from [`deltos_alloc`] holding the request.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn deltos_call(ptr: *const u8, len: usize) -> u64 {
    // SAFETY: the app wrote `len` bytes at `ptr`, a buffer from `deltos_alloc`.
    let request = unsafe { std::slice::from_raw_parts(ptr, len) };
    let answer = match serde_json::from_slice::<Value>(request) {
        Ok(r) => json!({ "ok": handle(&r) }),
        Err(e) => json!({ "error": format!("bad request: {e}") }),
    };
    let mut out = serde_json::to_vec(&answer)
        .unwrap_or_default()
        .into_boxed_slice();
    let (out_ptr, out_len) = (out.as_mut_ptr(), out.len());
    std::mem::forget(out);
    ((out_ptr as u64) << 32) | out_len as u64
}

fn handle(request: &Value) -> Value {
    let sql = request["inputs"]["sql"].as_str().unwrap_or("").to_owned();
    let connection = &request["context"]["connection"];
    let mut body = vec![
        json!({"type": "heading", "text": "Quick peek"}),
        match connection["name"].as_str() {
            Some(name) => json!({"type": "text", "style": "muted",
                "text": format!("On {name}. Only statements that read are run.")}),
            None => json!({"type": "text", "style": "muted",
                "text": "Open a connection to run a query."}),
        },
        json!({"type": "row", "children": [
            {"type": "input", "id": "sql", "value": sql, "placeholder": "SELECT …"},
            {"type": "button", "id": "run", "label": "Run", "primary": true},
        ]}),
    ];
    let run = request["method"] == "event" && matches!(request["id"].as_str(), Some("run" | "sql"));
    if run && !sql.trim().is_empty() {
        body.push(json!({"type": "divider"}));
        body.push(match query(&sql) {
            Ok(result) => table(&result),
            Err(e) => json!({"type": "text", "style": "error", "text": e}),
        });
    }
    json!({"type": "column", "children": body})
}

/// Runs `sql` through the app, which refuses anything that could write.
fn query(sql: &str) -> Result<Value, String> {
    say(1, &format!("running {} bytes of SQL", sql.len()));
    let answer = ask(&json!({"op": "query", "sql": sql, "limit": LIMIT}))?;
    match answer.get("ok") {
        Some(v) => Ok(v.clone()),
        None => Err(answer["error"]
            .as_str()
            .unwrap_or("the query failed")
            .to_owned()),
    }
}

fn table(result: &Value) -> Value {
    let columns: Vec<String> = result["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| c["name"].as_str().unwrap_or("").to_owned())
        .collect();
    let rows: Vec<Vec<String>> = result["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            r.as_array()
                .into_iter()
                .flatten()
                .map(|c| match c {
                    Value::Null => "NULL".to_owned(),
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .collect();
    let note = format!("{} rows", rows.len());
    json!({"type": "column", "children": [
        {"type": "table", "columns": columns, "rows": rows},
        {"type": "text", "style": "muted", "text": note},
    ]})
}

fn ask(request: &Value) -> Result<Value, String> {
    let bytes = serde_json::to_vec(request).map_err(|e| e.to_string())?;
    // SAFETY: the host reads `bytes` during the call and writes exactly the answer's
    // length, which it returned, into `buf`.
    let answer = unsafe {
        let len = host_call(bytes.as_ptr(), bytes.len());
        if len < 0 {
            return Err("the app refused the request".into());
        }
        let mut buf = vec![0u8; len as usize];
        host_read(buf.as_mut_ptr());
        buf
    };
    serde_json::from_slice(&answer).map_err(|e| e.to_string())
}

fn say(level: i32, message: &str) {
    // SAFETY: the host only reads `message` during the call.
    unsafe { log(level, message.as_ptr(), message.len()) };
}
