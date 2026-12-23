//! TOAST cleanup dispatched from the table vacuum.
//!
//! The heap stores large attribute values out of line in the `*.toast` fork,
//! with a `*.toast.idx` index mapping values to their chunks. After the heap
//! pass has removed dead tuples, some toast values have no referencing tuple
//! left. [`vacuum_toast`] opens the toast relation, removes every value that
//! is not in the referenced set, compacts the toast pages and flushes the
//! toast index.

use std::collections::BTreeSet;
use std::path::Path;

use rusty_heap::{ToastRelation, fork_path, heap::TOAST_FORK_SUFFIX};

use crate::error::VacuumError;

/// Counters from one TOAST cleanup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToastVacuumStats {
    /// Toast values whose chunks were removed.
    pub values_removed: u64,
    /// Chunk line pointers removed.
    pub chunks_removed: u64,
    /// Toast pages compacted.
    pub pages_compacted: u64,
}

impl ToastVacuumStats {
    /// Returns `true` when nothing was removed or compacted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Removes TOAST values that are not reachable from `referenced`.
///
/// `heap_path` is the main heap relation path; the toast fork sits beside it.
/// `referenced` holds the toast value ids found in the surviving heap tuples.
///
/// # Errors
///
/// Returns [`VacuumError`] when the toast relation cannot be opened, read or
/// written.
pub fn vacuum_toast(
    heap_path: &Path,
    referenced: &BTreeSet<u64>,
) -> Result<ToastVacuumStats, VacuumError> {
    let toast_path = fork_path(heap_path, TOAST_FORK_SUFFIX);
    if !toast_path.exists() {
        return Ok(ToastVacuumStats::default());
    }
    let mut toast = ToastRelation::open_or_create(&toast_path)?;
    let stats = toast.vacuum(referenced)?;
    toast.flush()?;
    Ok(ToastVacuumStats {
        values_removed: stats.values_removed,
        chunks_removed: stats.chunks_removed,
        pages_compacted: stats.pages_compacted,
    })
}
