//! Encrypted connection files, for moving saved connections and their passwords between
//! computers, such as a Linux and a Windows machine.
//!
//! A vault file is JSON: a header that names the format, the key derivation and its
//! parameters, then the connections, sealed with AES-256-GCM under a key that Argon2id
//! derives from a passphrase. The header is authenticated with the data, so a changed
//! parameter fails like a wrong passphrase. Nothing in the file is readable without the
//! passphrase, and reading never trusts the header's costs beyond fixed limits.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use zeroize::{Zeroize, Zeroizing};

use crate::SavedConnection;

/// What the header's `format` says.
const FORMAT: &str = "deltos-vault";
const VERSION: u32 = 1;
/// The suffix a vault file is saved with.
pub const EXTENSION: &str = "deltosvault";

/// Argon2id costs for new files: 64 MiB, three passes, one lane. A second or so on a
/// laptop, which a person typing the passphrase does not notice and a guesser does.
const M_COST: u32 = 64 * 1024;
const T_COST: u32 = 3;
const P_COST: u32 = 1;

/// The most a file may ask for when it is read: 256 MiB of memory, 8 passes, 4 lanes. A
/// hostile file can cost a few seconds, never the machine.
const MAX_M_COST: u32 = 256 * 1024;
const MAX_T_COST: u32 = 8;
const MAX_P_COST: u32 = 4;
/// Files bigger than this are not vaults.
pub const MAX_FILE: usize = 16 * 1024 * 1024;
/// The shortest passphrase a new file accepts.
pub const MIN_PASSPHRASE: usize = 8;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum VaultError {
    #[error("the passphrase must be at least {MIN_PASSPHRASE} characters")]
    WeakPassphrase,
    #[error("this is not a Deltos connection file")]
    NotAVault,
    #[error("this connection file is from a newer version of Deltos")]
    NewerVersion,
    #[error("the file asks for more work to open than Deltos allows")]
    TooCostly,
    #[error("wrong passphrase, or the file was changed")]
    WrongPassphrase,
    #[error("the file is too large")]
    TooLarge,
    #[error("could not encrypt: {0}")]
    Crypto(String),
}

/// One connection in a vault, with the secrets the keychain holds for it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct VaultEntry {
    pub connection: SavedConnection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_secret: Option<String>,
}

/// Shows whether secrets are there, never what they are.
impl std::fmt::Debug for VaultEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultEntry")
            .field("connection", &self.connection.id)
            .field("password", &self.password.as_ref().map(|_| "…"))
            .field("ssh_secret", &self.ssh_secret.as_ref().map(|_| "…"))
            .finish()
    }
}

impl Drop for VaultEntry {
    fn drop(&mut self) {
        if let Some(p) = &mut self.password {
            p.zeroize();
        }
        if let Some(p) = &mut self.ssh_secret {
            p.zeroize();
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Header {
    format: String,
    version: u32,
    kdf: String,
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
    salt: String,
    nonce: String,
}

impl Header {
    /// The bytes authenticated with the data: every header field, in a fixed order.
    fn aad(&self) -> Vec<u8> {
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            self.format,
            self.version,
            self.kdf,
            self.m_cost,
            self.t_cost,
            self.p_cost,
            self.salt,
            self.nonce
        )
        .into_bytes()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct File {
    #[serde(flatten)]
    header: Header,
    data: String,
}

#[derive(Serialize, Deserialize)]
struct Body {
    connections: Vec<VaultEntry>,
}

fn derive_key(
    passphrase: &str,
    salt: &[u8],
    m: u32,
    t: u32,
    p: u32,
) -> Result<Zeroizing<[u8; 32]>, VaultError> {
    let params = Params::new(m, t, p, Some(32)).map_err(|e| VaultError::Crypto(e.to_string()))?;
    let mut key = Zeroizing::new([0u8; 32]);
    // The same passphrase typed on Linux and Windows may compose accents differently.
    let normalized = Zeroizing::new(passphrase.nfkc().collect::<String>());
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(normalized.as_bytes(), salt, key.as_mut())
        .map_err(|e| VaultError::Crypto(e.to_string()))?;
    Ok(key)
}

fn random<const N: usize>() -> Result<[u8; N], VaultError> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out).map_err(|e| VaultError::Crypto(e.to_string()))?;
    Ok(out)
}

/// Seals `entries` under `passphrase`, as the text of a vault file.
pub fn seal(entries: &[VaultEntry], passphrase: &str) -> Result<String, VaultError> {
    seal_with(entries, passphrase, M_COST, T_COST, P_COST)
}

fn seal_with(
    entries: &[VaultEntry],
    passphrase: &str,
    m: u32,
    t: u32,
    p: u32,
) -> Result<String, VaultError> {
    if passphrase.chars().count() < MIN_PASSPHRASE {
        return Err(VaultError::WeakPassphrase);
    }
    let salt: [u8; 16] = random()?;
    let nonce: [u8; 12] = random()?;
    let header = Header {
        format: FORMAT.into(),
        version: VERSION,
        kdf: "argon2id".into(),
        m_cost: m,
        t_cost: t,
        p_cost: p,
        salt: B64.encode(salt),
        nonce: B64.encode(nonce),
    };
    let key = derive_key(passphrase, &salt, m, t, p)?;
    let cipher =
        Aes256Gcm::new_from_slice(key.as_ref()).map_err(|e| VaultError::Crypto(e.to_string()))?;
    let body = Body {
        connections: entries.to_vec(),
    };
    let plain =
        Zeroizing::new(serde_json::to_vec(&body).map_err(|e| VaultError::Crypto(e.to_string()))?);
    let aad = header.aad();
    let sealed = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &plain,
                aad: &aad,
            },
        )
        .map_err(|e| VaultError::Crypto(e.to_string()))?;
    let file = File {
        header,
        data: B64.encode(sealed),
    };
    serde_json::to_string_pretty(&file).map_err(|e| VaultError::Crypto(e.to_string()))
}

/// Whether `bytes` look like a vault file, without opening it.
pub fn is_vault(bytes: &[u8]) -> bool {
    let bytes = strip_bom(bytes);
    let head = &bytes[..bytes.len().min(512)];
    let head = String::from_utf8_lossy(head);
    head.trim_start().starts_with('{') && head.contains(&format!("\"{FORMAT}\""))
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Opens a vault file with `passphrase`.
pub fn open(bytes: &[u8], passphrase: &str) -> Result<Vec<VaultEntry>, VaultError> {
    if bytes.len() > MAX_FILE {
        return Err(VaultError::TooLarge);
    }
    let bytes = strip_bom(bytes);
    let file: File = serde_json::from_slice(bytes).map_err(|_| VaultError::NotAVault)?;
    let h = &file.header;
    if h.format != FORMAT {
        return Err(VaultError::NotAVault);
    }
    if h.version > VERSION {
        return Err(VaultError::NewerVersion);
    }
    if h.version != VERSION || h.kdf != "argon2id" {
        return Err(VaultError::NotAVault);
    }
    if h.m_cost > MAX_M_COST || h.t_cost > MAX_T_COST || h.p_cost > MAX_P_COST {
        return Err(VaultError::TooCostly);
    }
    let salt = B64.decode(&h.salt).map_err(|_| VaultError::NotAVault)?;
    let nonce: [u8; 12] = B64
        .decode(&h.nonce)
        .ok()
        .and_then(|n| n.try_into().ok())
        .ok_or(VaultError::NotAVault)?;
    let sealed = B64.decode(&file.data).map_err(|_| VaultError::NotAVault)?;
    // Argon2 refuses salts under 8 bytes and costs under its minimums; either is a
    // damaged file rather than a wrong passphrase.
    let key = derive_key(passphrase, &salt, h.m_cost, h.t_cost, h.p_cost)
        .map_err(|_| VaultError::NotAVault)?;
    let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| VaultError::NotAVault)?;
    let aad = h.aad();
    let plain = Zeroizing::new(
        cipher
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: &sealed,
                    aad: &aad,
                },
            )
            .map_err(|_| VaultError::WrongPassphrase)?,
    );
    let body: Body = serde_json::from_slice(&plain).map_err(|_| VaultError::NotAVault)?;
    Ok(body.connections)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cheap costs so tests run fast; the format is the same.
    fn seal_fast(entries: &[VaultEntry], pass: &str) -> String {
        seal_with(entries, pass, 64, 1, 1).unwrap()
    }

    fn entry(name: &str) -> VaultEntry {
        let mut connection = SavedConnection {
            id: format!("id-{name}"),
            name: name.into(),
            ..SavedConnection::default()
        };
        connection.config.host = "db.example.com".into();
        connection.config.user = "app".into();
        VaultEntry {
            connection,
            password: Some("s3cret".into()),
            ssh_secret: None,
        }
    }

    #[test]
    fn round_trip() {
        let entries = vec![entry("prod"), entry("dev")];
        let text = seal_fast(&entries, "correct horse");
        assert!(is_vault(text.as_bytes()));
        assert!(!text.contains("s3cret"));
        assert!(!text.contains("db.example.com"));
        let opened = open(text.as_bytes(), "correct horse").unwrap();
        assert_eq!(opened, entries);
    }

    #[test]
    fn wrong_passphrase_and_tampering_fail() {
        let text = seal_fast(&[entry("prod")], "correct horse");
        assert_eq!(
            open(text.as_bytes(), "wrong horse!").unwrap_err(),
            VaultError::WrongPassphrase
        );
        // A changed header field is caught by the authentication.
        let mut file: serde_json::Value = serde_json::from_str(&text).unwrap();
        file["t_cost"] = 2.into();
        let changed = serde_json::to_vec(&file).unwrap();
        assert_eq!(
            open(&changed, "correct horse").unwrap_err(),
            VaultError::WrongPassphrase
        );
        // So is a changed byte of the data.
        let mut file: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut data = B64.decode(file["data"].as_str().unwrap()).unwrap();
        data[0] ^= 1;
        file["data"] = B64.encode(data).into();
        let changed = serde_json::to_vec(&file).unwrap();
        assert_eq!(
            open(&changed, "correct horse").unwrap_err(),
            VaultError::WrongPassphrase
        );
    }

    #[test]
    fn refuses_weak_passphrases_and_bad_files() {
        assert_eq!(
            seal(&[entry("a")], "short").unwrap_err(),
            VaultError::WeakPassphrase
        );
        assert_eq!(open(b"", "x").unwrap_err(), VaultError::NotAVault);
        assert_eq!(open(b"{}", "x").unwrap_err(), VaultError::NotAVault);
        assert_eq!(
            open("\u{0}\u{ffff}garbage".as_bytes(), "x").unwrap_err(),
            VaultError::NotAVault
        );
        assert!(!is_vault(b"[connections]"));
        let text = seal_fast(&[entry("a")], "correct horse");
        // Costs above the limits are refused before any work is done.
        let mut file: serde_json::Value = serde_json::from_str(&text).unwrap();
        file["m_cost"] = (MAX_M_COST + 1).into();
        assert_eq!(
            open(&serde_json::to_vec(&file).unwrap(), "correct horse").unwrap_err(),
            VaultError::TooCostly
        );
        let mut file: serde_json::Value = serde_json::from_str(&text).unwrap();
        file["version"] = 2.into();
        assert_eq!(
            open(&serde_json::to_vec(&file).unwrap(), "correct horse").unwrap_err(),
            VaultError::NewerVersion
        );
        // A short salt or nonce is a damaged file.
        let mut file: serde_json::Value = serde_json::from_str(&text).unwrap();
        file["salt"] = B64.encode([1u8, 2]).into();
        assert_eq!(
            open(&serde_json::to_vec(&file).unwrap(), "correct horse").unwrap_err(),
            VaultError::NotAVault
        );
        let mut file: serde_json::Value = serde_json::from_str(&text).unwrap();
        file["nonce"] = B64.encode([1u8; 5]).into();
        assert_eq!(
            open(&serde_json::to_vec(&file).unwrap(), "correct horse").unwrap_err(),
            VaultError::NotAVault
        );
        assert_eq!(
            open(&vec![b' '; MAX_FILE + 1], "x").unwrap_err(),
            VaultError::TooLarge
        );
    }

    #[test]
    fn passphrases_are_normalized_and_boms_skipped() {
        // "é" precomposed when sealing, decomposed when opening.
        let text = seal_fast(&[entry("a")], "caf\u{e9} au lait");
        assert!(open(text.as_bytes(), "cafe\u{301} au lait").is_ok());
        let mut with_bom = b"\xEF\xBB\xBF".to_vec();
        with_bom.extend_from_slice(text.as_bytes());
        assert!(is_vault(&with_bom));
        assert!(open(&with_bom, "caf\u{e9} au lait").is_ok());
        // Secrets never show in debug output.
        assert!(!format!("{:?}", entry("a")).contains("s3cret"));
    }

    #[test]
    fn default_costs_are_within_the_limits() {
        const { assert!(M_COST <= MAX_M_COST && T_COST <= MAX_T_COST && P_COST <= MAX_P_COST) };
    }
}
