# Quick peek

An example panel plugin. It shows a field for a query and a Run button, runs the query
on the active connection through the app, and shows the first 200 rows. The app refuses
any statement that could write.

```sh
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown
mkdir -p ~/.config/deltos/plugins/quick-peek
cp plugin.toml ~/.config/deltos/plugins/quick-peek/
cp target/wasm32-unknown-unknown/release/quick_peek.wasm ~/.config/deltos/plugins/quick-peek/plugin.wasm
```

Restart the app, turn the plugin on in Settings > Plugins, then open it from the command
palette. See `docs/PLUGINS.md` for the interface.
