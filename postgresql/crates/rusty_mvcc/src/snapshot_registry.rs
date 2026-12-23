//! A registry of live snapshots used to compute the vacuum horizon.
//!
//! [`SnapshotRegistry::register`] returns a [`SnapshotGuard`] that removes the
//! snapshot again when dropped, so a long-running query keeps the horizon back
//! for exactly as long as it runs.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use crate::snapshot::Snapshot;
use crate::vacuum::FreezeHorizon;
use crate::xid::TransactionId;

#[derive(Debug, Default)]
struct RegistryState {
    next_id: u64,
    entries: BTreeMap<u64, Snapshot>,
}

/// Tracks snapshots of running transactions.
#[derive(Debug, Clone, Default)]
pub struct SnapshotRegistry {
    state: Arc<Mutex<RegistryState>>,
}

impl SnapshotRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `snapshot` and returns a guard that unregisters it on drop.
    #[must_use]
    pub fn register(&self, snapshot: Snapshot) -> SnapshotGuard {
        let mut state = crate::lock(&self.state);
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.entries.insert(id, snapshot.clone());
        drop(state);
        SnapshotGuard {
            registry: self.clone(),
            id,
            snapshot,
        }
    }

    /// Returns the oldest `xmin` across registered snapshots.
    #[must_use]
    pub fn oldest_xmin(&self) -> Option<TransactionId> {
        let state = crate::lock(&self.state);
        state
            .entries
            .values()
            .map(Snapshot::xmin)
            .reduce(TransactionId::min)
    }

    /// Computes a freeze horizon from the oldest registered snapshot.
    #[must_use]
    pub fn freeze_horizon(&self, freeze_min_age: u32) -> Option<FreezeHorizon> {
        self.oldest_xmin()
            .map(|xmin| FreezeHorizon::from_age(xmin, freeze_min_age))
    }

    /// Returns the number of registered snapshots.
    #[must_use]
    pub fn len(&self) -> usize {
        crate::lock(&self.state).entries.len()
    }

    /// Returns `true` when no snapshot is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn unregister(&self, id: u64) {
        crate::lock(&self.state).entries.remove(&id);
    }
}

/// Keeps one snapshot registered until it is dropped.
#[derive(Debug)]
pub struct SnapshotGuard {
    registry: SnapshotRegistry,
    id: u64,
    snapshot: Snapshot,
}

impl SnapshotGuard {
    /// Returns the guard's registration id.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the registered snapshot.
    #[must_use]
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }
}

impl Deref for SnapshotGuard {
    type Target = Snapshot;

    fn deref(&self) -> &Self::Target {
        &self.snapshot
    }
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        self.registry.unregister(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::SnapshotRegistry;
    use crate::snapshot::Snapshot;
    use crate::xid::{CommandId, TransactionId};

    fn snapshot(xmin: u32, xmax: u32) -> Snapshot {
        Snapshot::new(
            TransactionId::from_u32(xmin),
            TransactionId::from_u32(xmax),
            Vec::new(),
            CommandId::FIRST,
        )
    }

    #[test]
    fn register_and_unregister_raii() {
        let registry = SnapshotRegistry::new();
        assert!(registry.is_empty());
        let guard = registry.register(snapshot(10, 20));
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.oldest_xmin(), Some(TransactionId::from_u32(10)));
        assert_eq!(guard.xmin(), TransactionId::from_u32(10));
        drop(guard);
        assert!(registry.is_empty());
        assert_eq!(registry.oldest_xmin(), None);
    }

    #[test]
    fn oldest_xmin_is_the_minimum() {
        let registry = SnapshotRegistry::new();
        let _a = registry.register(snapshot(30, 40));
        let _b = registry.register(snapshot(10, 50));
        let _c = registry.register(snapshot(20, 30));
        assert_eq!(registry.oldest_xmin(), Some(TransactionId::from_u32(10)));
        assert_eq!(
            registry.freeze_horizon(5).unwrap().oldest_xmin(),
            TransactionId::from_u32(10)
        );
    }

    #[test]
    fn guards_unregister_independently() {
        let registry = SnapshotRegistry::new();
        let a = registry.register(snapshot(10, 20));
        let b = registry.register(snapshot(30, 40));
        assert_eq!(a.id() + 1, b.id());
        drop(a);
        assert_eq!(registry.oldest_xmin(), Some(TransactionId::from_u32(30)));
        drop(b);
        assert!(registry.is_empty());
    }
}
