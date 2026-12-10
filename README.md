# Deltos

A native database client for PostgreSQL, MySQL, MariaDB, SQLite, DuckDB, MongoDB, Redis,
Cassandra, ScyllaDB and ClickHouse, on Windows and Linux.

[![CI](https://github.com/khaodius/deltos/actions/workflows/ci.yml/badge.svg?branch=main&event=push)](https://github.com/khaodius/deltos/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/khaodius/deltos?display_name=tag&sort=semver)](https://github.com/khaodius/deltos/releases/latest)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

![Deltos in dark mode with the Obsidian palette: the 50 million row orders table filtered to this year, two edited cells and a deleted row staged for review in the status bar, and the inspector showing an edited field beside its old value](docs/images/screenshot.png)

Deltos is written in Rust and drawn on the GPU with [GPUI](https://www.gpui.rs). It ships as
one small binary, starts in well under a second, and keeps its memory flat however big the
table you open. There is no browser engine inside it.

[Download](https://github.com/khaodius/deltos/releases/latest) ·
[Changelog](CHANGELOG.md) ·
[Build from source](#build-from-source) ·
[Themes](docs/THEMES.md)

## Databases

| Database               | Browse and filter | Edit rows | Query editor | Cancel a running query |
| ---------------------- | :---------------: | :-------: | :----------: | :--------------------: |
| PostgreSQL             | yes               | yes       | SQL          | yes                    |
| MySQL and MariaDB      | yes               | yes       | SQL          | yes                    |
| SQLite                 | yes               | yes       | SQL          | yes                    |
| DuckDB                 | yes               | yes       | SQL          | yes                    |
| MongoDB                | yes               | yes       | Shell syntax | yes                    |
| Redis and Valkey       | yes               | yes       | Commands     | yes                    |
| Cassandra and ScyllaDB | yes               | yes       | CQL          | yes                    |
| ClickHouse             | yes               | no        | SQL          | yes                    |

DuckDB also opens data files on their own: a CSV, TSV, Parquet or JSON file, a glob such as
`logs/*.parquet`, or a folder of them, each shown as a view and read in place, never loaded
whole. Leave the path empty for a scratch in-memory database.

A DuckDB query can read your other saved connections with `deltos('connection', 'statement')`,
which runs the statement there, in that database's own language, and streams the rows back.
They join with DuckDB tables, data files and each other:

```sql
SELECT c.name, sum(o.total) AS spent
FROM deltos('Shop (prod)', 'SELECT id, name FROM customers') c
JOIN 'orders/*.parquet' o ON o.customer_id = c.id
GROUP BY 1
```

The connection is named by its name or id. Each call reads through a session of its own,
opened read-only, and only statements that read are sent; Stop cancels them too. `deltos()`
runs in the statements you run, never in the table view, so a view that calls it connects
nowhere until you query it. Integers, floats, booleans and bytes keep their type; other values
arrive as text, ready for a cast such as `born::DATE`. To read another DuckDB file, `ATTACH`
it instead.

Redis shows each database's keys as tables, one per key prefix (`user:*`, `session:*`) plus
`*` for all of them, with each key's type, TTL, size and value. Keys are listed with `SCAN`,
never `KEYS`, so a database of any size opens without blocking the server. Strings, TTLs and
key names edit in place; anything else is a command in the editor, typed as for `redis-cli`.
Redis has no read-only sessions, so a read-only Redis connection is kept read-only by Deltos,
which refuses every command not known to only read. Redis Cluster is not supported yet.

Cassandra and ScyllaDB show keyspaces with their tables and materialized views. Tables page
with the server's own paging, so any part of a table of any size opens at once; rows come in
token order and cannot be sorted, and filters run with `ALLOW FILTERING`. Edits locate rows
by their whole primary key and use `IF EXISTS` and `IF NOT EXISTS`, so an edit never revives
a deleted row or overwrites a new one. Requests all go through the node you connect to, which
works through SSH tunnels, Docker and NAT; add the option `routing=cluster` to reach every
node directly. TLS is not available for Cassandra yet.

ClickHouse connects over its HTTP interface (port 8123, or 8443 with TLS) and streams each
result as it arrives, so a query of any size runs in bounded memory; Stop sends `KILL QUERY`.
ClickHouse closes a result left unread for 30 seconds (its `http_send_timeout`), so a large
result that stands still past that ends with a message, and running it again reads on.
Rows are not edited in the table view, since ClickHouse changes rows through mutations that
belong in the editor. `USE` and `SET name = value` in the editor hold for the statements that
follow, on read-only connections too.

SQL Server is next. Every driver implements the same
contract in [`deltos-data`](crates/deltos-data), so the table view, editor and shortcuts work
the same everywhere.

## Panels

![Editing a total, which marks the row in light blue, then pressing Ctrl+G on a user_id cell to open the graph on that column, zooming out across the schemas, clicking products to fly to it, and pressing Esc to return to the orders table where it was](docs/images/panels.gif)

Every part of the window is a panel: connections, the object sidebar, tables, queries,
results, the inspector, history and settings. Drag a tab to split a pane or join another
stack. Pull it past the window's edge and it becomes a window of its own, which stays under
the pointer until you let go. Drop that window on the main one, or hold it there, and it docks again. The
layout is saved and comes back on the next start.

## Graph

The graph shows the whole connection on one plane: every database or schema as an area,
every table, view and collection as a card with its columns, and a line for each foreign
key. MongoDB collections get lines too, read from field names such as `user_id`,
`authorId` or `tag_ids`. It is off until you open it: press `Ctrl+G`, use the graph button
at the top of the objects panel, or pick Show in the graph on a database, schema, table or
column header. It opens zoomed in on where you were, the column or table in front or the
one picked in the sidebar, and from there you zoom out with the wheel and click through:
click a table to fly to it, click a linked column twice to follow it to the table it
points at, double-click to open a table. `Esc`, `Ctrl+G` or Back return to the tab you came
from, scrolled where you left it. The graph is a panel like the others, so it docks, splits
and tears off into its own window. Where it was looking is saved per connection, so it
comes back to the same spot after a restart, even when tables were added around it.

Deltos reopens your last session on launch: tabs, query text, panel windows and the
connections that need no password. Layout presets arrange the panels in one click: Default,
Focus, Query, or any arrangement you save under a name.

## Command palette

Ctrl+K opens the command palette: type a few letters of an action, a tab, a connection, a
table or a Settings page and press Enter. `>` limits it to commands, `@` to tables, views and
collections, and `#` to connections. What you used recently comes first. Ctrl+P opens it on
tables.

## Large tables

Rows are fetched page by page as you scroll and kept in a cache with a fixed memory budget.
A table with 300 million rows opens as fast as one with 300. Paging uses keyset seeks where
the table has a key, so the end of a big table is as quick to reach as the start. Sorting and
filtering run in the database. Query results larger than memory spill to a temporary file
instead of filling RAM.

## Editing

Edits are staged, the way a careful client should work. Change cells in the grid or fields in
the inspector, delete rows, add new ones: each change is drawn in the grid (amber for a
changed cell, red for a deleted row, green for a new one) and nothing reaches the database
until you commit. Review shows the exact SQL, or the mongosh calls for MongoDB, and a commit
runs in one transaction where the database has them. A failed commit keeps every change
staged. If you prefer each edit to be written at once, turn on Commit edits immediately in
Settings.

Foreign key cells carry an arrow that opens the row they point to in the inspector, and the
trail leads further from there.

## Filtering

Each table has a filter bar: pick a column, an operator and a value, add more conditions and
join them with All or Any, or switch to SQL and type the WHERE yourself. The WHERE that runs
is always shown under the bar. The status bar shows where you are in the table and its total,
counts exactly when you ask, and jumps to any page or row.

## Import and export

Export a table, a filtered view or a query result to CSV, JSON, SQL or Markdown, from the
app or the [command line](#command-line). The rows
stream to disk, so the size of the table does not matter. Import CSV or JSON into a table,
matching columns by name, or run a `.sql` file.

## Command line

The same binary works without a window. `deltos query`, `export`, `import`, `objects`,
`test` and `connections` use your saved connections (by name), their keychain passwords and
SSH tunnels, or any connection link, and keep read-only connections read-only. Results
stream, so they work on tables of any size.

```sh
deltos query prod -e "SELECT id, email FROM users LIMIT 20"
deltos query app.db -f report.sql --format json -o report.json
deltos export prod public.orders --where "created_at > '2026-01-01'" -o orders.csv
deltos import staging users.csv --into users --yes
echo "SELECT count(*) FROM orders" | deltos query prod --format csv
```

Statements the app would ask about, such as `DELETE` without `WHERE` or any write on a
Production connection, need `--yes`. `deltos help` lists every option, and
`DELTOS_PASSWORD` supplies a password where there is no keychain.

## Structure

Edit columns, indexes and foreign keys in a table's Structure tab, review the exact SQL, and
apply it in one transaction on PostgreSQL and SQLite. Create, empty and drop tables from the
sidebar.

## Connecting

Paste a connection URL such as `mysql://user:pass@db.example.com:3306/shop` anywhere in the
connection form and the fields fill themselves in. Deltos also offers a URL it finds on the
clipboard. Passwords go to the system keychain, never to the settings file. When a test
fails, the form says why it most likely failed: wrong credentials, a server that only
listens on localhost, or a firewall.

A database that only listens on its own server is reached through a built-in SSH tunnel:
turn on SSH tunnel, give the SSH host (a `Host` alias from `~/.ssh/config` works) and sign in
with a key, the ssh-agent or a password. Deltos opens the tunnel on a free local port, checks
the host key against `~/.ssh/known_hosts`, reconnects when the link drops and closes it on
disconnect. No OpenSSH client is needed, and a test says whether SSH or the database failed.

Connections can be imported from DBeaver, DataGrip and TablePlus from the connection list's
menu; passwords are asked for on first connect. `deltos postgres://user@host/db`, or any
`mysql://`, `mariadb://`, `mongodb://`, `sqlite:///` or `duckdb:///` link, SQLite or DuckDB
file, or CSV, Parquet or JSON file, opens that connection directly.

## Query editor

The editor suggests tables, columns, keywords and functions as you type, aliases included.
Ctrl+Enter runs the statement at the cursor or the selection, and Ctrl+Shift+Enter runs them
all, with a result tab for each statement that returns rows and a summary of the rest. Pin a
tab to keep it through the next run. Ctrl+E draws the query plan as a tree with the costly
step marked, and Ctrl+Shift+F formats the query without touching its strings or comments.
Every statement you run is kept in a searchable history between sessions, and Ctrl+Shift+S
saves a query by name for one connection or all of them.

## Safety

Tag a connection Local, Development, Testing, Staging or Production and its color follows it:
a strip under the title bar, its tabs, the status bars and the connection list, loudest for
Production. A connection can be read-only, which refuses edits and every statement that can
change data, and turns on the server's own read-only mode as well. `UPDATE` or `DELETE`
without `WHERE`, `DROP` and `TRUNCATE` always ask first, and on Staging and Production every
write asks.

## Appearance

Deltos starts in dark mode with the Obsidian palette. Ten palettes, four light and six dark,
chosen separately, so picking System to follow the OS switches between your two. Any accent color, with an optional tint across the window. Title bar,
tab and column header styles. Density, corner radius, separators and zoom. A live preview
shows each change as you make it. The interface uses Adwaita Sans and code uses Go Mono, both
bundled; the grid uses Malgun Gothic where it is installed. You can also pick any font
installed on your system, each previewed in its own face, or load your own colors from
a [theme file](docs/THEMES.md).

## Plain-language queries

Off until you turn it on in Settings > Editor. Then the Ask panel, from the command palette,
writes a query from a question such as "revenue per product last month". It uses a model
you choose: a local one through Ollama, llama.cpp or LM Studio, or a hosted service that
speaks the OpenAI chat API, with your own key kept in the system keychain. No model ships
with Deltos. For each question it reads the live connection's schema, picks the tables that
fit, and sends their names, column types, keys and indexes (field shapes for MongoDB) with
the database's dialect named. Rows are never sent. The query opens in a query tab and runs
only when you run it, with the usual confirmations.

## Plugins

Add panels and database drivers as WebAssembly plugins. Each plugin runs in a sandbox with a cap on memory and work, stays off
until you turn it on in Settings > Plugins, and reaches only what its manifest asks for:
read-only queries on the active connection, or TCP to the servers it names. A driver
plugin that is on is offered as a database type when you add a connection. See [docs/PLUGINS.md](docs/PLUGINS.md) and the example in `examples/plugins`.

## Install

**Windows** (PowerShell):

```powershell
irm https://raw.githubusercontent.com/khaodius/deltos/main/scripts/install.ps1 | iex
```

**Linux**:

```sh
curl -fsSL https://raw.githubusercontent.com/khaodius/deltos/main/scripts/install.sh | bash
```

Both check the download against the release's `SHA256SUMS.txt`.

- **Windows**: the script installs for your user, with no admin prompt.
- **Linux**: the script uses apt or dnf where it can. Otherwise it puts the binary in
  `~/.local/bin`.

Deltos then updates itself. Each update is signed, and Deltos verifies the signature before
installing it. You can turn automatic updates off in Settings.

<details>
<summary>Packages, older versions and verifying downloads</summary>

Every [release](https://github.com/khaodius/deltos/releases/latest) has:

| Platform | Files                                         |
| -------- | --------------------------------------------- |
| Windows  | `-setup.exe` installer, portable `.zip`       |
| Linux    | `.deb`, `.rpm`, `.AppImage`, `.tar.gz`        |

To install a specific version, pass it to the script:

```sh
curl -fsSL https://raw.githubusercontent.com/khaodius/deltos/main/scripts/install.sh | bash -s -- 0.1.0
```

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/khaodius/deltos/main/scripts/install.ps1))) 0.1.0
```

From Command Prompt on Windows:

```bat
curl -fsSL https://raw.githubusercontent.com/khaodius/deltos/main/scripts/install.cmd -o install.cmd && install.cmd && del install.cmd
```

To verify a download:

```sh
sha256sum --check --ignore-missing SHA256SUMS.txt     # Linux
gh attestation verify <file> --repo khaodius/deltos  # build provenance
```

The Windows builds are not code-signed yet, so SmartScreen may warn about an unknown
publisher the first time.

</details>

## Keyboard

| Action                      | Keys               |
| --------------------------- | ------------------ |
| Run the statement at the cursor, or the selection | `Ctrl+Enter` |
| New query tab               | `Ctrl+T`           |
| Close tab                   | `Ctrl+W`           |
| Next / previous tab         | `Ctrl+Tab` / `Ctrl+Shift+Tab` |
| Search tables and views     | `Ctrl+P` (the palette, on tables) |
| Reload                      | `Ctrl+R`           |
| Sidebar / inspector         | `Ctrl+B` / `Ctrl+I` |
| Settings                    | `Ctrl+,`           |
| Zoom in / out / reset       | `Ctrl+=` / `Ctrl+-` / `Ctrl+0` |
| Reset the panel layout      | `Ctrl+Shift+0`     |
| Graph / back to the regular view | `Ctrl+G`, `Esc` in the graph |
| Graph: zoom, show everything, pan | wheel or `+` `-`, `0`, drag or arrows |
| Edit the selected cell      | `Enter` or `F2`, or double-click |
| Save / cancel an edit       | `Enter`, `Tab` or click elsewhere / `Esc` |
| Commit / review / discard staged changes | `Ctrl+S` / `Ctrl+Shift+S` / `Ctrl+Shift+Z` |
| Add a row                   | `Ctrl+Shift+N`     |
| Command palette             | `Ctrl+K` or `Ctrl+Shift+P` |
| Duplicate rows              | `Ctrl+D`           |
| Start editing with what you type | any character on a selected cell |
| Save and move down / across | `Enter` / `Tab`, `Shift+Tab` |
| Set cells to NULL or empty  | `Delete` or `Backspace` |
| Copy / with headers / paste cells | `Ctrl+C` / `Ctrl+Shift+C` / `Ctrl+V` |
| First or last row / column  | `Ctrl+↑` `Ctrl+↓` / `Ctrl+←` `Ctrl+→` |
| First / last cell           | `Ctrl+Home` / `Ctrl+End` |
| Run every statement         | `Ctrl+Shift+Enter` |
| Show suggestions            | `Ctrl+Space`       |
| Explain the statement       | `Ctrl+E`           |
| Format SQL                  | `Ctrl+Shift+F`     |
| Filter rows                 | `Ctrl+F`           |
| Save the query              | `Ctrl+Shift+S` in a query tab |
| Open the referenced row     | `Ctrl+Enter` in a table |
| Show or hide the tasks      | `Ctrl+Shift+A`     |

Every binding can be changed in Settings → Keyboard.

## Build from source

You need [Rust](https://rustup.rs) 1.88 or newer.

On Windows, you also need the Visual Studio Build Tools with the C++ workload, which brings
the Windows SDK.

On Linux, you also need the development packages for xkbcommon, Wayland, X11, fontconfig and
Vulkan:

```sh
sudo apt install pkg-config libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-xcb-dev \
  libxcb1-dev libfontconfig-dev libfreetype-dev libvulkan-dev libgbm-dev libclang-dev
```

Then:

```sh
git clone https://github.com/khaodius/deltos.git
cd deltos
cargo run --release
```

`DELTOS_DEMO=1 cargo run` opens a built-in demo database with a 50 million row table, so you
can try Deltos without a server. Edits to its rows stage and show their SQL as on a real
database; committing them is refused, since the demo keeps nothing.

## Contributing

Read [AGENTS.md](AGENTS.md) first. It covers the crate layout, the checks CI runs and how
releases are made. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains how drivers, the row
cache and the dock fit together.

## License

[Apache License 2.0](LICENSE). The bundled fonts keep their own licenses, listed in
[assets/fonts](assets/fonts/README.md).
