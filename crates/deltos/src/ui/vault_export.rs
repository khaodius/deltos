//! Exporting saved connections to an encrypted file, in the connection list's right-hand
//! pane: the connections to include, whether their passwords go too, and a passphrase.
//! The file opens on another computer through Import, which puts the passwords in that
//! computer's keychain.

use std::path::PathBuf;

use deltos_settings::SavedConnection;
use deltos_settings::vault::{self, VaultEntry};
use gpui::{
    AnyElement, Context, Entity, EventEmitter, FontWeight, IntoElement, Render, SharedString,
    Window, div, prelude::*, px,
};
use zeroize::Zeroizing;

use crate::net::Net;
use crate::state::AppState;
use crate::theme::{Theme, theme};
use crate::ui::icons::{Icon, icon};
use crate::ui::text_input::TextInput;
use crate::ui::transfer::export::default_dir;
use crate::ui::{ButtonStyle, button, caption, environment, field, switch};

pub enum VaultExportEvent {
    /// The person is done; `wrote` names the file when one was written.
    Close { wrote: Option<PathBuf> },
}

struct Row {
    connection: SavedConnection,
    checked: bool,
}

pub struct VaultExportView {
    rows: Vec<Row>,
    with_passwords: bool,
    passphrase: Entity<TextInput>,
    confirm: Entity<TextInput>,
    working: bool,
    error: Option<SharedString>,
}

impl EventEmitter<VaultExportEvent> for VaultExportView {}

impl VaultExportView {
    pub fn new(state: &Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let rows = state
            .read(cx)
            .settings
            .connections
            .iter()
            .map(|c| Row {
                connection: c.clone(),
                checked: true,
            })
            .collect();
        Self {
            rows,
            with_passwords: true,
            passphrase: cx.new(|cx| TextInput::new("Passphrase", cx).masked()),
            confirm: cx.new(|cx| TextInput::new("Passphrase again", cx).masked()),
            working: false,
            error: None,
        }
    }

    /// What stops an export, if anything.
    fn problem(&self, cx: &Context<Self>) -> Option<&'static str> {
        let pass = self.passphrase.read(cx).text();
        if !self.rows.iter().any(|r| r.checked) {
            Some("Pick at least one connection.")
        } else if pass.chars().count() < vault::MIN_PASSPHRASE {
            Some("The passphrase needs at least 8 characters.")
        } else if pass != self.confirm.read(cx).text() {
            Some("The two passphrases differ.")
        } else {
            None
        }
    }

    fn export(&mut self, cx: &mut Context<Self>) {
        if self.working {
            return;
        }
        if let Some(p) = self.problem(cx) {
            self.error = Some(p.into());
            cx.notify();
            return;
        }
        let picked: Vec<SavedConnection> = self
            .rows
            .iter()
            .filter(|r| r.checked)
            .map(|r| r.connection.clone())
            .collect();
        let with_passwords = self.with_passwords;
        let passphrase = Zeroizing::new(self.passphrase.read(cx).text().to_owned());
        // Busy from the dialog on, so a second click opens no second dialog.
        self.working = true;
        self.error = None;
        cx.notify();
        let answer = cx.prompt_for_new_path(
            &default_dir(),
            Some(&format!("connections.{}", vault::EXTENSION)),
        );
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = answer.await else {
                this.update(cx, |this, cx| {
                    this.working = false;
                    cx.notify();
                })
                .ok();
                return;
            };
            let target = path.clone();
            // The keychain may block or prompt, and the key derivation takes a moment.
            let Ok(job) = this.update(cx, |_, cx| {
                cx.global::<Net>().run_blocking(move || {
                    write_vault(&picked, with_passwords, &passphrase, &target)
                })
            }) else {
                return;
            };
            let result = job
                .await
                .unwrap_or_else(|| Err("the export stopped".into()));
            this.update(cx, |this, cx| {
                this.working = false;
                match result {
                    Ok(()) => cx.emit(VaultExportEvent::Close { wrote: Some(path) }),
                    Err(e) => this.error = Some(e.into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn row(&self, ix: usize, row: &Row, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let c = &row.connection;
        div()
            .id(("vault-row", ix))
            .w_full()
            .px(px(10.))
            .py(px(6.))
            .flex()
            .items_center()
            .gap(px(10.))
            .rounded(t.radius_small)
            .cursor_pointer()
            .hover(|s| s.bg(t.hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(r) = this.rows.get_mut(ix) {
                    r.checked = !r.checked;
                }
                cx.notify();
            }))
            .child(
                div()
                    .flex_none()
                    .size(px(14.))
                    .rounded(px(3.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_1()
                    .when(row.checked, |el| {
                        el.bg(t.accent)
                            .border_color(t.accent)
                            .child(icon(Icon::Check).size(px(10.)).text_color(t.accent_text))
                    })
                    .when(!row.checked, |el| {
                        el.bg(t.input).border_color(t.border_strong)
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(t.ui_size)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.text)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(c.name.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(t.small_size)
                    .text_color(t.text_faint)
                    .child(c.kind.label()),
            )
            .children(environment::badge(c.tag, t))
            .into_any_element()
    }
}

/// Reads the picked connections' secrets from the keychain when asked, seals them and
/// writes the file, readable only by its owner where the system has such permissions.
fn write_vault(
    picked: &[SavedConnection],
    with_passwords: bool,
    passphrase: &str,
    path: &std::path::Path,
) -> Result<(), String> {
    use deltos_settings::secrets;
    let mut entries = Vec::with_capacity(picked.len());
    for c in picked {
        // A connection that asks for its password each time has none to give.
        let secrets_go = with_passwords && c.save_password;
        let (password, ssh_secret) = if secrets_go {
            (
                secrets::password(&c.id)
                    .map_err(|e| format!("could not read {}'s password: {e}", c.name))?,
                secrets::ssh_secret(&c.id)
                    .map_err(|e| format!("could not read {}'s SSH secret: {e}", c.name))?,
            )
        } else {
            (None, None)
        };
        let mut connection = c.clone();
        connection.config.password = None;
        connection.config.ssh.secret = None;
        if !secrets_go {
            // A URL and the driver options may carry a password of their own.
            connection.config.url = connection.config.url.as_deref().map(strip_url_password);
            connection
                .config
                .options
                .retain(|(k, _)| !is_secret_option(k));
        }
        entries.push(VaultEntry {
            connection,
            password,
            ssh_secret,
        });
    }
    let text = Zeroizing::new(vault::seal(&entries, passphrase).map_err(|e| e.to_string())?);
    write_private(path, text.as_bytes())
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// Driver options that hold a secret, by name.
fn is_secret_option(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    ["password", "passwd", "pwd", "secret", "token", "passphrase"]
        .iter()
        .any(|s| k.contains(s))
}

/// `scheme://user:secret@host/...?password=secret` without the secrets. The URL is split
/// as the drivers read it (`deltos_drivers::url`): the query at the first `?`, then the
/// authority at the first `/`. `#` is part of a password there, not a fragment.
fn strip_url_password(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (rest, None),
    };
    let authority = match authority.rsplit_once('@') {
        Some((userinfo, hosts)) => {
            let user = userinfo.split(':').next().unwrap_or("");
            format!("{user}@{hosts}")
        }
        None => authority.to_owned(),
    };
    let mut out = format!("{scheme}://{authority}");
    if let Some(p) = path {
        out.push('/');
        out.push_str(p);
    }
    if let Some(q) = query {
        let kept: Vec<&str> = q
            .split('&')
            .filter(|pair| !is_secret_option(pair.split('=').next().unwrap_or("")))
            .collect();
        if !kept.is_empty() {
            out.push('?');
            out.push_str(&kept.join("&"));
        }
    }
    out
}

/// Writes `bytes` to a new file beside `path`, readable only by its owner where the system
/// has such permissions, then moves it over `path`: an old export is replaced whole or
/// not at all, and never keeps looser permissions.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "connections".into());
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let result = write_new(&temp, bytes).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        std::fs::remove_file(&temp).ok();
    }
    result
}

#[cfg(unix)]
fn write_new(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// On Windows the file takes its folder's permissions; its content is encrypted.
#[cfg(not(unix))]
fn write_new(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

impl Render for VaultExportView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let picked = self.rows.iter().filter(|r| r.checked).count();
        let mut list = div().flex().flex_col().gap(px(2.));
        for (ix, row) in self.rows.iter().enumerate() {
            list = list.child(self.row(ix, row, &t, cx));
        }
        let ready = self.problem(cx).is_none() && !self.working;
        div()
            .id("vault-export")
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .max_w(px(620.))
                    .mx_auto()
                    .px(px(24.))
                    .py(px(24.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(t.s(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text)
                            .child("Export connections"),
                    )
                    .child(
                        div()
                            .text_size(t.small_size)
                            .text_color(t.text_muted)
                            .whitespace_normal()
                            .child("An encrypted file to bring connections to another computer, on Linux or Windows. Open it there with Import a file. Without the passphrase nothing in it can be read, and a lost passphrase cannot be recovered."),
                    )
                    .child(caption("Connections", &t))
                    .child(list)
                    .child(
                        div()
                            .pt(px(4.))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                switch("vault-passwords", self.with_passwords, &t).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.with_passwords = !this.with_passwords;
                                        cx.notify();
                                    }),
                                ),
                            )
                            .child(
                                div()
                                    .text_size(t.ui_size)
                                    .text_color(t.text)
                                    .child("Include saved passwords"),
                            ),
                    )
                    .child(caption("Passphrase", &t))
                    .child(field(&self.passphrase, &t, window, cx))
                    .child(field(&self.confirm, &t, window, cx))
                    .children(self.error.clone().map(|e| {
                        div()
                            .text_size(t.small_size)
                            .text_color(t.danger)
                            .whitespace_normal()
                            .child(e)
                    }))
                    .child(
                        div()
                            .pt(px(8.))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().flex_1())
                            .child(
                                button("vault-cancel", "Cancel", ButtonStyle::Ghost, &t)
                                    .when(self.working, |el| el.opacity(0.5))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        // A write under way finishes and says so.
                                        if !this.working {
                                            cx.emit(VaultExportEvent::Close { wrote: None })
                                        }
                                    })),
                            )
                            .child(
                                button(
                                    "vault-export-go",
                                    if self.working {
                                        "Exporting…".to_owned()
                                    } else {
                                        match picked {
                                            1 => "Export 1 connection…".to_owned(),
                                            n => format!("Export {n} connections…"),
                                        }
                                    },
                                    ButtonStyle::Primary,
                                    &t,
                                )
                                .when(!ready, |el| el.opacity(0.5))
                                .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_privately_and_replaces_whole() {
        let dir = std::env::temp_dir().join(format!("deltos-vexp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.deltosvault");
        std::fs::write(&path, b"old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_private(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn strips_passwords_from_urls() {
        assert_eq!(
            strip_url_password("postgres://app:s3cret@db:5432/shop"),
            "postgres://app@db:5432/shop"
        );
        assert_eq!(
            strip_url_password("mongodb://u:p@a,b/x?ssl=true"),
            "mongodb://u@a,b/x?ssl=true"
        );
        assert_eq!(
            strip_url_password("postgres://db/shop"),
            "postgres://db/shop"
        );
        assert_eq!(strip_url_password("not a url"), "not a url");
        // `#` belongs to the password, as the drivers read it.
        assert_eq!(
            strip_url_password("postgres://u:pa#ss@host/db"),
            "postgres://u@host/db"
        );
        // Passwords in the query go too.
        assert_eq!(
            strip_url_password("mysql://h/db?user=a&password=s&ssl-mode=required"),
            "mysql://h/db?user=a&ssl-mode=required"
        );
        assert_eq!(strip_url_password("mysql://h/db?pwd=s"), "mysql://h/db");
        // An @ in the path is not the authority's.
        assert_eq!(
            strip_url_password("sqlite:///home/a@b/db"),
            "sqlite:///home/a@b/db"
        );
    }
}
