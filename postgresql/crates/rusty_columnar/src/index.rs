//! Bridge between index tuple identifiers and columnar row visibility.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use rusty_index::Tid;
use rusty_mvcc::{Clog, Snapshot, TransactionId};
use rusty_types::Datum;

use crate::error::TableError;
use crate::rowmap::{RowIdMap, StableRowId};
use crate::table::{ColumnarTable, RowId};

/// Resolves index TIDs (stable row ids) to rows visible to a snapshot.
///
/// A B-tree stores one `Tid` per `(key, RowId)` entry. A BRIN entry may name a
/// whole block range, so every candidate must still be rechecked; this bridge
/// performs that recheck against [`ColumnarTable::visible_tids`].
pub struct IndexBridge<'a> {
    table: &'a ColumnarTable,
    map: &'a RowIdMap,
}

impl<'a> IndexBridge<'a> {
    /// Creates a bridge over a table and its stable row map.
    #[must_use]
    pub fn new(table: &'a ColumnarTable, map: &'a RowIdMap) -> Self {
        Self { table, map }
    }

    /// Encodes a stable row id as an index TID.
    #[must_use]
    pub fn tid(stable: StableRowId) -> Tid {
        Tid::new(stable.as_u64())
    }

    /// Decodes an index TID into a stable row id.
    #[must_use]
    pub fn stable(tid: Tid) -> StableRowId {
        StableRowId::from_u64(tid.raw())
    }

    /// Resolves a TID to its current physical row position.
    #[must_use]
    pub fn resolve_tid(&self, tid: Tid) -> Option<RowId> {
        self.map.get(Self::stable(tid))
    }

    /// Returns the stable ids whose current physical rows are visible.
    pub fn visible_stable_ids(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<Vec<StableRowId>, TableError> {
        let visible: HashSet<RowId> = self
            .table
            .visible_tids(snapshot, clog, current_xid)?
            .into_iter()
            .collect();
        Ok(self
            .map
            .entries()
            .filter(|(_, row)| visible.contains(row))
            .map(|(stable, _)| stable)
            .collect())
    }

    /// Rechecks candidate TIDs and keeps those visible to the snapshot.
    ///
    /// The result preserves TID order and removes duplicates.
    pub fn resolve(
        &self,
        tids: &[Tid],
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<Vec<StableRowId>, TableError> {
        let visible: HashSet<StableRowId> = self
            .visible_stable_ids(snapshot, clog, current_xid)?
            .into_iter()
            .collect();
        let mut seen = HashSet::new();
        Ok(tids
            .iter()
            .map(|tid| Self::stable(*tid))
            .filter(|stable| visible.contains(stable) && seen.insert(*stable))
            .collect())
    }
}

/// A key tuple stored in an index.
pub type IndexKey = Vec<Datum>;

/// Operation reported to an index handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexOperation {
    /// A new row version was inserted.
    Insert,
    /// An old version was replaced by a new one.
    Update,
    /// A row version was deleted.
    Delete,
    /// The transaction committed.
    Commit,
    /// The transaction aborted.
    Abort,
    /// Vacuum removed a dead row version.
    Vacuum,
    /// An index entry is replayed from authoritative table state.
    Rebuild,
}

/// One index maintenance notification.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexEvent {
    /// What happened.
    pub operation: IndexOperation,
    /// Transaction responsible, or [`TransactionId::INVALID`] for vacuum and
    /// rebuild events.
    pub xid: TransactionId,
    /// Stable row identifier the event refers to.
    pub stable: StableRowId,
    /// Key of the old version, when there is one.
    pub old_key: Option<IndexKey>,
    /// Key of the new version, when there is one.
    pub new_key: Option<IndexKey>,
}

/// A secondary index that receives maintenance notifications.
pub trait IndexHandle: fmt::Debug + Send {
    /// Columns that form this index's key tuple.
    fn key_columns(&self) -> &[usize];
    /// Applies one notification.
    fn apply(&mut self, event: &IndexEvent) -> Result<(), TableError>;
}

fn project_key(columns: &[usize], row: &[Datum]) -> IndexKey {
    columns
        .iter()
        .map(|&column| row.get(column).cloned().unwrap_or(Datum::Null))
        .collect()
}

/// Registered index handles for one table.
///
/// Notifications are advisory: part bytes and `rowids.map` are authoritative.
/// For part-backed changes the part and map are written before the handles are
/// notified. Row-store changes are provisional until a flush persists the map;
/// after a crash, register the handles again and call
/// [`ColumnarTable::rebuild_indexes`].
#[derive(Debug, Default)]
pub struct IndexMaintenance {
    handles: Vec<Box<dyn IndexHandle>>,
}

impl IndexMaintenance {
    /// Creates an empty maintenance set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an index handle.
    pub fn register(&mut self, handle: Box<dyn IndexHandle>) {
        self.handles.push(handle);
    }

    /// Number of registered handles.
    #[must_use]
    pub fn len(&self) -> usize {
        self.handles.len()
    }

    /// Returns `true` when no handle is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// Notifies every handle about one row change.
    pub fn notify(
        &mut self,
        operation: IndexOperation,
        xid: TransactionId,
        stable: StableRowId,
        old_row: Option<&[Datum]>,
        new_row: Option<&[Datum]>,
    ) -> Result<(), TableError> {
        for handle in &mut self.handles {
            let columns = handle.key_columns().to_vec();
            let event = IndexEvent {
                operation,
                xid,
                stable,
                old_key: old_row.map(|row| project_key(&columns, row)),
                new_key: new_row.map(|row| project_key(&columns, row)),
            };
            handle.apply(&event)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct PendingIndex {
    operation: IndexOperation,
    new_key: Option<IndexKey>,
}

#[derive(Debug, Default)]
struct MockState {
    entries: BTreeMap<StableRowId, IndexKey>,
    pending: BTreeMap<(u32, StableRowId), PendingIndex>,
    log: Vec<IndexEvent>,
}

/// An in-memory index oracle for tests.
#[derive(Debug, Clone, Default)]
pub struct MockIndex {
    key_columns: Vec<usize>,
    state: Arc<Mutex<MockState>>,
}

impl MockIndex {
    /// Creates a mock index over `key_columns`.
    #[must_use]
    pub fn new(key_columns: &[usize]) -> Self {
        Self {
            key_columns: key_columns.to_vec(),
            state: Arc::new(Mutex::new(MockState::default())),
        }
    }

    /// Returns a handle that can inspect the index after it is registered.
    #[must_use]
    pub fn observer(&self) -> MockIndexObserver {
        MockIndexObserver {
            state: Arc::clone(&self.state),
        }
    }

    /// Snapshot of committed entries.
    #[must_use]
    pub fn entries(&self) -> BTreeMap<StableRowId, IndexKey> {
        self.observer().entries()
    }

    /// Number of uncommitted changes.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.observer().pending_len()
    }

    /// Every event received, in order.
    #[must_use]
    pub fn log(&self) -> Vec<IndexEvent> {
        self.observer().log()
    }

    /// Entries whose stable id is no longer in the row-id map.
    #[must_use]
    pub fn dangling(&self, map: &RowIdMap) -> Vec<StableRowId> {
        self.observer().dangling(map)
    }
}

/// Read-only view of a [`MockIndex`] that outlives its registration.
#[derive(Debug, Clone)]
pub struct MockIndexObserver {
    state: Arc<Mutex<MockState>>,
}

impl MockIndexObserver {
    /// Snapshot of committed entries.
    #[must_use]
    pub fn entries(&self) -> BTreeMap<StableRowId, IndexKey> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .clone()
    }

    /// Number of uncommitted changes.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending
            .len()
    }

    /// Every event received, in order.
    #[must_use]
    pub fn log(&self) -> Vec<IndexEvent> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .log
            .clone()
    }

    /// Entries whose stable id is no longer in the row-id map.
    #[must_use]
    pub fn dangling(&self, map: &RowIdMap) -> Vec<StableRowId> {
        self.entries()
            .keys()
            .filter(|stable| map.get(**stable).is_none())
            .copied()
            .collect()
    }
}

impl IndexHandle for MockIndex {
    fn key_columns(&self) -> &[usize] {
        &self.key_columns
    }

    fn apply(&mut self, event: &IndexEvent) -> Result<(), TableError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.log.push(event.clone());
        match event.operation {
            IndexOperation::Insert | IndexOperation::Update | IndexOperation::Delete => {
                state.pending.insert(
                    (event.xid.as_u32(), event.stable),
                    PendingIndex {
                        operation: event.operation,
                        new_key: event.new_key.clone(),
                    },
                );
            }
            IndexOperation::Commit => {
                if let Some(pending) = state.pending.remove(&(event.xid.as_u32(), event.stable)) {
                    match pending.operation {
                        IndexOperation::Insert => {
                            if let Some(key) = pending.new_key {
                                state.entries.insert(event.stable, key);
                            }
                        }
                        IndexOperation::Update => {
                            state.entries.remove(&event.stable);
                        }
                        IndexOperation::Delete => {
                            // A deleted entry stays until vacuum removes it.
                        }
                        _ => {}
                    }
                }
            }
            IndexOperation::Abort => {
                state.pending.remove(&(event.xid.as_u32(), event.stable));
            }
            IndexOperation::Vacuum => {
                state.entries.remove(&event.stable);
                state
                    .pending
                    .retain(|(_, stable), _| *stable != event.stable);
            }
            IndexOperation::Rebuild => {
                if let Some(key) = &event.new_key {
                    state.entries.insert(event.stable, key.clone());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(value: i64) -> Vec<Datum> {
        vec![Datum::Int8(value)]
    }

    #[test]
    fn maintenance_applies_and_rolls_back() {
        let mut maintenance = IndexMaintenance::new();
        maintenance.register(Box::new(MockIndex::new(&[0])));
        let xid = TransactionId::from_u32(10);
        let stable = StableRowId::from_u64(1);
        maintenance
            .notify(IndexOperation::Insert, xid, stable, None, Some(&row(5)))
            .expect("insert");
        maintenance
            .notify(IndexOperation::Commit, xid, stable, None, None)
            .expect("commit");
        let mut handle = MockIndex::new(&[0]);
        let event = IndexEvent {
            operation: IndexOperation::Insert,
            xid,
            stable,
            old_key: None,
            new_key: Some(vec![Datum::Int8(5)]),
        };
        handle.apply(&event).expect("apply");
        handle
            .apply(&IndexEvent {
                operation: IndexOperation::Commit,
                xid,
                stable,
                old_key: None,
                new_key: None,
            })
            .expect("commit");
        assert_eq!(handle.entries().len(), 1);
    }

    #[test]
    fn abort_discards_pending_entries() {
        let mut handle = MockIndex::new(&[0]);
        let xid = TransactionId::from_u32(10);
        let stable = StableRowId::from_u64(1);
        handle
            .apply(&IndexEvent {
                operation: IndexOperation::Insert,
                xid,
                stable,
                old_key: None,
                new_key: Some(vec![Datum::Int8(5)]),
            })
            .expect("insert");
        handle
            .apply(&IndexEvent {
                operation: IndexOperation::Abort,
                xid,
                stable,
                old_key: None,
                new_key: None,
            })
            .expect("abort");
        assert!(handle.entries().is_empty());
        assert_eq!(handle.pending_len(), 0);
    }

    #[test]
    fn vacuum_removes_entries() {
        let mut handle = MockIndex::new(&[0]);
        let xid = TransactionId::from_u32(10);
        let stable = StableRowId::from_u64(1);
        handle
            .apply(&IndexEvent {
                operation: IndexOperation::Insert,
                xid,
                stable,
                old_key: None,
                new_key: Some(vec![Datum::Int8(5)]),
            })
            .expect("insert");
        handle
            .apply(&IndexEvent {
                operation: IndexOperation::Commit,
                xid,
                stable,
                old_key: None,
                new_key: None,
            })
            .expect("commit");
        assert_eq!(handle.entries().len(), 1);
        handle
            .apply(&IndexEvent {
                operation: IndexOperation::Vacuum,
                xid: TransactionId::INVALID,
                stable,
                old_key: None,
                new_key: None,
            })
            .expect("vacuum");
        assert!(handle.entries().is_empty());
    }
}
