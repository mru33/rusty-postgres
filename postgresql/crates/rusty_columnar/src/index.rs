//! Bridge between index tuple identifiers and columnar row visibility.

use std::collections::HashSet;

use rusty_index::Tid;
use rusty_mvcc::{Clog, Snapshot, TransactionId};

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
