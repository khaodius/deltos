//! Drivers added at run time, such as the WASM plugins the app loads. Each registers under
//! an id of its own; connections to it are [`DriverKind::Plugin`] with that id in
//! [`ConnectionConfig::plugin`], and [`crate::driver_for`] finds the driver.
//!
//! [`ConnectionConfig::plugin`]: deltos_data::ConnectionConfig::plugin
//! [`DriverKind::Plugin`]: deltos_data::DriverKind::Plugin

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use deltos_data::Driver;

/// A registered plugin driver.
#[derive(Clone)]
pub struct PluginDriver {
    pub id: String,
    /// The name the connection form shows.
    pub label: String,
    pub driver: Arc<dyn Driver>,
}

impl std::fmt::Debug for PluginDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginDriver")
            .field("id", &self.id)
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

static REGISTRY: RwLock<BTreeMap<String, PluginDriver>> = RwLock::new(BTreeMap::new());

/// Adds `driver` under `id`, replacing any driver registered there before. Its
/// [`Driver::kind`] and its connections' kind should be
/// [`DriverKind::Plugin`](deltos_data::DriverKind::Plugin).
pub fn register(id: impl Into<String>, label: impl Into<String>, driver: Arc<dyn Driver>) {
    let id = id.into();
    let entry = PluginDriver {
        id: id.clone(),
        label: label.into(),
        driver,
    };
    if let Ok(mut map) = REGISTRY.write() {
        map.insert(id, entry);
    }
}

/// Removes the driver registered under `id`. Connections already open stay open.
pub fn unregister(id: &str) {
    if let Ok(mut map) = REGISTRY.write() {
        map.remove(id);
    }
}

/// The driver registered under `id`.
pub fn get(id: &str) -> Option<Arc<dyn Driver>> {
    REGISTRY
        .read()
        .ok()
        .and_then(|map| map.get(id).map(|p| p.driver.clone()))
}

/// Every registered plugin driver, by id.
pub fn list() -> Vec<PluginDriver> {
    REGISTRY
        .read()
        .map(|map| map.values().cloned().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use deltos_data::{Connection, ConnectionConfig, DriverKind, Error, Result};
    use futures::future::BoxFuture;

    struct Fake;

    impl Driver for Fake {
        fn kind(&self) -> DriverKind {
            DriverKind::Plugin
        }

        fn connect<'a>(
            &'a self,
            _config: &'a ConnectionConfig,
        ) -> BoxFuture<'a, Result<Arc<dyn Connection>>> {
            Box::pin(async { Err(Error::Unsupported("connecting")) })
        }
    }

    #[test]
    fn registers_and_finds_plugins() {
        register("test.fake", "Fake", Arc::new(Fake));
        let config = ConnectionConfig {
            plugin: Some("test.fake".into()),
            ..Default::default()
        };
        assert!(crate::driver_for(DriverKind::Plugin, &config).is_some());
        assert!(list().iter().any(|p| p.id == "test.fake"));
        unregister("test.fake");
        assert!(crate::driver_for(DriverKind::Plugin, &config).is_none());
        assert!(crate::driver_for(DriverKind::Plugin, &ConnectionConfig::default()).is_none());
    }
}
