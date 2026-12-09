//! WebAssembly plugins: panels that dock like any other, and database drivers whose
//! connections open like built-in ones.
//!
//! A plugin is a folder in the plugins directory holding `plugin.toml` (see
//! [`manifest::Manifest`]) and a WebAssembly module. Modules run in an interpreter with
//! bounded memory and a fuel budget per call, on a thread of their own, and reach nothing
//! on the computer except what their manifest declares and the person enables: TCP to the
//! servers it names, and read-only queries on the active connection. A plugin is off until
//! it is enabled in Settings. `docs/PLUGINS.md` describes the interface for plugin authors.

use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod driver;
pub mod host;
pub mod manifest;
pub mod runtime;
pub mod view;
pub mod worker;

pub use manifest::{API_VERSION, Manifest, Permissions, PluginKind};

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("plugin.toml: {0}")]
    Manifest(String),
    #[error("built for plugin interface {0}; this version of Deltos speaks {API_VERSION}")]
    Api(u32),
    #[error("{0}")]
    Module(String),
    #[error("{0}")]
    Plugin(String),
    #[error("{0}")]
    Io(String),
}

/// An installed plugin, read from its folder.
#[derive(Debug, Clone)]
pub struct Installed {
    pub dir: PathBuf,
    pub manifest: Arc<Manifest>,
    pub wasm: Arc<[u8]>,
}

/// A folder that looked like a plugin but could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broken {
    pub dir: PathBuf,
    pub error: Error,
}

/// Reads the plugin in `dir`.
pub fn load(dir: &Path) -> Result<Installed, Error> {
    let manifest_path = dir.join("plugin.toml");
    let text = read_bounded(&manifest_path, manifest::MAX_MANIFEST)?;
    let manifest = Manifest::parse(&String::from_utf8_lossy(&text))?;
    let wasm = read_bounded(&dir.join(&manifest.entry), runtime::MAX_MODULE)?;
    Ok(Installed {
        dir: dir.to_owned(),
        manifest: Arc::new(manifest),
        wasm: wasm.into(),
    })
}

fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>, Error> {
    use std::io::Read;
    let file = std::fs::File::open(path)
        .map_err(|e| Error::Io(format!("could not read {}: {e}", path.display())))?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(Error::Io(format!("{} is not a file", path.display())));
    }
    let mut out = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut out)
        .map_err(|e| Error::Io(format!("could not read {}: {e}", path.display())))?;
    if out.len() as u64 > max {
        return Err(Error::Io(format!("{} is too large", path.display())));
    }
    Ok(out)
}

/// Every plugin in `root`, one per folder, and the folders that failed to load. Two
/// plugins with one id keep the first by folder name.
pub fn discover(root: &Path) -> (Vec<Installed>, Vec<Broken>) {
    let mut found = Vec::new();
    let mut broken = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return (found, broken);
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join("plugin.toml").is_file())
        .take(256)
        .collect();
    dirs.sort();
    for dir in dirs {
        match load(&dir) {
            Ok(p)
                if found
                    .iter()
                    .any(|f: &Installed| f.manifest.id == p.manifest.id) =>
            {
                broken.push(Broken {
                    dir,
                    error: Error::Manifest(format!(
                        "another plugin already has the id {}",
                        p.manifest.id
                    )),
                });
            }
            Ok(p) => found.push(p),
            Err(error) => broken.push(Broken { dir, error }),
        }
    }
    (found, broken)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_plugins_and_reports_broken_ones() {
        let root = std::env::temp_dir().join(format!("deltos-plugins-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        let write = |dir: &str, manifest: &str, wasm: Option<&[u8]>| {
            let d = root.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("plugin.toml"), manifest).unwrap();
            if let Some(w) = wasm {
                std::fs::write(d.join("plugin.wasm"), w).unwrap();
            }
        };
        let panel = |id: &str| {
            format!("id = \"{id}\"\nname = \"P\"\nversion = \"1\"\napi = 1\nkind = \"panel\"\n")
        };
        write("a", &panel("one"), Some(b"\0asm"));
        write("b", &panel("one"), Some(b"\0asm"));
        write("c", &panel("two"), None);
        write("d", "id = ", None);
        std::fs::create_dir_all(root.join("not-a-plugin")).unwrap();
        let (found, broken) = discover(&root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].manifest.id, "one");
        assert_eq!(broken.len(), 3);
        assert!(broken[0].error.to_string().contains("already has the id"));
        assert!(matches!(broken[1].error, Error::Io(_)));
        assert!(matches!(broken[2].error, Error::Manifest(_)));
        assert!(discover(&root.join("missing")).0.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }
}
