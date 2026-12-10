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
on allows what it asks for at that moment, for that version in that folder: a new version,
or another copy with the same id, stays off until you turn it on again. Linked folders,
and modules or manifests that are links, are not loaded. The app reads the folder at start, so restart after you add,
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

Each call gets a budget of about a billion instructions, a few seconds of work, and
must finish within two minutes counting the time host calls wait. Host calls and log
lines cost from the same budget, by size. A plugin that runs past either fails that call
instead of stopping the app. Memory is capped at 256 MiB, a request at 64 MiB, and a
response at 4 MiB for panels and 64 MiB for drivers. At most 100 log lines are kept per
call. Each plugin instance runs on a thread of its own, and stops when its panel closes or
it is turned off.

### Host calls

| `op` | Arguments | Answer | Needs |
| --- | --- | --- | --- |
| `query` | `sql`, `limit` (default 1000, at most 10000) | `{"columns": [{"name", "type"}], "rows": [[...]], "truncated": bool}` | `query`; panels only |
| `tcp_connect` | `host`, `port`, `timeout_ms` | `{"socket": n}` | a matching `network` rule |
| `tcp_write` | `socket`, `data` (base64) | `{"written": n}` | |
| `tcp_read` | `socket`, `max` (at most 1 MiB), `timeout_ms` | `{"data": base64, "eof": bool}`, with `"timeout": true` when nothing came | |
| `tcp_close` | `socket` | `null` | |

`query` runs on the connection active in the window and refuses any statement that could
write. On PostgreSQL, MySQL and SQLite it also runs on a separate connection opened
read-only, so the server refuses writes as well. It stops after 30 seconds, and after
about 16 MiB of cells, with `truncated` set.

A plugin holds at most 16 sockets; waits are capped at 60 seconds. A rule that names a
host does not reach addresses on this computer or a private network, whatever the name
resolves to; a rule with an address, `localhost` or `*` goes where it says.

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

A driver plugin that is on shows as a database type in the connection form, under its
`label`, with its `default_port` as the port's placeholder. Its connections open, browse
and run queries like a built-in driver's. Turning the plugin off closes them; they stay
saved, and their form shows the plugin as off until it is on again. Plugin connections
have no SSH tunnel, since the plugin reaches only the servers its manifest names. A
password kept for a connection is not sent to a different driver: pointing a saved
connection at another plugin asks for it again.

Each connection gets its own instance. The app sends:

| `method` | With | Answer |
| --- | --- | --- |
| `connect` | `config` | `{"version": "...", "schemas": bool}` |
| `namespaces` | | `[{"path": [...], "kind": "database" \| "schema" \| "keyspace"}]` |
| `objects` | `namespace` | `[{"name", "kind": "table" \| "view" \| "collection", "rows"}]` |
| `describe` | `object` | `{"columns": [{"name", "type", "nullable", "primary_key"}]}` |
| `browse` | `object`, `offset`, `limit`, `sort` | a result |
| `count` | `object` | a number |
| `execute` | `statement`, `batch_size`, `namespace` | a result, with `cursor` while rows remain |
| `fetch` | `cursor` | `{"rows": [...], "cursor": ...}` |
| `close` | | anything |

A result is `{"columns": [{"name", "type"}], "rows": [[...]], "affected": n, "more": bool}`.
Values are JSON; `{"$base64": "..."}` is bytes, and other arrays and objects show as
JSON. An answer carries at most 10,000 rows. Filtering a plugin's tables is not part of
version 1, so filtered views of them say so. `config` holds the saved connection's host,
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
