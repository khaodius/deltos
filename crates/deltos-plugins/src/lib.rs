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

/// An installed plugin: its folder and manifest. The module is read when the plugin
/// starts, so plugins that are off cost nothing.
#[derive(Debug, Clone)]
pub struct Installed {
    pub dir: PathBuf,
    pub manifest: Arc<Manifest>,
}

impl Installed {
    /// Reads the plugin's module.
    pub fn module(&self) -> Result<Arc<[u8]>, Error> {
        read_bounded(&self.dir.join(&self.manifest.entry), runtime::MAX_MODULE).map(Arc::from)
    }

    /// The folder's own name, which tells two copies of a plugin apart.
    pub fn folder(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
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
    let entry = dir.join(&manifest.entry);
    if regular_file(&entry)?.len() > runtime::MAX_MODULE {
        return Err(Error::Io(format!("{} is too large", entry.display())));
    }
    Ok(Installed {
        dir: dir.to_owned(),
        manifest: Arc::new(manifest),
    })
}

/// The metadata of `path` when it is a regular file. Links, pipes and devices are
/// refused before anything opens them: a pipe would block the open forever.
fn regular_file(path: &Path) -> Result<std::fs::Metadata, Error> {
    let m = std::fs::symlink_metadata(path)
        .map_err(|e| Error::Io(format!("could not read {}: {e}", path.display())))?;
    if !m.file_type().is_file() {
        return Err(Error::Io(format!("{} is not a plain file", path.display())));
    }
    Ok(m)
}

fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>, Error> {
    use std::io::Read;
    regular_file(path)?;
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
    // Linked folders are skipped: a plugin is what sits in the folder itself.
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .filter(|p| p.join("plugin.toml").exists())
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
        assert_eq!(&*found[0].module().unwrap(), b"\0asm");
        assert_eq!(found[0].folder(), "a");
        assert!(discover(&root.join("missing")).0.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_links_and_pipes() {
        let root = std::env::temp_dir().join(format!("deltos-plugin-links-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        let manifest = "id = \"x\"\nname = \"X\"\nversion = \"1\"\napi = 1\nkind = \"panel\"\n";
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("plugin.toml"), manifest).unwrap();
        std::fs::write(real.join("elsewhere.wasm"), b"\0asm").unwrap();
        std::os::unix::fs::symlink(real.join("elsewhere.wasm"), real.join("plugin.wasm")).unwrap();
        let fifo = root.join("fifo");
        std::fs::create_dir_all(&fifo).unwrap();
        std::fs::write(fifo.join("plugin.toml"), manifest.replace("\"x\"", "\"y\"")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(fifo.join("plugin.wasm"))
            .status()
            .is_ok_and(|s| s.success());
        let plugins = root.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::os::unix::fs::symlink(&real, plugins.join("linked")).unwrap();
        // A linked folder is skipped; a linked or piped module is refused without blocking.
        assert!(discover(&plugins).0.is_empty());
        assert!(matches!(load(&real), Err(Error::Io(_))));
        if made {
            assert!(matches!(load(&fifo), Err(Error::Io(_))));
        }
        std::fs::remove_dir_all(&root).ok();
    }
}
