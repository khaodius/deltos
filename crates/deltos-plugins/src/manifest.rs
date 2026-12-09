//! `plugin.toml`: what a plugin is, what it adds, and what it may reach.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::Error;

/// The plugin interface version this build speaks.
pub const API_VERSION: u32 = 1;

/// Manifests larger than this are refused.
pub const MAX_MANIFEST: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginKind {
    /// A panel that docks and pops out like any other.
    Panel,
    /// A database driver: its connections open in the app like a built-in one's.
    Driver,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Permissions {
    /// Hosts the plugin may open TCP connections to, as `host:port`, `host:*` or `*:port`.
    /// A driver usually asks for `*:<its default port>` or `*:*`, since the host comes
    /// from the connection the person saves.
    pub network: Vec<String>,
    /// Running read-only queries on the active connection, for panels.
    pub query: bool,
}

impl Permissions {
    /// The rules that allow `host:port`. IPv6 hosts match with or without brackets.
    fn matching(&self, host: &str, port: u16) -> impl Iterator<Item = &str> {
        let host = unbracket(host);
        self.network.iter().filter_map(move |rule| {
            let (h, p) = rule.rsplit_once(':')?;
            let h = unbracket(h);
            let host_ok = h == "*" || h.eq_ignore_ascii_case(host);
            let port_ok = p == "*" || p.parse::<u16>().is_ok_and(|p| p == port);
            (host_ok && port_ok).then_some(h)
        })
    }

    /// Whether `host:port` is allowed.
    pub fn allows(&self, host: &str, port: u16) -> bool {
        self.matching(host, port).next().is_some()
    }

    /// Whether `host:port` is allowed only by rules that name a host, so its name must
    /// not resolve to this computer or the local network: a name the plugin's author
    /// controls could otherwise point anywhere. A wildcard, an address or `localhost`
    /// says where it goes and needs no such check.
    pub fn needs_public_address(&self, host: &str, port: u16) -> bool {
        let mut any = false;
        for h in self.matching(host, port) {
            any = true;
            if h == "*" || h.eq_ignore_ascii_case("localhost") || h.parse::<IpAddr>().is_ok() {
                return false;
            }
        }
        any
    }

    /// Each permission as the settings record it when the plugin is turned on: the
    /// network rules, then `query`.
    pub fn grants(&self) -> Vec<String> {
        let mut out = self.network.clone();
        if self.query {
            out.push("query".into());
        }
        out
    }

    /// Plain words for the settings screen, one per permission.
    pub fn describe(&self) -> Vec<String> {
        let mut out = Vec::new();
        for rule in &self.network {
            out.push(match rule.as_str() {
                "*:*" => {
                    "Connect to any server, including this computer and your network".to_owned()
                }
                r if r.starts_with("*:") => format!(
                    "Connect to any server on port {}, including this computer and your network",
                    &r[2..]
                ),
                r => format!("Connect to {r}"),
            });
        }
        if self.query {
            out.push("Run read-only queries on the active connection".to_owned());
        }
        out
    }
}

fn unbracket(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// What a driver plugin's connections look like in the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverInfo {
    /// The name the connection form shows: `CockroachDB`, `Redis`.
    pub label: String,
    /// The editor's language for its queries: `sql` or `text`.
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default)]
    pub default_port: Option<u16>,
}

fn default_language() -> String {
    "sql".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Lowercase letters, digits, `-`, `_` and `.`; unique among installed plugins.
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// The plugin interface it was built for. Only [`API_VERSION`] loads.
    pub api: u32,
    pub kind: PluginKind,
    /// The module, relative to the manifest. `plugin.wasm` when left out.
    #[serde(default = "default_entry")]
    pub entry: String,
    #[serde(default)]
    pub permissions: Permissions,
    /// Required for drivers.
    #[serde(default)]
    pub driver: Option<DriverInfo>,
}

fn default_entry() -> String {
    "plugin.wasm".into()
}

impl Manifest {
    /// Plain words for the settings screen: what the plugin may reach, and for a driver,
    /// that it receives the connection's password.
    pub fn describe(&self) -> Vec<String> {
        let mut out = self.permissions.describe();
        if self.kind == PluginKind::Driver {
            out.push("Receive the user name and password of its connections".to_owned());
        }
        out
    }

    pub fn parse(text: &str) -> Result<Self, Error> {
        let m: Manifest = toml::from_str(text).map_err(|e| Error::Manifest(e.to_string()))?;
        m.validate()?;
        Ok(m)
    }

    fn validate(&self) -> Result<(), Error> {
        let bad = |why: &str| Err(Error::Manifest(why.to_owned()));
        if self.id.is_empty()
            || self.id.len() > 64
            || !self
                .id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_.".contains(c))
            || self.id.starts_with('.')
        {
            return bad("the id must be 1 to 64 lowercase letters, digits, '-', '_' or '.'");
        }
        if self.name.trim().is_empty() || self.name.len() > 80 {
            return bad("the name must be 1 to 80 characters");
        }
        if self.api != API_VERSION {
            return Err(Error::Api(self.api));
        }
        // The module sits beside the manifest: no other folder, no absolute path.
        if self.entry.is_empty()
            || self.entry.contains(['/', '\\', ':'])
            || self.entry.starts_with('.')
        {
            return bad("the entry must be a file name beside plugin.toml");
        }
        match (self.kind, &self.driver) {
            (PluginKind::Driver, None) => return bad("a driver needs a [driver] section"),
            (PluginKind::Panel, Some(_)) => return bad("a panel has no [driver] section"),
            _ => {}
        }
        if let Some(d) = &self.driver
            && !matches!(d.language.as_str(), "sql" | "text")
        {
            return bad("the driver language must be sql or text");
        }
        for rule in &self.permissions.network {
            let ok = rule.rsplit_once(':').is_some_and(|(h, p)| {
                !h.is_empty() && (p == "*" || p.parse::<u16>().is_ok_and(|p| p != 0))
            });
            if !ok {
                return bad("network permissions are host:port, host:* or *:port");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRIVER: &str = r#"
id = "acme-db"
name = "Acme DB"
version = "1.0.0"
api = 1
kind = "driver"
[permissions]
network = ["*:7000"]
[driver]
label = "Acme"
default_port = 7000
"#;

    #[test]
    fn reads_a_driver_manifest() {
        let m = Manifest::parse(DRIVER).unwrap();
        assert_eq!(m.entry, "plugin.wasm");
        assert_eq!(m.driver.as_ref().unwrap().language, "sql");
        assert!(m.permissions.allows("db.example.com", 7000));
        assert!(!m.permissions.allows("db.example.com", 7001));
        assert_eq!(
            m.permissions.describe(),
            vec!["Connect to any server on port 7000, including this computer and your network"]
        );
    }

    #[test]
    fn refuses_bad_manifests() {
        let with = |from: &str, to: &str| Manifest::parse(&DRIVER.replace(from, to));
        assert!(matches!(
            with("acme-db", "Acme DB"),
            Err(Error::Manifest(_))
        ));
        assert!(matches!(with("acme-db", "../x"), Err(Error::Manifest(_))));
        assert!(matches!(with("api = 1", "api = 2"), Err(Error::Api(2))));
        assert!(with("api = 1", "api = 1\nentry = \"../../evil.wasm\"").is_err());
        assert!(with("api = 1", "api = 1\nentry = \"/abs.wasm\"").is_err());
        assert!(with("*:7000", "nope").is_err());
        assert!(with("*:7000", "*:0").is_err());
        assert!(with("kind = \"driver\"", "kind = \"panel\"").is_err());
        assert!(with("api = 1", "api = 1\nsurprise = true").is_err());
        assert!(Manifest::parse("not toml [").is_err());
    }

    #[test]
    fn host_rules() {
        let p = Permissions {
            network: vec!["db.local:*".into(), "*:5432".into()],
            query: false,
        };
        assert!(p.allows("DB.local", 1));
        assert!(p.allows("anything", 5432));
        assert!(!p.allows("other", 1));
        assert!(!Permissions::default().allows("x", 1));
        assert!(p.needs_public_address("db.local", 1));
        assert!(!p.needs_public_address("db.local", 5432));
        assert!(!p.needs_public_address("other", 1));
        let v6 = Permissions {
            network: vec!["[::1]:5432".into(), "localhost:1".into()],
            query: false,
        };
        assert!(v6.allows("::1", 5432));
        assert!(v6.allows("[::1]", 5432));
        assert!(!v6.needs_public_address("::1", 5432));
        assert!(!v6.needs_public_address("localhost", 1));
    }
}
