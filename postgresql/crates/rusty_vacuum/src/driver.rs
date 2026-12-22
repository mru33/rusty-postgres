//! The vacuum driver.
//!
//! A run performs three heap passes and an optional index step:
//!
//! 1. Scan every page, mark dead line pointers `LP_DEAD`, freeze tuples below
//!    the freeze limit and collect the dead tuple identifiers for the indexes.
//! 2. Hand the collected identifiers to every [`IndexVacuum`].
//! 3. Prune dead line pointers and orphaned redirect stubs, defragment pages,
//!    refresh the free-space and visibility maps.
//!
//! Empty pages at the tail of the relation are truncated afterwards, and an
//! optional analyze refresh updates the planner statistics.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rusty_heap::{
    FreeSpaceMap, HeapTable, PageStore, TableStats, fork_path,
    heap::FSM_FORK_SUFFIX,
    page::{prune_page, set_item_id, with_item_mut},
    tuple::{decode_header, overwrite_header},
    vm::VisibilityMap,
};
use rusty_mvcc::{Clog, Snapshot, TransactionId, TransactionStatus};
use rusty_storage::{ItemId, LP_DEAD, LP_REDIRECT, LP_UNUSED, PAGE_SIZE};

use crate::error::VacuumError;
use crate::horizon::VacuumHorizon;
use crate::index_vacuum::{IndexTid, IndexVacuum, index_tid, vacuum_indexes};
use crate::liveness::{page_all_visible, tuple_dead, xmin_status};
use crate::stats::VacuumStats;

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
}

impl Default for VacuumOptions {
    fn default() -> Self {
        Self {
            freeze_min_age: 50_000_000,
            relfrozenxid: TransactionId::FIRST_NORMAL,
            truncate: true,
            analyze: false,
        }
    }
}

/// The MVCC context of one vacuum run.
#[derive(Debug, Clone, Copy)]
pub struct VacuumParams<'a> {
    /// Snapshot taken by the vacuuming transaction.
    pub snapshot: &'a Snapshot,
    /// Commit log used to resolve transaction outcomes.
    pub clog: &'a Clog,
    /// Transaction id performing the vacuum.
    pub current_xid: TransactionId,
    /// Oldest xid any live snapshot can still see (`OldestXmin`).
    pub oldest_xmin: TransactionId,
}

impl<'a> VacuumParams<'a> {
    /// Builds the context of a vacuum run.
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
        }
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
    /// Visibility map after the run.
    pub visibility_map: VisibilityMap,
    /// Refreshed statistics when analyze was requested.
    pub table_stats: Option<TableStats>,
    /// Index entries removed by the index step.
    pub indexes_vacuumed: u64,
}

impl VacuumOutcome {
    /// Returns the dead tuple identifiers as a set, ready for
    /// [`vacuum_indexes`].
    #[must_use]
    pub fn dead_tid_set(&self) -> BTreeSet<IndexTid> {
        self.dead_tids.iter().copied().collect()
    }
}

/// Runs vacuum passes over one heap relation.
#[derive(Debug, Clone)]
pub struct VacuumDriver {
    path: PathBuf,
    options: VacuumOptions,
}

impl VacuumDriver {
    /// Creates a driver for the relation at `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, options: VacuumOptions) -> Self {
        Self {
            path: path.into(),
            options,
        }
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
        self.run(params, &mut indexes, &[])
    }

    /// Vacuums the heap and then every index in `indexes`.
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
        self.run(params, indexes, key_hints)
    }

    fn run(
        &self,
        params: &VacuumParams<'_>,
        indexes: &mut [&mut dyn IndexVacuum],
        key_hints: &[Vec<u8>],
    ) -> Result<VacuumOutcome, VacuumError> {
        let mut horizon = VacuumHorizon::new(
            params.oldest_xmin,
            self.options.freeze_min_age,
            self.options.relfrozenxid,
        );
        let mut stats = VacuumStats::new();
        let mut dead_tids: BTreeSet<IndexTid> = BTreeSet::new();
        let mut visibility = VisibilityMap::new();
        let mut oldest_unfrozen: Option<TransactionId> = None;

        let mut store = PageStore::open(&self.path)?;
        let blocks = u32::try_from(store.nblocks()?)
            .map_err(|_| VacuumError::Config("relation has more than u32::MAX blocks".into()))?;
        let mut fsm = FreeSpaceMap::open_or_create(fork_path(&self.path, FSM_FORK_SUFFIX), blocks)?;

        // First pass: mark dead tuples, freeze old ones and remember dead TIDs.
        for block in 0..blocks {
            stats.pages_scanned += 1;
            let mut page = store.read(block)?;
            page.validate()?;
            let count = page.item_count();
            for index in 0..count {
                let id = page.item_id(index)?;
                let offset = u16::try_from(index)
                    .map_err(|_| VacuumError::Config("line pointer index exceeds u16".into()))?;
                if id.flags() == LP_DEAD {
                    dead_tids.insert(index_tid(rusty_heap::Tid::new(block, offset)));
                    continue;
                }
                if matches!(id.flags(), LP_UNUSED | LP_REDIRECT) {
                    continue;
                }
                let header = decode_header(page.get_item(index)?)?;
                let status = xmin_status(&header, params.clog);
                if tuple_dead(
                    &header,
                    status,
                    params.clog,
                    params.snapshot,
                    params.current_xid,
                    params.oldest_xmin,
                ) {
                    let marker = ItemId::encode(id.offset(), id.length(), LP_DEAD)?;
                    set_item_id(&mut page, index, marker)?;
                    stats.tuples_removed += 1;
                    stats.bytes_reclaimed += u64::from(id.length());
                    dead_tids.insert(index_tid(rusty_heap::Tid::new(block, offset)));
                    continue;
                }
                if header.is_frozen() {
                    continue;
                }
                if status == TransactionStatus::Committed && horizon.can_freeze(header.xmin()) {
                    let mut frozen = header;
                    frozen.mark_frozen();
                    with_item_mut(&mut page, index, |bytes| overwrite_header(bytes, &frozen))?;
                    stats.tuples_frozen += 1;
                } else {
                    oldest_unfrozen = Some(match oldest_unfrozen {
                        Some(current) if current.is_older_than(header.xmin()) => current,
                        _ => header.xmin(),
                    });
                }
            }
            store.write(block, &page)?;
            fsm.set(block, u16::try_from(page.free_space()).unwrap_or(u16::MAX));
        }

        // Index step: remove every entry that pointed at a dead heap tuple.
        let indexes_vacuumed = vacuum_indexes(indexes, &dead_tids, key_hints)?;

        // Second pass: prune dead line pointers and redirect stubs, defragment.
        let mut last_nonempty = None;
        for block in 0..blocks {
            let mut page = store.read(block)?;
            page.validate()?;
            prune_page(&mut page, |_| Ok(false))?;
            if page.item_count() > 0 {
                last_nonempty = Some(block);
            }
            if page_all_visible(&page, params.clog)? {
                visibility.set_visible(block);
            } else {
                visibility.clear(block);
            }
            store.write(block, &page)?;
            fsm.set(block, u16::try_from(page.free_space()).unwrap_or(u16::MAX));
        }
        drop(store);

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
        fsm.flush()?;

        if horizon.advance(oldest_unfrozen) {
            stats.horizon_advanced = true;
        }
        let relfrozenxid = horizon.relfrozenxid();

        let table_stats = if self.options.analyze {
            let table = HeapTable::open(&self.path)?;
            Some(table.analyze(params.snapshot, params.clog, params.current_xid)?)
        } else {
            None
        };

        Ok(VacuumOutcome {
            stats,
            relfrozenxid,
            dead_tids: dead_tids.into_iter().collect(),
            visibility_map: visibility,
            table_stats,
            indexes_vacuumed,
        })
    }
}

/// Shrinks the relation at `path` to `nblocks` blocks and removes segment
/// files past the new end.
fn truncate_relation(path: &Path, nblocks: u32) -> Result<(), VacuumError> {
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
