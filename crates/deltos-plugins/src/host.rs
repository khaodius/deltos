//! What the host answers a plugin: TCP sockets to the servers its manifest names, and
//! read-only queries on the active connection, each only when granted.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value as Json, json};

use crate::manifest::Permissions;
use crate::runtime::Host;

/// Most sockets one plugin instance holds open.
pub const MAX_SOCKETS: usize = 16;
/// Most bytes one read returns.
pub const MAX_READ: usize = 1024 * 1024;
/// Longest a connect or a read waits, whatever the plugin asks.
pub const MAX_WAIT: Duration = Duration::from_secs(60);

/// Runs a read-only query for a panel: `(statement, row limit)` to
/// `{"columns": [...], "rows": [[...]]}`. The app supplies it, bound to the active
/// connection; it refuses statements that could write.
pub type QueryFn = Arc<dyn Fn(&str, u32) -> Result<Json, String> + Send + Sync>;

/// The host side of one plugin instance.
pub struct PluginHost {
    permissions: Permissions,
    sockets: HashMap<u32, TcpStream>,
    next_socket: u32,
    query: Option<QueryFn>,
}

impl std::fmt::Debug for PluginHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginHost")
            .field("sockets", &self.sockets.len())
            .finish_non_exhaustive()
    }
}

impl PluginHost {
    /// A host granting `permissions`. `query` is used only when they include queries.
    pub fn new(permissions: Permissions, query: Option<QueryFn>) -> Self {
        let query = if permissions.query { query } else { None };
        Self {
            permissions,
            sockets: HashMap::new(),
            next_socket: 1,
            query,
        }
    }

    fn socket(&mut self, args: &Json) -> Result<&mut TcpStream, String> {
        let id = args
            .get("socket")
            .and_then(Json::as_u64)
            .ok_or("socket is missing")?;
        self.sockets
            .get_mut(&(id as u32))
            .ok_or_else(|| format!("no socket {id}"))
    }
}

/// Whether `ip` is on the internet rather than this computer or a private network.
fn is_public(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                // 100.64.0.0/10, shared by carriers and some VPNs.
                || (v4.octets()[0] == 100 && v4.octets()[1] & 0xC0 == 64))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || first & 0xFE00 == 0xFC00
                || first & 0xFFC0 == 0xFE80)
        }
    }
}

fn wait(args: &Json) -> Duration {
    args.get("timeout_ms")
        .and_then(Json::as_u64)
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(30))
        .clamp(Duration::from_millis(1), MAX_WAIT)
}

impl Host for PluginHost {
    fn call(&mut self, op: &str, args: &Json) -> Result<Json, String> {
        match op {
            "tcp_connect" => {
                let host = args
                    .get("host")
                    .and_then(Json::as_str)
                    .ok_or("host is missing")?;
                let port = args
                    .get("port")
                    .and_then(Json::as_u64)
                    .and_then(|p| u16::try_from(p).ok())
                    .ok_or("port is missing")?;
                if !self.permissions.allows(host, port) {
                    return Err(format!("this plugin may not connect to {host}:{port}"));
                }
                if self.sockets.len() >= MAX_SOCKETS {
                    return Err("too many open sockets".into());
                }
                let timeout = wait(args);
                let addrs = (host, port)
                    .to_socket_addrs()
                    .map_err(|e| format!("could not resolve {host}: {e}"))?;
                let public_only = self.permissions.needs_public_address(host, port);
                let mut last = format!("could not resolve {host}");
                for addr in addrs {
                    if public_only && !is_public(addr.ip()) {
                        last = format!(
                            "{host} points at a private address, which this plugin may not reach"
                        );
                        continue;
                    }
                    match TcpStream::connect_timeout(&addr, timeout) {
                        Ok(s) => {
                            s.set_nodelay(true).ok();
                            let id = self.next_socket;
                            self.next_socket = self.next_socket.wrapping_add(1).max(1);
                            self.sockets.insert(id, s);
                            return Ok(json!({ "socket": id }));
                        }
                        Err(e) => last = format!("could not connect to {addr}: {e}"),
                    }
                }
                Err(last)
            }
            "tcp_write" => {
                let data = args
                    .get("data")
                    .and_then(Json::as_str)
                    .ok_or("data is missing")?;
                let bytes = B64
                    .decode(data)
                    .map_err(|e| format!("data is not base64: {e}"))?;
                let s = self.socket(args)?;
                s.set_write_timeout(Some(MAX_WAIT)).ok();
                s.write_all(&bytes).map_err(|e| e.to_string())?;
                Ok(json!({ "written": bytes.len() }))
            }
            "tcp_read" => {
                let max = args
                    .get("max")
                    .and_then(Json::as_u64)
                    .map_or(64 * 1024, |m| m as usize)
                    .clamp(1, MAX_READ);
                let timeout = wait(args);
                let s = self.socket(args)?;
                s.set_read_timeout(Some(timeout)).ok();
                let mut buf = vec![0u8; max];
                match s.read(&mut buf) {
                    Ok(0) => Ok(json!({ "data": "", "eof": true })),
                    Ok(n) => Ok(json!({ "data": B64.encode(&buf[..n]), "eof": false })),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        Ok(json!({ "data": "", "eof": false, "timeout": true }))
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            "tcp_close" => {
                let id = args
                    .get("socket")
                    .and_then(Json::as_u64)
                    .ok_or("socket is missing")?;
                if let Some(s) = self.sockets.remove(&(id as u32)) {
                    s.shutdown(std::net::Shutdown::Both).ok();
                }
                Ok(Json::Null)
            }
            "query" => {
                let Some(query) = &self.query else {
                    return Err("this plugin may not run queries".into());
                };
                let sql = args
                    .get("sql")
                    .and_then(Json::as_str)
                    .ok_or("sql is missing")?;
                let limit = args
                    .get("limit")
                    .and_then(Json::as_u64)
                    .map_or(1000, |l| l.min(10_000) as u32);
                query(sql, limit)
            }
            other => Err(format!("{other} is not available to plugins")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    fn granted(rule: &str) -> PluginHost {
        PluginHost::new(
            Permissions {
                network: vec![rule.into()],
                query: false,
            },
            None,
        )
    }

    #[test]
    fn sockets_only_where_granted() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).unwrap();
            s.write_all(b"pong").unwrap();
        });
        let mut host = granted(&format!("127.0.0.1:{port}"));
        let refused = host.call(
            "tcp_connect",
            &json!({"host": "127.0.0.1", "port": port - 1}),
        );
        assert!(refused.unwrap_err().contains("may not connect"));
        let s = host
            .call("tcp_connect", &json!({"host": "127.0.0.1", "port": port}))
            .unwrap();
        let socket = s["socket"].clone();
        host.call(
            "tcp_write",
            &json!({"socket": socket, "data": B64.encode(b"ping")}),
        )
        .unwrap();
        let r = host
            .call("tcp_read", &json!({"socket": socket, "max": 16}))
            .unwrap();
        assert_eq!(B64.decode(r["data"].as_str().unwrap()).unwrap(), b"pong");
        server.join().unwrap();
        let r = host.call("tcp_read", &json!({"socket": socket})).unwrap();
        assert_eq!(r["eof"], json!(true));
        host.call("tcp_close", &json!({"socket": socket})).unwrap();
        assert!(host.call("tcp_read", &json!({"socket": socket})).is_err());
    }

    #[test]
    fn named_hosts_stay_off_private_addresses() {
        let ip = |s: &str| s.parse().unwrap();
        assert!(!is_public(ip("127.0.0.1")));
        assert!(!is_public(ip("10.1.2.3")));
        assert!(!is_public(ip("169.254.169.254")));
        assert!(!is_public(ip("100.64.0.1")));
        assert!(!is_public(ip("::1")));
        assert!(!is_public(ip("fd00::1")));
        assert!(!is_public(ip("::ffff:192.168.0.1")));
        assert!(is_public(ip("93.184.216.34")));
        assert!(is_public(ip("2606:2800::1")));
        // A name that resolves here to this computer, allowed by name: refused.
        if ("localhost.", 9)
            .to_socket_addrs()
            .is_ok_and(|mut a| a.next().is_some())
        {
            let mut host = granted("localhost.:*");
            let err = host
                .call("tcp_connect", &json!({"host": "localhost.", "port": 9}))
                .unwrap_err();
            assert!(err.contains("private address"), "{err}");
        }
    }

    #[test]
    fn queries_need_the_permission() {
        let q: QueryFn = Arc::new(|sql, limit| Ok(json!({"sql": sql, "limit": limit})));
        let mut without = PluginHost::new(Permissions::default(), Some(q.clone()));
        assert!(without.call("query", &json!({"sql": "select 1"})).is_err());
        let mut with = PluginHost::new(
            Permissions {
                network: vec![],
                query: true,
            },
            Some(q),
        );
        let r = with
            .call("query", &json!({"sql": "select 1", "limit": 99_999}))
            .unwrap();
        assert_eq!(r, json!({"sql": "select 1", "limit": 10_000}));
        assert!(with.call("exec", &json!({})).is_err());
    }
}
