//! The connection list and the form behind it: saved connections on the left, the
//! selected one's settings on the right. Passwords go to the system keychain, never to
//! the settings file.

use deltos_data::{ConnectionConfig, DriverKind, SshAuth, SshTunnel, TlsMode};
use deltos_settings::{ConnectionTag, PanelKind, SafeMode, SavedConnection};
use gpui::{
    AnyElement, App, AppContext, Context, Entity, FontWeight, IntoElement, MouseButton, Render,
    SharedString, Subscription, Window, div, prelude::*, px,
};

use crate::state::{AppState, ConnectState, DEMO_ID, StateEvent, fill_secrets, open_connection};
use crate::theme::{Theme, color, theme};
use crate::ui::environment;
use crate::ui::icons::{Icon, icon};
use crate::ui::import::{ImportEvent, ImportView};
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::vault_export::{VaultExportEvent, VaultExportView};
use crate::ui::{
    ButtonStyle, MenuItem, Tooltip, button, caption, dot, empty_state, field, icon_button, menu,
    segmented, switch,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Selected {
    New,
    Saved(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenMenu {
    Tag,
    /// The list's menu: importing.
    More,
}

/// The result of the last Test press.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Test {
    Running,
    /// The server's version, how long the connection took in milliseconds, and whether
    /// it went through an SSH tunnel.
    Passed(String, u128, bool),
    Failed(String),
}

struct Form {
    kind: DriverKind,
    /// For [`DriverKind::Plugin`], the driver plugin's id.
    plugin: Option<String>,
    tag: ConnectionTag,
    tls: TlsMode,
    save_password: bool,
    read_only: bool,
    safe_mode: SafeMode,
    name: Entity<TextInput>,
    url: Entity<TextInput>,
    host: Entity<TextInput>,
    port: Entity<TextInput>,
    user: Entity<TextInput>,
    password: Entity<TextInput>,
    database: Entity<TextInput>,
    ssh_enabled: bool,
    ssh_auth: SshAuth,
    ssh_host: Entity<TextInput>,
    ssh_port: Entity<TextInput>,
    ssh_user: Entity<TextInput>,
    ssh_key: Entity<TextInput>,
    ssh_secret: Entity<TextInput>,
    /// MongoDB: the `authSource`, `replicaSet` and `tlsCAFile` URL options, and whether
    /// the host is an SRV record (`mongodb+srv://`).
    mongo_auth_source: Entity<TextInput>,
    mongo_replica_set: Entity<TextInput>,
    mongo_ca_file: Entity<TextInput>,
    mongo_srv: bool,
    /// Driver options of the selected connection that no field shows, kept as they are.
    other_options: Vec<(String, String)>,
}

/// The MongoDB URL options the form has fields for, as the driver spells them.
const MONGO_OPTIONS: [&str; 3] = ["authSource", "replicaSet", "tlsCAFile"];

pub struct ConnectionsPanel {
    state: Entity<AppState>,
    selected: Option<Selected>,
    form: Form,
    menu: Option<OpenMenu>,
    test: Option<Test>,
    error: Option<String>,
    /// What the form did with a pasted URL, shown under the URL field.
    notice: Option<SharedString>,
    /// What `~/.ssh/config` says about the SSH host, shown under it.
    ssh_note: Option<SharedString>,
    /// A database URL found on the clipboard when a new connection was started.
    clipboard_url: Option<String>,
    /// Text the form put into the URL and host fields itself, so their change handlers
    /// leave it alone.
    ignore_url: Option<String>,
    ignore_host: Option<String>,
    /// The field lengths before the last change, to tell a paste from typing.
    url_len: usize,
    host_len: usize,
    /// Connections from other tools, shown instead of the form while it is open.
    import: Option<(Entity<ImportView>, Subscription)>,
    /// The encrypted export pane, in place of the form.
    export: Option<(Entity<VaultExportView>, Subscription)>,
    _subs: Vec<Subscription>,
}

impl ConnectionsPanel {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let input = |placeholder: &'static str, cx: &mut Context<Self>| {
            cx.new(|cx| TextInput::new(placeholder, cx))
        };
        let form = Form {
            kind: DriverKind::Postgres,
            plugin: None,
            tag: ConnectionTag::None,
            tls: TlsMode::Prefer,
            save_password: true,
            read_only: false,
            safe_mode: SafeMode::Auto,
            name: input("My database", cx),
            url: input("Paste a connection URL to fill in the form", cx),
            host: input("localhost", cx),
            port: input("5432", cx),
            user: input("postgres", cx),
            password: cx.new(|cx| TextInput::new("Password", cx).masked()),
            database: input("postgres", cx),
            ssh_enabled: false,
            ssh_auth: SshAuth::Key,
            ssh_host: input("Host alias from ~/.ssh/config, or an address", cx),
            ssh_port: input("22", cx),
            ssh_user: input("From ~/.ssh/config, or your login", cx),
            ssh_key: input("IdentityFile from ~/.ssh/config, or ~/.ssh/id_ed25519", cx),
            ssh_secret: cx.new(|cx| TextInput::new("Key passphrase, if it has one", cx).masked()),
            mongo_auth_source: input("The database, or admin", cx),
            mongo_replica_set: input("Found by the driver", cx),
            mongo_ca_file: input("System certificates", cx),
            mongo_srv: false,
            other_options: Vec::new(),
        };
        let mut subs = vec![cx.subscribe(&state, |_, _, e, cx| {
            if matches!(
                e,
                StateEvent::Sessions | StateEvent::Settings | StateEvent::ActiveSession
            ) {
                cx.notify();
            }
        })];
        for input in [
            &form.name,
            &form.port,
            &form.user,
            &form.password,
            &form.database,
            &form.ssh_port,
            &form.ssh_user,
            &form.ssh_key,
            &form.ssh_secret,
            &form.mongo_auth_source,
            &form.mongo_replica_set,
            &form.mongo_ca_file,
        ] {
            subs.push(cx.subscribe(input, |this, _, e, cx| match e {
                InputEvent::Submit => this.save(true, cx),
                InputEvent::Changed => this.edited(cx),
                InputEvent::Cancel => {}
            }));
        }
        // The SSH host may be an alias; say what ~/.ssh/config makes of it.
        subs.push(cx.subscribe(&form.ssh_host, |this, _, e, cx| match e {
            InputEvent::Changed => {
                this.describe_ssh_host(cx);
                this.edited(cx);
            }
            InputEvent::Submit => this.save(true, cx),
            InputEvent::Cancel => {}
        }));
        // A URL or `host:port` pasted into the host field is split into the fields.
        subs.push(cx.subscribe(&form.host, |this, input, e, cx| match e {
            InputEvent::Changed => {
                let text = input.read(cx).text().to_owned();
                let pasted = text.len() > this.host_len + 1;
                this.host_len = text.len();
                if this.ignore_host.take().is_some_and(|t| t == text) || !pasted {
                    this.edited(cx);
                    return;
                }
                if text.contains("://") {
                    this.apply_url(&text, cx);
                } else if let Some((host, port)) = split_host_port(&text) {
                    this.set_field(Field::Host, host, cx);
                    this.set_field(Field::Port, port.to_string(), cx);
                }
                this.edited(cx);
            }
            InputEvent::Submit => this.save(true, cx),
            InputEvent::Cancel => {}
        }));
        // A pasted URL fills in the form; Enter does the same for a typed one, then
        // connects.
        subs.push(cx.subscribe(&form.url, |this, input, e, cx| match e {
            InputEvent::Changed => {
                let text = input.read(cx).text().to_owned();
                let pasted = text.len() > this.url_len + 1;
                this.url_len = text.len();
                if this.ignore_url.take().is_some_and(|t| t == text) {
                    this.edited(cx);
                    return;
                }
                if text.trim().is_empty() {
                    this.notice = None;
                } else if pasted {
                    this.apply_url(&text, cx);
                } else if let Some(kind) = deltos_drivers::kind_from_url(&text) {
                    this.set_kind(kind, cx);
                }
                this.edited(cx);
            }
            InputEvent::Submit => {
                let text = input.read(cx).text().to_owned();
                if !text.trim().is_empty() {
                    this.apply_url(&text, cx);
                }
                this.save(true, cx);
            }
            InputEvent::Cancel => {}
        }));
        let mut this = Self {
            state,
            selected: None,
            form,
            menu: None,
            test: None,
            error: None,
            notice: None,
            ssh_note: None,
            clipboard_url: None,
            ignore_url: None,
            ignore_host: None,
            url_len: 0,
            host_len: 0,
            import: None,
            export: None,
            _subs: subs,
        };
        if this.state.read(cx).settings.connections.is_empty() {
            this.select(Some(Selected::New), cx);
        }
        this
    }

    /// After any edit: the last test no longer applies, and the name the connection
    /// would get follows the fields.
    fn edited(&mut self, cx: &mut Context<Self>) {
        self.test = None;
        let name = self.auto_name(cx);
        self.form
            .name
            .update(cx, |i, cx| i.set_placeholder(name, cx));
        cx.notify();
    }

    fn set_field(&mut self, field: Field, text: impl Into<String>, cx: &mut Context<Self>) {
        let text = text.into();
        let input = match field {
            Field::Url => {
                self.url_len = text.len();
                self.ignore_url = Some(text.clone());
                &self.form.url
            }
            Field::Host => {
                self.host_len = text.len();
                self.ignore_host = Some(text.clone());
                &self.form.host
            }
            Field::Port => &self.form.port,
            Field::User => &self.form.user,
            Field::Password => &self.form.password,
            Field::Database => &self.form.database,
        };
        input.update(cx, |i, cx| i.set_text(text, cx));
    }

    /// Fills the form from a connection URL. A URL the fields can hold whole is cleared
    /// once it is split; one with options, several hosts or SRV lookup is kept, as it
    /// is what the driver will use, and the fields show what it points at. Returns
    /// whether the text was a URL.
    fn apply_url(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let text = text.trim();
        let Ok((kind, config)) = deltos_drivers::parse_url(text) else {
            // A plugin's connections take URLs of their own, which go to it as they are.
            if self.form.kind != DriverKind::Plugin {
                self.notice = Some("That is not a connection URL Deltos knows.".into());
            }
            return false;
        };
        let lossless = url_fits_fields(kind, text, &config);
        self.set_kind(kind, cx);
        self.set_field(Field::Host, config.host.clone(), cx);
        self.set_field(
            Field::Port,
            config.port.map(|p| p.to_string()).unwrap_or_default(),
            cx,
        );
        self.set_field(Field::User, config.user.clone(), cx);
        if let Some(password) = config.password.clone() {
            self.set_field(Field::Password, password, cx);
        }
        self.set_field(Field::Database, config.database.clone(), cx);
        self.form.tls = config.tls;
        self.set_options(kind, &config.options, text, cx);
        if lossless {
            self.set_field(Field::Url, String::new(), cx);
            self.notice = Some("Filled in from the URL.".into());
        } else {
            self.set_field(Field::Url, text.to_owned(), cx);
            self.notice = Some(
                "The URL is kept because it has settings the fields can't hold. The fields show where it connects."
                    .into(),
            );
        }
        self.clipboard_url = None;
        self.edited(cx);
        true
    }

    /// Picks the driver plugin `id` as the connection's database type.
    fn set_plugin(&mut self, id: String, cx: &mut Context<Self>) {
        self.form.plugin = Some(id);
        self.set_kind(DriverKind::Plugin, cx);
    }

    fn set_kind(&mut self, kind: DriverKind, cx: &mut Context<Self>) {
        self.form.kind = kind;
        if kind != DriverKind::Plugin {
            self.form.plugin = None;
        }
        let plugin_port = self
            .form
            .plugin
            .as_deref()
            .filter(|_| kind == DriverKind::Plugin)
            .and_then(|id| crate::plugins::find(id, cx))
            .and_then(|p| p.manifest.driver.as_ref()?.default_port);
        let (port, user, database) = match kind {
            DriverKind::Postgres => ("5432", "postgres", "postgres"),
            DriverKind::Mysql => ("3306", "root", "optional"),
            DriverKind::Sqlite => ("", "", "/path/to/file.db"),
            DriverKind::Duckdb => ("", "", "file.duckdb, data.parquet, a folder, or empty"),
            DriverKind::Mongodb => ("27017", "optional", "admin"),
            DriverKind::Redis => ("6379", "optional", "0"),
            DriverKind::Cassandra => ("9042", "optional", "keyspace, optional"),
            DriverKind::Clickhouse => ("8123", "default", "default"),
            DriverKind::Mssql => ("1433", "sa", "master"),
            _ => ("", "", ""),
        };
        let port: SharedString = kind
            .default_port()
            .or(plugin_port)
            .map_or_else(|| port.into(), |p| p.to_string().into());
        self.form
            .port
            .update(cx, |i, cx| i.set_placeholder(port, cx));
        self.form
            .user
            .update(cx, |i, cx| i.set_placeholder(user, cx));
        self.form
            .database
            .update(cx, |i, cx| i.set_placeholder(database, cx));
        cx.notify();
    }

    /// With a tunnel the host is the database's address on the SSH server, which is
    /// usually the server's own loopback.
    fn set_ssh_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        self.form.ssh_enabled = on;
        let placeholder = if on { "127.0.0.1" } else { "localhost" };
        self.form
            .host
            .update(cx, |i, cx| i.set_placeholder(placeholder, cx));
        self.edited(cx);
    }

    fn set_ssh_auth(&mut self, auth: SshAuth, cx: &mut Context<Self>) {
        self.form.ssh_auth = auth;
        let placeholder = match auth {
            SshAuth::Key => "Key passphrase, if it has one",
            SshAuth::Password => "SSH password",
            SshAuth::Agent => "",
        };
        self.form
            .ssh_secret
            .update(cx, |i, cx| i.set_placeholder(placeholder, cx));
        cx.notify();
    }

    /// Notes what `~/.ssh/config` has for the SSH host, so an alias shows where it goes.
    fn describe_ssh_host(&mut self, cx: &mut Context<Self>) {
        let alias = self.form.ssh_host.read(cx).text().trim().to_owned();
        self.ssh_note = None;
        if alias.is_empty() {
            return;
        }
        let file = deltos_ssh::config::lookup(&alias);
        if file == deltos_ssh::config::HostConfig::default() {
            return;
        }
        let mut parts = Vec::new();
        let host = file.hostname.clone().unwrap_or_else(|| alias.clone());
        let user = file
            .user
            .clone()
            .map(|u| format!("{u}@"))
            .unwrap_or_default();
        let port = file.port.map(|p| format!(":{p}")).unwrap_or_default();
        parts.push(format!("{user}{host}{port}"));
        if let Some(key) = file.identity_files.first() {
            parts.push(format!("key {key}"));
        }
        if let Some(jump) = &file.proxy_jump {
            parts.push(format!("ProxyJump {jump} is not supported and is skipped"));
        }
        self.ssh_note = Some(format!("From ~/.ssh/config: {}", parts.join(", ")).into());
    }

    /// Fills the form from a saved connection, or empties it for a new one.
    fn select(&mut self, selected: Option<Selected>, cx: &mut Context<Self>) {
        self.import = None;
        self.export = None;
        let saved = match &selected {
            Some(Selected::Saved(id)) => self.state.read(cx).saved_or_unsaved(id).cloned(),
            _ => None,
        };
        let c = saved.unwrap_or_default();
        self.form
            .name
            .update(cx, |i, cx| i.set_text(c.name.clone(), cx));
        self.set_field(Field::Url, c.config.url.clone().unwrap_or_default(), cx);
        self.set_field(Field::Host, c.config.host.clone(), cx);
        self.set_field(
            Field::Port,
            c.config.port.map(|p| p.to_string()).unwrap_or_default(),
            cx,
        );
        self.set_field(Field::User, c.config.user.clone(), cx);
        // An unsaved connection's password is only in memory; the form shows it so that
        // saving can keep it.
        self.set_field(
            Field::Password,
            c.config.password.clone().unwrap_or_default(),
            cx,
        );
        self.form
            .password
            .update(cx, |i, cx| i.set_masked(true, cx));
        self.set_field(Field::Database, c.config.database.clone(), cx);
        let ssh = &c.config.ssh;
        self.set_ssh_enabled(ssh.enabled, cx);
        self.form.ssh_auth = ssh.auth;
        for (input, text) in [
            (&self.form.ssh_host, ssh.host.clone()),
            (
                &self.form.ssh_port,
                ssh.port.map(|p| p.to_string()).unwrap_or_default(),
            ),
            (&self.form.ssh_user, ssh.user.clone()),
            (&self.form.ssh_key, ssh.key_path.clone()),
            (&self.form.ssh_secret, String::new()),
        ] {
            input.update(cx, |i, cx| i.set_text(text, cx));
        }
        self.form
            .ssh_secret
            .update(cx, |i, cx| i.set_masked(true, cx));
        self.set_ssh_auth(ssh.auth, cx);
        self.describe_ssh_host(cx);
        let srv_url = c.config.url.as_deref().unwrap_or("");
        self.set_options(c.kind, &c.config.options, srv_url, cx);
        self.form.tag = c.tag;
        self.form.tls = c.config.tls;
        self.form.save_password = c.save_password;
        self.form.read_only = c.read_only;
        self.form.safe_mode = c.safe_mode;
        self.form.plugin = c.config.plugin.clone();
        self.set_kind(c.kind, cx);
        // A new connection offers a database URL that is on the clipboard.
        self.clipboard_url = (selected == Some(Selected::New))
            .then(|| cx.read_from_clipboard().and_then(|c| c.text()))
            .flatten()
            .map(|t| t.trim().to_owned())
            .filter(|t| {
                t.len() < 4096
                    && t.contains("://")
                    && deltos_drivers::kind_from_url(t).is_some()
                    && deltos_drivers::parse_url(t).is_ok()
            });
        self.selected = selected;
        self.test = None;
        self.error = None;
        self.notice = None;
        self.menu = None;
        cx.notify();
    }

    /// Shows driver `options` in the fields that hold them and keeps the rest. `url` is
    /// the connection URL, if any, which says whether the host is an SRV record.
    fn set_options(
        &mut self,
        kind: DriverKind,
        options: &[(String, String)],
        url: &str,
        cx: &mut Context<Self>,
    ) {
        let mongo = kind == DriverKind::Mongodb;
        let (known, other) = split_options(kind, options);
        for (input, key) in [
            (&self.form.mongo_auth_source, "authSource"),
            (&self.form.mongo_replica_set, "replicaSet"),
            (&self.form.mongo_ca_file, "tlsCAFile"),
        ] {
            let value = known
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            input.update(cx, |i, cx| i.set_text(value, cx));
        }
        self.form.mongo_srv = mongo
            && (url.trim().to_ascii_lowercase().starts_with("mongodb+srv")
                || known.iter().any(|(k, v)| k == "srv" && v == "true"));
        self.form.other_options = other;
    }

    /// The name a connection gets when the Name field is left empty.
    fn auto_name(&self, cx: &App) -> String {
        let text = |i: &Entity<TextInput>| i.read(cx).text().trim().to_owned();
        let f = &self.form;
        let (url, host, database) = (text(&f.url), text(&f.host), text(&f.database));
        match f.kind {
            kind if kind.is_file() && !database.is_empty() => database
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(kind.label())
                .to_owned(),
            _ if f.ssh_enabled && !text(&f.ssh_host).is_empty() && !database.is_empty() => {
                format!("{database} on {}", text(&f.ssh_host))
            }
            _ if f.ssh_enabled && !text(&f.ssh_host).is_empty() => text(&f.ssh_host),
            _ if url.is_empty() && !host.is_empty() && !database.is_empty() => {
                format!("{database} on {host}")
            }
            _ if url.is_empty() && !host.is_empty() => host,
            kind => crate::plugins::kind_name(kind, f.plugin.as_deref(), cx),
        }
    }

    /// The form as a saved connection; the password is only in the returned config.
    fn build(&self, cx: &App) -> Result<SavedConnection, String> {
        let text = |i: &Entity<TextInput>| i.read(cx).text().trim().to_owned();
        let f = &self.form;
        let port = match text(&f.port) {
            p if p.is_empty() => None,
            p => Some(
                p.parse::<u16>()
                    .map_err(|_| format!("“{p}” is not a port number."))?,
            ),
        };
        let url = Some(text(&f.url)).filter(|u| !u.is_empty());
        let host = text(&f.host);
        let database = text(&f.database);
        if f.kind == DriverKind::Plugin && f.plugin.is_none() {
            return Err("Choose a database type.".into());
        }
        if url.is_none() && f.kind == DriverKind::Sqlite && database.is_empty() {
            return Err("Give the path of the database file.".into());
        }
        let ssh_port = match text(&f.ssh_port) {
            p if p.is_empty() => None,
            p => Some(
                p.parse::<u16>()
                    .map_err(|_| format!("“{p}” is not an SSH port number."))?,
            ),
        };
        // A plugin may reach only the servers its manifest names, not the tunnel's port.
        let tunnel = f.ssh_enabled && !f.kind.is_file() && f.kind != DriverKind::Plugin;
        if tunnel && text(&f.ssh_host).is_empty() {
            return Err("Give the SSH host, or turn the SSH tunnel off.".into());
        }
        let ssh_secret = f.ssh_secret.read(cx).text().to_owned();
        let mut name = text(&f.name);
        if name.is_empty() {
            name = self.auto_name(cx);
        }
        let password = f.password.read(cx).text().to_owned();
        let mut options = f.other_options.clone();
        if f.kind == DriverKind::Mongodb {
            for (input, key) in [
                (&f.mongo_auth_source, "authSource"),
                (&f.mongo_replica_set, "replicaSet"),
                (&f.mongo_ca_file, "tlsCAFile"),
            ] {
                let value = text(input);
                if !value.is_empty() {
                    options.push((key.to_owned(), value));
                }
            }
            if f.mongo_srv {
                options.push(("srv".to_owned(), "true".to_owned()));
            }
        }
        let settings = &self.state.read(cx).settings;
        let id = match &self.selected {
            Some(Selected::Saved(id)) => id.clone(),
            _ => settings.new_connection_id(&name),
        };
        let plugin = f.plugin.clone().filter(|_| f.kind == DriverKind::Plugin);
        Ok(SavedConnection {
            id,
            name,
            kind: f.kind,
            config: ConnectionConfig {
                host,
                port,
                user: text(&f.user),
                password: (!password.is_empty()).then_some(password),
                database,
                tls: f.tls,
                url,
                options,
                ssh: SshTunnel {
                    enabled: tunnel,
                    host: text(&f.ssh_host),
                    port: ssh_port,
                    user: text(&f.ssh_user),
                    auth: f.ssh_auth,
                    key_path: text(&f.ssh_key),
                    secret: (!ssh_secret.is_empty() && f.ssh_auth != SshAuth::Agent)
                        .then_some(ssh_secret),
                },
                plugin,
            },
            tag: f.tag,
            save_password: f.save_password,
            read_only: f.read_only,
            safe_mode: f.safe_mode,
        })
    }

    fn save(&mut self, connect: bool, cx: &mut Context<Self>) {
        let saved = match self.build(cx) {
            Ok(s) => s,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        self.error = None;
        let id = saved.id.clone();
        self.state.update(cx, |s, cx| {
            // Read-only is enforced by the session, so an open one changes by reconnecting.
            let reconnect = s
                .session(&id)
                .is_some_and(|open| open.read_only != saved.read_only);
            s.save_connection(saved.clone(), cx);
            if connect || reconnect {
                if s.session(&id).is_some() {
                    s.disconnect(&id, cx);
                }
                // What the form has is used as it is; only what it leaves empty comes
                // from the keychain, so a keychain write still on its way does not matter.
                s.connect(&id, cx);
            }
        });
        self.selected = Some(Selected::Saved(id));
        self.clipboard_url = None;
        cx.notify();
    }

    /// Shows the import pane, looking in the usual places, or asking for a file.
    fn open_import(&mut self, scan: bool, cx: &mut Context<Self>) {
        let state = self.state.clone();
        let view = cx.new(|cx| ImportView::new(state, scan, cx));
        if !scan {
            view.update(cx, |v, cx| v.choose_file(cx));
        }
        let sub = cx.subscribe(&view, |this, _, e: &ImportEvent, cx| match e {
            ImportEvent::Close { added } => {
                let added = *added;
                this.select(None, cx);
                if added > 0 {
                    this.notice = Some(
                        match added {
                            1 => "Added 1 connection.".to_owned(),
                            n => format!("Added {n} connections."),
                        }
                        .into(),
                    );
                }
                cx.notify();
            }
        });
        self.menu = None;
        self.selected = None;
        self.export = None;
        self.import = Some((view, sub));
        cx.notify();
    }

    /// Shows the pane that exports connections to an encrypted file.
    fn open_export(&mut self, cx: &mut Context<Self>) {
        let view = cx.new(|cx| VaultExportView::new(&self.state, cx));
        let sub = cx.subscribe(&view, |this, _, e: &VaultExportEvent, cx| match e {
            VaultExportEvent::Close { wrote } => {
                let wrote = wrote.clone();
                this.select(None, cx);
                if let Some(path) = wrote {
                    this.notice = Some(format!("Exported to {}.", path.display()).into());
                }
                cx.notify();
            }
        });
        self.menu = None;
        self.selected = None;
        self.import = None;
        self.export = Some((view, sub));
        cx.notify();
    }

    fn test(&mut self, cx: &mut Context<Self>) {
        let saved = match self.build(cx) {
            Ok(s) => s,
            Err(e) => {
                self.test = Some(Test::Failed(e));
                cx.notify();
                return;
            }
        };
        self.test = Some(Test::Running);
        let kind = saved.kind;
        // A saved connection tests with its saved passwords when the fields are empty,
        // unless the form now points it at another driver plugin.
        let same = self
            .state
            .read(cx)
            .saved_or_unsaved(&saved.id)
            .is_none_or(|old| {
                crate::plugins::same_driver(
                    (old.kind, old.config.plugin.as_deref()),
                    (saved.kind, saved.config.plugin.as_deref()),
                )
            });
        let filled = (matches!(self.selected, Some(Selected::Saved(_))) && same)
            .then(|| fill_secrets(saved.clone(), cx));
        let config = saved.config;
        cx.spawn(async move |this, cx| {
            let config = match filled {
                Some(f) => f.await,
                None => config,
            };
            let Ok(attempt) = cx.update(|cx| open_connection(kind, config, cx)) else {
                return;
            };
            let started = std::time::Instant::now();
            let result = attempt.await;
            let took = started.elapsed().as_millis();
            this.update(cx, |this, cx| {
                this.test = Some(match result {
                    Ok(opened) => {
                        let conn = opened.conn;
                        let version = conn.server_version();
                        let tunnel = opened.tunnel;
                        let tunneled = tunnel.is_some();
                        let net = cx.global::<crate::net::Net>();
                        net.spawn(async move {
                            conn.close().await;
                            drop(conn);
                            if let Some(t) = tunnel.and_then(std::sync::Arc::into_inner) {
                                t.close().await;
                            }
                        });
                        Test::Passed(version, took, tunneled)
                    }
                    Err(e) => Test::Failed(e),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn list(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let s = self.state.read(cx);
        let mut rows = div().flex().flex_col().gap(px(1.)).px(px(6.));
        let mut entries: Vec<(String, SharedString, SharedString, ConnectionTag, bool)> = s
            .settings
            .connections
            .iter()
            .map(|c| {
                let target = c.config.url.clone().unwrap_or_else(|| match c.kind {
                    kind if kind.is_file() => c.config.database.clone(),
                    _ => format!(
                        "{}{}{}",
                        if c.config.host.is_empty() {
                            "localhost"
                        } else {
                            &c.config.host
                        },
                        c.config.port.map(|p| format!(":{p}")).unwrap_or_default(),
                        if c.config.database.is_empty() {
                            String::new()
                        } else {
                            format!("/{}", c.config.database)
                        }
                    ),
                });
                // Through a tunnel the host is on the SSH server, so name the server.
                let target = if c.config.ssh.enabled && !c.kind.is_file() {
                    match c.config.database.as_str() {
                        "" => format!("via SSH {}", c.config.ssh.host),
                        db => format!("{db} via SSH {}", c.config.ssh.host),
                    }
                } else {
                    target
                };
                (
                    c.id.clone(),
                    c.name.clone().into(),
                    format!(
                        "{} · {}",
                        crate::plugins::kind_name(c.kind, c.config.plugin.as_deref(), cx),
                        target
                    )
                    .into(),
                    c.tag,
                    c.read_only,
                )
            })
            .collect();
        // Connections opened from a link, until they are saved.
        entries.extend(s.unsaved.iter().map(|u| {
            let target = match u.kind {
                kind if kind.is_file() => u.config.database.clone(),
                _ => format!(
                    "{}{}",
                    u.config.host,
                    u.config.port.map(|p| format!(":{p}")).unwrap_or_default()
                ),
            };
            (
                u.id.clone(),
                u.name.clone().into(),
                format!("Not saved · {} · {target}", u.kind.label()).into(),
                u.tag,
                u.read_only,
            )
        }));
        entries.insert(
            0,
            (
                DEMO_ID.to_owned(),
                "Demo".into(),
                "Built-in sample data · 50M rows".into(),
                ConnectionTag::Local,
                false,
            ),
        );
        for (id, name, detail, env, read_only) in entries {
            let tag = env.color();
            // Staging and production say so by name too; the quieter tags have the tile.
            let badge = (environment::emphasis(env) >= Some(environment::Emphasis::Strong))
                .then(|| environment::badge(env, t))
                .flatten();
            let selected = self.selected == Some(Selected::Saved(id.clone()));
            let connected = s.session(&id).is_some();
            let status = s.connecting.get(&id).cloned();
            let (pick, open) = (id.clone(), id.clone());
            rows = rows.child(
                div()
                    .id(SharedString::from(format!("conn-{id}")))
                    .h(t.s(44.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .rounded(t.radius_small)
                    .cursor_pointer()
                    .when(selected, |el| el.bg(t.selected))
                    .when(!selected, |el| el.hover(|s| s.bg(t.hover)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &gpui::MouseDownEvent, _, cx| {
                            if e.click_count >= 2 {
                                let id = open.clone();
                                this.state.update(cx, |s, cx| s.connect(&id, cx));
                            } else if pick == DEMO_ID {
                                this.selected = Some(Selected::Saved(pick.clone()));
                                cx.notify();
                            } else {
                                this.select(Some(Selected::Saved(pick.clone())), cx);
                            }
                        }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .size(t.s(28.))
                            .rounded(t.radius_small)
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(tag.map_or(t.surface_alt, |c| color(c).opacity(0.16)))
                            .child(
                                icon(Icon::Database)
                                    .size(px(14.))
                                    .text_color(tag.map_or(t.text_muted, color)),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(t.ui_size)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.text)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(name),
                            )
                            .child(
                                div()
                                    .text_size(t.small_size)
                                    .text_color(match &status {
                                        Some(ConnectState::Failed(_)) => t.danger,
                                        Some(ConnectState::Notice(_)) => t.warning,
                                        _ => t.text_faint,
                                    })
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(match &status {
                                        Some(ConnectState::Connecting) => {
                                            SharedString::from("Connecting…")
                                        }
                                        Some(ConnectState::Failed(e) | ConnectState::Notice(e)) => {
                                            e.clone().into()
                                        }
                                        None => detail,
                                    }),
                            ),
                    )
                    .children(badge)
                    .when(read_only, |el| {
                        el.child(icon(Icon::Lock).size(px(11.)).text_color(t.text_faint))
                    })
                    .when(connected, |el| el.child(dot(t.success, 7.))),
            );
        }
        rows.into_any_element()
    }

    fn picker(
        &self,
        id: &'static str,
        label: SharedString,
        t: &Theme,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .relative()
            .h(t.s(26.))
            .px(px(8.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .rounded(t.radius_small)
            .bg(t.input)
            .border_1()
            .border_color(t.border_strong)
            .cursor_pointer()
            .text_size(t.ui_size)
            .child(label)
            .child(
                icon(Icon::ChevronDown)
                    .size(px(12.))
                    .text_color(t.text_faint),
            )
    }

    /// One tile per database this build can open; the selected one is lit.
    /// The database types to choose from: the built-in drivers, then the driver plugins
    /// that are on. A connection's plugin that is off still shows, marked so.
    fn kind_tiles(&self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut tiles: Vec<(DriverKind, Option<String>, SharedString)> =
            deltos_drivers::available()
                .into_iter()
                .map(|kind| (kind, None, short_label(kind).into()))
                .collect();
        let plugins = deltos_drivers::plugins::list();
        if let Some(id) = self.form.plugin.as_ref()
            && !plugins.iter().any(|p| &p.id == id)
        {
            let name = crate::plugins::kind_name(DriverKind::Plugin, Some(id), cx);
            tiles.push((
                DriverKind::Plugin,
                Some(id.clone()),
                format!("{name} (off)").into(),
            ));
        }
        tiles.extend(
            plugins
                .into_iter()
                .map(|p| (DriverKind::Plugin, Some(p.id), p.label.into())),
        );
        let mut row = div().flex().flex_wrap().gap(px(6.));
        for (kind, plugin, label) in tiles {
            let on = kind == self.form.kind && plugin == self.form.plugin;
            let id = match &plugin {
                Some(id) => format!("kind-plugin-{id}"),
                None => format!("kind-{}", kind.label()),
            };
            row = row.child(
                div()
                    .id(SharedString::from(id))
                    .flex_1()
                    .min_w(px(118.))
                    .h(t.s(30.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .rounded(t.radius_small)
                    .border_1()
                    .cursor_pointer()
                    .text_size(t.small_size)
                    .when(on, |el| {
                        el.bg(t.accent.opacity(0.14))
                            .border_color(t.accent)
                            .text_color(t.text)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!on, |el| {
                        el.bg(t.input)
                            .border_color(t.border_strong)
                            .text_color(t.text_muted)
                            .hover(|s| s.bg(t.hover).text_color(t.text))
                    })
                    .child(icon(Icon::Database).size(px(12.)).text_color(if on {
                        t.accent
                    } else {
                        t.text_faint
                    }))
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(label),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match plugin.clone() {
                            Some(id) => this.set_plugin(id, cx),
                            None => this.set_kind(kind, cx),
                        }
                        this.edited(cx);
                    })),
            );
        }
        row.into_any_element()
    }

    /// The SSH tunnel part of the form: a switch, and when it is on the server, the sign-in
    /// and a note on what Host and Port now mean.
    fn ssh_section(&self, t: &Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let f = &self.form;
        let label = |text: &'static str| {
            div()
                .w(px(96.))
                .flex_none()
                .text_size(t.ui_size)
                .text_color(t.text_muted)
                .flex()
                .justify_end()
                .child(text)
        };
        let row = |text: &'static str, content: AnyElement| {
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(label(text))
                .child(div().flex_1().min_w_0().child(content))
        };
        let note = |text: SharedString, c: gpui::Hsla| {
            row(
                "",
                div()
                    .text_size(t.small_size)
                    .text_color(c)
                    .whitespace_normal()
                    .child(text)
                    .into_any_element(),
            )
        };
        let on = f.ssh_enabled;
        let mut section = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(div().h(px(1.)).bg(t.border).my(px(4.)))
            .child(row(
                "SSH tunnel",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        switch("ssh-on", on, t).on_click(cx.listener(|this, _, _, cx| {
                            let on = !this.form.ssh_enabled;
                            this.set_ssh_enabled(on, cx);
                        })),
                    )
                    .child(
                        div()
                            .text_size(t.small_size)
                            .text_color(t.text_muted)
                            .child(if on {
                                "Deltos opens the tunnel itself on a free local port."
                            } else {
                                "For a database that only listens on its server."
                            }),
                    )
                    .into_any_element(),
            ));
        if !on {
            return section.into_any_element();
        }
        let weak = cx.entity().downgrade();
        let auth = segmented(
            "ssh-auth",
            &[
                ("Key file", SshAuth::Key),
                ("Agent", SshAuth::Agent),
                ("Password", SshAuth::Password),
            ],
            f.ssh_auth,
            move |a, _, cx| {
                weak.update(cx, |this, cx| {
                    this.set_ssh_auth(a, cx);
                    this.edited(cx);
                })
                .ok();
            },
            t,
        );
        let masked = f.ssh_secret.read(cx).is_masked();
        let secret_label = match f.ssh_auth {
            SshAuth::Password => "SSH password",
            _ => "Passphrase",
        };
        section = section
            .child(row(
                "SSH host",
                div()
                    .flex()
                    .gap(px(8.))
                    .child(div().flex_1().child(field(&f.ssh_host, t, window, cx)))
                    .child(div().w(px(80.)).child(field(&f.ssh_port, t, window, cx)))
                    .into_any_element(),
            ))
            .children(self.ssh_note.clone().map(|n| note(n, t.text_faint)))
            .child(row(
                "SSH user",
                field(&f.ssh_user, t, window, cx).into_any_element(),
            ))
            .child(row("Sign in", div().flex().child(auth).into_any_element()));
        if f.ssh_auth == SshAuth::Key {
            section = section.child(row(
                "Key file",
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().child(field(&f.ssh_key, t, window, cx)))
                    .child(
                        button("ssh-key-browse", "Choose…", ButtonStyle::Ghost, t)
                            .h(t.s(24.))
                            .px(px(8.))
                            .on_click(cx.listener(|this, _, _, cx| this.choose_key(cx))),
                    )
                    .into_any_element(),
            ));
        }
        if f.ssh_auth != SshAuth::Agent {
            section = section.child(row(
                secret_label,
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().child(field(&f.ssh_secret, t, window, cx)))
                    .child(
                        button(
                            "ssh-show-secret",
                            if masked { "Show" } else { "Hide" },
                            ButtonStyle::Ghost,
                            t,
                        )
                        .h(t.s(24.))
                        .px(px(8.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.form
                                .ssh_secret
                                .update(cx, |i, cx| i.set_masked(!i.is_masked(), cx));
                        })),
                    )
                    .into_any_element(),
            ));
        }
        section
            .child(note(
                "Host and Port above are the database's address as seen from the SSH server, 127.0.0.1 and the default port when left empty. Secrets are kept in the keychain with the database password.".into(),
                t.text_faint,
            ))
            .into_any_element()
    }

    /// Picks a private key file, starting in ~/.ssh.
    fn choose_key(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| {
                let text = path.to_string_lossy().into_owned();
                this.form.ssh_key.update(cx, |i, cx| i.set_text(text, cx));
                this.edited(cx);
            })
            .ok();
        })
        .detach();
    }

    fn form(&mut self, t: &Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        if let Some((view, _)) = &self.import {
            return view.clone().into_any_element();
        }
        if let Some((view, _)) = &self.export {
            return view.clone().into_any_element();
        }
        let Some(selected) = self.selected.clone() else {
            return empty_state(
                "Select a connection",
                Some(self.notice.clone().unwrap_or_else(|| {
                    "Or create one with the + button. Double-click to connect.".into()
                })),
                t,
            )
            .into_any_element();
        };
        if selected == Selected::Saved(DEMO_ID.into()) {
            let state = self.state.clone();
            let connected = self.state.read(cx).session(DEMO_ID).is_some();
            return empty_state(
                "Demo",
                Some("A built-in PostgreSQL-like database with a 50 million row table, a 300 column table and JSON documents. Nothing leaves your computer.".into()),
                t,
            )
            .child(
                button("demo-connect", if connected { "Open" } else { "Connect" }, ButtonStyle::Primary, t)
                    .mt(px(10.))
                    .on_click(move |_, _, cx| state.update(cx, |s, cx| s.open_demo(cx))),
            )
            .into_any_element();
        }
        let kind_tiles = self.kind_tiles(t, cx);
        let f = &self.form;
        let file = f.kind.is_file();
        let mongo = f.kind == DriverKind::Mongodb;
        let mongo_srv = f.mongo_srv;
        let row = |label: &'static str, content: AnyElement| {
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .w(px(96.))
                        .flex_none()
                        .text_size(t.ui_size)
                        .text_color(t.text_muted)
                        .flex()
                        .justify_end()
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(content))
        };
        let note = |text: SharedString, color: gpui::Hsla| {
            div()
                .text_size(t.small_size)
                .text_color(color)
                .whitespace_normal()
                .child(text)
                .into_any_element()
        };
        let mut tag = self
            .picker("conn-tag", f.tag.label().into(), t)
            .on_click(cx.listener(|this, _, _, cx| {
                this.menu = Some(OpenMenu::Tag);
                cx.notify();
            }));
        if self.menu == Some(OpenMenu::Tag) {
            let weak = cx.entity().downgrade();
            let items = ConnectionTag::ALL
                .iter()
                .map(|g| {
                    let (w, g) = (weak.clone(), *g);
                    MenuItem::new(g.label(), move |_, cx| {
                        w.update(cx, |this, cx| {
                            this.form.tag = g;
                            cx.notify();
                        })
                        .ok();
                    })
                    .checked(g == f.tag)
                })
                .collect();
            let close = weak.clone();
            tag = tag.child(menu(
                "tag-menu",
                items,
                160.,
                move |_, cx| {
                    close
                        .update(cx, |this, cx| {
                            this.menu = None;
                            cx.notify();
                        })
                        .ok();
                },
                t,
            ));
        }
        let weak = cx.entity().downgrade();
        let tls = segmented(
            "conn-tls",
            &[
                ("Off", TlsMode::Disable),
                ("Prefer", TlsMode::Prefer),
                ("Require", TlsMode::Require),
                ("Verify", TlsMode::VerifyFull),
            ],
            f.tls,
            move |m, _, cx| {
                weak.update(cx, |this, cx| {
                    this.form.tls = m;
                    this.test = None;
                    cx.notify();
                })
                .ok();
            },
            t,
        );
        let save_pw = f.save_password;
        let read_only = f.read_only;
        let safe_mode = f.safe_mode;
        let safe_on = safe_mode.is_on(f.tag);
        let data = &self.state.read(cx).settings.data;
        let (confirm_writes, confirm_destructive) =
            (data.confirm_production_writes, data.confirm_destructive);
        let weak_safe = cx.entity().downgrade();
        let masked = f.password.read(cx).is_masked();
        let kind = f.kind;
        let test_line = self.test.clone().map(|test| {
            let (c, text, hint): (_, SharedString, Option<&'static str>) = match test {
                Test::Running => (t.text_faint, "Testing…".into(), None),
                Test::Passed(v, ms, tunneled) => {
                    let via = if tunneled {
                        "Tunnel OK, connected"
                    } else {
                        "Connected"
                    };
                    let text = if v.is_empty() {
                        format!("{via} in {ms} ms")
                    } else {
                        format!("{via} to {v} in {ms} ms")
                    };
                    (t.success, text.into(), None)
                }
                Test::Failed(e) => {
                    let hint = hint_for(kind, &e);
                    (t.danger, e.into(), hint)
                }
            };
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(note(text, c))
                .children(hint.map(|h| note(h.into(), t.text_muted)))
        });
        let no_ssh = file || f.kind == DriverKind::Plugin;
        let tunnel = f.ssh_enabled && !no_ssh;
        let ssh_section = self.ssh_section(t, window, cx);
        let f = &self.form;
        let saved_id = match &selected {
            Selected::Saved(id) => Some(id.clone()),
            Selected::New => None,
        };
        let connected = saved_id
            .as_ref()
            .is_some_and(|id| self.state.read(cx).session(id).is_some());
        let unsaved = saved_id
            .as_ref()
            .is_some_and(|id| self.state.read(cx).settings.connection(id).is_none());
        let title: SharedString = if unsaved {
            "Save connection".into()
        } else if saved_id.is_some() {
            "Edit connection".into()
        } else {
            "New connection".into()
        };
        let clipboard = self.clipboard_url.clone().map(|url| {
            let shown: SharedString = describe_url(&url).into();
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(8.))
                .rounded(t.radius_small)
                .bg(t.accent.opacity(0.08))
                .border_1()
                .border_color(t.accent.opacity(0.35))
                .child(icon(Icon::Link).size(px(13.)).text_color(t.accent))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(t.small_size)
                                .text_color(t.text_muted)
                                .child("Connection URL on the clipboard"),
                        )
                        .child(
                            div()
                                .text_size(t.ui_size)
                                .text_color(t.text)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(shown),
                        ),
                )
                .child(
                    button("conn-use-clipboard", "Use it", ButtonStyle::Secondary, t).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.apply_url(&url, cx);
                        }),
                    ),
                )
                .child(
                    icon_button("conn-dismiss-clipboard", Icon::Close, t).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.clipboard_url = None;
                            cx.notify();
                        },
                    )),
                )
        });
        div()
            .id("conn-form")
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .max_w(px(580.))
                    .mx_auto()
                    .px(px(24.))
                    .py(px(24.))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .pb(px(6.))
                            .text_size(t.s(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text)
                            .child(title),
                    )
                    .children(clipboard)
                    .child(row("Type", kind_tiles))
                    .child(row(
                        "Name",
                        div()
                            .flex()
                            .gap(px(8.))
                            .child(div().flex_1().child(field(&f.name, t, window, cx)))
                            .child(div().w(px(130.)).child(tag))
                            .into_any_element(),
                    ))
                    .child(row(
                        "Read-only",
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(switch("conn-read-only", read_only, t).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.form.read_only = !this.form.read_only;
                                    cx.notify();
                                },
                            )))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(t.small_size)
                                    .text_color(t.text_muted)
                                    .whitespace_normal()
                                    .child(if read_only {
                                        "Only reads run. Edits and writes are refused."
                                    } else {
                                        "Refuse edits and every statement that writes."
                                    }),
                            )
                            .into_any_element(),
                    ))
                    .child(row(
                        "Safe mode",
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(segmented(
                                "conn-safe-mode",
                                &SafeMode::ALL.map(|m| (m.label(), m)),
                                safe_mode,
                                move |mode, _, cx| {
                                    weak_safe
                                        .update(cx, |this, cx| {
                                            this.form.safe_mode = mode;
                                            cx.notify();
                                        })
                                        .ok();
                                },
                                t,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(t.small_size)
                                    .text_color(t.text_muted)
                                    .whitespace_normal()
                                    .child(match (safe_mode, safe_on, confirm_writes) {
                                        (SafeMode::Auto, false, _) => {
                                            "Off for this tag. Staging and Production turn it on."
                                        }
                                        (_, false, _) => {
                                            "Only statements that drop, truncate or touch every row are confirmed."
                                        }
                                        (_, true, true) => {
                                            "A colored border, and every write and ALTER is confirmed. UPDATE and DELETE offer a dry run."
                                        }
                                        (_, true, false) if confirm_destructive => {
                                            "A colored border, and ALTER is confirmed. Settings → Data can confirm every write too."
                                        }
                                        (_, true, false) => {
                                            "A colored border. Confirmations are off in Settings → Data."
                                        }
                                    }),
                            )
                            .into_any_element(),
                    ))
                    .child(div().h(px(1.)).bg(t.border).my(px(4.)))
                    .child(row("URL", field(&f.url, t, window, cx).into_any_element()))
                    .children(self.notice.clone().map(|n| row("", note(n, t.text_faint))))
                    .when(!file, |el| {
                        el.child(row(
                            if tunnel { "Host via SSH" } else { "Host" },
                            div()
                                .flex()
                                .gap(px(8.))
                                .child(div().flex_1().child(field(&f.host, t, window, cx)))
                                .child(div().w(px(80.)).child(field(&f.port, t, window, cx)))
                                .into_any_element(),
                        ))
                        .child(row(
                            "User",
                            field(&f.user, t, window, cx).into_any_element(),
                        ))
                        .child(row(
                            "Password",
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(div().flex_1().child(field(&f.password, t, window, cx)))
                                .child(
                                    button(
                                        "conn-show-pw",
                                        if masked { "Show" } else { "Hide" },
                                        ButtonStyle::Ghost,
                                        t,
                                    )
                                    .h(t.s(24.))
                                    .px(px(8.))
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.form.password.update(cx, |i, cx| {
                                                i.set_masked(!i.is_masked(), cx)
                                            });
                                        },
                                    )),
                                )
                                .child(switch("save-pw", save_pw, t).on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.form.save_password = !this.form.save_password;
                                        cx.notify();
                                    },
                                )))
                                .child(
                                    div()
                                        .text_size(t.small_size)
                                        .text_color(t.text_muted)
                                        .child("Keychain"),
                                )
                                .into_any_element(),
                        ))
                    })
                    .child(row(
                        if file { "File" } else { "Database" },
                        field(&f.database, t, window, cx).into_any_element(),
                    ))
                    .when(!file, |el| {
                        el.child(row("TLS", div().flex().child(tls).into_any_element()))
                    })
                    .when(mongo, |el| {
                        el.child(row(
                            "SRV",
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(switch("mongo-srv", mongo_srv, t).on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.form.mongo_srv = !this.form.mongo_srv;
                                        this.edited(cx);
                                    },
                                )))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(t.small_size)
                                        .text_color(t.text_muted)
                                        .whitespace_normal()
                                        .child(
                                            "The host is a DNS seed list (mongodb+srv), as Atlas gives.",
                                        ),
                                )
                                .into_any_element(),
                        ))
                        .child(row(
                            "Auth source",
                            field(&f.mongo_auth_source, t, window, cx).into_any_element(),
                        ))
                        .child(row(
                            "Replica set",
                            field(&f.mongo_replica_set, t, window, cx).into_any_element(),
                        ))
                        .child(row(
                            "CA file",
                            field(&f.mongo_ca_file, t, window, cx).into_any_element(),
                        ))
                    })
                    .when(!no_ssh, |el| el.child(ssh_section))
                    .when(saved_id.is_some() && !unsaved, |el| {
                        el.child(row(
                            "",
                            note(
                                "Leave the password empty to keep the saved one.".into(),
                                t.text_faint,
                            ),
                        ))
                    })
                    .when(unsaved, |el| {
                        el.child(row(
                            "",
                            note(
                                "Opened from a link and not saved yet: it goes when Deltos quits. Save keeps it, and the password too when Keychain is on.".into(),
                                t.text_faint,
                            ),
                        ))
                    })
                    .children(
                        self.error
                            .clone()
                            .map(|e| row("", note(e.into(), t.danger))),
                    )
                    .children(test_line.map(|l| row("", l.into_any_element())))
                    .child(
                        div()
                            .pt(px(8.))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .when_some(saved_id.clone(), |el, id| {
                                el.child(
                                    button("conn-delete", "Delete", ButtonStyle::Danger, t)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let id = id.clone();
                                            this.state.update(cx, |s, cx| {
                                                s.disconnect(&id, cx);
                                                s.delete_connection(&id, cx);
                                            });
                                            this.select(None, cx);
                                        })),
                                )
                            })
                            .child(div().flex_1())
                            .child(
                                button("conn-test", "Test", ButtonStyle::Secondary, t)
                                    .on_click(cx.listener(|this, _, _, cx| this.test(cx))),
                            )
                            .child(
                                button("conn-save", "Save", ButtonStyle::Secondary, t)
                                    .on_click(cx.listener(|this, _, _, cx| this.save(false, cx))),
                            )
                            .child(
                                button(
                                    "conn-connect",
                                    if connected { "Reconnect" } else { "Connect" },
                                    ButtonStyle::Primary,
                                    t,
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.save(true, cx))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .text_size(t.small_size)
                            .text_color(t.text_faint)
                            .child("Tab moves between fields. Enter connects."),
                    ),
            )
            .into_any_element()
    }
}

#[derive(Debug, Clone, Copy)]
enum Field {
    Url,
    Host,
    Port,
    User,
    Password,
    Database,
}

/// The name on a database tile.
fn short_label(kind: DriverKind) -> &'static str {
    match kind {
        DriverKind::Mysql => "MySQL/MariaDB",
        kind => kind.label(),
    }
}

/// `db.example.com:5433` as host and port. IPv6 addresses need brackets: `[::1]:5433`.
fn split_host_port(text: &str) -> Option<(String, u16)> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        return Some((host.to_owned(), tail.strip_prefix(':')?.parse().ok()?));
    }
    let (host, port) = text.rsplit_once(':')?;
    if host.is_empty() || host.contains(':') {
        return None;
    }
    Some((host.to_owned(), port.parse().ok()?))
}

/// Whether the form's fields hold everything in `url`, so it can be split and dropped.
fn url_fits_fields(kind: DriverKind, url: &str, config: &ConnectionConfig) -> bool {
    if kind.is_file() {
        return config.options.is_empty();
    }
    let lower = url.to_ascii_lowercase();
    let authority = url
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?']).next().unwrap_or(""))
        .unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    // MongoDB's common options and SRV have fields of their own.
    let (_, other) = split_options(kind, &config.options);
    let srv = lower.starts_with("mongodb+srv");
    other.is_empty() && !host.contains(',') && (!srv || kind == DriverKind::Mongodb)
}

/// `options` split into the ones the form has fields for, by their canonical names, and
/// the rest. URL option names are case-insensitive to the driver.
fn split_options(
    kind: DriverKind,
    options: &[(String, String)],
) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let mut known = Vec::new();
    let mut other = Vec::new();
    for (key, value) in options {
        let name = (kind == DriverKind::Mongodb)
            .then(|| {
                MONGO_OPTIONS
                    .iter()
                    .chain(&["srv"])
                    .find(|k| k.eq_ignore_ascii_case(key))
            })
            .flatten();
        match name {
            Some(name) => known.push(((*name).to_owned(), value.clone())),
            None => other.push((key.clone(), value.clone())),
        }
    }
    (known, other)
}

/// A URL for display, with any password left out.
fn describe_url(url: &str) -> String {
    match deltos_drivers::parse_url(url) {
        Ok((kind, config)) if kind.is_file() => format!("{} · {}", kind.label(), config.database),
        Ok((kind, config)) => {
            let mut out = format!("{} · ", short_label(kind));
            if !config.user.is_empty() {
                out.push_str(&config.user);
                out.push('@');
            }
            out.push_str(&config.host);
            if let Some(port) = config.port {
                out.push_str(&format!(":{port}"));
            }
            if !config.database.is_empty() {
                out.push('/');
                out.push_str(&config.database);
            }
            out
        }
        Err(_) => String::new(),
    }
}

/// What to try next after a failed connection, for the errors people meet most.
fn hint_for(kind: DriverKind, error: &str) -> Option<&'static str> {
    let e = error.to_ascii_lowercase();
    let mysql = kind == DriverKind::Mysql;
    if e.starts_with("ssh:") {
        return Some(if e.contains("host unreachable") {
            "Check the SSH host and port, and that this computer can reach the server (a VPN or firewall may stand in between)."
        } else if e.contains("auth failed") {
            "Check the SSH user and the key, agent or password. The server only accepts a key listed in ~/.ssh/authorized_keys of that user."
        } else {
            return None;
        });
    }
    let tunneled = e.starts_with("tunnel ok");
    if tunneled && e.contains("refused") {
        return Some(
            "The tunnel works, but nothing listens on that address on the SSH server. Host and Port are as seen from the server: usually 127.0.0.1 and the default port.",
        );
    }
    if tunneled && e.contains("access denied") && mysql {
        return Some(
            "Check the user and password. Through the tunnel the server sees you connect from the server itself, so the user must be allowed from 'localhost' or '127.0.0.1'.",
        );
    }
    Some(if e.contains("access denied") && mysql {
        "Check the user and password. A server on another machine must also allow this user from your address, for example a user created as 'name'@'%'."
    } else if e.contains("password authentication failed")
        || e.contains("authentication failed")
        || e.contains("access denied")
    {
        "Check the user and password."
    } else if e.contains("refused") {
        if mysql {
            "Nothing answered on that port. Check that the server runs and listens on more than localhost (bind-address in the MariaDB or MySQL config)."
        } else {
            "Nothing answered on that port. Check the port, and that the server runs and accepts connections from other machines."
        }
    } else if e.contains("timed out") || e.contains("did not answer") || e.contains("timeout") {
        "The server did not answer. A firewall is most likely blocking the port, or the host is wrong."
    } else if e.contains("lookup")
        || e.contains("resolve")
        || e.contains("not known")
        || e.contains("no such host")
    {
        "The host name could not be found. Check its spelling."
    } else if e.contains("certificate") || e.contains("tls") || e.contains("ssl") {
        "TLS failed. Try Prefer, or Off for a server without TLS. Verify needs a certificate that matches the host name."
    } else if e.contains("unknown database") || e.contains("does not exist") {
        "That database does not exist on the server. Check its name."
    } else {
        return None;
    })
}

impl Render for ConnectionsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let list = self.list(&t, cx);
        let form = self.form(&t, window, cx);
        let mut more = div().relative().child(
            icon_button("conn-more", Icon::More, &t)
                .tooltip(|_, cx| Tooltip::view("Import and export connections", cx))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.menu = Some(OpenMenu::More);
                    cx.notify();
                })),
        );
        if self.menu == Some(OpenMenu::More) {
            let weak = cx.entity().downgrade();
            let (w1, w2, w3, close) = (weak.clone(), weak.clone(), weak.clone(), weak);
            more = more.child(menu(
                "conn-more-menu",
                vec![
                    MenuItem::new(
                        "Import from DBeaver, DataGrip, TablePlus…",
                        move |_, cx| {
                            w1.update(cx, |this, cx| this.open_import(true, cx)).ok();
                        },
                    ),
                    MenuItem::new("Import a file…", move |_, cx| {
                        w2.update(cx, |this, cx| this.open_import(false, cx)).ok();
                    }),
                    MenuItem::separator(),
                    MenuItem::new("Export to an encrypted file…", move |_, cx| {
                        w3.update(cx, |this, cx| this.open_export(cx)).ok();
                    }),
                ],
                240.,
                move |_, cx| {
                    close
                        .update(cx, |this, cx| {
                            this.menu = None;
                            cx.notify();
                        })
                        .ok();
                },
                &t,
            ));
        }
        let state = self.state.clone();
        div()
            .size_full()
            .flex()
            .bg(t.surface)
            .child(
                div()
                    .w(px(300.))
                    .flex_none()
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(t.sidebar)
                    .border_r_1()
                    .border_color(t.border)
                    .child(
                        div()
                            .flex_none()
                            .h(t.bar_height)
                            .px(px(12.))
                            .flex()
                            .items_center()
                            .child(caption("Connections", &t))
                            .child(div().flex_1())
                            .child(more)
                            .child(
                                icon_button("conn-new", Icon::Plus, &t)
                                    .tooltip(|_, cx| Tooltip::view("New connection", cx))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.select(Some(Selected::New), cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("conn-list")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(list),
                    )
                    .child(
                        div()
                            .flex_none()
                            .p(px(8.))
                            .border_t_1()
                            .border_color(t.border)
                            .child(
                                button("conn-query", "New query", ButtonStyle::Ghost, &t).on_click(
                                    move |_, _, cx| {
                                        let connection = state.read(cx).active.clone();
                                        state.update(cx, |s, cx| {
                                            s.open(
                                                PanelKind::Query {
                                                    connection,
                                                    text: String::new(),
                                                },
                                                true,
                                                cx,
                                            )
                                        });
                                    },
                                ),
                            ),
                    ),
            )
            .child(div().flex_1().min_w_0().h_full().child(form))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_host_and_port() {
        assert_eq!(
            split_host_port("db.local:3307"),
            Some(("db.local".into(), 3307))
        );
        assert_eq!(split_host_port("[::1]:5432"), Some(("::1".into(), 5432)));
        assert_eq!(split_host_port("db.local"), None);
        assert_eq!(split_host_port("::1"), None);
        assert_eq!(split_host_port("db.local:port"), None);
    }

    #[test]
    fn keeps_urls_the_fields_cannot_hold() {
        let fits = |url: &str| {
            let (kind, config) = deltos_drivers::parse_url(url).expect("parses");
            url_fits_fields(kind, url, &config)
        };
        assert!(fits("mysql://fivem:pw@155.1.2.3:3306/HomiesRP"));
        assert!(fits("postgres://u@h/db?sslmode=require"));
        assert!(!fits("postgres://u@h/db?application_name=x"));
        assert!(!fits("mongodb://a:1,b:2/app"));
        // MongoDB's SRV switch and common options have fields.
        assert!(fits("mongodb+srv://u@cluster0.example.net/app"));
        assert!(fits(
            "mongodb://u@h/app?authSource=admin&replicaSet=rs0&tlsCAFile=/etc/ca.pem"
        ));
        assert!(fits("mongodb://u@h/app?authsource=admin"));
        assert!(!fits("mongodb://u@h/app?readPreference=secondary"));
        let (known, other) = split_options(
            DriverKind::Mongodb,
            &[
                ("AUTHSOURCE".into(), "admin".into()),
                ("w".into(), "majority".into()),
            ],
        );
        assert_eq!(known, vec![("authSource".to_owned(), "admin".to_owned())]);
        assert_eq!(other, vec![("w".to_owned(), "majority".to_owned())]);
    }

    #[test]
    fn hides_the_password() {
        let shown = describe_url("mysql://fivem:secret@db.local:3306/game");
        assert_eq!(shown, "MySQL/MariaDB · fivem@db.local:3306/game");
        assert!(!shown.contains("secret"));
    }

    #[test]
    fn hints_at_common_failures() {
        assert!(
            hint_for(DriverKind::Mysql, "Access denied for user 'x'@'1.2.3.4'")
                .is_some_and(|h| h.contains("'%'"))
        );
        assert!(hint_for(DriverKind::Postgres, "connection refused (os error 111)").is_some());
        assert!(hint_for(DriverKind::Mysql, "something else").is_none());
    }
}
