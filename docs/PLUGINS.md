# Plugins

A plugin is a WebAssembly module and a `plugin.toml` in a folder of its own. It adds a
panel, or a database driver. Plugins run in a sandbox inside the app: they get a fixed
amount of memory and work per call, they cannot read files, and they reach the network
or your data only through what their manifest asks for and you allow.

## Installing

Put each plugin in its own folder under `plugins`, next to `settings.toml`:

- Linux: `~/.config/deltos/plugins/<plugin>/`
- Windows: `%APPDATA%\khaodius\deltos\config\plugins\<plugin>\`

Settings > Plugins shows the folder, every plugin found in it, what each one asks for,
and why any folder was not loaded. A plugin is off until you turn it on there. Turning it
on allows what it asks for at that moment; a later version that asks for more stays off
until you turn it on again. The app reads the folder at start, so restart after you add,
change or remove a plugin.

Panel plugins then open from the command palette under their name. They dock, stack and
pop out like any other panel.

## The manifest

```toml
id = "quick-peek"          # lowercase letters, digits, - _ and .; unique
name = "Quick peek"
version = "0.1.0"
description = "Runs a read-only query on the active connection."
api = 1                    # the plugin interface it was built for
kind = "panel"             # "panel" or "driver"
entry = "plugin.wasm"      # optional; plugin.wasm when left out

[permissions]
query = true               # panels: read-only queries on the active connection
network = ["*:6379"]       # TCP to host:port; * matches any host or any port

[driver]                   # drivers only
label = "Redis"
language = "text"          # the editor's language for its queries: "sql" or "text"
default_port = 6379
```

Unknown keys are an error, so a typo does not quietly drop a permission. Manifests over
64 KiB and modules over 64 MiB are refused.

## The interface, version 1

Everything that crosses the boundary is UTF-8 JSON. The module exports:

| Export | Signature | Purpose |
| --- | --- | --- |
| `memory` | | its linear memory |
| `deltos_alloc` | `(len: i32) -> i32` | a buffer of `len` bytes for the app to write a request into |
| `deltos_call` | `(ptr: i32, len: i32) -> i64` | handles the request in the buffer; returns the response as `ptr << 32 \| len` |
| `deltos_free` | `(ptr: i32, len: i32)` | optional; the app frees each request and response with it |

A response is `{"ok": value}` or `{"error": "message"}`.

The module may import from `deltos`:

| Import | Signature | Purpose |
| --- | --- | --- |
| `log` | `(level: i32, ptr: i32, len: i32)` | writes to the app's log: 0 debug, 1 info, 2 warning, 3 error |
| `host_call` | `(ptr: i32, len: i32) -> i32` | sends `{"op": ..., ...}` to the app and returns the answer's length |
| `host_read` | `(ptr: i32)` | copies that answer into a buffer the plugin allocated |

Answers to `host_call` are `{"ok": value}` or `{"error": "message"}` too.

Each call gets a budget of about four billion instructions; a plugin that runs past it
fails that call instead of stopping the app. Memory is capped at 256 MiB, and a request
or response at 64 MiB. Each plugin instance runs on a thread of its own.

### Host calls

| `op` | Arguments | Answer | Needs |
| --- | --- | --- | --- |
| `query` | `sql`, `limit` (default 1000, at most 10000) | `{"columns": [{"name", "type"}], "rows": [[...]]}` | `query`; panels only |
| `tcp_connect` | `host`, `port`, `timeout_ms` | a socket number | a matching `network` rule |
| `tcp_write` | `socket`, `data` (base64) | `null` | |
| `tcp_read` | `socket`, `max` (at most 1 MiB), `timeout_ms` | base64, empty at the end of the stream | |
| `tcp_close` | `socket` | `null` | |

`query` runs on the connection active in the window and refuses any statement that could
write. A plugin holds at most 16 sockets; waits are capped at 60 seconds.

### Panels

The app sends `{"method": "render"}` when the panel opens and when the active
connection changes, and `{"method": "event", "id": ..., "value": ...}` when a button is
pressed or Enter is pressed in a field. Every request also carries:

- `context`: `{"connection": {"name": ..., "kind": ...}}`, or `{"connection": null}`;
- `inputs`: the current text of each field, by id.

The answer is a view: a tree of nodes the app draws in its own style.

| `type` | Fields |
| --- | --- |
| `column`, `row` | `children` |
| `heading` | `text` |
| `text` | `text`, `style`: `normal`, `muted`, `strong`, `code` or `error` |
| `button` | `id`, `label`, `primary` |
| `input` | `id`, `value`, `placeholder` |
| `table` | `columns`, `rows` (strings) |
| `divider` | |

Views are cut to 5,000 nodes, 32 levels, 1,000 table rows and 10,000 characters per text.

### Drivers

Each connection gets its own instance. The app sends:

| `method` | With | Answer |
| --- | --- | --- |
| `connect` | `config` | `{"version": "...", "schemas": bool}` |
| `namespaces` | | `[{"path": [...], "kind": "database" \| "schema" \| "keyspace"}]` |
| `objects` | `namespace` | `[{"name", "kind": "table" \| "view" \| "collection", "rows"}]` |
| `describe` | `object` | `{"columns": [{"name", "type", "nullable", "primary_key"}]}` |
| `browse` | `object`, `offset`, `limit`, `sort`, `filters` | a result |
| `count` | `object` | a number |
| `execute` | `statement`, `batch_size`, `namespace` | a result, with `cursor` while rows remain |
| `fetch` | `cursor` | `{"rows": [...], "cursor": ...}` |
| `close` | | anything |

A result is `{"columns": [{"name", "type"}], "rows": [[...]], "affected": n, "more": bool}`.
Values are JSON; `{"$base64": "..."}` is bytes, and other arrays and objects show as
JSON. An answer carries at most 10,000 rows. `config` holds the saved connection's host,
port, user, password, database and options; the password is only sent to the plugin the
connection belongs to.

## An example

[`examples/plugins/quick-peek`](../examples/plugins/quick-peek) is a complete panel in
Rust: a field, a Run button and a table of the first 200 rows.

```sh
rustup target add wasm32-unknown-unknown
cd examples/plugins/quick-peek
cargo build --release --target wasm32-unknown-unknown
```

Any language that compiles to WebAssembly works, as long as the module exports the
functions above. To try a plugin against the demo database without touching your
settings, run `DELTOS_DEMO=plugin DELTOS_PLUGINS=<folder holding plugin folders>`.
