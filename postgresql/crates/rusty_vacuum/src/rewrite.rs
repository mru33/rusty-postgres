//! Table rewrite and index rebuild.
//!
//! [`rewrite_table`] compacts a heap into a fresh shadow relation containing
//! only the rows visible to a snapshot, then swaps the new files into place.
//! The swap is journaled: a marker file records that a swap is in progress, old
//! files move to a backup name, and the shadow's files are installed with the
//! main relation renamed last. [`recover_relation_swap`] finishes or rolls back
//! an interrupted swap, so a crash leaves either the old or the new relation,
//! never a mixture.
//!
//! [`OnlineRewrite`] is the pg_repack-style variant: the shadow is built while
//! the relation stays available, changes are reconciled against a fresh scan,
//! and the final reconciliation plus swap run inside a documented lock window
//! during which the caller must block writers.
//!
//! [`rebuild_indexes`] recreates index files from the rewritten heap's visible
//! rows and renames them into place, reclaiming the old index space.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use rusty_heap::{
    FreeSpaceMap, HeapTable, PageStore, ScanTuple, fork_path,
    heap::{FSM_FORK_SUFFIX, TOAST_FORK_SUFFIX},
    page::{prune_page, resolve_item, set_item_id},
    tuple::encode_tuple,
};
use rusty_index::{BTreeIndex, HashIndex, IndexKind};
use rusty_mvcc::{Clog, CommandId, HeapTupleHeader, Snapshot, TransactionId};
use rusty_storage::{ItemId, LP_DEAD, PAGE_SIZE};
use rusty_types::Datum;

use crate::change_log::{
    CHANGE_LOG_SUFFIX, Change, ChangeLog, ChangeLogStats, ChangeSource, DEFAULT_CHANGE_LOG_BUDGET,
    MemoryChangeSource,
};
use crate::driver::truncate_relation;
use crate::error::VacuumError;
use crate::index_vacuum::{IndexTid, heap_tid, index_tid};

/// Suffix of the shadow relation used by a rewrite.
pub const SHADOW_SUFFIX: &str = ".rewrite";
/// Suffix of the swap journal marker.
pub const SWAP_MARKER_SUFFIX: &str = ".swap";
/// Suffix of the backup relation kept during a swap.
pub const SWAP_BACKUP_SUFFIX: &str = ".old";
/// Forks that participate in a rewrite swap.
const SWAPPED_FORKS: [&str; 4] = ["", ".fsm", ".toast", ".toast.idx"];
/// Number of renames a complete swap performs.
#[cfg(test)]
pub(crate) const SWAP_STEPS: usize = SWAPPED_FORKS.len() * 2;

/// Result of a completed table rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RewriteOutcome {
    /// Visible rows copied into the new relation.
    pub rows_copied: u64,
    /// Bytes occupied by the old relation and its forks.
    pub old_bytes: u64,
    /// Bytes occupied by the new relation and its forks.
    pub new_bytes: u64,
    /// Old minus new bytes, returned to the filesystem.
    pub bytes_reclaimed: u64,
}

/// Outcome of [`recover_relation_swap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapRecovery {
    /// No swap was in progress.
    Nothing,
    /// The shadow relation was installed.
    Completed,
    /// The old relation was restored.
    RolledBack,
}

/// Rewrites `path` into a compact shadow relation and swaps it in.
///
/// Only rows visible to `snapshot` are copied. The old relation files are
/// removed after the swap, returning their space to the filesystem.
///
/// # Errors
///
/// Returns [`VacuumError`] when the relation cannot be read or written, a
/// tuple is corrupt, or the swap fails.
pub fn rewrite_table(
    path: impl AsRef<Path>,
    snapshot: &Snapshot,
    clog: &Clog,
    current_xid: TransactionId,
) -> Result<RewriteOutcome, VacuumError> {
    let path = path.as_ref();
    let shadow = shadow_path(path);
    remove_forks(&shadow)?;
    let old_bytes = relation_bytes(path);
    let rows_copied = {
        let source = HeapTable::open(path)?;
        let target = HeapTable::create(&shadow)?;
        let rows = source.scan(snapshot, clog, current_xid)?;
        for row in &rows {
            target.insert(rewrite_header(&row.header), &row.values)?;
        }
        target.flush()?;
        rows.len() as u64
    };
    let new_bytes = relation_bytes(&shadow);
    swap_relation_files(path, &shadow)?;
    Ok(RewriteOutcome {
        rows_copied,
        old_bytes,
        new_bytes,
        bytes_reclaimed: old_bytes.saturating_sub(new_bytes),
    })
}

/// Counters from truncating the TOAST relation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToastTruncateStats {
    /// Toast blocks before truncation.
    pub old_blocks: u32,
    /// Toast blocks that remain.
    pub new_blocks: u32,
    /// Bytes returned to the filesystem.
    pub bytes_reclaimed: u64,
}

/// Everything a `VACUUM FULL` of one relation produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullVacuumOutcome {
    /// Heap rewrite counters.
    pub rewrite: RewriteOutcome,
    /// Toast truncation counters.
    pub toast: ToastTruncateStats,
    /// Per-index rebuild counters.
    pub indexes: Vec<IndexRebuildStats>,
    /// Total bytes returned to the filesystem across the heap, TOAST and
    /// indexes.
    pub bytes_returned: u64,
}

/// Completes a `VACUUM FULL`: rewrites the heap, truncates the TOAST relation,
/// rebuilds every index in `specs` and reports the bytes returned.
///
/// # Errors
///
/// Returns [`VacuumError`] when the heap or TOAST relation cannot be rewritten
/// or an index cannot be rebuilt.
pub fn full_vacuum(
    path: impl AsRef<Path>,
    snapshot: &Snapshot,
    clog: &Clog,
    current_xid: TransactionId,
    specs: &[IndexRebuildSpec],
) -> Result<FullVacuumOutcome, VacuumError> {
    let path = path.as_ref();
    let rewrite = rewrite_table(path, snapshot, clog, current_xid)?;
    let toast = truncate_toast(path)?;
    let rows = visible_rows(path, snapshot, clog, current_xid)?;
    let indexes = rebuild_indexes(specs, &rows)?;
    let index_bytes: u64 = indexes
        .iter()
        .map(|index| index.old_bytes.saturating_sub(index.new_bytes))
        .sum();
    Ok(FullVacuumOutcome {
        rewrite,
        toast,
        indexes,
        bytes_returned: rewrite
            .bytes_reclaimed
            .saturating_add(toast.bytes_reclaimed)
            .saturating_add(index_bytes),
    })
}

/// Truncates empty pages from the tail of the `*.toast` relation.
///
/// The toast index is left untouched: only pages without any live chunk are
/// removed, so no index entry can point into them.
///
/// # Errors
///
/// Returns [`VacuumError`] when the toast relation cannot be read, validated
/// or truncated.
pub fn truncate_toast(heap_path: &Path) -> Result<ToastTruncateStats, VacuumError> {
    let toast_path = fork_path(heap_path, TOAST_FORK_SUFFIX);
    if !toast_path.exists() {
        return Ok(ToastTruncateStats::default());
    }
    let store = PageStore::open(&toast_path)?;
    let blocks = u32::try_from(store.nblocks()?)
        .map_err(|_| VacuumError::Config("toast relation has more than u32::MAX blocks".into()))?;
    let mut last_nonempty = None;
    for block in 0..blocks {
        let page = store.read(block)?;
        page.validate()?;
        if page.item_count() > 0 {
            last_nonempty = Some(block);
        }
    }
    drop(store);
    let keep = last_nonempty.map_or(0, |block| block + 1);
    if keep < blocks {
        truncate_relation(&toast_path, keep)?;
    }
    Ok(ToastTruncateStats {
        old_blocks: blocks,
        new_blocks: keep,
        bytes_reclaimed: u64::from(blocks - keep) * u64::try_from(PAGE_SIZE).unwrap_or(u64::MAX),
    })
}

/// Swaps the main relation and its FSM/TOAST forks with `shadow`.///
/// The swap writes a journal marker, moves the old files aside, installs the
/// shadow files with the main relation last, syncs the directory and removes
/// the backups. An interrupted swap is finished by
/// [`recover_relation_swap`].
///
/// # Errors
///
/// Returns [`VacuumError`] when a rename or directory sync fails.
pub fn swap_relation_files(path: &Path, shadow: &Path) -> Result<(), VacuumError> {
    swap_files(path, shadow, None)
}

/// Completes or rolls back a swap that was interrupted.
///
/// If the shadow main file is still present the swap is completed; otherwise
/// the backed-up old files are restored.
///
/// # Errors
///
/// Returns [`VacuumError`] when the journal or the relation files cannot be
/// read, renamed or synced.
pub fn recover_relation_swap(path: &Path) -> Result<SwapRecovery, VacuumError> {
    let marker = marker_path(path);
    if !marker.exists() {
        return Ok(SwapRecovery::Nothing);
    }
    let shadow = shadow_path(path);
    let backup = backup_path(path);
    let shadow_main = fork_path(&shadow, "");
    let backup_main = fork_path(&backup, "");
    let outcome = if shadow_main.exists() {
        for suffix in SWAPPED_FORKS {
            let target = fork_path(path, suffix);
            let source = fork_path(&shadow, suffix);
            let saved = fork_path(&backup, suffix);
            if target.exists() && !saved.exists() {
                fs::rename(&target, &saved)?;
            }
            if source.exists() {
                fs::rename(&source, &target)?;
            }
        }
        SwapRecovery::Completed
    } else if !backup_main.exists() {
        SwapRecovery::Completed
    } else {
        for suffix in SWAPPED_FORKS {
            let target = fork_path(path, suffix);
            let saved = fork_path(&backup, suffix);
            if saved.exists() {
                if target.exists() {
                    fs::remove_file(&target)?;
                }
                fs::rename(&saved, &target)?;
            }
        }
        remove_forks(&shadow)?;
        SwapRecovery::RolledBack
    };
    remove_forks(&backup)?;
    match fs::remove_file(&marker) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    fsync_dir(parent(path))?;
    Ok(outcome)
}

/// The online rewrite: capture concurrent changes while building a shadow,
/// then apply the log and swap under a short exclusive lock.
#[derive(Debug)]
pub struct OnlineRewrite {
    path: PathBuf,
    shadow: PathBuf,
    log: ChangeLog,
    copied: BTreeMap<IndexTid, IndexTid>,
    copied_done: bool,
    finished: bool,
}

impl OnlineRewrite {
    /// Starts an online rewrite with the default change-log budget.
    ///
    /// Creates the change log and the shadow relation, then runs the initial
    /// [`copy_visible`](Self::copy_visible) pass.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the relation cannot be read or written.
    pub fn begin(
        path: impl AsRef<Path>,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<Self, VacuumError> {
        Self::begin_with_budget(path, snapshot, clog, current_xid, DEFAULT_CHANGE_LOG_BUDGET)
    }

    /// Starts an online rewrite with an explicit change-log memory budget.
    ///
    /// A budget of zero means unlimited.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the relation cannot be read or written.
    pub fn begin_with_budget(
        path: impl AsRef<Path>,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        log_budget: usize,
    ) -> Result<Self, VacuumError> {
        let path = path.as_ref().to_path_buf();
        let shadow = shadow_path(&path);
        remove_forks(&shadow)?;
        let mut log = ChangeLog::new(change_log_path(&path), log_budget);
        log.discard()?;
        let mut online = Self {
            path,
            shadow,
            log,
            copied: BTreeMap::new(),
            copied_done: false,
            finished: false,
        };
        online.copy_visible(snapshot, clog, current_xid)?;
        Ok(online)
    }

    /// Returns the shadow relation path.
    #[must_use]
    pub fn shadow_path(&self) -> &Path {
        &self.shadow
    }

    /// Returns the change-log path.
    #[must_use]
    pub fn change_log_path(&self) -> &Path {
        self.log.path()
    }

    /// Returns the change-log counters.
    #[must_use]
    pub fn log_stats(&self) -> ChangeLogStats {
        self.log.stats()
    }

    /// Returns how many rows are currently represented in the shadow.
    #[must_use]
    pub fn rows_copied(&self) -> usize {
        self.copied.len()
    }

    /// Copies every row visible to `snapshot` into the shadow.
    ///
    /// The pass runs at most once; later calls return zero. Writers are not
    /// blocked while it runs.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the relation cannot be read or written.
    pub fn copy_visible(
        &mut self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<u64, VacuumError> {
        if self.copied_done {
            return Ok(0);
        }
        let source = HeapTable::open(&self.path)?;
        let rows = source.scan(snapshot, clog, current_xid)?;
        drop(source);
        let target = HeapTable::create(&self.shadow)?;
        for row in rows {
            let new_tid = target.insert(rewrite_header(&row.header), &row.values)?;
            self.copied.insert(index_tid(row.tid), index_tid(new_tid));
        }
        target.flush()?;
        self.copied_done = true;
        Ok(u64::try_from(self.copied.len()).unwrap_or(u64::MAX))
    }

    /// Moves captured changes from `source` into the change log.
    ///
    /// Returns how many changes were captured.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the source cannot be drained or the log
    /// cannot be written.
    pub fn capture(&mut self, source: &mut dyn ChangeSource) -> Result<u64, VacuumError> {
        let changes = source.drain_changes()?;
        let count = u64::try_from(changes.len()).unwrap_or(u64::MAX);
        for change in changes {
            self.log.append(change)?;
        }
        Ok(count)
    }

    /// Captures and applies changes until the source is drained twice in a
    /// row.
    ///
    /// Returns how many logged changes were applied.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the source or the shadow fails.
    pub fn catch_up(&mut self, source: &mut dyn ChangeSource) -> Result<u64, VacuumError> {
        let mut applied = 0;
        let mut empty_rounds = 0;
        while empty_rounds < 2 {
            if self.capture(source)? == 0 {
                empty_rounds += 1;
            } else {
                empty_rounds = 0;
            }
            applied += self.apply_log()?;
        }
        Ok(applied)
    }

    /// Reconciles the shadow against a fresh scan of the source.
    ///
    /// This is the safety net for changes that were not captured, and is used
    /// by the compatibility [`commit`](Self::commit) path. The caller must hold
    /// the exclusive lock for the duration.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when either relation cannot be read or written.
    pub fn reconcile(
        &mut self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<u64, VacuumError> {
        let source = HeapTable::open(&self.path)?;
        let rows = source.scan(snapshot, clog, current_xid)?;
        drop(source);
        let visible: BTreeSet<IndexTid> = rows.iter().map(|row| index_tid(row.tid)).collect();

        let mut changes = 0;
        let gone: Vec<IndexTid> = self
            .copied
            .keys()
            .filter(|old| !visible.contains(old))
            .copied()
            .collect();
        for old in gone {
            if let Some(new) = self.copied.remove(&old) {
                remove_shadow_tuple(&self.shadow, new)?;
                changes += 1;
            }
        }

        let target = HeapTable::open(&self.shadow)?;
        for row in rows {
            let old = index_tid(row.tid);
            if self.copied.contains_key(&old) {
                continue;
            }
            let new_tid = target.insert(rewrite_header(&row.header), &row.values)?;
            self.copied.insert(old, index_tid(new_tid));
            changes += 1;
        }
        target.flush()?;
        Ok(changes)
    }

    /// Short lock window: applies the remaining logged changes, swaps the
    /// files atomically and drops the change log.
    ///
    /// **Lock window:** from the first statement of this method until it
    /// returns, no writer may modify the relation. The caller must have
    /// stopped producing changes before calling it.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the log or the swap fails, or when the
    /// rewrite already finished.
    pub fn final_sync(
        &mut self,
        source: &mut dyn ChangeSource,
    ) -> Result<RewriteOutcome, VacuumError> {
        if self.finished {
            return Err(VacuumError::Config(
                "online rewrite is already finished".into(),
            ));
        }
        let changes = source.drain_changes()?;
        for change in changes {
            self.log.append(change)?;
        }
        self.apply_log()?;
        cleanup_shadow(&self.shadow)?;
        let old_bytes = relation_bytes(&self.path);
        let new_bytes = relation_bytes(&self.shadow);
        let rows_copied = u64::try_from(self.copied.len()).unwrap_or(u64::MAX);
        swap_relation_files(&self.path, &self.shadow)?;
        self.log.discard()?;
        self.finished = true;
        Ok(RewriteOutcome {
            rows_copied,
            old_bytes,
            new_bytes,
            bytes_reclaimed: old_bytes.saturating_sub(new_bytes),
        })
    }

    /// Reconciles and swaps the shadow into place.
    ///
    /// This is the compatibility path for callers without a change source: it
    /// re-scans the source under the lock before the swap.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when reconciliation or the swap fails.
    pub fn commit(
        mut self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<RewriteOutcome, VacuumError> {
        self.reconcile(snapshot, clog, current_xid)?;
        let mut empty = MemoryChangeSource::default();
        self.final_sync(&mut empty)
    }

    /// Catches up from `source` and then runs the final sync.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the source, the shadow or the swap fails.
    pub fn commit_with_source(
        mut self,
        source: &mut dyn ChangeSource,
    ) -> Result<RewriteOutcome, VacuumError> {
        self.catch_up(source)?;
        self.final_sync(source)
    }

    /// Discards the shadow and the change log, keeping the original relation.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the shadow or log files cannot be removed.
    pub fn abort(mut self) -> Result<(), VacuumError> {
        self.log.discard()?;
        remove_forks(&self.shadow)?;
        self.finished = true;
        Ok(())
    }

    fn apply_log(&mut self) -> Result<u64, VacuumError> {
        let changes = self.log.drain_all()?;
        if changes.is_empty() {
            return Ok(0);
        }
        let applied = u64::try_from(changes.len()).unwrap_or(u64::MAX);
        let mut final_rows: BTreeMap<IndexTid, (HeapTupleHeader, Vec<Datum>)> = BTreeMap::new();
        let mut touched: BTreeSet<IndexTid> = BTreeSet::new();
        for change in changes {
            match change {
                Change::Insert {
                    tid,
                    header,
                    values,
                } => {
                    touched.insert(tid);
                    final_rows.insert(tid, (header, values));
                }
                Change::Update {
                    old_tid,
                    new_tid,
                    header,
                    values,
                } => {
                    touched.insert(old_tid);
                    touched.insert(new_tid);
                    final_rows.remove(&old_tid);
                    final_rows.insert(new_tid, (header, values));
                }
                Change::Delete { tid } => {
                    touched.insert(tid);
                    final_rows.remove(&tid);
                }
            }
        }
        let mut removals = Vec::new();
        for tid in &touched {
            if let Some(shadow_tid) = self.copied.remove(tid) {
                removals.push(shadow_tid);
            }
        }
        for shadow_tid in removals {
            remove_shadow_tuple(&self.shadow, shadow_tid)?;
        }
        let target = HeapTable::open(&self.shadow)?;
        for (tid, (header, values)) in final_rows {
            let new_tid = target.insert(rewrite_header(&header), &values)?;
            self.copied.insert(tid, index_tid(new_tid));
        }
        target.flush()?;
        Ok(applied)
    }
}

impl Drop for OnlineRewrite {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.log.discard();
            let _ = remove_forks(&self.shadow);
        }
    }
}

/// Resolves an interrupted online rewrite after a crash.
///
/// A pending swap is finished or rolled back by
/// [`recover_relation_swap`]; afterwards the shadow and change log are always
/// removed, so a reopen never leaves both a shadow and a live relation behind.
///
/// # Errors
///
/// Returns [`VacuumError`] when the swap journal or the leftover files cannot
/// be read or removed.
pub fn recover_online_rewrite(path: &Path) -> Result<SwapRecovery, VacuumError> {
    let shadow = shadow_path(path);
    let log = change_log_path(path);
    let recovery = recover_relation_swap(path)?;
    remove_forks(&shadow)?;
    match std::fs::remove_file(&log) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(recovery)
}

/// One visible row of a relation, keyed by its tuple identifier.
#[derive(Debug, Clone, PartialEq)]
pub struct RewriteRow {
    /// Tuple identifier encoded for an index.
    pub tid: IndexTid,
    /// Decoded attribute values.
    pub values: Vec<Datum>,
}

/// Reads every row visible to `snapshot`.
///
/// # Errors
///
/// Returns [`VacuumError`] when the relation cannot be read.
pub fn visible_rows(
    path: impl AsRef<Path>,
    snapshot: &Snapshot,
    clog: &Clog,
    current_xid: TransactionId,
) -> Result<Vec<RewriteRow>, VacuumError> {
    let table = HeapTable::open(path)?;
    let rows = table.scan(snapshot, clog, current_xid)?;
    Ok(rows.into_iter().map(rewrite_row).collect())
}

/// One index to rebuild from a rewritten heap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRebuildSpec {
    /// Index relation path.
    pub path: PathBuf,
    /// Access method to build.
    pub kind: IndexKind,
    /// Attribute positions that form the key, in order.
    pub columns: Vec<usize>,
}

/// Counters from rebuilding one index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexRebuildStats {
    /// Access method that was built.
    pub kind: IndexKind,
    /// Entries inserted.
    pub entries: u64,
    /// Bytes of the old index file.
    pub old_bytes: u64,
    /// Bytes of the new index file.
    pub new_bytes: u64,
}

/// Rebuilds every index in `specs` from `rows` and installs the new files.
///
/// Each index is built at a temporary path and renamed over the old file, so
/// readers see either the old or the new index.
///
/// # Errors
///
/// Returns [`VacuumError`] when a key cannot be encoded, the access method is
/// not supported, or the index cannot be written or renamed.
pub fn rebuild_indexes(
    specs: &[IndexRebuildSpec],
    rows: &[RewriteRow],
) -> Result<Vec<IndexRebuildStats>, VacuumError> {
    let mut stats = Vec::with_capacity(specs.len());
    for spec in specs {
        let temporary = fork_path(&spec.path, ".rebuild");
        match fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let old_bytes = file_size(&spec.path);
        let mut entries = 0u64;
        match spec.kind {
            IndexKind::BTree => {
                let mut index: BTreeIndex = BTreeIndex::create(&temporary, false)?;
                for row in rows {
                    let key = encode_key(&row.values, &spec.columns)?;
                    index.insert(&key, row.tid)?;
                    entries += 1;
                }
            }
            IndexKind::Hash => {
                let mut index = HashIndex::create(&temporary, false)?;
                for row in rows {
                    let key = encode_key(&row.values, &spec.columns)?;
                    index.insert(&key, row.tid)?;
                    entries += 1;
                }
            }
            other => {
                return Err(VacuumError::Config(format!(
                    "index rebuild does not support {}",
                    other.as_str()
                )));
            }
        }
        let new_bytes = file_size(&temporary);
        fs::rename(&temporary, &spec.path)?;
        fsync_dir(parent(&spec.path))?;
        stats.push(IndexRebuildStats {
            kind: spec.kind,
            entries,
            old_bytes,
            new_bytes,
        });
    }
    Ok(stats)
}

fn encode_key(values: &[Datum], columns: &[usize]) -> Result<Vec<u8>, VacuumError> {
    let mut selected = Vec::with_capacity(columns.len());
    for &column in columns {
        let value = values
            .get(column)
            .cloned()
            .ok_or_else(|| VacuumError::Config(format!("index column {column} is out of range")))?;
        selected.push(value);
    }
    let header = HeapTupleHeader::new(TransactionId::INVALID, CommandId::FIRST);
    Ok(encode_tuple(&header, &selected)?)
}

fn rewrite_row(row: ScanTuple) -> RewriteRow {
    RewriteRow {
        tid: index_tid(row.tid),
        values: row.values,
    }
}

fn rewrite_header(header: &HeapTupleHeader) -> HeapTupleHeader {
    let mut rewritten = HeapTupleHeader::new(header.xmin(), header.cid());
    if header.is_frozen() {
        rewritten.mark_frozen();
    }
    rewritten
}

fn remove_shadow_tuple(shadow: &Path, tid: IndexTid) -> Result<(), VacuumError> {
    let (block, offset) = heap_tid(tid);
    let store = PageStore::open(shadow)?;
    let blocks = u32::try_from(store.nblocks()?)
        .map_err(|_| VacuumError::Config("shadow relation is too large".into()))?;
    if block >= blocks {
        return Ok(());
    }
    let mut page = store.read(block)?;
    let index = match resolve_item(&page, usize::from(offset)) {
        Ok(index) => index,
        Err(_) => return Ok(()),
    };
    let id = page.item_id(index)?;
    if id.is_unused() || id.flags() == LP_DEAD {
        return Ok(());
    }
    // Keep the line pointer in place: later log entries refer to shadow TIDs
    // recorded earlier, so the page must not be renumbered until the final
    // cleanup.
    let marker = ItemId::encode(id.offset(), id.length(), LP_DEAD)?;
    set_item_id(&mut page, index, marker)?;
    store.write(block, &page)?;
    Ok(())
}

fn cleanup_shadow(shadow: &Path) -> Result<(), VacuumError> {
    let store = PageStore::open(shadow)?;
    let blocks = u32::try_from(store.nblocks()?)
        .map_err(|_| VacuumError::Config("shadow relation is too large".into()))?;
    let mut fsm = FreeSpaceMap::open_or_create(fork_path(shadow, FSM_FORK_SUFFIX), blocks)?;
    let mut last_nonempty = None;
    for block in 0..blocks {
        let mut page = store.read(block)?;
        page.validate()?;
        prune_page(&mut page, |_| Ok(false))?;
        if page.item_count() > 0 {
            last_nonempty = Some(block);
        }
        store.write(block, &page)?;
        fsm.set(block, u16::try_from(page.free_space()).unwrap_or(u16::MAX));
    }
    drop(store);
    let keep = last_nonempty.map_or(0, |block| block + 1);
    if keep < blocks {
        truncate_relation(shadow, keep)?;
        for block in keep..blocks {
            fsm.remove(block);
        }
    }
    fsm.flush()?;
    Ok(())
}

fn swap_files(path: &Path, shadow: &Path, crash_after: Option<usize>) -> Result<(), VacuumError> {
    let marker = marker_path(path);
    if marker.exists() {
        return Err(VacuumError::Config(
            "a relation swap is already in progress".into(),
        ));
    }
    {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&marker)?;
        file.write_all(b"rusty_vacuum swap\n")?;
        file.sync_all()?;
    }
    fsync_dir(parent(path))?;

    let backup = backup_path(path);
    remove_forks(&backup)?;
    let mut steps: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(SWAPPED_FORKS.len() * 2);
    for suffix in SWAPPED_FORKS {
        steps.push((fork_path(path, suffix), fork_path(&backup, suffix)));
    }
    for suffix in SWAPPED_FORKS.into_iter().rev() {
        steps.push((fork_path(shadow, suffix), fork_path(path, suffix)));
    }
    let mut completed = 0;
    for (from, to) in steps {
        if crash_after == Some(completed) {
            return Err(VacuumError::Config(
                "simulated crash during relation swap".into(),
            ));
        }
        if from.exists() {
            fs::rename(&from, &to)?;
        }
        completed += 1;
    }
    if crash_after == Some(completed) {
        return Err(VacuumError::Config(
            "simulated crash during relation swap".into(),
        ));
    }
    fsync_dir(parent(path))?;
    remove_forks(&backup)?;
    match fs::remove_file(&marker) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    fsync_dir(parent(path))?;
    Ok(())
}

/// Test hook: runs a swap that stops after `crash_after` renames.
#[cfg(test)]
pub(crate) fn swap_files_with_crash(
    path: &Path,
    shadow: &Path,
    crash_after: usize,
) -> Result<(), VacuumError> {
    swap_files(path, shadow, Some(crash_after))
}

fn shadow_path(path: &Path) -> PathBuf {
    fork_path(path, SHADOW_SUFFIX)
}

fn change_log_path(path: &Path) -> PathBuf {
    fork_path(path, CHANGE_LOG_SUFFIX)
}

fn backup_path(path: &Path) -> PathBuf {
    fork_path(path, SWAP_BACKUP_SUFFIX)
}

fn marker_path(path: &Path) -> PathBuf {
    fork_path(path, SWAP_MARKER_SUFFIX)
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or_else(|| Path::new("."))
}

fn relation_bytes(path: &Path) -> u64 {
    ["", ".fsm", ".toast", ".toast.idx", ".vm"]
        .into_iter()
        .map(|suffix| file_size(&fork_path(path, suffix)))
        .sum()
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn remove_forks(path: &Path) -> Result<(), VacuumError> {
    for suffix in ["", ".fsm", ".toast", ".toast.idx", ".vm", ".dead"] {
        match fs::remove_file(fork_path(path, suffix)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn fsync_dir(dir: &Path) -> Result<(), VacuumError> {
    File::open(dir)?.sync_all()?;
    Ok(())
}
