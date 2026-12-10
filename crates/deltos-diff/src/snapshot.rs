//! The structure of one namespace, read live or saved to a file.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use deltos_data::{Connection, DriverKind, Error, ObjectInfo, ObjectKind, ObjectRef, Result};
use deltos_drivers::ddl::Flavor;
use serde::{Deserialize, Serialize};

/// The snapshot file format this build writes and reads.
pub const FORMAT: u32 = 1;

/// The objects a snapshot keeps: what has a structure worth comparing.
pub fn compared(kind: ObjectKind) -> bool {
    matches!(
        kind,
        ObjectKind::Table
            | ObjectKind::View
            | ObjectKind::MaterializedView
            | ObjectKind::Collection
    )
}

/// One namespace's tables, views and collections with their structure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaSnapshot {
    pub format: u32,
    pub kind: DriverKind,
    /// The server's version banner, which decides what its statements may use (SQLite's
    /// `DROP COLUMN`, for one).
    pub server_version: String,
    /// Where it was read: a connection's name, or a file's.
    pub label: String,
    pub namespace: Vec<String>,
    /// Seconds since 1970 when it was read.
    pub taken_at: u64,
    pub objects: Vec<SnapshotObject>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotObject {
    pub object: ObjectRef,
    pub info: ObjectInfo,
}

impl SchemaSnapshot {
    pub fn new(kind: DriverKind, server_version: &str, label: &str, namespace: &[String]) -> Self {
        Self {
            format: FORMAT,
            kind,
            server_version: server_version.to_owned(),
            label: label.to_owned(),
            namespace: namespace.to_vec(),
            taken_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            objects: Vec::new(),
        }
    }

    /// The statement flavor of the database it came from, if Deltos writes statements for it.
    pub fn flavor(&self) -> Option<Flavor> {
        Flavor::of(self.kind, &self.server_version)
    }

    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string_pretty(self)
            .map_err(|e| Error::Other(format!("could not write the snapshot: {e}")))
    }

    /// Reads a snapshot file. Run counts and sizes are not part of the comparison and
    /// may be left out of a hand-written file.
    pub fn from_json(text: &str) -> Result<Self> {
        let snapshot: SchemaSnapshot = serde_json::from_str(text)
            .map_err(|e| Error::Other(format!("this is not a Deltos schema snapshot: {e}")))?;
        if snapshot.format > FORMAT {
            return Err(Error::Other(format!(
                "this snapshot was saved by a newer Deltos (format {}); update to read it",
                snapshot.format
            )));
        }
        Ok(snapshot)
    }
}

/// Reads the structure of every table, view and collection in `namespace`. `progress`
/// hears how many objects are done of how many; setting `cancel` stops between objects.
pub async fn capture(
    conn: &dyn Connection,
    label: &str,
    namespace: &[String],
    cancel: &AtomicBool,
    progress: &(dyn Fn(usize, usize) + Send + Sync),
) -> Result<SchemaSnapshot> {
    let mut snapshot = SchemaSnapshot::new(conn.kind(), &conn.server_version(), label, namespace);
    let mut objects: Vec<ObjectRef> = conn
        .objects(namespace)
        .await?
        .into_iter()
        .map(|e| e.object)
        .filter(|o| compared(o.kind))
        .collect();
    objects.sort_by(|a, b| a.name.cmp(&b.name));
    let total = objects.len();
    progress(0, total);
    for (done, object) in objects.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let mut info = conn.describe(&object).await?;
        // Counts change by the minute and say nothing about structure.
        info.estimated_rows = None;
        info.size_bytes = None;
        snapshot.objects.push(SnapshotObject { object, info });
        progress(done + 1, total);
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use deltos_data::{Column, ValueKind};

    #[test]
    fn round_trips_through_json() {
        let mut snapshot = SchemaSnapshot::new(
            DriverKind::Postgres,
            "PostgreSQL 16",
            "dev",
            &["app".into(), "public".into()],
        );
        snapshot.objects.push(SnapshotObject {
            object: ObjectRef {
                namespace: vec!["app".into(), "public".into()],
                name: "users".into(),
                kind: ObjectKind::Table,
            },
            info: ObjectInfo {
                columns: vec![Column::new("id", "int4", ValueKind::Int)],
                ..Default::default()
            },
        });
        let text = snapshot.to_json().unwrap();
        assert_eq!(SchemaSnapshot::from_json(&text).unwrap(), snapshot);
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        assert!(SchemaSnapshot::from_json("{}").is_err());
        assert!(SchemaSnapshot::from_json("not json").is_err());
        let mut newer = SchemaSnapshot::new(DriverKind::Sqlite, "SQLite 3.45", "f", &[]);
        newer.format = FORMAT + 1;
        let err = SchemaSnapshot::from_json(&newer.to_json().unwrap()).unwrap_err();
        assert!(err.to_string().contains("newer"), "{err}");
    }
}
