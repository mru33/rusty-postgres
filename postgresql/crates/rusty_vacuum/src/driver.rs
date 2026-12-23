//! The vacuum driver.
//!
//! A run performs two heap passes and an optional index step:
//!
//! 1. Scan every page, mark dead line pointers `LP_DEAD`, freeze eligible
//!    tuples and collect the dead tuple identifiers for the indexes.
//! 2. Hand the collected identifiers to every [`IndexVacuum`], optionally on
//!    several threads.
//! 3. Prune dead line pointers and orphaned redirect stubs, defragment pages,
//!    refresh the free-space and visibility maps.
//!
//! Empty pages at the tail of the relation are truncated afterwards, and an
//! optional analyze refresh updates the planner statistics.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rusty_heap::{
    FreeSpaceMap, HeapTable, PageStore, TableStats, fork_path, heap::FSM_FORK_SUFFIX,
    page::prune_page, vm::VisibilityMap,
};
use rusty_mvcc::{Clog, Snapshot, TransactionId};
use rusty_storage::{LP_NORMAL, PAGE_SIZE};

use crate::dead_tids::{DeadTidStats, DeadTidStore};
use crate::error::VacuumError;
use crate::horizon::VacuumHorizon;
use crate::index_vacuum::{
    IndexTid, IndexVacuum, IndexVacuumStats, ParallelVacuumStats, vacuum_indexes_parallel,
};
use crate::liveness::page_all_visible;
use crate::progress::{VacuumPhase, VacuumProgress};
use crate::scan;
use crate::statement::VacuumStatement;
use crate::stats::VacuumStats;
use crate::toast_vacuum::{ToastVacuumStats, vacuum_toast};
use crate::wraparound::WraparoundGuard;

/// Knobs of one vacuum run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacuumOptions {
    /// How far below the oldest visible xid a tuple must be before it is
    /// frozen (`vacuum_freeze_min_age`).
    pub freeze_min_age: u32,
    /// The relation's `relfrozenxid` before the run.
    pub relfrozenxid: TransactionId,
    /// Whether empty pages at the relation tail are truncated.
    pub truncate: bool,
    /// Whether table and column statistics are refreshed afterwards.
    pub analyze: bool,
    /// Memory budget in bytes for dead tuple identifiers; zero means
    /// unlimited. Past the budget the identifiers spill to a file beside the
    /// relation.
    pub dead_tid_budget: usize,
    /// Whether every eligible tuple is frozen, regardless of the freeze
    /// horizon. Emergency wraparound vacuum sets this.
    pub aggressive_freeze: bool,
    /// Worker threads used for the heap pass. One keeps the pass serial.
    pub scan_workers: usize,
    /// Whether orphaned TOAST chunks are removed after the heap pass.
    pub vacuum_toast: bool,
}

impl VacuumOptions {
    /// Options with the default freeze age, no truncation known and no
    /// analyze.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the freeze minimum age.
    #[must_use]
    pub fn with_freeze_min_age(mut self, freeze_min_age: u32) -> Self {
        self.freeze_min_age = freeze_min_age;
        self
    }

    /// Sets the relation's current `relfrozenxid`.
    #[must_use]
    pub fn with_relfrozenxid(mut self, relfrozenxid: TransactionId) -> Self {
        self.relfrozenxid = relfrozenxid;
        self
    }

    /// Enables or disables tail truncation.
    #[must_use]
    pub fn with_truncate(mut self, truncate: bool) -> Self {
        self.truncate = truncate;
        self
    }

    /// Enables or disables the analyze refresh.
    #[must_use]
    pub fn with_analyze(mut self, analyze: bool) -> Self {
        self.analyze = analyze;
        self
    }

    /// Sets the dead-TID memory budget in bytes (zero means unlimited).
    #[must_use]
    pub fn with_dead_tid_budget(mut self, dead_tid_budget: usize) -> Self {
        self.dead_tid_budget = dead_tid_budget;
        self
    }

    /// Enables or disables aggressive freezing.
    #[must_use]
    pub fn with_aggressive_freeze(mut self, aggressive_freeze: bool) -> Self {
        self.aggressive_freeze = aggressive_freeze;
        self
    }

    /// Turns on aggressive freezing when `guard` reports an emergency.
    #[must_use]
    pub fn with_wraparound_guard(mut self, guard: &WraparoundGuard) -> Self {
        if guard.needs_aggressive_freeze() {
            self.aggressive_freeze = true;
        }
        self
    }

    /// Sets the number of heap-pass worker threads (one keeps it serial).
    #[must_use]
    pub fn with_scan_workers(mut self, scan_workers: usize) -> Self {
        self.scan_workers = scan_workers;
        self
    }

    /// Enables or disables TOAST vacuum dispatch.
    #[must_use]
    pub fn with_toast_vacuum(mut self, vacuum_toast: bool) -> Self {
        self.vacuum_toast = vacuum_toast;
        self
    }
}

impl Default for VacuumOptions {
    fn default() -> Self {
        Self {
            freeze_min_age: 50_000_000,
            relfrozenxid: TransactionId::FIRST_NORMAL,
            truncate: true,
            analyze: false,
            dead_tid_budget: 0,
            aggressive_freeze: false,
            scan_workers: 1,
            vacuum_toast: true,
        }
    }
}

/// The MVCC context and statement options of one vacuum run.
#[derive(Debug, Clone)]
pub struct VacuumParams<'a> {
    /// Snapshot taken by the vacuuming transaction.
    pub snapshot: &'a Snapshot,
    /// Commit log used to resolve transaction outcomes.
    pub clog: &'a Clog,
    /// Transaction id performing the vacuum.
    pub current_xid: TransactionId,
    /// Oldest xid any live snapshot can still see (`OldestXmin`).
    pub oldest_xmin: TransactionId,
    /// Parsed `VACUUM` options and target.
    pub statement: VacuumStatement,
}

impl<'a> VacuumParams<'a> {
    /// Builds the context of a vacuum run with no statement options.
    #[must_use]
    pub fn new(
        snapshot: &'a Snapshot,
        clog: &'a Clog,
        current_xid: TransactionId,
        oldest_xmin: TransactionId,
    ) -> Self {
        Self {
            snapshot,
            clog,
            current_xid,
            oldest_xmin,
            statement: VacuumStatement::default(),
        }
    }

    /// Attaches parsed statement options.
    #[must_use]
    pub fn with_statement(mut self, statement: VacuumStatement) -> Self {
        self.statement = statement;
        self
    }

    /// Parses a `VACUUM` command and attaches its options.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Config`] when the statement is malformed.
    pub fn with_vacuum_sql(mut self, sql: &str) -> Result<Self, VacuumError> {
        self.statement = VacuumStatement::parse(sql)?;
        Ok(self)
    }

    /// Applies the statement's dependencies to `base`.
    #[must_use]
    pub fn vacuum_options(&self, base: VacuumOptions) -> VacuumOptions {
        self.statement.apply_to(base)
    }
}

/// Everything one vacuum run produced.
#[derive(Debug)]
pub struct VacuumOutcome {
    /// Summary counters.
    pub stats: VacuumStats,
    /// The relation's `relfrozenxid` after the run.
    pub relfrozenxid: TransactionId,
    /// Tuple identifiers that were removed from the heap and must be removed
    /// from every index, sorted and deduplicated.
    pub dead_tids: Vec<IndexTid>,
    /// How the dead tuple identifiers were held in memory or on disk.
    pub dead_tid_stats: DeadTidStats,
    /// Visibility map after the run.
    pub visibility_map: VisibilityMap,
    /// Relation blocks left after truncation.
    pub relation_blocks: u32,
    /// Worker partitions the heap pass used.
    pub scan_workers: usize,
    /// TOAST cleanup counters.
    pub toast: ToastVacuumStats,
    /// Refreshed statistics when analyze was requested.
    pub table_stats: Option<TableStats>,
    /// Index entries removed by the index step.
    pub indexes_vacuumed: u64,
    /// Number of worker partitions the index step used.
    pub index_workers: usize,
    /// Per-index bloat counters after the index step.
    pub index_stats: Vec<IndexVacuumStats>,
}

impl VacuumOutcome {
    /// Returns the dead tuple identifiers as a set, ready for
    /// [`vacuum_indexes`](crate::index_vacuum::vacuum_indexes).
    #[must_use]
    pub fn dead_tid_set(&self) -> BTreeSet<IndexTid> {
        self.dead_tids.iter().copied().collect()
    }

    /// Returns `true` when `block` is marked all-visible in the visibility map.
    #[must_use]
    pub fn is_all_visible(&self, block: u32) -> bool {
        self.visibility_map.is_visible(block)
    }

    /// Fraction of the relation's pages marked all-visible after the run.
    #[must_use]
    pub fn visible_fraction(&self) -> f64 {
        crate::visibility::visible_fraction(&self.visibility_map, self.relation_blocks)
    }

    /// Aggregate bloat counters of the index step.
    #[must_use]
    pub fn index_bloat(&self) -> ParallelVacuumStats {
        ParallelVacuumStats {
            workers: self.index_workers,
            indexes: self.index_stats.clone(),
        }
    }
}

/// Runs vacuum passes over one heap relation.
#[derive(Debug, Clone)]
pub struct VacuumDriver {
    path: PathBuf,
    options: VacuumOptions,
    progress: Option<Arc<VacuumProgress>>,
    cancel: Option<Arc<AtomicBool>>,
}

impl VacuumDriver {
    /// Creates a driver for the relation at `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, options: VacuumOptions) -> Self {
        Self {
            path: path.into(),
            options,
            progress: None,
            cancel: None,
        }
    }

    /// Attaches a progress record that the run updates through its phases.
    #[must_use]
    pub fn with_progress(mut self, progress: Arc<VacuumProgress>) -> Self {
        self.progress = Some(progress);
        self
    }

    /// Attaches a cancel flag checked between vacuum phases and page writes.
    #[must_use]
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Returns `true` when a cancel was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    }

    fn check_cancel(&self) -> Result<(), VacuumError> {
        if self.is_cancelled() {
            Err(VacuumError::Config("vacuum cancelled by request".into()))
        } else {
            Ok(())
        }
    }

    /// Returns the attached progress record, if any.
    #[must_use]
    pub fn progress(&self) -> Option<&Arc<VacuumProgress>> {
        self.progress.as_ref()
    }

    /// Returns the relation path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the run options.
    #[must_use]
    pub fn options(&self) -> &VacuumOptions {
        &self.options
    }

    /// Vacuums the heap without touching any index.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the relation cannot be read or written, a
    /// page or tuple is corrupt, or the analyze refresh fails.
    pub fn vacuum(&self, params: &VacuumParams<'_>) -> Result<VacuumOutcome, VacuumError> {
        let mut indexes: [&mut dyn IndexVacuum; 0] = [];
        self.run(params, &mut indexes, &[], 1)
    }

    /// Vacuums the heap and then every index in `indexes` on one thread.
    ///
    /// `key_hints` are candidate index keys used by access methods that cannot
    /// enumerate their own entries.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the heap or an index fails, a page is
    /// corrupt, or the analyze refresh fails.
    pub fn vacuum_with_indexes(
        &self,
        params: &VacuumParams<'_>,
        indexes: &mut [&mut dyn IndexVacuum],
        key_hints: &[Vec<u8>],
    ) -> Result<VacuumOutcome, VacuumError> {
        self.run(params, indexes, key_hints, 1)
    }

    /// Vacuums the heap and distributes the index step over `workers`
    /// threads.
    ///
    /// Each worker receives a disjoint chunk of `indexes` and owns them for
    /// the duration of the index vacuum; the coordinator merges the per-index
    /// statistics. `workers` is clamped to the number of indexes.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError`] when the heap or an index fails, a page is
    /// corrupt, a worker panics, or the analyze refresh fails.
    pub fn vacuum_with_indexes_parallel(
        &self,
        params: &VacuumParams<'_>,
        indexes: &mut [&mut dyn IndexVacuum],
        key_hints: &[Vec<u8>],
        workers: usize,
    ) -> Result<VacuumOutcome, VacuumError> {
        self.run(params, indexes, key_hints, workers)
    }

    fn run(
        &self,
        params: &VacuumParams<'_>,
        indexes: &mut [&mut dyn IndexVacuum],
        key_hints: &[Vec<u8>],
        index_workers: usize,
    ) -> Result<VacuumOutcome, VacuumError> {
        self.check_cancel()?;
        let mut horizon = VacuumHorizon::new(
            params.oldest_xmin,
            self.options.freeze_min_age,
            self.options.relfrozenxid,
        );
        let mut stats = VacuumStats::new();
        let mut dead_tids =
            DeadTidStore::new(self.options.dead_tid_budget, fork_path(&self.path, ".dead"));
        let mut visibility = VisibilityMap::new();

        let store = PageStore::open(&self.path)?;
        let blocks = u32::try_from(store.nblocks()?)
            .map_err(|_| VacuumError::Config("relation has more than u32::MAX blocks".into()))?;
        let mut fsm = FreeSpaceMap::open_or_create(fork_path(&self.path, FSM_FORK_SUFFIX), blocks)?;
        if let Some(progress) = &self.progress {
            progress.begin_heap(blocks);
        }

        // First pass: mark dead tuples, freeze old ones and remember dead TIDs.
        let scan_context = scan::PassContext {
            path: &self.path,
            current_xid: params.current_xid,
            oldest_xmin: params.oldest_xmin,
            aggressive: self.options.aggressive_freeze,
            horizon: &horizon,
        };
        let pass = if self.options.scan_workers > 1 {
            scan::parallel_heap_pass(
                &scan_context,
                params.snapshot,
                params.clog,
                blocks,
                self.options.scan_workers,
            )?
        } else {
            scan::heap_pass(&scan_context, params.snapshot, params.clog, blocks)?
        };
        let scan_workers = pass.workers;
        stats.merge(&pass.stats);
        for (block, free) in pass.free_space {
            fsm.set(block, free);
        }
        for tid in pass.dead_tids {
            dead_tids.insert(tid)?;
        }
        let oldest_unfrozen = pass.oldest_unfrozen;
        if let Some(progress) = &self.progress {
            progress.finish_heap();
            progress.begin_indexes(indexes.len());
        }
        self.check_cancel()?;

        // Index step: remove every entry that pointed at a dead heap tuple.
        let dead_tid_stats = dead_tids.stats();
        let collected = dead_tids.finish()?;
        let dead_set = collected.to_set();
        let index_report = vacuum_indexes_parallel(indexes, &dead_set, key_hints, index_workers)?;
        let index_workers = index_report.workers;
        let indexes_vacuumed = index_report.removed_entries();
        let index_stats = index_report.indexes;
        if let Some(progress) = &self.progress {
            for _ in 0..index_stats.len() {
                progress.index_finished();
            }
            progress.set_phase(VacuumPhase::TruncatingHeap);
        }
        self.check_cancel()?;

        // Second pass: prune dead line pointers and redirect stubs, defragment.
        let mut last_nonempty = None;
        let mut referenced_toast = BTreeSet::new();
        for block in 0..blocks {
            self.check_cancel()?;
            let mut page = store.read(block)?;
            page.validate()?;
            prune_page(&mut page, |_| Ok(false))?;
            if self.options.vacuum_toast {
                for index in 0..page.item_count() {
                    let id = page.item_id(index)?;
                    if id.flags() != LP_NORMAL {
                        continue;
                    }
                    referenced_toast
                        .extend(rusty_heap::tuple::external_ids(page.get_item(index)?)?);
                }
            }
            if page.item_count() > 0 {
                last_nonempty = Some(block);
            }
            if page_all_visible(&page, params.clog, params.oldest_xmin)? {
                visibility.set_visible(block);
            } else {
                visibility.clear(block);
            }
            store.write(block, &page)?;
            fsm.set(block, u16::try_from(page.free_space()).unwrap_or(u16::MAX));
        }
        drop(store);

        self.check_cancel()?;
        if self.options.truncate {
            let keep = last_nonempty.map_or(0, |block| block + 1);
            if keep < blocks {
                truncate_relation(&self.path, keep)?;
                for block in keep..blocks {
                    fsm.remove(block);
                    visibility.clear(block);
                }
                let removed = blocks - keep;
                stats.pages_truncated = removed;
                stats.bytes_reclaimed +=
                    u64::from(removed) * u64::try_from(PAGE_SIZE).unwrap_or(u64::MAX);
            }
        }
        let relation_blocks = if self.options.truncate {
            last_nonempty.map_or(0, |block| block + 1)
        } else {
            blocks
        };
        fsm.flush()?;

        let toast = if self.options.vacuum_toast {
            vacuum_toast(&self.path, &referenced_toast)?
        } else {
            ToastVacuumStats::default()
        };

        if horizon.advance(oldest_unfrozen) {
            stats.horizon_advanced = true;
        }
        let relfrozenxid = horizon.relfrozenxid();

        self.check_cancel()?;
        let table_stats = if self.options.analyze {
            let table = HeapTable::open(&self.path)?;
            Some(table.analyze(params.snapshot, params.clog, params.current_xid)?)
        } else {
            None
        };
        if let Some(progress) = &self.progress {
            progress.record_dead(
                u64::try_from(collected.len()).unwrap_or(u64::MAX),
                stats.bytes_reclaimed,
            );
            progress.set_phase(VacuumPhase::Done);
        }

        Ok(VacuumOutcome {
            stats,
            relfrozenxid,
            dead_tids: collected.to_vec(),
            dead_tid_stats,
            visibility_map: visibility,
            relation_blocks,
            scan_workers,
            toast,
            table_stats,
            indexes_vacuumed,
            index_workers,
            index_stats,
        })
    }
}

/// Shrinks the relation at `path` to `nblocks` blocks and removes segment
/// files past the new end.
pub(crate) fn truncate_relation(path: &Path, nblocks: u32) -> Result<(), VacuumError> {
    if nblocks == 0 {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(0)?;
    } else {
        rusty_storage::RelationFile::open(path)?.extend_to(u64::from(nblocks))?;
    }
    let last_segment = nblocks.saturating_sub(1) / rusty_storage::RELSEG_SIZE;
    let mut segment = last_segment + 1;
    loop {
        let segment_file = rusty_storage::smgr::segment_path(path, segment);
        match std::fs::remove_file(&segment_file) {
            Ok(()) => segment += 1,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}
