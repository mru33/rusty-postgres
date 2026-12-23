//! A registry of live snapshots used to compute the vacuum horizon.
//!
//! Identical snapshots are stored once. Every [`SnapshotRegistry::register`]
//! call increments that entry's reference count and returns a
//! [`SnapshotGuard`] that decrements it again when dropped, so a long-running
//! query keeps the horizon back for exactly as long as it runs without copying
//! the snapshot.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use crate::snapshot::Snapshot;
use crate::vacuum::FreezeHorizon;
use crate::xid::TransactionId;

/// The fields that make two snapshots interchangeable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SnapshotKey {
    xmin: u32,
    xmax: u32,
    xip: Vec<u32>,
    curcid: u32,
    suboverflowed: bool,
}

impl From<&Snapshot> for SnapshotKey {
    fn from(snapshot: &Snapshot) -> Self {
        Self {
            xmin: snapshot.xmin().as_u32(),
            xmax: snapshot.xmax().as_u32(),
            xip: snapshot.xip().iter().map(|xid| xid.as_u32()).collect(),
            curcid: snapshot.curcid().as_u32(),
            suboverflowed: snapshot.suboverflowed(),
        }
    }
}

#[derive(Debug)]
struct RegistryEntry {
    snapshot: Arc<Snapshot>,
    refs: usize,
}

#[derive(Debug, Default)]
struct RegistryState {
    next_id: u64,
    entries: BTreeMap<SnapshotKey, RegistryEntry>,
}

/// Aggregate counts for the snapshots in one registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SnapshotStats {
    /// Total registrations.
    pub total: usize,
    /// Registrations that reuse an existing snapshot entry.
    pub shared: usize,
    /// Distinct snapshot entries.
    pub unique: usize,
}

/// Tracks snapshots of running transactions, sharing identical ones.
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
    ///
    /// Registering a snapshot equal to a live one increments its reference
    /// count instead of storing a copy.
    #[must_use]
    pub fn register(&self, snapshot: Snapshot) -> SnapshotGuard {
        let key = SnapshotKey::from(&snapshot);
        let mut state = crate::lock(&self.state);
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        let entry = state
            .entries
            .entry(key.clone())
            .or_insert_with(|| RegistryEntry {
                snapshot: Arc::new(snapshot),
                refs: 0,
            });
        entry.refs += 1;
        let shared = Arc::clone(&entry.snapshot);
        drop(state);
        SnapshotGuard {
            registry: self.clone(),
            key,
            id,
            snapshot: shared,
        }
    }

    /// Returns how many registrations currently share `snapshot`.
    #[must_use]
    pub fn reference_count(&self, snapshot: &Snapshot) -> usize {
        let key = SnapshotKey::from(snapshot);
        crate::lock(&self.state)
            .entries
            .get(&key)
            .map_or(0, |entry| entry.refs)
    }

    /// Returns the oldest `xmin` across registered snapshots.
    #[must_use]
    pub fn oldest_xmin(&self) -> Option<TransactionId> {
        let state = crate::lock(&self.state);
        state
            .entries
            .values()
            .map(|entry| entry.snapshot.xmin())
            .reduce(TransactionId::min)
    }

    /// Computes a freeze horizon from the oldest registered snapshot.
    #[must_use]
    pub fn freeze_horizon(&self, freeze_min_age: u32) -> Option<FreezeHorizon> {
        self.oldest_xmin()
            .map(|xmin| FreezeHorizon::from_age(xmin, freeze_min_age))
    }

    /// Returns the number of registrations (summed reference counts).
    #[must_use]
    pub fn len(&self) -> usize {
        crate::lock(&self.state)
            .entries
            .values()
            .map(|entry| entry.refs)
            .sum()
    }

    /// Returns the number of distinct snapshots.
    #[must_use]
    pub fn unique_len(&self) -> usize {
        crate::lock(&self.state).entries.len()
    }

    /// Returns aggregate sharing statistics for this registry.
    #[must_use]
    pub fn stats(&self) -> SnapshotStats {
        let state = crate::lock(&self.state);
        let unique = state.entries.len();
        let total: usize = state.entries.values().map(|entry| entry.refs).sum();
        SnapshotStats {
            total,
            shared: total.saturating_sub(unique),
            unique,
        }
    }

    /// Returns `true` when no snapshot is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn unregister(&self, key: &SnapshotKey) {
        let mut state = crate::lock(&self.state);
        let remove = match state.entries.get_mut(key) {
            Some(entry) => {
                entry.refs = entry.refs.saturating_sub(1);
                entry.refs == 0
            }
            None => false,
        };
        if remove {
            state.entries.remove(key);
        }
    }
}

/// Keeps one snapshot registered until it is dropped.
#[derive(Debug)]
pub struct SnapshotGuard {
    registry: SnapshotRegistry,
    key: SnapshotKey,
    id: u64,
    snapshot: Arc<Snapshot>,
}

impl SnapshotGuard {
    /// Returns the guard's registration id.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the shared snapshot.
    #[must_use]
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Returns the shared snapshot handle.
    #[must_use]
    pub fn snapshot_arc(&self) -> &Arc<Snapshot> {
        &self.snapshot
    }

    /// Returns `true` when both guards share the same stored snapshot.
    #[must_use]
    pub fn is_shared_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.snapshot, &other.snapshot)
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
        self.registry.unregister(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::SnapshotRegistry;
    use crate::snapshot::Snapshot;
    use crate::xid::{CommandId, TransactionId};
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

    #[test]
    fn identical_snapshots_share_one_entry() {
        let registry = SnapshotRegistry::new();
        let snap = snapshot(10, 20);
        let first = registry.register(snap.clone());
        let second = registry.register(snap.clone());
        assert!(first.is_shared_with(&second));
        assert_eq!(registry.reference_count(&snap), 2);
        assert_eq!(registry.len(), 2);
        assert_eq!(registry.unique_len(), 1);
        assert_eq!(
            registry.stats(),
            super::SnapshotStats {
                total: 2,
                shared: 1,
                unique: 1
            }
        );
        assert_eq!(registry.oldest_xmin(), Some(TransactionId::from_u32(10)));
        drop(first);
        assert_eq!(registry.reference_count(&snap), 1);
        assert_eq!(registry.unique_len(), 1);
        drop(second);
        assert!(registry.is_empty());
        assert_eq!(registry.unique_len(), 0);
        assert_eq!(registry.stats(), super::SnapshotStats::default());
    }

    #[test]
    fn different_snapshots_do_not_share() {
        let registry = SnapshotRegistry::new();
        let first = registry.register(snapshot(10, 20));
        let second = registry.register(snapshot(10, 21));
        assert!(!first.is_shared_with(&second));
        assert_eq!(registry.unique_len(), 2);
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn concurrent_registration_refcounts() {
        let registry = Arc::new(SnapshotRegistry::new());
        let snap = snapshot(10, 20);
        let threads = 8;
        let mut joins = Vec::new();
        for _ in 0..threads {
            let registry = Arc::clone(&registry);
            let snap = snap.clone();
            joins.push(std::thread::spawn(move || registry.register(snap)));
        }
        let guards: Vec<_> = joins.into_iter().map(|join| join.join().unwrap()).collect();
        assert_eq!(registry.len(), threads);
        assert_eq!(registry.unique_len(), 1);
        assert_eq!(registry.reference_count(&snap), threads);
        let stats = registry.stats();
        assert_eq!(stats.total, threads);
        assert_eq!(stats.shared, threads - 1);
        assert_eq!(stats.unique, 1);
        assert!(guards.iter().all(|guard| guard.is_shared_with(&guards[0])));
        drop(guards);
        assert!(registry.is_empty());
        assert_eq!(registry.unique_len(), 0);
    }
}
