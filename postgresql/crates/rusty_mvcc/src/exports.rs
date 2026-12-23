//! Exported snapshots for parallel operations such as `pg_dump`.
//!
//! [`ExportedSnapshots`] keeps a snapshot alive under a generated id until the
//! exporting transaction ends and every importer has released it. Exported
//! snapshots are also registered in the [`SnapshotRegistry`], so they hold the
//! vacuum horizon back while they are live.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

use crate::error::MvccError;
use crate::manager::TransactionHandle;
use crate::snapshot::Snapshot;
use crate::snapshot_registry::SnapshotGuard;

/// Isolation level of a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum IsolationLevel {
    /// Each statement sees a fresh snapshot.
    #[default]
    ReadCommitted,
    /// One snapshot for the whole transaction.
    RepeatableRead,
    /// Repeatable read plus serializable conflict detection.
    Serializable,
}

impl IsolationLevel {
    /// Returns `true` when the level may be the source of an imported
    /// snapshot.
    #[must_use]
    pub fn allows_snapshot_import(self) -> bool {
        matches!(self, Self::RepeatableRead | Self::Serializable)
    }

    /// Returns the SQL name of the level.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ReadCommitted => "read committed",
            Self::RepeatableRead => "repeatable read",
            Self::Serializable => "serializable",
        }
    }
}

impl fmt::Display for IsolationLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug)]
struct ExportedEntry {
    guard: SnapshotGuard,
    exporter: TransactionHandle,
    isolation: IsolationLevel,
    exporter_alive: bool,
    importers: usize,
}

/// A snapshot acquired by an importing transaction.
#[derive(Debug)]
pub struct ExportedHandle {
    id: String,
    snapshot: Snapshot,
    isolation: IsolationLevel,
}

impl ExportedHandle {
    /// Returns the export id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the imported snapshot.
    #[must_use]
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Returns the isolation level of the exporting transaction.
    #[must_use]
    pub fn isolation(&self) -> IsolationLevel {
        self.isolation
    }
}

#[derive(Debug, Default)]
struct ExportState {
    entries: BTreeMap<String, ExportedEntry>,
    counter: u64,
}

/// Registry of snapshots exported by running transactions.
#[derive(Debug, Default)]
pub struct ExportedSnapshots {
    state: Mutex<ExportState>,
}

impl ExportedSnapshots {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores `guard` for `exporter` and returns the generated id.
    ///
    /// Ids look like `00000003-0000001B-0`: the snapshot bounds in uppercase
    /// hex followed by a decimal counter that keeps concurrent exports
    /// distinct even when their snapshots are identical.
    pub fn export(
        &self,
        guard: SnapshotGuard,
        exporter: TransactionHandle,
        isolation: IsolationLevel,
    ) -> String {
        let mut state = crate::lock(&self.state);
        let snapshot = guard.snapshot();
        let id = format!(
            "{:08X}-{:08X}-{}",
            snapshot.xmin().as_u32(),
            snapshot.xmax().as_u32(),
            state.counter
        );
        state.counter = state.counter.wrapping_add(1);
        state.entries.insert(
            id.clone(),
            ExportedEntry {
                guard,
                exporter,
                isolation,
                exporter_alive: true,
                importers: 0,
            },
        );
        id
    }

    /// Acquires an import reference on `id`.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when the id is not live.
    pub fn acquire(&self, id: &str) -> Result<ExportedHandle, MvccError> {
        let mut state = crate::lock(&self.state);
        let entry = state.entries.get_mut(id).ok_or_else(|| {
            MvccError::Unsupported(format!("exported snapshot {id} is not available"))
        })?;
        entry.importers += 1;
        Ok(ExportedHandle {
            id: id.to_string(),
            snapshot: entry.guard.snapshot().clone(),
            isolation: entry.isolation,
        })
    }

    /// Releases one import reference.
    pub fn release_import(&self, id: &str) {
        let mut state = crate::lock(&self.state);
        if let Some(entry) = state.entries.get_mut(id) {
            entry.importers = entry.importers.saturating_sub(1);
        }
        cleanup(&mut state, id);
    }

    /// Marks every export of `exporter` as no longer owned by a live
    /// transaction, removing entries with no importers.
    pub fn release_exporter(&self, exporter: TransactionHandle) {
        let mut state = crate::lock(&self.state);
        let ids: Vec<String> = state
            .entries
            .iter()
            .filter(|(_, entry)| entry.exporter == exporter && entry.exporter_alive)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(entry) = state.entries.get_mut(&id) {
                entry.exporter_alive = false;
            }
            cleanup(&mut state, &id);
        }
    }

    /// Returns `true` when `id` is still available.
    #[must_use]
    pub fn is_live(&self, id: &str) -> bool {
        crate::lock(&self.state).entries.contains_key(id)
    }

    /// Returns the number of importers holding `id`.
    #[must_use]
    pub fn importers(&self, id: &str) -> Option<usize> {
        crate::lock(&self.state)
            .entries
            .get(id)
            .map(|entry| entry.importers)
    }

    /// Returns the exporter of `id`.
    #[must_use]
    pub fn exporter(&self, id: &str) -> Option<TransactionHandle> {
        crate::lock(&self.state)
            .entries
            .get(id)
            .map(|entry| entry.exporter)
    }

    /// Returns the isolation level recorded for `id`.
    #[must_use]
    pub fn isolation(&self, id: &str) -> Option<IsolationLevel> {
        crate::lock(&self.state)
            .entries
            .get(id)
            .map(|entry| entry.isolation)
    }

    /// Returns the number of live exported snapshots.
    #[must_use]
    pub fn len(&self) -> usize {
        crate::lock(&self.state).entries.len()
    }

    /// Returns `true` when nothing is exported.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn cleanup(state: &mut ExportState, id: &str) {
    let remove = state
        .entries
        .get(id)
        .is_some_and(|entry| !entry.exporter_alive && entry.importers == 0);
    if remove {
        state.entries.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::{ExportedSnapshots, IsolationLevel};
    use crate::manager::TransactionManager;
    use crate::snapshot::Snapshot;
    use crate::xid::{CommandId, TransactionId};
    use std::collections::BTreeSet;
    use std::sync::Arc;

    fn snapshot(xmin: u32, xmax: u32) -> Snapshot {
        Snapshot::new(
            TransactionId::from_u32(xmin),
            TransactionId::from_u32(xmax),
            Vec::new(),
            CommandId::FIRST,
        )
    }

    #[test]
    fn isolation_levels_gate_imports() {
        assert!(!IsolationLevel::ReadCommitted.allows_snapshot_import());
        assert!(IsolationLevel::RepeatableRead.allows_snapshot_import());
        assert!(IsolationLevel::Serializable.allows_snapshot_import());
        assert_eq!(IsolationLevel::Serializable.to_string(), "serializable");
        assert_eq!(IsolationLevel::default(), IsolationLevel::ReadCommitted);
    }

    #[test]
    fn export_ids_are_distinct_and_live() {
        let manager = TransactionManager::new(TransactionId::from_u32(100));
        let handle = manager.begin();
        let registry = manager.snapshot_registry();
        let exports = ExportedSnapshots::new();

        let first = exports.export(
            registry.register(snapshot(10, 20)),
            handle,
            IsolationLevel::RepeatableRead,
        );
        let second = exports.export(
            registry.register(snapshot(10, 20)),
            handle,
            IsolationLevel::RepeatableRead,
        );
        assert_ne!(first, second);
        assert_eq!(first.split('-').count(), 3);
        assert!(first.starts_with("0000000A-00000014-"));
        assert!(exports.is_live(&first));
        assert_eq!(
            exports.isolation(&first),
            Some(IsolationLevel::RepeatableRead)
        );
        assert_eq!(exports.len(), 2);
    }

    #[test]
    fn concurrent_exports_are_thread_safe() {
        let manager = TransactionManager::new(TransactionId::from_u32(100));
        let registry = manager.snapshot_registry().clone();
        let exports = Arc::new(ExportedSnapshots::new());
        let handles: Vec<_> = (0..8u32).map(|_| manager.begin()).collect();
        let mut joins = Vec::new();
        for (index, handle) in handles.into_iter().enumerate() {
            let registry = registry.clone();
            let exports = Arc::clone(&exports);
            joins.push(std::thread::spawn(move || {
                let guard = registry.register(snapshot(10 + index as u32, 100));
                exports.export(guard, handle, IsolationLevel::Serializable)
            }));
        }
        let mut ids = BTreeSet::new();
        for join in joins {
            assert!(ids.insert(join.join().unwrap()));
        }
        assert_eq!(exports.len(), 8);
    }

    #[test]
    fn importer_refcounts_keep_an_export_alive() {
        let manager = TransactionManager::new(TransactionId::from_u32(100));
        let handle = manager.begin();
        let registry = manager.snapshot_registry();
        let exports = ExportedSnapshots::new();
        let id = exports.export(
            registry.register(snapshot(10, 20)),
            handle,
            IsolationLevel::Serializable,
        );

        let acquired = exports.acquire(&id).unwrap();
        assert_eq!(acquired.snapshot().xmin().as_u32(), 10);
        assert_eq!(exports.importers(&id), Some(1));
        exports.release_exporter(handle);
        assert!(exports.is_live(&id), "an importer still holds it");
        exports.release_import(&id);
        assert!(!exports.is_live(&id));
        assert!(exports.acquire(&id).is_err());
    }
}
