//! The heap table access method.
//!
//! [`HeapTable`] stores MVCC tuples in slotted pages of a [`rusty_storage`]
//! relation. It keeps a free space map so inserts reuse holes, a visibility map
//! for vacuum, and a toast relation for large values.
//!
//! Operations take `&self`: the table is safe to share as an `Arc<HeapTable>`
//! across sessions. Mutating a page goes through [`PageStore::modify`], which
//! pins the buffer first and then takes the block's content latch. The FSM,
//! visibility map, toast and WAL mutexes are leaves and are never held while
//! waiting for a page latch. DML holds a shared maintenance gate through index
//! callbacks; vacuum holds it exclusively while reclaiming line pointers.
//!
//! HOT updates insert the new version on the same page, preserve the old
//! version at a history line pointer and turn the old line pointer into a
//! redirect. An index entry that still points at the old line pointer stays
//! valid: lookups follow the redirect and choose the newest version visible to
//! their snapshot.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use rusty_mvcc::{
    Clog, CommandId, FreezeHorizon, FreezePlan, HeapTupleHeader, Snapshot, TransactionId,
    TransactionStatus, VacuumStats, Visibility,
};
use rusty_storage::{
    ItemId, LP_DEAD, LP_NORMAL, LP_REDIRECT, LP_UNUSED, MAX_ITEM_SIZE, MAXALIGN, PAGE_HEADER_SIZE,
    PAGE_SIZE, Page, RelationFile, StorageError,
};
use rusty_types::Datum;
use rusty_types::numeric::Numeric;
use rusty_wal::{Lsn, PAGE_IMAGE_RMID, PageImage, WalConfig, WalWriter};

use crate::error::HeapError;
use crate::fsm::FreeSpaceMap;
use crate::page::{
    init_page, prune_page_preserving_indexes, redirect_chain, resolve_item, resolve_item_id,
    set_item_id, set_redirect, with_item_mut,
};
use crate::store::{PageCompression, PageStore, fork_path};
use crate::toast::{ToastRelation, ToastStats};
use crate::tuple::{
    HINT_XMAX_ABORTED, HINT_XMAX_COMMITTED, HINT_XMIN_ABORTED, HINT_XMIN_COMMITTED,
    INVALID_CTID_BLOCK, decode_header, decode_header_and_count, decode_values_count,
    decode_values_into_count, decode_values_into_with_count, decode_values_projected_count,
    decode_values_projected_with_count, decode_values_with_count, encode_tuple_with_checksums,
    external_ids, overwrite_ctid, overwrite_header, set_hint_bits, tuple_ctid,
};
use crate::vm::{VisibilityMap, VisibilitySnapshot};
use crate::wal::{HEAP_RMID, HeapRecord, HeapRecordKind, apply_record_to_page};

/// Suffix of the free space map fork.
pub const FSM_FORK_SUFFIX: &str = ".fsm";
/// Suffix of the visibility map fork (the map is in memory only).
pub const VM_FORK_SUFFIX: &str = ".vm";
/// Suffix of the toast fork.
pub const TOAST_FORK_SUFFIX: &str = ".toast";
/// Default payload size above which a value is stored in the toast relation.
pub const DEFAULT_TOAST_THRESHOLD: usize = 1024;
/// Maximum number of most-common values reported per column by
/// [`HeapTable::analyze`].
pub const MCV_LIMIT: usize = 5;
/// Number of distinct values tracked while computing MCVs.
const MCV_CANDIDATES: usize = 256;
/// Retry bound for an insert that raced another session for page space.
const INSERT_ATTEMPTS: usize = 1024;
/// Page flag marking every tuple on the page as all-visible.
pub const PAGE_FLAG_ALL_VISIBLE: u16 = 0x0001;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn to_u16(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// A tuple identifier: block number and line pointer index.
///
/// The offset is the zero-based index of the line pointer inside the page,
/// matching [`rusty_storage::Page::item_id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Tid {
    block: u32,
    offset: u16,
}

impl Tid {
    /// Creates a tuple identifier.
    #[must_use]
    pub const fn new(block: u32, offset: u16) -> Self {
        Self { block, offset }
    }

    /// Returns the block number.
    #[must_use]
    pub const fn block(self) -> u32 {
        self.block
    }

    /// Returns the zero-based line pointer index.
    #[must_use]
    pub const fn offset(self) -> u16 {
        self.offset
    }
}

impl fmt::Display for Tid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({}, {})", self.block, self.offset)
    }
}

/// One tuple returned by a scan.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanTuple {
    /// Where the tuple lives.
    pub tid: Tid,
    /// The MVCC header of the tuple.
    pub header: HeapTupleHeader,
    /// The decoded attribute values.
    pub values: Vec<Datum>,
}

/// Projection and filtering for [`HeapTable::scan_with`].
#[derive(Default)]
pub struct ScanOptions<'a> {
    /// Attribute indexes to keep, in output order. `None` keeps every
    /// attribute.
    pub projection: Option<&'a [usize]>,
    /// Optional predicate on the full (unprojected) tuple.
    pub filter: Option<&'a (dyn Fn(&ScanTuple) -> bool + Sync)>,
    /// Starts the scan near another scan's position and wraps around.
    pub synchronize_seqscans: bool,
    /// Number of following blocks to prefetch during the scan (`0` disables
    /// read-ahead).
    pub prefetch_depth: usize,
}

impl fmt::Debug for ScanOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanOptions")
            .field("projection", &self.projection)
            .field("filter", &self.filter.map(|_| "<callback>"))
            .finish()
    }
}

/// Work performed by a scan, including opportunistic pruning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanCounters {
    /// Tuples whose payload was decoded.
    pub tuples_scanned: u64,
    /// Dead line pointers marked during the scan.
    pub dead_marked: u64,
    /// Hint bits written for marked tuples.
    pub hint_bits_set: u64,
    /// Buffer-pool read-ahead requests that found a resident page.
    pub prefetch_hits: u64,
}

/// Per-column statistics produced by [`HeapTable::analyze`].
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnStats {
    /// Fraction of rows where the column is null, in `0.0..=1.0`.
    pub null_fraction: f64,
    /// Smallest non-null value, when one was seen and is comparable.
    pub min: Option<Datum>,
    /// Largest non-null value, when one was seen and is comparable.
    pub max: Option<Datum>,
    /// Most common non-null values and their frequencies, at most
    /// [`MCV_LIMIT`] entries.
    pub mcv: Vec<(Datum, u64)>,
}

/// Table-level statistics produced by [`HeapTable::analyze`].
#[derive(Debug, Clone, PartialEq)]
pub struct TableStats {
    /// Number of visible rows at the time of the analysis.
    pub row_count: u64,
    /// One entry per attribute position, up to the widest tuple seen.
    pub columns: Vec<ColumnStats>,
}

/// Counters returned by [`HeapTable::freeze`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreezeStats {
    /// Pages examined.
    pub pages_scanned: u64,
    /// Tuples examined.
    pub tuples_scanned: u64,
    /// Tuples whose `xmin` was frozen.
    pub tuples_frozen: u64,
    /// Tuples left unfrozen.
    pub tuples_skipped: u64,
    /// Value reported to the `relfrozenxid` callback.
    pub new_relfrozenxid: TransactionId,
}

/// Raw versus stored size of a heap relation's pages.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageCompressionRatio {
    /// Number of heap blocks.
    pub blocks: u32,
    /// Bytes the blocks would occupy uncompressed.
    pub raw_bytes: u64,
    /// Bytes the blocks actually occupy in the relation file.
    pub stored_bytes: u64,
    /// `stored_bytes / raw_bytes`, or `1.0` for an empty relation.
    pub ratio: f64,
}

/// `pgstattuple`-style statistics for a heap relation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HeapStats {
    /// Size of the heap relation in bytes.
    pub table_len: u64,
    /// Number of live tuples.
    pub tuple_count: u64,
    /// Payload bytes of live tuples.
    pub tuple_len: u64,
    /// `tuple_len` as a percentage of `table_len`.
    pub tuple_percent: f64,
    /// Number of dead tuples.
    pub dead_tuple_count: u64,
    /// Payload bytes of dead tuples.
    pub dead_tuple_len: u64,
    /// `dead_tuple_len` as a percentage of `table_len`.
    pub dead_tuple_percent: f64,
    /// Free bytes available for new tuples.
    pub free_space: u64,
    /// `free_space` as a percentage of `table_len`.
    pub free_percent: f64,
}

/// Statistics for one heap page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageStats {
    /// Bytes used by the page header.
    pub header_bytes: u64,
    /// Bytes used by line pointers.
    pub item_id_bytes: u64,
    /// Aligned payload bytes of live line pointers.
    pub tuple_bytes: u64,
    /// Aligned payload bytes of dead line pointers.
    pub dead_bytes: u64,
    /// Bytes still free between the line pointers and the payloads.
    pub free_bytes: u64,
    /// Number of redirect line pointers.
    pub redirect_count: u64,
    /// Total number of line pointers.
    pub item_count: u64,
}

/// One line pointer as reported by [`HeapTable::heap_page_items`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapPageItem {
    /// Zero-based line pointer index.
    pub offset: u16,
    /// Tuple payload length, or zero for redirects and unused slots.
    pub length: u16,
    /// Raw line pointer flags.
    pub flags: u8,
    /// Inserting transaction id, or zero when the slot has no tuple.
    pub xmin: u32,
    /// Deleting/updating transaction id, or zero when unset.
    pub xmax: u32,
    /// Command id, or zero when the slot has no tuple.
    pub cid: u32,
}

/// Byte sizes of a heap relation and its forks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RelationSizes {
    /// Main heap fork.
    pub main: u64,
    /// Free space map fork.
    pub fsm: u64,
    /// Visibility map fork.
    pub vm: u64,
    /// TOAST relation.
    pub toast: u64,
    /// TOAST index relation.
    pub toast_index: u64,
    /// Sum of every component.
    pub total: u64,
}

/// `pgstatindex`-style statistics for one index.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IndexStats {
    /// B-tree depth, with the root at level 0.
    pub level: u32,
    /// Total pages.
    pub pages: u64,
    /// Leaf pages.
    pub leaf_pages: u64,
    /// Index entries.
    pub entries: u64,
    /// Mean item size in bytes.
    pub average_item_size: f64,
    /// Mean page fill factor as a percentage.
    pub fill_factor: f64,
}

/// A source of [`IndexStats`].
///
/// The heap does not own an index; callers implement this trait over their
/// B-tree and pass it to [`HeapTable::index_stats`] or
/// [`HeapTable::space_report`].
pub trait IndexStatsSource {
    /// Returns the current statistics of the index.
    fn index_stats(&self) -> IndexStats;
}

/// One problem found by [`HeapTable::validate_chains`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainProblem {
    /// A redirect chain loops.
    RedirectCycle {
        /// Heap block.
        block: u32,
        /// Line pointer.
        offset: u16,
    },
    /// A redirect points at a dead or unused line pointer.
    RedirectTargetDead {
        /// Heap block.
        block: u32,
        /// Redirect line pointer.
        offset: u16,
        /// Dead target.
        target: u16,
    },
    /// A `t_ctid` points at a dead or unused line pointer.
    ForwardPointerDead {
        /// Heap block.
        block: u32,
        /// Source line pointer.
        offset: u16,
        /// Target block.
        target_block: u32,
        /// Target line pointer.
        target_offset: u16,
    },
    /// A `t_ctid` points outside the relation or page.
    ForwardPointerOutOfRange {
        /// Heap block.
        block: u32,
        /// Source line pointer.
        offset: u16,
        /// Target block.
        target_block: u32,
        /// Target line pointer.
        target_offset: u16,
    },
    /// A `t_ctid` chain loops.
    CtidCycle {
        /// Heap block.
        block: u32,
        /// Line pointer where the loop was detected.
        offset: u16,
    },
    /// Two roots reach the same version, so a chain has more than one root.
    MultipleRoots {
        /// Heap block of the shared version.
        block: u32,
        /// Line pointer of the shared version.
        offset: u16,
    },
    /// A version belongs to no rooted chain.
    DanglingChain {
        /// Heap block.
        block: u32,
        /// Line pointer.
        offset: u16,
    },
}

/// Result of [`HeapTable::validate_chains`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainReport {
    /// Redirect roots seen.
    pub redirect_chains: u64,
    /// `t_ctid` chains seen.
    pub tuple_chains: u64,
    /// Tuple versions visited.
    pub versions: u64,
    /// Chain roots counted across redirects and `t_ctid` links.
    pub roots: u64,
    /// Every invariant violation found.
    pub problems: Vec<ChainProblem>,
}

impl ChainReport {
    /// Returns `true` when no problem was recorded.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Callbacks the heap invokes so a server can keep indexes in sync.
///
/// The heap calls them after a page change has been written and its page
/// latches released, so an implementation may read the heap again. Callbacks
/// are serialized by the heap's index-maintenance lock and must not re-enter
/// index maintenance.
pub trait IndexMaintenance: Send {
    /// A tuple was inserted at `tid`.
    fn on_insert(&mut self, tid: Tid, values: &[Datum]);
    /// The tuple at `tid` was deleted.
    fn on_delete(&mut self, tid: Tid);
    /// The tuple at `old` was updated to `new`.
    ///
    /// `updated_columns` lists attribute positions the heap cannot prove
    /// unchanged; `hot` is true when the new version is on the same page.
    fn on_update(&mut self, old: Tid, new: Tid, updated_columns: &[usize], hot: bool);
}

/// An [`IndexMaintenance`] that ignores every callback.
#[derive(Debug, Default)]
pub struct NoIndexMaintenance;

impl IndexMaintenance for NoIndexMaintenance {
    fn on_insert(&mut self, _tid: Tid, _values: &[Datum]) {}
    fn on_delete(&mut self, _tid: Tid) {}
    fn on_update(&mut self, _old: Tid, _new: Tid, _updated_columns: &[usize], _hot: bool) {}
}

/// One index that receives heap maintenance callbacks.
///
/// Handles are owned by an [`IndexSet`], which fans each heap callback out to
/// every handle.
pub trait IndexHandle: Send {
    /// A tuple was inserted at `tid`.
    fn on_insert(&mut self, tid: Tid, values: &[Datum]);
    /// The tuple at `tid` was deleted.
    fn on_delete(&mut self, tid: Tid);
    /// The tuple at `old` was updated to `new`.
    fn on_update(&mut self, old: Tid, new: Tid, updated_columns: &[usize], hot: bool);
}

/// An [`IndexMaintenance`] that dispatches to several [`IndexHandle`]s.
#[derive(Default)]
pub struct IndexSet {
    handles: Vec<Box<dyn IndexHandle>>,
}

impl IndexSet {
    /// Creates an empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a set from existing handles.
    #[must_use]
    pub fn with_handles(handles: Vec<Box<dyn IndexHandle>>) -> Self {
        Self { handles }
    }

    /// Adds one handle.
    pub fn add_handle(&mut self, handle: Box<dyn IndexHandle>) {
        self.handles.push(handle);
    }

    /// Number of handles.
    #[must_use]
    pub fn len(&self) -> usize {
        self.handles.len()
    }

    /// Returns `true` when no handle is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }
}

impl fmt::Debug for IndexSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexSet")
            .field("handles", &self.handles.len())
            .finish()
    }
}

impl IndexMaintenance for IndexSet {
    fn on_insert(&mut self, tid: Tid, values: &[Datum]) {
        for handle in &mut self.handles {
            handle.on_insert(tid, values);
        }
    }

    fn on_delete(&mut self, tid: Tid) {
        for handle in &mut self.handles {
            handle.on_delete(tid);
        }
    }

    fn on_update(&mut self, old: Tid, new: Tid, updated_columns: &[usize], hot: bool) {
        for handle in &mut self.handles {
            handle.on_update(old, new, updated_columns, hot);
        }
    }
}

/// A heap relation.
pub struct HeapTable {
    path: PathBuf,
    pub(crate) main: PageStore,
    toast: Mutex<ToastRelation>,
    fsm: Mutex<FreeSpaceMap>,
    vm: Mutex<VisibilityMap>,
    nblocks: AtomicU32,
    dml_vacuum_latch: RwLock<()>,
    /// Serializes block reservation through initialization and publication.
    /// Readers and vacuum treat every block below `nblocks` as initialized.
    extend_latch: Mutex<()>,
    /// Last block used for an insert; avoids an FSM lookup on append-heavy
    /// workloads. `u32::MAX` means no hint.
    last_insert_block: AtomicU32,
    toast_threshold: AtomicUsize,
    wal: Mutex<Option<WalWriter>>,
    /// Blocks that have already contributed a full-page image to the current
    /// WAL generation, so later tuple changes log delta records only.
    page_images: Mutex<HashSet<u32>>,
    index: Mutex<Option<Box<dyn IndexMaintenance>>>,
    has_index: AtomicBool,
    checksums: AtomicBool,
    fillfactor: AtomicU8,
    attribute_checksums: AtomicBool,
    sync_scan: Mutex<u32>,
}

impl fmt::Debug for HeapTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeapTable")
            .field("path", &self.path)
            .field("nblocks", &self.nblocks())
            .field("toast_threshold", &self.toast_threshold())
            .field("wal", &self.wal_write_lsn().is_some())
            .finish_non_exhaustive()
    }
}

impl HeapTable {
    /// Creates a new, empty heap relation at `path`, plus its FSM and toast
    /// forks.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when a relation file cannot be created.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, HeapError> {
        let path = path.as_ref().to_path_buf();
        let main = PageStore::create(&path)?;
        let fsm = FreeSpaceMap::create(fork_path(&path, FSM_FORK_SUFFIX))?;
        let toast = ToastRelation::create(fork_path(&path, TOAST_FORK_SUFFIX))?;
        let vm = VisibilityMap::create(fork_path(&path, VM_FORK_SUFFIX))?;
        Ok(Self {
            path,
            main,
            toast: Mutex::new(toast),
            fsm: Mutex::new(fsm),
            vm: Mutex::new(vm),
            nblocks: AtomicU32::new(0),
            dml_vacuum_latch: RwLock::new(()),
            extend_latch: Mutex::new(()),
            last_insert_block: AtomicU32::new(u32::MAX),
            toast_threshold: AtomicUsize::new(DEFAULT_TOAST_THRESHOLD),
            wal: Mutex::new(None),
            page_images: Mutex::new(HashSet::new()),
            index: Mutex::new(None),
            has_index: AtomicBool::new(false),
            checksums: AtomicBool::new(false),
            fillfactor: AtomicU8::new(100),
            attribute_checksums: AtomicBool::new(false),
            sync_scan: Mutex::new(0),
        })
    }

    /// Opens an existing heap relation and its forks.
    ///
    /// A missing FSM or toast fork is created. The visibility map starts empty.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when a relation cannot be opened and
    /// [`HeapError::TooLarge`] when the relation has more than `u32::MAX`
    /// blocks.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, HeapError> {
        let path = path.as_ref().to_path_buf();
        let main = PageStore::open(&path)?;
        let blocks = main.nblocks()?;
        let nblocks = u32::try_from(blocks).map_err(|_| HeapError::TooLarge)?;
        let fsm = FreeSpaceMap::open_or_create(fork_path(&path, FSM_FORK_SUFFIX), nblocks)?;
        let toast = ToastRelation::open_or_create(fork_path(&path, TOAST_FORK_SUFFIX))?;
        let vm = VisibilityMap::open_or_create(fork_path(&path, VM_FORK_SUFFIX), nblocks)?;
        let last_insert_block = nblocks.checked_sub(1).unwrap_or(u32::MAX);
        Ok(Self {
            path,
            main,
            toast: Mutex::new(toast),
            fsm: Mutex::new(fsm),
            vm: Mutex::new(vm),
            nblocks: AtomicU32::new(nblocks),
            dml_vacuum_latch: RwLock::new(()),
            extend_latch: Mutex::new(()),
            last_insert_block: AtomicU32::new(last_insert_block),
            toast_threshold: AtomicUsize::new(DEFAULT_TOAST_THRESHOLD),
            wal: Mutex::new(None),
            page_images: Mutex::new(HashSet::new()),
            index: Mutex::new(None),
            has_index: AtomicBool::new(false),
            checksums: AtomicBool::new(false),
            fillfactor: AtomicU8::new(100),
            attribute_checksums: AtomicBool::new(false),
            sync_scan: Mutex::new(0),
        })
    }

    /// Opens a heap and returns it wrapped in an [`Arc`] ready for sharing
    /// between sessions.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`HeapTable::open`].
    pub fn with_shared(path: impl AsRef<Path>) -> Result<Arc<Self>, HeapError> {
        Ok(Arc::new(Self::open(path)?))
    }

    /// Creates a heap and returns it wrapped in an [`Arc`] ready for sharing
    /// between sessions.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`HeapTable::create`].
    pub fn with_shared_create(path: impl AsRef<Path>) -> Result<Arc<Self>, HeapError> {
        Ok(Arc::new(Self::create(path)?))
    }

    /// Wraps an owned heap in an [`Arc`].
    #[must_use]
    pub fn into_shared(self) -> Arc<Self> {
        Arc::new(self)
    }

    /// Returns the main relation path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the number of heap blocks.
    #[must_use]
    pub fn nblocks(&self) -> u32 {
        self.nblocks.load(AtomicOrdering::SeqCst)
    }

    /// Returns a snapshot of the visibility map.
    #[must_use]
    pub fn visibility_map(&self) -> VisibilitySnapshot {
        lock(&self.vm).snapshot()
    }

    /// Returns whether `block` is marked all-visible.
    #[must_use]
    pub fn is_all_visible(&self, block: u32) -> bool {
        lock(&self.vm).is_visible(block)
    }

    /// Installs index maintenance callbacks, replacing the current ones.
    pub fn set_index_maintenance(&self, maintenance: Option<Box<dyn IndexMaintenance>>) {
        let has = maintenance.is_some();
        *lock(&self.index) = maintenance;
        self.has_index.store(has, AtomicOrdering::SeqCst);
    }

    /// Returns whether heap page checksums are enabled.
    #[must_use]
    pub fn checksums(&self) -> bool {
        self.checksums.load(AtomicOrdering::SeqCst)
    }

    /// Enables or disables heap page checksums for subsequent reads and
    /// writes.
    pub fn set_checksums(&self, enabled: bool) {
        self.checksums.store(enabled, AtomicOrdering::SeqCst);
    }

    /// Returns whether attribute-level checksums are enabled for new tuples.
    #[must_use]
    pub fn attribute_checksums(&self) -> bool {
        self.attribute_checksums.load(AtomicOrdering::SeqCst)
    }

    /// Enables or disables attribute-level checksums for subsequently encoded
    /// tuples.
    pub fn set_attribute_checksums(&self, enabled: bool) {
        self.attribute_checksums
            .store(enabled, AtomicOrdering::SeqCst);
    }

    /// Returns the fillfactor percentage (10 to 100).
    #[must_use]
    pub fn fillfactor(&self) -> u8 {
        self.fillfactor.load(AtomicOrdering::SeqCst)
    }

    /// Sets the fillfactor percentage.
    ///
    /// Inserts and updates leave `(100 - fillfactor)%` of each page free when
    /// the tuple fits; a tuple that cannot fit anywhere is still placed on an
    /// empty page.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] when `fillfactor` is outside 10..=100.
    pub fn set_fillfactor(&self, fillfactor: u8) -> Result<(), HeapError> {
        if !(10..=100).contains(&fillfactor) {
            return Err(HeapError::Corrupt(format!(
                "fillfactor {fillfactor} is outside 10..=100"
            )));
        }
        self.fillfactor.store(fillfactor, AtomicOrdering::SeqCst);
        Ok(())
    }

    /// Returns the page compression used for subsequent heap writes.
    #[must_use]
    pub fn page_compression(&self) -> PageCompression {
        self.main.compression()
    }

    /// Changes page compression for subsequent heap writes.
    pub fn set_page_compression(&self, compression: PageCompression) {
        self.main.set_compression(compression);
    }

    /// Returns whether the `PD_ALL_VISIBLE` flag is set on `block`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the page cannot be read.
    pub fn page_is_all_visible(&self, block: u32) -> Result<bool, HeapError> {
        Ok(self.read_main(block)?.flags() & PAGE_FLAG_ALL_VISIBLE != 0)
    }

    /// Returns raw and stored bytes for the heap relation's pages.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a block cannot be read.
    pub fn heap_page_compression_ratio(&self) -> Result<PageCompressionRatio, HeapError> {
        let blocks = self.nblocks();
        let mut stored_bytes = 0u64;
        for block in 0..blocks {
            stored_bytes += u64::try_from(self.main.stored_size(block)?).unwrap_or(u64::MAX);
        }
        let raw_bytes = u64::from(blocks) * PAGE_SIZE as u64;
        let ratio = if raw_bytes == 0 {
            1.0
        } else {
            stored_bytes as f64 / raw_bytes as f64
        };
        Ok(PageCompressionRatio {
            blocks,
            raw_bytes,
            stored_bytes,
            ratio,
        })
    }

    /// Collects `pgstattuple`-style statistics with a full visibility check.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page cannot be read or decoded.
    pub fn table_stats(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<HeapStats, HeapError> {
        self.table_stats_with(snapshot, clog, current_xid, false)
    }

    /// Collects heap statistics, trusting the visibility map and FSM for
    /// all-visible pages.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page cannot be read or decoded.
    pub fn table_stats_fast(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<HeapStats, HeapError> {
        self.table_stats_with(snapshot, clog, current_xid, true)
    }

    /// Collects heap statistics, optionally using the fast path.
    ///
    /// Every line pointer is examined. Live tuples are those visible to the
    /// snapshot; dead tuples are line pointers marked dead or tuples that are
    /// not visible. In fast mode an all-visible page (both the page flag and
    /// the visibility map bit) skips the per-tuple visibility check, and the
    /// FSM supplies the page free space when it has an entry.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page cannot be read or decoded.
    pub fn table_stats_with(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        fast: bool,
    ) -> Result<HeapStats, HeapError> {
        let table_len = u64::from(self.nblocks()) * PAGE_SIZE as u64;
        let mut tuple_count = 0u64;
        let mut tuple_len = 0u64;
        let mut dead_tuple_count = 0u64;
        let mut dead_tuple_len = 0u64;
        let mut free_space = 0u64;
        for block in 0..self.nblocks() {
            let page = self.read_main(block)?;
            page.validate()?;
            let fsm_free = u64::from(self.free_space(block));
            free_space += if fast && fsm_free != 0 {
                fsm_free
            } else {
                u64::try_from(page.free_space()).unwrap_or(u64::MAX)
            };
            let trusted =
                fast && self.is_all_visible(block) && page.flags() & PAGE_FLAG_ALL_VISIBLE != 0;
            for index in 0..page.item_count() {
                let id = page.item_id(index)?;
                if id.is_unused() || id.flags() == LP_REDIRECT {
                    continue;
                }
                let bytes = page.get_item(index)?;
                let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                if id.flags() == LP_DEAD {
                    dead_tuple_count += 1;
                    dead_tuple_len += length;
                    continue;
                }
                if trusted {
                    tuple_count += 1;
                    tuple_len += length;
                    continue;
                }
                let header = decode_header(bytes)?;
                if header.visibility(snapshot, clog, current_xid) == Visibility::Visible {
                    tuple_count += 1;
                    tuple_len += length;
                } else {
                    dead_tuple_count += 1;
                    dead_tuple_len += length;
                }
            }
        }
        Ok(HeapStats {
            table_len,
            tuple_count,
            tuple_len,
            tuple_percent: percentage(tuple_len, table_len),
            dead_tuple_count,
            dead_tuple_len,
            dead_tuple_percent: percentage(dead_tuple_len, table_len),
            free_space,
            free_percent: percentage(free_space, table_len),
        })
    }

    /// Returns space statistics for one page.
    ///
    /// Payload sizes are aligned to [`MAXALIGN`], so for a valid page
    /// `header_bytes + item_id_bytes + tuple_bytes + dead_bytes + free_bytes`
    /// equals [`PAGE_SIZE`].
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the page cannot be read.
    pub fn page_stats(&self, block: u32) -> Result<PageStats, HeapError> {
        let page = self.read_main(block)?;
        page.validate()?;
        let mut tuple_bytes = 0u64;
        let mut dead_bytes = 0u64;
        let mut redirect_count = 0u64;
        for index in 0..page.item_count() {
            let id = page.item_id(index)?;
            let aligned =
                u64::try_from(aligned_length(usize::from(id.length()))).unwrap_or(u64::MAX);
            match id.flags() {
                LP_NORMAL => tuple_bytes += aligned,
                LP_DEAD => dead_bytes += aligned,
                LP_REDIRECT => redirect_count += 1,
                _ => {}
            }
        }
        let item_count = u64::try_from(page.item_count()).unwrap_or(u64::MAX);
        Ok(PageStats {
            header_bytes: PAGE_HEADER_SIZE as u64,
            item_id_bytes: item_count * ItemId::SIZE as u64,
            tuple_bytes,
            dead_bytes,
            free_bytes: u64::try_from(page.free_space()).unwrap_or(u64::MAX),
            redirect_count,
            item_count,
        })
    }

    /// Returns one inspection row per line pointer of `block`.
    ///
    /// Redirect and unused line pointers report zero `length`, `xmin`, `xmax`
    /// and `cid`; normal and dead line pointers report their decoded MVCC
    /// header.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the page cannot be read or decoded.
    pub fn heap_page_items(&self, block: u32) -> Result<Vec<HeapPageItem>, HeapError> {
        let page = self.read_main(block)?;
        page.validate()?;
        let mut items = Vec::with_capacity(page.item_count());
        for index in 0..page.item_count() {
            let id = page.item_id(index)?;
            let (length, xmin, xmax, cid) = match id.flags() {
                LP_NORMAL | LP_DEAD => {
                    let header = decode_header(page.get_item(index)?)?;
                    (
                        id.length(),
                        header.xmin().as_u32(),
                        header.xmax().as_u32(),
                        header.cid().as_u32(),
                    )
                }
                _ => (0, 0, 0, 0),
            };
            items.push(HeapPageItem {
                offset: u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
                length,
                flags: id.flags(),
                xmin,
                xmax,
                cid,
            });
        }
        Ok(items)
    }

    /// Returns the size of every relation and fork that belongs to this heap.
    ///
    /// Sizes come from the relation files themselves, not from estimates.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a relation cannot be inspected.
    pub fn relation_sizes(&self) -> Result<RelationSizes, HeapError> {
        let main = u64::from(self.nblocks()) * PAGE_SIZE as u64;
        let fsm = fork_size(&fork_path(&self.path, FSM_FORK_SUFFIX))?;
        let vm = fork_size(&fork_path(&self.path, VM_FORK_SUFFIX))?;
        let (toast, toast_index) = {
            let toast = lock(&self.toast);
            (
                toast.nblocks()? * PAGE_SIZE as u64,
                fork_size(&toast.index_path())?,
            )
        };
        let total = main
            .checked_add(fsm)
            .and_then(|sum| sum.checked_add(vm))
            .and_then(|sum| sum.checked_add(toast))
            .and_then(|sum| sum.checked_add(toast_index))
            .ok_or(HeapError::TooLarge)?;
        Ok(RelationSizes {
            main,
            fsm,
            vm,
            toast,
            toast_index,
            total,
        })
    }

    /// Returns the total size of the heap and all its forks in bytes.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a relation cannot be inspected.
    pub fn total_relation_size(&self) -> Result<u64, HeapError> {
        Ok(self.relation_sizes()?.total)
    }

    /// Alias for [`relation_sizes`](Self::relation_sizes), mirroring
    /// `pg_relation_size`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a relation cannot be inspected.
    pub fn pg_relation_size(&self) -> Result<RelationSizes, HeapError> {
        self.relation_sizes()
    }

    /// Alias for [`total_relation_size`](Self::total_relation_size),
    /// mirroring `pg_total_relation_size`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a relation cannot be inspected.
    pub fn pg_total_relation_size(&self) -> Result<u64, HeapError> {
        self.total_relation_size()
    }

    /// Returns payload and chunk statistics for the toast relation.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a toast chunk cannot be read.
    pub fn toast_stats(&self) -> Result<ToastStats, HeapError> {
        lock(&self.toast).stats()
    }

    /// Returns statistics from an index callback.
    #[must_use]
    pub fn index_stats(&self, source: &dyn IndexStatsSource) -> IndexStats {
        source.index_stats()
    }

    /// Renders a PostgreSQL-like text report of heap, fork, toast and index
    /// space usage.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when statistics cannot be collected.
    pub fn space_report(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        index: Option<&dyn IndexStatsSource>,
    ) -> Result<String, HeapError> {
        self.space_report_with(snapshot, clog, current_xid, index, false)
    }

    /// Renders [`space_report`](Self::space_report) using the fast heap
    /// statistics path.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when statistics cannot be collected.
    pub fn space_report_fast(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        index: Option<&dyn IndexStatsSource>,
    ) -> Result<String, HeapError> {
        self.space_report_with(snapshot, clog, current_xid, index, true)
    }

    fn space_report_with(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        index: Option<&dyn IndexStatsSource>,
        fast: bool,
    ) -> Result<String, HeapError> {
        let heap = self.table_stats_with(snapshot, clog, current_xid, fast)?;
        let sizes = self.relation_sizes()?;
        let toast = self.toast_stats()?;
        let index = index.map(IndexStatsSource::index_stats);
        Ok(render_space_report(&heap, &sizes, &toast, index.as_ref()))
    }

    fn fillfactor_reserve(&self) -> usize {
        PAGE_SIZE * usize::from(100 - self.fillfactor()) / 100
    }

    /// Returns the recorded free space of `block`.
    #[must_use]
    pub fn free_space(&self, block: u32) -> u16 {
        lock(&self.fsm).get(block)
    }

    /// Returns the number of toast pages.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the toast relation cannot be
    /// inspected.
    pub fn toast_blocks(&self) -> Result<u64, HeapError> {
        lock(&self.toast).nblocks()
    }

    /// Returns the payload size above which values are stored out of line.
    #[must_use]
    pub fn toast_threshold(&self) -> usize {
        self.toast_threshold.load(AtomicOrdering::SeqCst)
    }

    /// Changes the toast threshold.
    pub fn set_toast_threshold(&self, threshold: usize) {
        self.toast_threshold
            .store(threshold, AtomicOrdering::SeqCst);
    }

    /// Starts writing WAL records to a WAL in `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Wal`] when the WAL cannot be created.
    pub fn enable_wal(&self, dir: impl AsRef<Path>) -> Result<(), HeapError> {
        let writer = WalWriter::create(dir, WalConfig::default())?;
        *lock(&self.wal) = Some(writer);
        // A fresh WAL starts a new redo horizon, so every page may image once.
        lock(&self.page_images).clear();
        Ok(())
    }

    /// Stops writing WAL records.
    pub fn disable_wal(&self) {
        *lock(&self.wal) = None;
        lock(&self.page_images).clear();
    }

    /// Returns the WAL write position, or `None` when WAL is disabled.
    #[must_use]
    pub fn wal_write_lsn(&self) -> Option<Lsn> {
        lock(&self.wal).as_ref().map(WalWriter::write_lsn)
    }

    /// Returns the highest WAL LSN known durable, or `None` when WAL is off.
    #[must_use]
    pub fn wal_flushed_lsn(&self) -> Option<Lsn> {
        lock(&self.wal).as_ref().map(WalWriter::flushed_lsn)
    }

    /// Flushes every buffered WAL record up to the current write position.
    ///
    /// Heap mutations append their records without flushing per record; the
    /// transaction commit path calls this once per relation so the whole
    /// transaction's WAL is durable before the commit is acknowledged.
    /// Returns the flushed LSN, or `None` when WAL is disabled.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Wal`] when the WAL cannot be synced.
    pub fn flush_wal(&self) -> Result<Option<Lsn>, HeapError> {
        let mut wal = lock(&self.wal);
        let Some(writer) = wal.as_mut() else {
            return Ok(None);
        };
        let lsn = writer.flush()?;
        Ok(Some(lsn))
    }

    /// Flushes the FSM and any cached pages.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a fork cannot be written.
    pub fn flush(&self) -> Result<(), HeapError> {
        self.main.flush()?;
        lock(&self.toast).flush()?;
        lock(&self.fsm).flush()?;
        lock(&self.vm).flush()?;
        Ok(())
    }

    /// Inserts a tuple and returns its [`Tid`].
    ///
    /// Values larger than the toast threshold are stored in the toast
    /// relation first. The page is chosen from the free space map, extending
    /// the relation by one block when no page has room.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the encoded tuple cannot fit on a
    /// page, [`HeapError::UnsupportedType`] for an unrepresentable datum and
    /// [`HeapError`] for storage, toast or WAL failures.
    pub fn insert(&self, header: HeapTupleHeader, values: &[Datum]) -> Result<Tid, HeapError> {
        let _dml = self
            .dml_vacuum_latch
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let encoded = self.encode_values(&header, values)?;
        let tid = self.insert_encoded(&header, &encoded)?;
        self.notify_index(|maintenance| maintenance.on_insert(tid, values));
        Ok(tid)
    }

    /// Inserts many tuples and returns their [`Tid`]s in input order.
    ///
    /// Tuples are packed into pages to amortize page latching, WAL logging and
    /// free-space updates. Tuples that land on the same page are recorded with
    /// one multi-insert WAL record.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when an encoded tuple cannot fit on a
    /// page, [`HeapError::UnsupportedType`] for an unrepresentable datum and
    /// [`HeapError`] for storage, toast or WAL failures.
    pub fn insert_batch(&self, rows: &[(HeapTupleHeader, Vec<Datum>)]) -> Result<Vec<Tid>, HeapError> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let _dml = self
            .dml_vacuum_latch
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut encoded = Vec::with_capacity(rows.len());
        for (header, values) in rows {
            encoded.push((header.xmin(), self.encode_values(header, values)?));
        }
        let tids = self.insert_encoded_batch(&encoded)?;
        if self.has_index.load(AtomicOrdering::Relaxed) {
            let mut maintenance = lock(&self.index);
            if let Some(entry) = maintenance.as_mut() {
                for ((_, values), tid) in rows.iter().zip(tids.iter().copied()) {
                    entry.on_insert(tid, values);
                }
            }
        }
        Ok(tids)
    }

    fn encode_values(
        &self,
        header: &HeapTupleHeader,
        values: &[Datum],
    ) -> Result<Vec<u8>, HeapError> {
        let threshold = self.toast_threshold();
        let mut toast = lock(&self.toast);
        encode_tuple_with_checksums(
            header,
            values,
            threshold,
            &mut *toast,
            self.attribute_checksums(),
        )
    }

    fn insert_encoded(&self, header: &HeapTupleHeader, encoded: &[u8]) -> Result<Tid, HeapError> {
        enum InsertAttempt {
            Inserted(u16, usize, bool),
            NoSpace(usize),
        }
        if encoded.len() > MAX_ITEM_SIZE {
            return Err(HeapError::TooLarge);
        }
        let needed = encoded.len() + ItemId::SIZE + self.fillfactor_reserve();
        for _ in 0..INSERT_ATTEMPTS {
            let block = self.find_or_extend(needed)?;
            let outcome = self.modify_main(block, |page| match page.insert_item(encoded) {
                Ok(index) => {
                    let index = u16::try_from(index).map_err(|_| HeapError::TooLarge)?;
                    let flags = page.flags();
                    let was_visible = flags & PAGE_FLAG_ALL_VISIBLE != 0;
                    if was_visible {
                        page.set_flags(flags & !PAGE_FLAG_ALL_VISIBLE);
                    }
                    self.log_heap_insert_with_page_image(
                        block,
                        index,
                        header.xmin(),
                        encoded,
                        page,
                    )?;
                    Ok(InsertAttempt::Inserted(
                        index,
                        page.free_space(),
                        was_visible,
                    ))
                }
                Err(StorageError::NoSpace) => Ok(InsertAttempt::NoSpace(page.free_space())),
                Err(err) => Err(HeapError::Storage(err)),
            })?;
            match outcome {
                InsertAttempt::Inserted(index, free, was_visible) => {
                    lock(&self.fsm).set(block, to_u16(free));
                    self.last_insert_block.store(block, AtomicOrdering::Relaxed);
                    if was_visible {
                        lock(&self.vm).clear(block);
                    }
                    return Ok(Tid::new(block, index));
                }
                InsertAttempt::NoSpace(free) => {
                    lock(&self.fsm).set(block, to_u16(free));
                    if self.last_insert_block.load(AtomicOrdering::Relaxed) == block {
                        self.last_insert_block.store(u32::MAX, AtomicOrdering::Relaxed);
                    }
                }
            }
        }
        Err(HeapError::TooLarge)
    }

    fn insert_encoded_batch(&self, rows: &[(TransactionId, Vec<u8>)]) -> Result<Vec<Tid>, HeapError> {
        let mut tids = Vec::with_capacity(rows.len());
        let mut i = 0usize;
        while i < rows.len() {
            let first_len = rows[i].1.len();
            if first_len > MAX_ITEM_SIZE {
                return Err(HeapError::TooLarge);
            }
            let needed = first_len + ItemId::SIZE + self.fillfactor_reserve();

            let mut used_new_page = false;
            let mut block = self.find_existing_block(needed);
            let mut extend_guard = None;
            if block.is_none() {
                let guard = lock(&self.extend_latch);
                if let Some(existing) = self.find_existing_block(needed) {
                    block = Some(existing);
                } else {
                    block = Some(self.allocate_new_block()?);
                    used_new_page = true;
                    extend_guard = Some(guard);
                }
            }
            let mut block = block.unwrap();
            let mut placed_any = false;
            for _ in 0..INSERT_ATTEMPTS {
                let outcome = if used_new_page {
                    let mut page = self.empty_page();
                    let mut placed: Vec<(u16, usize)> = Vec::new();
                    while i + placed.len() < rows.len() {
                        let (_, encoded) = &rows[i + placed.len()];
                        match page.insert_item(encoded) {
                            Ok(index) => {
                                let index = u16::try_from(index).map_err(|_| HeapError::TooLarge)?;
                                placed.push((index, encoded.len()));
                            }
                            Err(StorageError::NoSpace) => break,
                            Err(err) => return Err(HeapError::Storage(err)),
                        }
                    }
                    if placed.is_empty() {
                        return Err(HeapError::TooLarge);
                    }
                    let start = i;
                    self.log_placed_records(block, &mut page, rows, start, &placed)?;
                    if self.checksums() {
                        page.update_checksum();
                    }
                    self.main.write(block, &page)?;
                    (placed, page.free_space(), false, true)
                } else {
                    self.modify_main(block, |page| {
                        let mut placed: Vec<(u16, usize)> = Vec::new();
                        let mut was_visible = false;
                        while i + placed.len() < rows.len() {
                            let (_, encoded) = &rows[i + placed.len()];
                            match page.insert_item(encoded) {
                                Ok(index) => {
                                    let index = u16::try_from(index).map_err(|_| HeapError::TooLarge)?;
                                    let flags = page.flags();
                                    if flags & PAGE_FLAG_ALL_VISIBLE != 0 {
                                        page.set_flags(flags & !PAGE_FLAG_ALL_VISIBLE);
                                        was_visible = true;
                                    }
                                    placed.push((index, encoded.len()));
                                }
                                Err(StorageError::NoSpace) => break,
                                Err(err) => return Err(HeapError::Storage(err)),
                            }
                        }
                        if placed.is_empty() {
                            return Ok((Vec::new(), page.free_space(), false, false));
                        }
                        let start = i;
                        self.log_placed_records(block, page, rows, start, &placed)?;
                        Ok((placed, page.free_space(), was_visible, true))
                    })?
                };

                let (placed, free, was_visible, did_place) = outcome;
                if did_place {
                    for (offset, _) in &placed {
                        tids.push(Tid::new(block, *offset));
                    }
                    i += placed.len();
                    self.nblocks.fetch_max(block + 1, AtomicOrdering::SeqCst);
                    drop(extend_guard.take());
                    lock(&self.fsm).set(block, to_u16(free));
                    self.last_insert_block.store(block, AtomicOrdering::Relaxed);
                    if was_visible {
                        lock(&self.vm).clear(block);
                    }
                    placed_any = true;
                    break;
                }
                drop(extend_guard.take());
                lock(&self.fsm).set(block, to_u16(free));
                if self.last_insert_block.load(AtomicOrdering::Relaxed) == block {
                    self.last_insert_block.store(u32::MAX, AtomicOrdering::Relaxed);
                }
                // Optimization: if the current block still has enough free space
                // for the requested amount, reuse it instead of performing a full
                // FSM search. The FSM entry was just updated above with the correct
                // free space, so find_or_extend would find this block anyway.
                if free >= needed {
                    // Keep the current block; the retry loop will try inserting
                    // on it again, and since the FSM entry is up-to-date, it will
                    // succeed without a full FSM search.
                    used_new_page = false;
                } else {
                    block = self.find_or_extend(needed)?;
                    used_new_page = false;
                }
            }
            if !placed_any {
                return Err(HeapError::TooLarge);
            }
        }
        Ok(tids)
    }

    fn log_placed_records(
        &self,
        block: u32,
        page: &mut Page,
        rows: &[(TransactionId, Vec<u8>)],
        start: usize,
        placed: &[(u16, usize)],
    ) -> Result<(), HeapError> {
        if placed.len() == 1 {
            let (index, _) = placed[0];
            let (xid, encoded) = &rows[start];
            self.log_heap_insert_with_page_image(block, index, *xid, encoded, page)?;
        } else {
            let xid = rows[start].0;
            let items = placed
                .iter()
                .enumerate()
                .map(|(k, (offset, _))| (*offset, rows[start + k].1.as_slice()));
            self.log_heap_payload_with_page_image(
                xid.as_u32(),
                HeapRecordKind::MultiInsert as u8,
                || HeapRecord::encode_multi_insert(block, xid.as_u32(), items),
                block,
                page,
                xid,
            )?;
        }
        Ok(())
    }

    fn find_existing_block(&self, needed: usize) -> Option<u32> {
        let fillfactor = self.fillfactor();
        let nblocks = self.nblocks();
        if fillfactor == 100 {
            let hint = self.last_insert_block.load(AtomicOrdering::Relaxed);
            if hint != u32::MAX && hint < nblocks {
                return Some(hint);
            }
        }

        let mut fsm = lock(&self.fsm);
        let attempts = fsm.len() + 1;
        for _ in 0..attempts {
            let Some(block) = fsm.find_page(needed) else {
                break;
            };
            if block >= nblocks {
                fsm.remove(block);
                continue;
            }
            if fillfactor == 100 {
                self.last_insert_block.store(block, AtomicOrdering::Relaxed);
                return Some(block);
            }
            drop(fsm);
            let page = self.read_main(block).ok()?;
            let free = page.free_space();
            if free >= needed {
                return Some(block);
            }
            fsm = lock(&self.fsm);
            fsm.set(block, to_u16(free));
        }
        None
    }

    fn allocate_new_block(&self) -> Result<u32, HeapError> {
        self.main.allocate_block()
    }

    /// Updates the tuple at `tid`: inserts a new version and marks the old one
    /// updated by `xmax` in command `cid`.
    ///
    /// When both versions fit on the old page the update is HOT: the old
    /// version is preserved at a history line pointer and the old line pointer
    /// becomes a redirect to the new version. Otherwise the old version is
    /// marked and the new one goes wherever the free space map points.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] for an invalid `tid`,
    /// [`HeapError::TooLarge`] when the new tuple cannot fit on a page and
    /// [`HeapError`] for storage, toast or WAL failures.
    pub fn update(
        &self,
        tid: Tid,
        xmax: TransactionId,
        cid: CommandId,
        values: &[Datum],
    ) -> Result<Tid, HeapError> {
        self.update_with_history(tid, xmax, cid, values)
            .map(|(new, _, _)| new)
    }

    /// Updates the tuple at `tid` like [`update`](Self::update) and also
    /// returns the physical location of the superseded version and whether
    /// the update was HOT.
    ///
    /// The second value identifies the line pointer holding the old tuple
    /// payload: the history item for a HOT update, or the old line pointer
    /// itself otherwise. The third value is `true` when the new version was
    /// placed on the same page and the old line pointer became a redirect, so
    /// index entries that still reference it remain valid.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`update`](Self::update).
    pub fn update_with_history(
        &self,
        tid: Tid,
        xmax: TransactionId,
        cid: CommandId,
        values: &[Datum],
    ) -> Result<(Tid, Tid, bool), HeapError> {
        let _dml = self
            .dml_vacuum_latch
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let new_header = HeapTupleHeader::new(xmax, cid);
        let encoded = self.encode_values(&new_header, values)?;
        if encoded.len() > MAX_ITEM_SIZE {
            return Err(HeapError::TooLarge);
        }
        let needed_new = encoded.len() + ItemId::SIZE;

        let hot = self.modify_main(tid.block, |page| {
            let (old_index, old_id) = resolve_item_id(page, usize::from(tid.offset))?;
            if old_id.is_unused() {
                return Err(HeapError::Corrupt(format!(
                    "update target {tid} is an unused line pointer"
                )));
            }
            if old_id.flags() != LP_NORMAL {
                return Ok(None);
            }
            let old_bytes = page.get_item(old_index)?.to_vec();
            let needed_history = old_bytes.len() + ItemId::SIZE;
            if page.free_space() < needed_new + needed_history + self.fillfactor_reserve() {
                return Ok(None);
            }
            let history_index = page.insert_item(&old_bytes)?;
            let new_index = page.insert_item(&encoded)?;
            with_item_mut(page, history_index, |bytes| {
                let mut header = decode_header(bytes)?;
                header.mark_updated(xmax, cid);
                overwrite_header(bytes, &header)?;
                overwrite_ctid(
                    bytes,
                    tid.block,
                    u16::try_from(new_index).map_err(|_| HeapError::TooLarge)?,
                )
            })?;
            // Repair the forward link of the previous newest version so the
            // whole chain stays walkable through t_ctid.
            for probe in 0..page.item_count() {
                if page.item_id(probe)?.flags() != LP_REDIRECT {
                    continue;
                }
                let Some(existing) = redirect_chain(page, probe)? else {
                    continue;
                };
                if existing.final_index != old_index {
                    continue;
                }
                for &saved in existing.history.iter().rev() {
                    let saved_id = page.item_id(saved)?;
                    if saved_id.is_unused() || saved_id.flags() == LP_REDIRECT {
                        continue;
                    }
                    with_item_mut(page, saved, |bytes| {
                        overwrite_ctid(
                            bytes,
                            tid.block,
                            u16::try_from(history_index).map_err(|_| HeapError::TooLarge)?,
                        )
                    })?;
                    break;
                }
            }
            set_redirect(page, old_index, new_index, Some(history_index))?;
            let flags = page.flags();
            let was_visible = flags & PAGE_FLAG_ALL_VISIBLE != 0;
            if was_visible {
                page.set_flags(flags & !PAGE_FLAG_ALL_VISIBLE);
            }
            let record = HeapRecord::update_hot(
                tid.block,
                u16::try_from(old_index).map_err(|_| HeapError::TooLarge)?,
                u16::try_from(new_index).map_err(|_| HeapError::TooLarge)?,
                u16::try_from(history_index).map_err(|_| HeapError::TooLarge)?,
                xmax.as_u32(),
                cid.as_u32(),
                encoded.clone(),
            );
            self.log_heap_record_with_page_image(&record, tid.block, page, xmax)?;
            Ok(Some((
                new_index,
                history_index,
                page.free_space(),
                was_visible,
            )))
        })?;

        let columns: Vec<usize> = (0..values.len()).collect();
        if let Some((index, history_index, free, was_visible)) = hot {
            lock(&self.fsm).set(tid.block, to_u16(free));
            if was_visible {
                lock(&self.vm).clear(tid.block);
            }
            let new = Tid::new(
                tid.block,
                u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
            );
            let old = Tid::new(
                tid.block,
                u16::try_from(history_index).map_err(|_| HeapError::TooLarge)?,
            );
            self.notify_index(|maintenance| maintenance.on_update(tid, new, &columns, true));
            return Ok((new, old, true));
        }

        let (was_visible, old_index) = self.modify_main(tid.block, |page| {
            let old_index = resolve_item(page, usize::from(tid.offset))?;
            with_item_mut(page, old_index, |bytes| {
                let mut header = decode_header(bytes)?;
                header.mark_updated(xmax, cid);
                overwrite_header(bytes, &header)
            })?;
            let flags = page.flags();
            let was_visible = flags & PAGE_FLAG_ALL_VISIBLE != 0;
            if was_visible {
                page.set_flags(flags & !PAGE_FLAG_ALL_VISIBLE);
            }
            let record = HeapRecord::mark_updated(
                tid.block,
                u16::try_from(old_index).map_err(|_| HeapError::TooLarge)?,
                xmax.as_u32(),
                xmax.as_u32(),
                cid.as_u32(),
            );
            self.log_heap_record_with_page_image(&record, tid.block, page, xmax)?;
            Ok((was_visible, old_index))
        })?;
        if was_visible {
            lock(&self.vm).clear(tid.block);
        }
        let new = self.insert_encoded(&new_header, &encoded)?;
        let old = Tid::new(
            tid.block,
            u16::try_from(old_index).map_err(|_| HeapError::TooLarge)?,
        );
        self.notify_index(|maintenance| maintenance.on_update(tid, new, &columns, false));
        Ok((new, old, false))
    }

    /// Returns the line-pointer identifiers an index entry for the tuple at
    /// `tid` may currently reference.
    ///
    /// Index entries normally point at the newest version's line pointer, but
    /// a HOT update turns that pointer into a redirect while the entry can be
    /// left in place. Later index maintenance may therefore need to remove an
    /// entry anchored at any redirect hop of the same chain. The result contains
    /// the supplied identifier, the resolved final version and every redirect
    /// item whose chain ends at that version, all on the same block.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] when the page or a redirect chain is
    /// malformed, and storage errors when the page cannot be read.
    pub fn index_anchor_tids(&self, tid: Tid) -> Result<Vec<Tid>, HeapError> {
        let page = self.read_main(tid.block)?;
        page.validate()?;
        let count = page.item_count();
        let target = resolve_item(&page, usize::from(tid.offset))?;
        let mut anchors = Vec::new();
        let push = |index: usize, anchors: &mut Vec<Tid>| {
            let anchor = Tid::new(tid.block, u16::try_from(index).unwrap_or(u16::MAX));
            if !anchors.contains(&anchor) {
                anchors.push(anchor);
            }
        };
        push(usize::from(tid.offset), &mut anchors);
        push(target, &mut anchors);
        for index in 0..count {
            if page.item_id(index)?.flags() != LP_REDIRECT {
                continue;
            }
            let Some(chain) = redirect_chain(&page, index)? else {
                continue;
            };
            if chain.final_index == target {
                push(index, &mut anchors);
            }
        }
        Ok(anchors)
    }

    /// Marks every version in the update lineage starting at `tid` as aborted.
    ///
    /// Used to undo an insert (and to discard the new version of an undone
    /// update). Following redirects and their preserved history lets a single
    /// call hide a row even after several HOT updates.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] for an invalid `tid` or storage/WAL failures.
    pub fn abort_version_family(
        &self,
        tid: Tid,
        abort_xid: TransactionId,
    ) -> Result<(), HeapError> {
        self.modify_main(tid.block, |page| {
            let index = usize::from(tid.offset);
            if index >= page.item_count() {
                return Ok(());
            }
            let id = page.item_id(index)?;
            let mut indexes = Vec::new();
            match id.flags() {
                LP_UNUSED | LP_DEAD => return Ok(()),
                LP_REDIRECT => {
                    let Some(chain) = redirect_chain(page, index)? else {
                        return Ok(());
                    };
                    indexes.extend(chain.history);
                    indexes.push(chain.final_index);
                }
                _ => indexes.push(index),
            }
            for index in indexes {
                let flags = page.item_id(index)?.flags();
                if flags == LP_UNUSED || flags == LP_REDIRECT || flags == LP_DEAD {
                    continue;
                }
                with_item_mut(page, index, |bytes| {
                    let mut header = decode_header(bytes)?;
                    header.set_xmin(abort_xid);
                    overwrite_header(bytes, &header)?;
                    Ok(())
                })?;
            }
            let flags = page.flags();
            if flags & PAGE_FLAG_ALL_VISIBLE != 0 {
                page.set_flags(flags & !PAGE_FLAG_ALL_VISIBLE);
            }
            self.force_log_page_image(tid.block, page, abort_xid)?;
            Ok(())
        })?;
        lock(&self.vm).clear(tid.block);
        Ok(())
    }

    /// Clears the update/delete marker on the version at `tid`.
    ///
    /// Used to restore the old version of an undone update or delete. When
    /// `tid` is a redirect, its newest preserved history version is restored.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] for an invalid `tid` or storage/WAL failures.
    pub fn restore_version(&self, tid: Tid, xid: TransactionId) -> Result<(), HeapError> {
        self.modify_main(tid.block, |page| {
            let index = usize::from(tid.offset);
            if index >= page.item_count() {
                return Ok(());
            }
            let target = if page.item_id(index)?.flags() == LP_REDIRECT {
                let Some(chain) = redirect_chain(page, index)? else {
                    return Ok(());
                };
                chain.final_index
            } else {
                index
            };
            let flags = page.item_id(target)?.flags();
            if flags == LP_UNUSED || flags == LP_REDIRECT || flags == LP_DEAD {
                return Ok(());
            }
            with_item_mut(page, target, |bytes| {
                let mut header = decode_header(bytes)?;
                header.clear_xmax();
                header.set_cmin(CommandId::FIRST);
                overwrite_header(bytes, &header)?;
                Ok(())
            })?;
            let flags = page.flags();
            if flags & PAGE_FLAG_ALL_VISIBLE != 0 {
                page.set_flags(flags & !PAGE_FLAG_ALL_VISIBLE);
            }
            self.force_log_page_image(tid.block, page, xid)?;
            Ok(())
        })?;
        lock(&self.vm).clear(tid.block);
        Ok(())
    }

    /// Marks the tuple at `tid` deleted by `xmax` in command `cid`.
    ///
    /// Returns `false` when the line pointer is unused or the tuple already
    /// carries an `xmax` (a repeated delete is a no-op).
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] for an invalid `tid` and [`HeapError`]
    /// for storage or WAL failures.
    pub fn delete(&self, tid: Tid, xmax: TransactionId, cid: CommandId) -> Result<bool, HeapError> {
        let _dml = self
            .dml_vacuum_latch
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let changed = self.modify_main(tid.block, |page| {
            let (index, id) = resolve_item_id(page, usize::from(tid.offset))?;
            if id.is_unused() {
                return Ok((false, false));
            }
            if id.flags() != LP_NORMAL && id.flags() != LP_DEAD {
                return Err(HeapError::Corrupt(format!(
                    "delete target {tid} has flags {} and no tuple payload",
                    id.flags()
                )));
            }
            let offset = usize::from(id.offset());
            let length = usize::from(id.length());
            let end = offset
                .checked_add(length)
                .ok_or_else(|| HeapError::Corrupt(format!("item {index} range overflows")))?;
            let bytes = page
                .as_bytes_mut()
                .get_mut(offset..end)
                .ok_or_else(|| HeapError::Corrupt(format!("item {index} is outside the page")))?;
            let mut header = decode_header(bytes)?;
            if header.has_xmax() {
                return Ok((false, false));
            }
            header.mark_deleted(xmax, cid);
            overwrite_header(bytes, &header)?;

            let flags = page.flags();
            let was_visible = flags & PAGE_FLAG_ALL_VISIBLE != 0;
            if was_visible {
                page.set_flags(flags & !PAGE_FLAG_ALL_VISIBLE);
            }
            let record = HeapRecord::mark_deleted(
                tid.block,
                u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
                xmax.as_u32(),
                xmax.as_u32(),
                cid.as_u32(),
            );
            self.log_heap_record_with_page_image(&record, tid.block, page, xmax)?;
            Ok((true, was_visible))
        })?;
        let (changed, was_visible) = changed;
        if was_visible {
            lock(&self.vm).clear(tid.block);
        }
        if changed {
            self.notify_index(|maintenance| maintenance.on_delete(tid));
        }
        Ok(changed)
    }

    /// Marks many tuples deleted by `xmax` in command `cid`.
    ///
    /// Deletes are grouped by page so each touched page is latched, modified,
    /// checksummed and written once. Each deleted tuple still emits its own WAL
    /// record. Returns the number of tuples whose `xmax` changed.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] for an invalid `tid` and [`HeapError`]
    /// for storage or WAL failures.
    pub fn delete_batch(
        &self,
        tids: &[Tid],
        xmax: TransactionId,
        cid: CommandId,
    ) -> Result<usize, HeapError> {
        if tids.is_empty() {
            return Ok(0);
        }
        let _dml = self
            .dml_vacuum_latch
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut ordered_tids = tids.to_vec();
        ordered_tids.sort_unstable();

        let mut deleted = 0usize;
        let mut pos = 0usize;
        while pos < ordered_tids.len() {
            let block = ordered_tids[pos].block;
            let mut end = pos + 1;
            while end < ordered_tids.len() && ordered_tids[end].block == block {
                end += 1;
            }
            let block_tids = &ordered_tids[pos..end];

            let (changed_flags, was_visible) = self.modify_main(block, |page| {
                let mut changed = vec![false; block_tids.len()];
                let mut changed_offsets = Vec::with_capacity(block_tids.len());
                let mut was_visible = false;
                for (slot, &tid) in block_tids.iter().enumerate() {
                    let (index, id) = resolve_item_id(page, usize::from(tid.offset))?;
                    if id.is_unused() {
                        continue;
                    }
                    if id.flags() != LP_NORMAL && id.flags() != LP_DEAD {
                        return Err(HeapError::Corrupt(format!(
                            "delete target {tid} has flags {} and no tuple payload",
                            id.flags()
                        )));
                    }
                    let offset = usize::from(id.offset());
                    let length = usize::from(id.length());
                    let item_end = offset.checked_add(length).ok_or_else(|| {
                        HeapError::Corrupt(format!("item {index} range overflows"))
                    })?;
                    let bytes = page.as_bytes_mut().get_mut(offset..item_end).ok_or_else(|| {
                        HeapError::Corrupt(format!("item {index} is outside the page"))
                    })?;
                    let mut header = decode_header(bytes)?;
                    if header.has_xmax() {
                        continue;
                    }
                    header.mark_deleted(xmax, cid);
                    overwrite_header(bytes, &header)?;

                    let flags = page.flags();
                    if flags & PAGE_FLAG_ALL_VISIBLE != 0 {
                        page.set_flags(flags & !PAGE_FLAG_ALL_VISIBLE);
                        was_visible = true;
                    }
                    let offset = u16::try_from(index).map_err(|_| HeapError::TooLarge)?;
                    changed_offsets.push(offset);
                    changed[slot] = true;
                }
                if !changed_offsets.is_empty() {
                    let record = if changed_offsets.len() == 1 {
                        HeapRecord::mark_deleted(
                            block,
                            changed_offsets[0],
                            xmax.as_u32(),
                            xmax.as_u32(),
                            cid.as_u32(),
                        )
                    } else {
                        HeapRecord::multi_delete(
                            block,
                            xmax.as_u32(),
                            xmax.as_u32(),
                            cid.as_u32(),
                            &changed_offsets,
                        )?
                    };
                    self.log_heap_record_with_page_image(&record, block, page, xmax)?;
                }
                Ok((changed, was_visible))
            })?;

            if was_visible {
                lock(&self.vm).clear(block);
            }
            if self.has_index.load(AtomicOrdering::Relaxed) {
                let mut maintenance = lock(&self.index);
                if let Some(entry) = maintenance.as_mut() {
                    for (slot, &tid) in block_tids.iter().enumerate() {
                        if changed_flags[slot] {
                            deleted += 1;
                            entry.on_delete(tid);
                        }
                    }
                } else {
                    for flag in &changed_flags {
                        if *flag {
                            deleted += 1;
                        }
                    }
                }
            } else {
                for flag in &changed_flags {
                    if *flag {
                        deleted += 1;
                    }
                }
            }
            pos = end;
        }
        Ok(deleted)
    }

    /// Sequentially scans the table with no projection or filter.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page or tuple is corrupt or the toast
    /// relation cannot be read.
    pub fn scan(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<Vec<ScanTuple>, HeapError> {
        self.scan_with(snapshot, clog, current_xid, &ScanOptions::default())
    }

    /// Sequentially scans the table, applying an optional filter and
    /// projection.
    ///
    /// Only tuples whose MVCC visibility is [`Visibility::Visible`] are
    /// returned. Redirect chains are followed: when the newest version is not
    /// visible to the snapshot, a preserved older version is returned instead.
    /// The filter runs on the full tuple; the projection runs afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] when a page or tuple is malformed or a
    /// projection index is out of range, and [`HeapError`] for toast or
    /// storage failures.
    pub fn scan_with(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        options: &ScanOptions<'_>,
    ) -> Result<Vec<ScanTuple>, HeapError> {
        Ok(self
            .scan_with_counters(snapshot, clog, current_xid, options)?
            .0)
    }

    /// Scans like [`scan_with`](Self::scan_with) and also reports pruning
    /// counters.
    ///
    /// A tuple that is dead to the snapshot is marked `LP_DEAD` when that is
    /// safe for every snapshot (its `xmin` aborted, or its committed `xmax` is
    /// older than the snapshot's `xmin`). Hint bits for the committed/aborted
    /// `xmin`/`xmax` are stored in the tuple flags at the same time.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page or tuple is malformed.
    pub fn scan_with_counters(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        options: &ScanOptions<'_>,
    ) -> Result<(Vec<ScanTuple>, ScanCounters), HeapError> {
        let mut counters = ScanCounters::default();
        let mut tuples = Vec::new();
        let blocks = self.nblocks();
        let start = if options.synchronize_seqscans && blocks > 0 {
            *lock(&self.sync_scan) % blocks
        } else {
            0
        };
        for step in 0..blocks {
            let block = (start + step) % blocks;
            if options.synchronize_seqscans {
                *lock(&self.sync_scan) = block;
            }
            tuples.extend(self.scan_block(
                block,
                snapshot,
                clog,
                current_xid,
                options,
                &mut counters,
            )?);
        }
        Ok((tuples, counters))
    }

    /// Returns the last block another synchronized scan started at.
    #[must_use]
    pub fn sync_scan_position(&self) -> u32 {
        *lock(&self.sync_scan)
    }

    /// Scans one block, updating pruning and prefetch counters.
    fn scan_block(
        &self,
        block: u32,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        options: &ScanOptions<'_>,
        counters: &mut ScanCounters,
    ) -> Result<Vec<ScanTuple>, HeapError> {
        let (page, prefetch_hits) = if options.prefetch_depth > 0 {
            self.main.read_prefetched(block, options.prefetch_depth)?
        } else {
            (self.read_main(block)?, 0)
        };
        counters.prefetch_hits += prefetch_hits;
        page.validate()?;
        let count = page.item_count();
        let project_at_decode = options.filter.is_none() && options.projection.is_some();
        let all_visible = page.flags() & PAGE_FLAG_ALL_VISIBLE != 0;
        if all_visible {
            let mut tuples = Vec::with_capacity(count);
            for index in 0..count {
                let id = page.item_id(index)?;
                if id.flags() != LP_NORMAL {
                    continue;
                }
                let start = usize::from(id.offset());
                let end = start + usize::from(id.length());
                let bytes = page.as_bytes().get(start..end).ok_or_else(|| {
                    HeapError::Corrupt(format!("item {index} is outside the page"))
                })?;
                let (header, attr_count) = decode_header_and_count(bytes)?;
                counters.tuples_scanned += 1;
                let mut projected = false;
                let values = if project_at_decode {
                    let projection = options.projection.unwrap_or(&[]);
                    if projection.len() < usize::from(attr_count) {
                        projected = true;
                        self.decode_tuple_values_projected_count(bytes, attr_count, projection)?
                    } else {
                        self.decode_tuple_values_count(bytes, attr_count)?
                    }
                } else {
                    self.decode_tuple_values_count(bytes, attr_count)?
                };
                let mut tuple = ScanTuple {
                    tid: Tid::new(block, u16::try_from(index).map_err(|_| HeapError::TooLarge)?),
                    header,
                    values,
                };
                if let Some(filter) = options.filter {
                    if !filter(&tuple) {
                        continue;
                    }
                    if let Some(projection) = options.projection {
                        tuple.values = project(&tuple.values, projection)?;
                    }
                } else if let Some(projection) = options.projection {
                    if !projected {
                        tuple.values = project(&tuple.values, projection)?;
                    }
                }
                tuples.push(tuple);
            }
            return Ok(tuples);
        }

        let mut item_ids = Vec::with_capacity(count);
        for index in 0..count {
            item_ids.push(page.item_id(index)?);
        }
        let meta = RedirectMeta::collect_from_ids(&item_ids)?;
        let hidden = if meta.is_some() {
            self.hidden_chain_versions(&page, block)?
        } else {
            BTreeSet::new()
        };
        let mut prune: Vec<(usize, Vec<u8>, u8)> = Vec::new();
        let mut tuples = Vec::with_capacity(count);
        let has_redirects = meta.is_some();
        for index in 0..count {
            let id = item_ids[index];
            if id.is_unused() {
                continue;
            }
            if has_redirects
                && (meta.as_ref().is_some_and(|m| m.history.contains(&index))
                    || hidden.contains(&index))
            {
                continue;
            }
            let mut projected = false;
            let candidate = match id.flags() {
                LP_DEAD => None,
                LP_REDIRECT => {
                    let Some(meta) = meta.as_ref() else {
                        continue;
                    };
                    if meta.targets.contains(&index) {
                        continue;
                    }
                    let chain = redirect_chain(&page, index)?
                        .ok_or_else(|| HeapError::Corrupt("redirect chain disappeared".into()))?;
                    let start = chain.history.first().copied().unwrap_or(chain.final_index);
                    let mut versions = self.version_chain(&page, block, start)?;
                    if !versions.contains(&chain.final_index) {
                        versions.push(chain.final_index);
                    }
                    let mut found = None;
                    for &version in versions.iter().rev() {
                        if let Some(tuple) = self.visible_tuple_at(
                            &page,
                            block,
                            version,
                            snapshot,
                            clog,
                            current_xid,
                        )? {
                            if version != chain.final_index {
                                found = Some(tuple);
                            }
                            break;
                        }
                    }
                    found
                }
                _ => {
                    let start = usize::from(id.offset());
                    let end = start + usize::from(id.length());
                    let bytes = page.as_bytes().get(start..end).ok_or_else(|| {
                        HeapError::Corrupt(format!("item {index} is outside the page"))
                    })?;
                    let (header, attr_count) = decode_header_and_count(bytes)?;
                    counters.tuples_scanned += 1;
                    if header.visibility(snapshot, clog, current_xid) == Visibility::Visible {
                        let values = if project_at_decode {
                            let projection = options.projection.unwrap_or(&[]);
                            if projection.len() < usize::from(attr_count) {
                                projected = true;
                                self.decode_tuple_values_projected_count(bytes, attr_count, projection)?
                            } else {
                                self.decode_tuple_values_count(bytes, attr_count)?
                            }
                        } else {
                            self.decode_tuple_values_count(bytes, attr_count)?
                        };
                        Some(ScanTuple {
                            tid: Tid::new(
                                block,
                                u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
                            ),
                            header,
                            values,
                        })
                    } else {
                        if safe_to_prune(&header, snapshot, clog) {
                            let hints = hint_bits_for(&header, clog);
                            prune.push((index, bytes.to_vec(), hints));
                        }
                        None
                    }
                }
            };
            let Some(mut tuple) = candidate else {
                continue;
            };
            if let Some(filter) = options.filter {
                if !filter(&tuple) {
                    continue;
                }
                if let Some(projection) = options.projection {
                    tuple.values = project(&tuple.values, projection)?;
                }
            } else if let Some(projection) = options.projection {
                if !projected {
                    tuple.values = project(&tuple.values, projection)?;
                }
            }
            tuples.push(tuple);
        }
        if !prune.is_empty() {
            let (marked, hinted) = self.mark_dead_candidates(block, &prune)?;
            counters.dead_marked += marked;
            counters.hint_bits_set += hinted;
        }
        Ok(tuples)
    }

    fn scan_range(
        &self,
        start: u32,
        end: u32,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        options: &ScanOptions<'_>,
    ) -> Result<Vec<ScanTuple>, HeapError> {
        let mut counters = ScanCounters::default();
        let mut tuples = Vec::new();
        for block in start..end {
            tuples.extend(self.scan_block(
                block,
                snapshot,
                clog,
                current_xid,
                options,
                &mut counters,
            )?);
        }
        Ok(tuples)
    }

    /// Scans the table with `workers` threads, each taking a contiguous block
    /// range.
    ///
    /// The table must already be shared as an [`Arc`]. Results are merged in
    /// range order; `ordered` additionally sorts them by [`Tid`]. Synchronized
    /// scan starts do not apply to parallel scans because the ranges already
    /// cover the whole relation.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a worker fails.
    pub fn scan_parallel(
        self: &Arc<Self>,
        workers: usize,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        options: &ScanOptions<'_>,
        ordered: bool,
    ) -> Result<Vec<ScanTuple>, HeapError> {
        let blocks = self.nblocks();
        if blocks == 0 {
            return Ok(Vec::new());
        }
        let workers = workers.max(1).min(blocks as usize);
        let chunk = (blocks as usize).div_ceil(workers);
        let mut ranges = Vec::new();
        for worker in 0..workers {
            let start = worker * chunk;
            if start >= blocks as usize {
                break;
            }
            let end = ((worker + 1) * chunk).min(blocks as usize);
            ranges.push((start as u32, end as u32));
        }
        let results = std::thread::scope(|scope| {
            let table: &Self = self;
            let mut handles = Vec::new();
            for (start, end) in ranges {
                handles.push(scope.spawn(move || {
                    table.scan_range(start, end, snapshot, clog, current_xid, options)
                }));
            }
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(HeapError::Corrupt("parallel scan worker panicked".into()))
                    })
                })
                .collect::<Vec<Result<Vec<ScanTuple>, HeapError>>>()
        });
        let mut tuples = Vec::new();
        for result in results {
            tuples.extend(result?);
        }
        if ordered {
            tuples.sort_by_key(|tuple| (tuple.tid.block(), tuple.tid.offset()));
        }
        Ok(tuples)
    }

    /// Computes simple scalar aggregates over a sequential scan without
    /// materializing a [`ScanTuple`] and a full `Vec<Datum>` per row.
    ///
    /// Each entry in `aggregates` produces one result datum, in order:
    ///
    /// * [`HeapAggregate::CountStar`] yields an `int8` count of every visible
    ///   tuple and decodes no columns at all.
    /// * [`HeapAggregate::CountColumn`] yields an `int8` count of visible
    ///   tuples where that physical attribute is not SQL `NULL`.
    /// * [`HeapAggregate::Sum`] accumulates an `int2`/`int4` column as `int8`,
    ///   an `int8`/`numeric` column as `numeric`, and `float4`/`float8`
    ///   columns in `float8` (with a `float4` final result for a `float4`
    ///   column), matching the SQL aggregate result types.
    ///
    /// Visibility, redirect/HOT chains, pruning, TOAST and compression are
    /// handled by the same helpers as [`HeapTable::scan_with`]; only the
    /// decoded columns differ. The attribute indexes are physical tuple
    /// positions (zero based), so callers that hide dropped columns must map
    /// their logical columns first.
    ///
    /// # Errors
    ///
    /// Returns [`AggregateScanError::UnsupportedColumn`] when a summed value
    /// is not in the numeric family, [`AggregateScanError::SumOverflow`] when
    /// an integer sum leaves the `int8` range, and
    /// [`AggregateScanError::Heap`] for page, visibility, toast or decode
    /// failures.
    pub fn scan_aggregate(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        aggregates: &[HeapAggregate],
    ) -> Result<Vec<Datum>, AggregateScanError> {
        // Unique physical columns the aggregates need, in sorted order so the
        // projection decoder walks the tuple deterministically.
        let mut projection: Vec<usize> = aggregates
            .iter()
            .filter_map(|aggregate| aggregate.column())
            .collect();
        projection.sort_unstable();
        projection.dedup();
        let positions: Vec<Option<usize>> = aggregates
            .iter()
            .map(|aggregate| {
                aggregate
                    .column()
                    .and_then(|column| projection.binary_search(&column).ok())
            })
            .collect();

        let mut counts = vec![0i64; aggregates.len()];
        let mut sums: Vec<DirectSum> = (0..aggregates.len()).map(|_| DirectSum::Empty).collect();
        // Reused across every tuple so the hot path allocates no per-row
        // result vector.
        let mut slots = vec![None; projection.len()];

        for block in 0..self.nblocks() {
            self.aggregate_block(
                block,
                snapshot,
                clog,
                current_xid,
                aggregates,
                &projection,
                &positions,
                &mut counts,
                &mut sums,
                &mut slots,
            )?;
        }

        let mut results = Vec::with_capacity(aggregates.len());
        for (index, aggregate) in aggregates.iter().enumerate() {
            match aggregate {
                HeapAggregate::CountStar | HeapAggregate::CountColumn(_) => {
                    results.push(Datum::Int8(counts[index]));
                }
                HeapAggregate::Sum(_) => {
                    results.push(sums[index].finish());
                }
            }
        }
        Ok(results)
    }

    /// Scans one block for [`HeapTable::scan_aggregate`], folding visible
    /// tuples directly into the aggregate accumulators.
    #[allow(clippy::too_many_arguments)]
    fn aggregate_block(
        &self,
        block: u32,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        aggregates: &[HeapAggregate],
        projection: &[usize],
        positions: &[Option<usize>],
        counts: &mut [i64],
        sums: &mut [DirectSum],
        slots: &mut [Option<Datum>],
    ) -> Result<(), AggregateScanError> {
        let page = self.read_main(block)?;
        page.validate()?;
        let count = page.item_count();
        let mut item_ids = Vec::with_capacity(count);
        for index in 0..count {
            item_ids.push(page.item_id(index)?);
        }
        let meta = RedirectMeta::collect_from_ids(&item_ids)?;
        let hidden = if meta.is_some() {
            self.hidden_chain_versions(&page, block)?
        } else {
            BTreeSet::new()
        };
        let mut prune: Vec<(usize, Vec<u8>, u8)> = Vec::new();
        let has_redirects = meta.is_some();

        for index in 0..count {
            let id = item_ids[index];
            if id.is_unused() {
                continue;
            }
            if has_redirects
                && (meta.as_ref().is_some_and(|m| m.history.contains(&index))
                    || hidden.contains(&index))
            {
                continue;
            }

            // Resolve the visible tuple. Normal items expose their raw bytes
            // for projection-only decoding; redirect/HOT chains reuse the
            // existing chain walker and return a fully decoded older version,
            // which is rare and stays correct.
            let resolved: Option<ResolvedAggregateTuple> = match id.flags() {
                LP_DEAD => None,
                LP_REDIRECT => {
                    let Some(meta) = meta.as_ref() else {
                        continue;
                    };
                    if meta.targets.contains(&index) {
                        continue;
                    }
                    let chain = redirect_chain(&page, index)?
                        .ok_or_else(|| HeapError::Corrupt("redirect chain disappeared".into()))?;
                    let start = chain.history.first().copied().unwrap_or(chain.final_index);
                    let mut versions = self.version_chain(&page, block, start)?;
                    if !versions.contains(&chain.final_index) {
                        versions.push(chain.final_index);
                    }
                    let mut found = None;
                    for &version in versions.iter().rev() {
                        if let Some(tuple) = self.visible_tuple_at(
                            &page,
                            block,
                            version,
                            snapshot,
                            clog,
                            current_xid,
                        )? {
                            if version != chain.final_index {
                                found = Some(ResolvedAggregateTuple::Decoded(tuple));
                            }
                            break;
                        }
                    }
                    found
                }
                _ => {
                    let start = usize::from(id.offset());
                    let end = start + usize::from(id.length());
                    let bytes = page.as_bytes().get(start..end).ok_or_else(|| {
                        HeapError::Corrupt(format!("item {index} is outside the page"))
                    })?;
                    let (header, attr_count) = decode_header_and_count(bytes)?;
                    if header.visibility(snapshot, clog, current_xid) == Visibility::Visible {
                        self.decode_attributes_into(bytes, attr_count, projection, slots)?;
                        Some(ResolvedAggregateTuple::Projected)
                    } else {
                        if safe_to_prune(&header, snapshot, clog) {
                            let hints = hint_bits_for(&header, clog);
                            prune.push((index, bytes.to_vec(), hints));
                        }
                        None
                    }
                }
            };

            match resolved {
                None => continue,
                Some(ResolvedAggregateTuple::Projected) => {
                    fold_aggregate_row(aggregates, positions, slots, counts, sums)?;
                }
                Some(ResolvedAggregateTuple::Decoded(tuple)) => {
                    for (slot, &column) in slots.iter_mut().zip(projection.iter()) {
                        let value = tuple.values.get(column).cloned().ok_or_else(|| {
                            HeapError::Corrupt(format!(
                                "redirected tuple references column {column} but has {} columns",
                                tuple.values.len()
                            ))
                        })?;
                        *slot = Some(value);
                    }
                    fold_aggregate_row(aggregates, positions, slots, counts, sums)?;
                }
            }
        }

        if !prune.is_empty() {
            self.mark_dead_candidates(block, &prune)?;
        }
        Ok(())
    }

    /// Decodes only `projection` attributes into reusable `slots`, applying
    /// the TOAST fallback used by the full scan path.
    fn decode_attributes_into(
        &self,
        bytes: &[u8],
        attr_count: u16,
        projection: &[usize],
        slots: &mut [Option<Datum>],
    ) -> Result<(), HeapError> {
        match decode_values_into_count(bytes, attr_count, projection, slots) {
            Ok(()) => Ok(()),
            Err(HeapError::Corrupt(message))
                if message.contains("external value but no toast relation was given") =>
            {
                let toast = lock(&self.toast);
                decode_values_into_with_count(bytes, attr_count, projection, &*toast, slots)
            }
            Err(error) => Err(error),
        }
    }

    /// Looks up one tuple by [`Tid`] the way an index scan does: redirects are
    /// followed and the newest version visible to the snapshot is returned.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the page or tuple is corrupt.
    pub fn fetch_visible(
        &self,
        tid: Tid,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<Option<ScanTuple>, HeapError> {
        let page = self.read_main(tid.block)?;
        page.validate()?;
        let index = usize::from(tid.offset);
        if index >= page.item_count() {
            return Ok(None);
        }
        let mut versions = match redirect_chain(&page, index)? {
            Some(chain) => {
                let start = chain.history.first().copied().unwrap_or(chain.final_index);
                let mut versions = self.version_chain(&page, tid.block, start)?;
                if !versions.contains(&chain.final_index) {
                    versions.push(chain.final_index);
                }
                versions
            }
            None => self.version_chain(&page, tid.block, index)?,
        };
        if versions.is_empty() {
            versions.push(index);
        }
        for candidate in versions.into_iter().rev() {
            if let Some(tuple) =
                self.visible_tuple_at(&page, tid.block, candidate, snapshot, clog, current_xid)?
            {
                return Ok(Some(tuple));
            }
        }
        Ok(None)
    }

    /// Looks up a tuple by [`Tid`] for an index-only scan.
    ///
    /// When the page is marked all-visible in the visibility map the tuple is
    /// returned without an MVCC check; otherwise this falls back to
    /// [`fetch_visible`](Self::fetch_visible).
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the page or tuple is corrupt.
    pub fn index_only_fetch(
        &self,
        tid: Tid,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<Option<ScanTuple>, HeapError> {
        if !self.is_all_visible(tid.block) || !self.page_is_all_visible(tid.block)? {
            return self.fetch_visible(tid, snapshot, clog, current_xid);
        }
        let page = self.read_main(tid.block)?;
        page.validate()?;
        let index = usize::from(tid.offset);
        if index >= page.item_count() {
            return Ok(None);
        }
        let index = match redirect_chain(&page, index)? {
            Some(chain) => chain.final_index,
            None => index,
        };
        self.decode_tuple_at(&page, tid.block, index)
    }

    /// Walks every redirect and `t_ctid` chain and reports invariant
    /// violations.
    ///
    /// The report records chains, versions and roots, plus problems: redirect
    /// cycles, redirects to dead line pointers, forward pointers to dead or
    /// out-of-range line pointers, `t_ctid` cycles, chains with more than one
    /// root and versions that belong to no rooted chain.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page cannot be read or decoded.
    pub fn validate_chains(&self) -> Result<ChainReport, HeapError> {
        let mut report = ChainReport::default();
        let mut nodes: BTreeSet<(u32, u16)> = BTreeSet::new();
        let mut edges: BTreeMap<(u32, u16), (u32, u16)> = BTreeMap::new();
        let mut incoming: BTreeSet<(u32, u16)> = BTreeSet::new();

        for block in 0..self.nblocks() {
            let page = self.read_main(block)?;
            page.validate()?;
            let count = page.item_count();
            let mut redirect_targets = BTreeSet::new();
            for index in 0..count {
                let id = page.item_id(index)?;
                if id.flags() != LP_REDIRECT {
                    continue;
                }
                let raw = usize::from(id.offset());
                if raw >= PAGE_HEADER_SIZE {
                    let target = (raw - PAGE_HEADER_SIZE) / ItemId::SIZE;
                    redirect_targets.insert(target);
                }
            }
            for index in 0..count {
                let id = page.item_id(index)?;
                let offset = u16::try_from(index).map_err(|_| HeapError::TooLarge)?;
                match id.flags() {
                    LP_UNUSED => {}
                    LP_REDIRECT => match redirect_chain(&page, index) {
                        Ok(Some(chain)) => {
                            if !redirect_targets.contains(&index) {
                                report.redirect_chains += 1;
                                report.roots += 1;
                            }
                            let target = page.item_id(chain.final_index)?;
                            if target.is_unused() || target.flags() == LP_DEAD {
                                report.problems.push(ChainProblem::RedirectTargetDead {
                                    block,
                                    offset,
                                    target: u16::try_from(chain.final_index).unwrap_or(u16::MAX),
                                });
                            }
                            for saved in chain.history {
                                let saved_id = page.item_id(saved)?;
                                if saved_id.is_unused() || saved_id.flags() == LP_DEAD {
                                    report.problems.push(ChainProblem::ForwardPointerDead {
                                        block,
                                        offset,
                                        target_block: block,
                                        target_offset: u16::try_from(saved).unwrap_or(u16::MAX),
                                    });
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(_) => report
                            .problems
                            .push(ChainProblem::RedirectCycle { block, offset }),
                    },
                    _ => {
                        let node = (block, offset);
                        nodes.insert(node);
                        report.versions += 1;
                        let bytes = page.get_item(index)?;
                        let Some((target_block, target_offset)) = tuple_ctid(bytes)? else {
                            continue;
                        };
                        let in_range = if target_block >= self.nblocks() {
                            false
                        } else if target_block == block {
                            usize::from(target_offset) < count
                        } else {
                            let target_page = self.read_main(target_block)?;
                            usize::from(target_offset) < target_page.item_count()
                        };
                        if !in_range {
                            report
                                .problems
                                .push(ChainProblem::ForwardPointerOutOfRange {
                                    block,
                                    offset,
                                    target_block,
                                    target_offset,
                                });
                            continue;
                        }
                        let target_id = if target_block == block {
                            page.item_id(usize::from(target_offset))?
                        } else {
                            self.read_main(target_block)?
                                .item_id(usize::from(target_offset))?
                        };
                        if target_id.is_unused() || target_id.flags() == LP_DEAD {
                            report.problems.push(ChainProblem::ForwardPointerDead {
                                block,
                                offset,
                                target_block,
                                target_offset,
                            });
                            continue;
                        }
                        edges.insert(node, (target_block, target_offset));
                        incoming.insert((target_block, target_offset));
                    }
                }
            }
        }

        let mut visited: BTreeSet<(u32, u16)> = BTreeSet::new();
        for &node in &nodes {
            if incoming.contains(&node) {
                continue;
            }
            report.tuple_chains += 1;
            report.roots += 1;
            let mut current = node;
            let mut path = BTreeSet::new();
            loop {
                if !path.insert(current) {
                    report.problems.push(ChainProblem::CtidCycle {
                        block: current.0,
                        offset: current.1,
                    });
                    break;
                }
                if !visited.insert(current) {
                    report.problems.push(ChainProblem::MultipleRoots {
                        block: current.0,
                        offset: current.1,
                    });
                    break;
                }
                match edges.get(&current) {
                    Some(&next) => current = next,
                    None => break,
                }
            }
        }
        for &node in &nodes {
            if visited.contains(&node) {
                continue;
            }
            let mut current = node;
            let mut path = BTreeSet::new();
            loop {
                if !path.insert(current) {
                    report.problems.push(ChainProblem::CtidCycle {
                        block: current.0,
                        offset: current.1,
                    });
                    break;
                }
                if !visited.insert(current) {
                    break;
                }
                match edges.get(&current) {
                    Some(&next) => current = next,
                    None => {
                        report.problems.push(ChainProblem::DanglingChain {
                            block: current.0,
                            offset: current.1,
                        });
                        break;
                    }
                }
            }
        }
        Ok(report)
    }

    /// Vacuum pass: freezes old tuples, removes dead ones, prunes redirect
    /// chains, compacts pages, updates the visibility map and returns space to
    /// the free space map.
    ///
    /// A tuple is dead when its inserting transaction aborted, or when its
    /// `xmax` committed and is older than `horizon.oldest_xmin()`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page is corrupt or a write fails.
    pub fn vacuum(
        &self,
        horizon: &FreezeHorizon,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<VacuumStats, HeapError> {
        let _vacuum = self
            .dml_vacuum_latch
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A vacuum may free space in earlier blocks; clear the append hint so
        // the next insert consults the FSM and can reuse reclaimed space.
        self.last_insert_block.store(u32::MAX, AtomicOrdering::Relaxed);
        let mut stats = VacuumStats::new();
        let mut live_toast = BTreeSet::new();
        for block in 0..self.nblocks() {
            stats.pages_scanned += 1;
            let (free, redirects_left, all_visible) = self.modify_main(block, |page| {
                page.validate()?;
                let count = page.item_count();
                let mut removed = 0u64;
                for index in 0..count {
                    let id = page.item_id(index)?;
                    if id.flags() == LP_UNUSED || id.flags() == LP_REDIRECT {
                        continue;
                    }
                    stats.tuples_scanned += 1;
                    let (mut header, toast_ids) = {
                        let item_bytes = page.get_item(index)?;
                        (decode_header(item_bytes)?, external_ids(item_bytes)?)
                    };
                    let xmin_status = if header.is_frozen() {
                        TransactionStatus::Committed
                    } else {
                        clog.get_status(header.xmin())
                    };
                    let dead = if xmin_status == TransactionStatus::Aborted {
                        true
                    } else if header.has_xmax() {
                        clog.get_status(header.xmax()) == TransactionStatus::Committed
                            && header.xmax().is_older_than(horizon.oldest_xmin())
                    } else {
                        false
                    };
                    if dead {
                        let marker = ItemId::encode(id.offset(), id.length(), LP_DEAD)?;
                        set_item_id(page, index, marker)?;
                        removed += 1;
                    } else {
                        live_toast.extend(toast_ids);
                        if !header.is_frozen() && horizon.can_freeze(header.xmin()) {
                            header.mark_frozen();
                            with_item_mut(page, index, |bytes| overwrite_header(bytes, &header))?;
                            stats.record_frozen();
                        }
                    }
                }

                // Collapse each redirect chain onto its newest surviving
                // version in one pass, relinking t_ctid pointers and dropping
                // dead history versions.
                for index in 0..count {
                    let id = page.item_id(index)?;
                    if id.flags() != LP_REDIRECT {
                        continue;
                    }
                    let Some(chain) = redirect_chain(page, index)? else {
                        continue;
                    };
                    let mut versions = chain.history.clone();
                    versions.push(chain.final_index);
                    let survivors: Vec<usize> = versions
                        .into_iter()
                        .filter(|&version| {
                            page.item_id(version)
                                .map(|id| id.flags() == LP_NORMAL)
                                .unwrap_or(false)
                        })
                        .collect();
                    if survivors.is_empty() {
                        continue;
                    }
                    for pair in survivors.windows(2) {
                        with_item_mut(page, pair[0], |bytes| {
                            overwrite_ctid(
                                bytes,
                                block,
                                u16::try_from(pair[1]).map_err(|_| HeapError::TooLarge)?,
                            )
                        })?;
                    }
                    let newest = *survivors.last().unwrap_or(&chain.final_index);
                    with_item_mut(page, newest, |bytes| {
                        overwrite_ctid(bytes, INVALID_CTID_BLOCK, 0)
                    })?;
                    let oldest = survivors[0];
                    let history = if oldest == newest { None } else { Some(oldest) };
                    set_redirect(page, index, newest, history)?;
                }

                let pruned = prune_page_preserving_indexes(page, |_| Ok(false))?;
                stats.tuples_removed += removed + pruned.tuples_pruned;
                stats.dead_item_ids_pruned += pruned.dead_items_removed + pruned.redirects_removed;
                let redirects_left = (0..page.item_count()).any(|index| {
                    page.item_id(index)
                        .map(|id| id.flags() == LP_REDIRECT)
                        .unwrap_or(false)
                });
                let free = page.free_space();
                let all_visible =
                    removed == 0 && pruned.dead_items_removed == 0 && pruned.redirects_removed == 0;
                let flags = page.flags();
                if all_visible && !redirects_left {
                    page.set_flags(flags | PAGE_FLAG_ALL_VISIBLE);
                } else {
                    page.set_flags(flags & !PAGE_FLAG_ALL_VISIBLE);
                }
                self.force_log_page_image(block, page, current_xid)?;
                Ok((free, redirects_left, all_visible))
            })?;
            lock(&self.fsm).set(block, to_u16(free));
            let mut vm = lock(&self.vm);
            if all_visible && !redirects_left {
                vm.set_visible(block);
            } else {
                vm.clear(block);
            }
        }
        stats.horizon_advanced = false;
        lock(&self.toast).vacuum(&live_toast)?;
        lock(&self.vm).flush()?;
        Ok(stats)
    }

    /// Freezes tuples below the plan's cutoff xid.
    ///
    /// Only relations listed in the plan are scanned. A tuple is frozen when
    /// its `xmin` is older than `plan.cutoff_xid` and the commit log says that
    /// transaction committed; aborted and in-progress tuples are skipped. The
    /// callback receives the new `relfrozenxid`-style value once, after the
    /// pass.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page cannot be read or written, or when
    /// the callback fails.
    pub fn freeze(
        &self,
        plan: &FreezePlan,
        relation: u32,
        clog: &Clog,
        callback: &mut dyn FnMut(TransactionId) -> Result<(), HeapError>,
    ) -> Result<FreezeStats, HeapError> {
        let mut stats = FreezeStats {
            pages_scanned: 0,
            tuples_scanned: 0,
            tuples_frozen: 0,
            tuples_skipped: 0,
            new_relfrozenxid: plan.cutoff_xid,
        };
        if !plan.needs_freeze(relation) {
            callback(plan.cutoff_xid)?;
            return Ok(stats);
        }
        let mut oldest_remaining: Option<TransactionId> = None;
        for block in 0..self.nblocks() {
            stats.pages_scanned += 1;
            self.modify_main(block, |page| {
                page.validate()?;
                for index in 0..page.item_count() {
                    let id = page.item_id(index)?;
                    if id.is_unused() || id.flags() == LP_REDIRECT {
                        continue;
                    }
                    stats.tuples_scanned += 1;
                    let mut header = decode_header(page.get_item(index)?)?;
                    if header.is_frozen() {
                        continue;
                    }
                    let xmin = header.xmin();
                    if xmin.is_older_than(plan.cutoff_xid)
                        && clog.get_status(xmin) == TransactionStatus::Committed
                    {
                        header.mark_frozen();
                        with_item_mut(page, index, |bytes| overwrite_header(bytes, &header))?;
                        stats.tuples_frozen += 1;
                    } else {
                        stats.tuples_skipped += 1;
                        if oldest_remaining.is_none_or(|oldest| xmin.is_older_than(oldest)) {
                            oldest_remaining = Some(xmin);
                        }
                    }
                }
                Ok(())
            })?;
        }
        let new_relfrozenxid = match oldest_remaining {
            Some(oldest) if oldest.is_older_than(plan.cutoff_xid) => oldest,
            _ => plan.cutoff_xid,
        };
        callback(new_relfrozenxid)?;
        stats.new_relfrozenxid = new_relfrozenxid;
        Ok(stats)
    }

    /// Collects statistics over the visible rows: row count, null fraction,
    /// min/max and a small most-common-value list per column.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the scan fails.
    pub fn analyze(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<TableStats, HeapError> {
        let tuples = self.scan(snapshot, clog, current_xid)?;
        let row_count = u64::try_from(tuples.len()).unwrap_or(u64::MAX);
        let column_count = tuples
            .iter()
            .map(|tuple| tuple.values.len())
            .max()
            .unwrap_or(0);
        let mut columns: Vec<ColumnAccumulator> = (0..column_count)
            .map(|_| ColumnAccumulator::default())
            .collect();
        for tuple in &tuples {
            for (index, column) in columns.iter_mut().enumerate() {
                match tuple.values.get(index) {
                    Some(value) if !value.is_null() => column.observe(value),
                    _ => column.null_count += 1,
                }
            }
        }
        Ok(TableStats {
            row_count,
            columns: columns
                .into_iter()
                .map(|column| column.finish(row_count))
                .collect(),
        })
    }

    /// Applies a full-page image during recovery, writing it through the
    /// compression-aware page store.
    pub(crate) fn apply_page_image(&self, block: u32, bytes: &[u8]) -> Result<(), HeapError> {
        self.ensure_block(block)?;
        let page = Page::from_bytes(bytes)?;
        self.main.write(block, &page)?;
        lock(&self.fsm).set(block, to_u16(page.free_space()));
        let mut vm = lock(&self.vm);
        if page.flags() & PAGE_FLAG_ALL_VISIBLE != 0 {
            vm.set_visible(block);
        } else {
            vm.clear(block);
        }
        Ok(())
    }

    /// Applies one heap WAL record during recovery.
    pub(crate) fn apply_redo(&self, record: &HeapRecord, lsn: Lsn) -> Result<(), HeapError> {
        self.ensure_block(record.block)?;
        if record.new_block != record.block {
            self.ensure_block(record.new_block)?;
        }
        let free = self.modify_main(record.block, |page| {
            if page.lsn() != 0 && page.lsn() >= lsn.as_u64() {
                return Ok(page.free_space());
            }
            apply_record_to_page(page, record)?;
            page.set_lsn(lsn.as_u64());
            Ok(page.free_space())
        })?;
        lock(&self.fsm).set(record.block, to_u16(free));
        Ok(())
    }

    fn ensure_block(&self, block: u32) -> Result<(), HeapError> {
        let _extend = lock(&self.extend_latch);
        while self.nblocks() <= block {
            let page = self.empty_page();
            let appended = self.main.append(&page)?;
            self.nblocks.fetch_max(appended + 1, AtomicOrdering::SeqCst);
        }
        Ok(())
    }

    fn read_main(&self, block: u32) -> Result<Page, HeapError> {
        let page = self.main.read(block)?;
        if self.checksums() && !page.verify_checksum() {
            return Err(HeapError::Corrupt(format!(
                "heap page {block} failed its checksum"
            )));
        }
        Ok(page)
    }

    fn modify_main<R>(
        &self,
        block: u32,
        f: impl FnOnce(&mut Page) -> Result<R, HeapError>,
    ) -> Result<R, HeapError> {
        self.main.modify(block, |page| {
            let value = f(page)?;
            if self.checksums() {
                page.update_checksum();
            }
            Ok(value)
        })
    }

    fn empty_page(&self) -> Page {
        let mut page = init_page();
        if self.checksums() {
            page.update_checksum();
        }
        page
    }

    fn find_or_extend(&self, needed: usize) -> Result<u32, HeapError> {
        let fillfactor = self.fillfactor();
        let nblocks = self.nblocks();
        if fillfactor == 100 {
            let hint = self.last_insert_block.load(AtomicOrdering::Relaxed);
            if hint != u32::MAX && hint < nblocks {
                return Ok(hint);
            }
        }

        let mut fsm = lock(&self.fsm);
        let attempts = fsm.len() + 1;
        for _ in 0..attempts {
            let Some(block) = fsm.find_page(needed) else {
                break;
            };
            if block >= nblocks {
                fsm.remove(block);
                continue;
            }
            if fillfactor == 100 {
                // Trust the FSM entry; insert_encoded retries on NoSpace and
                // refreshes the entry with the real free space.
                self.last_insert_block.store(block, AtomicOrdering::Relaxed);
                return Ok(block);
            }
            drop(fsm);
            let page = self.read_main(block)?;
            let free = page.free_space();
            if free >= needed {
                return Ok(block);
            }
            fsm = lock(&self.fsm);
            fsm.set(block, to_u16(free));
        }
        drop(fsm);

        let _extend = lock(&self.extend_latch);
        if let Some(block) = self.find_existing_block(needed) {
            return Ok(block);
        }
        let page = self.empty_page();
        let block = self.main.append(&page)?;
        self.nblocks.fetch_max(block + 1, AtomicOrdering::SeqCst);
        lock(&self.fsm).set(block, to_u16(page.free_space()));
        if fillfactor == 100 {
            self.last_insert_block.store(block, AtomicOrdering::Relaxed);
        }
        Ok(block)
    }

    fn notify_index(&self, callback: impl FnOnce(&mut dyn IndexMaintenance)) {
        if !self.has_index.load(AtomicOrdering::Relaxed) {
            return;
        }
        let mut maintenance = lock(&self.index);
        if let Some(entry) = maintenance.as_mut() {
            callback(&mut **entry);
        }
    }

    fn log_heap_record_with_page_image(
        &self,
        record: &HeapRecord,
        block: u32,
        page: &mut Page,
        xid: TransactionId,
    ) -> Result<(), HeapError> {
        self.log_heap_payload_with_page_image(
            record.xid,
            record.info(),
            || record.encode(),
            block,
            page,
            xid,
        )
    }

    fn log_heap_insert_with_page_image(
        &self,
        block: u32,
        offset: u16,
        xid: TransactionId,
        tuple: &[u8],
        page: &mut Page,
    ) -> Result<(), HeapError> {
        self.log_heap_payload_with_page_image(
            xid.as_u32(),
            HeapRecordKind::Insert as u8,
            || HeapRecord::encode_insert(block, offset, xid.as_u32(), tuple),
            block,
            page,
            xid,
        )
    }

    fn log_heap_payload_with_page_image(
        &self,
        record_xid: u32,
        info: u8,
        encode_payload: impl FnOnce() -> Result<Vec<u8>, HeapError>,
        block: u32,
        page: &mut Page,
        xid: TransactionId,
    ) -> Result<(), HeapError> {
        let mut wal = lock(&self.wal);
        let Some(writer) = wal.as_mut() else {
            return Ok(());
        };
        let payload = encode_payload()?;
        let lsn = writer.append(record_xid, HEAP_RMID, info, &payload)?;
        page.set_lsn(lsn.as_u64());

        let mut page_images = lock(&self.page_images);
        if page_images.contains(&block) {
            return Ok(());
        }
        let image_bytes = if self.checksums() {
            let mut logged = page.clone();
            logged.update_checksum();
            logged.as_bytes().to_vec()
        } else {
            page.as_bytes().to_vec()
        };
        let image = PageImage {
            block,
            page: image_bytes,
        };
        writer.append(xid.as_u32(), PAGE_IMAGE_RMID, 0, &image.encode())?;
        page_images.insert(block);
        Ok(())
    }

    /// Logs a full-page image even when `block` already supplied one.
    ///
    /// Image-only maintenance changes (undo restoration and vacuum) write no
    /// delta record, so their image is their only WAL presence and must not be
    /// suppressed by the first-image dedup.
    fn force_log_page_image(
        &self,
        block: u32,
        page: &Page,
        xid: TransactionId,
    ) -> Result<(), HeapError> {
        self.append_page_image(block, page, xid, true)
    }

    fn append_page_image(
        &self,
        block: u32,
        page: &Page,
        xid: TransactionId,
        force: bool,
    ) -> Result<(), HeapError> {
        let mut wal = lock(&self.wal);
        let Some(writer) = wal.as_mut() else {
            return Ok(());
        };
        let mut page_images = lock(&self.page_images);
        if !force && page_images.contains(&block) {
            return Ok(());
        }
        let image_bytes = if self.checksums() {
            let mut logged = page.clone();
            logged.update_checksum();
            logged.as_bytes().to_vec()
        } else {
            page.as_bytes().to_vec()
        };
        let image = PageImage {
            block,
            page: image_bytes,
        };
        writer.append(xid.as_u32(), PAGE_IMAGE_RMID, 0, &image.encode())?;
        page_images.insert(block);
        Ok(())
    }

    fn mark_dead_candidates(
        &self,
        block: u32,
        candidates: &[(usize, Vec<u8>, u8)],
    ) -> Result<(u64, u64), HeapError> {
        self.modify_main(block, |page| {
            let mut marked = 0u64;
            let mut hinted = 0u64;
            for (index, fingerprint, hints) in candidates {
                let index = *index;
                if index >= page.item_count() {
                    continue;
                }
                let id = page.item_id(index)?;
                if id.flags() != LP_NORMAL || page.get_item(index)? != fingerprint.as_slice() {
                    continue;
                }
                with_item_mut(page, index, |bytes| set_hint_bits(bytes, *hints))?;
                let id = page.item_id(index)?;
                set_item_id(
                    page,
                    index,
                    ItemId::encode(id.offset(), id.length(), LP_DEAD)?,
                )?;
                marked += 1;
                hinted += u64::from(hints.count_ones());
            }
            Ok((marked, hinted))
        })
    }

    fn version_chain(
        &self,
        page: &Page,
        block: u32,
        start: usize,
    ) -> Result<Vec<usize>, HeapError> {
        let count = page.item_count();
        if start >= count {
            return Ok(Vec::new());
        }
        let id = page.item_id(start)?;
        if id.is_unused() || id.flags() == LP_REDIRECT {
            return Ok(Vec::new());
        }
        let bytes = page.get_item(start)?;
        let next = match tuple_ctid(bytes)? {
            Some((next_block, next_offset))
                if next_block == block && usize::from(next_offset) < count =>
            {
                usize::from(next_offset)
            }
            _ => return Ok(vec![start]),
        };
        if next == start {
            return Ok(vec![start]);
        }

        let mut versions = Vec::with_capacity(2);
        let mut seen = BTreeSet::new();
        let mut current = start;
        for _ in 0..count {
            if current >= count || !seen.insert(current) {
                break;
            }
            let id = page.item_id(current)?;
            if id.is_unused() || id.flags() == LP_REDIRECT {
                break;
            }
            versions.push(current);
            let bytes = page.get_item(current)?;
            match tuple_ctid(bytes)? {
                Some((next_block, next_offset))
                    if next_block == block && usize::from(next_offset) < count =>
                {
                    current = usize::from(next_offset);
                }
                _ => break,
            }
        }
        Ok(versions)
    }

    fn hidden_chain_versions(&self, page: &Page, block: u32) -> Result<BTreeSet<usize>, HeapError> {
        let mut hidden = BTreeSet::new();
        for index in 0..page.item_count() {
            if page.item_id(index)?.flags() != LP_REDIRECT {
                continue;
            }
            let Some(chain) = redirect_chain(page, index)? else {
                continue;
            };
            let start = chain.history.first().copied().unwrap_or(chain.final_index);
            for version in self.version_chain(page, block, start)? {
                if version != chain.final_index {
                    hidden.insert(version);
                }
            }
        }
        Ok(hidden)
    }

    fn decode_tuple_values_count(
        &self,
        bytes: &[u8],
        attr_count: u16,
    ) -> Result<Vec<Datum>, HeapError> {
        match decode_values_count(bytes, attr_count) {
            Ok(values) => Ok(values),
            Err(HeapError::Corrupt(msg))
                if msg.contains("external value but no toast relation was given") =>
            {
                let toast = lock(&self.toast);
                decode_values_with_count(bytes, attr_count, &*toast)
            }
            Err(err) => Err(err),
        }
    }

    fn decode_tuple_values_projected_count(
        &self,
        bytes: &[u8],
        attr_count: u16,
        projection: &[usize],
    ) -> Result<Vec<Datum>, HeapError> {
        match decode_values_projected_count(bytes, attr_count, projection) {
            Ok(values) => Ok(values),
            Err(HeapError::Corrupt(msg))
                if msg.contains("external value but no toast relation was given") =>
            {
                let toast = lock(&self.toast);
                decode_values_projected_with_count(bytes, attr_count, projection, &*toast)
            }
            Err(err) => Err(err),
        }
    }

    fn decode_tuple_at(
        &self,
        page: &Page,
        block: u32,
        index: usize,
    ) -> Result<Option<ScanTuple>, HeapError> {
        let id = page.item_id(index)?;
        if id.is_unused() || id.flags() == LP_DEAD || id.flags() == LP_REDIRECT {
            return Ok(None);
        }
        let bytes = item_payload(page, id, index)?;
        let (header, attr_count) = decode_header_and_count(bytes)?;
        let values = self.decode_tuple_values_count(bytes, attr_count)?;
        Ok(Some(ScanTuple {
            tid: Tid::new(
                block,
                u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
            ),
            header,
            values,
        }))
    }

    fn visible_tuple_at(
        &self,
        page: &Page,
        block: u32,
        index: usize,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<Option<ScanTuple>, HeapError> {
        let id = page.item_id(index)?;
        if id.is_unused() || id.flags() == LP_DEAD || id.flags() == LP_REDIRECT {
            return Ok(None);
        }
        let bytes = item_payload(page, id, index)?;
        let (header, attr_count) = decode_header_and_count(bytes)?;
        if header.visibility(snapshot, clog, current_xid) != Visibility::Visible {
            return Ok(None);
        }
        let values = self.decode_tuple_values_count(bytes, attr_count)?;
        Ok(Some(ScanTuple {
            tid: Tid::new(
                block,
                u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
            ),
            header,
            values,
        }))
    }
}

/// One simple aggregate computed by [`HeapTable::scan_aggregate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapAggregate {
    /// `count(*)`: counts every visible tuple without decoding columns.
    CountStar,
    /// `count(column)`: counts visible tuples with a non-NULL column value.
    CountColumn(usize),
    /// `sum(column)` over an integer, floating-point or numeric column.
    Sum(usize),
}

impl HeapAggregate {
    /// Returns the physical attribute index this aggregate reads, if any.
    #[must_use]
    pub const fn column(self) -> Option<usize> {
        match self {
            Self::CountStar => None,
            Self::CountColumn(column) | Self::Sum(column) => Some(column),
        }
    }
}

/// Failure from [`HeapTable::scan_aggregate`].
#[derive(Debug)]
pub enum AggregateScanError {
    /// The underlying page, visibility, toast or decode operation failed.
    Heap(HeapError),
    /// A summed column holds a value outside the numeric family.
    UnsupportedColumn {
        /// Physical attribute index of the column.
        column: usize,
        /// OID of the offending value's type.
        type_oid: u32,
    },
    /// An integer sum exceeded the `int8` result range.
    SumOverflow {
        /// Physical attribute index of the summed column.
        column: usize,
    },
}

impl fmt::Display for AggregateScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Heap(error) => write!(f, "{error}"),
            Self::UnsupportedColumn { column, type_oid } => write!(
                f,
                "aggregate scan cannot sum column {column} with type OID {type_oid}"
            ),
            Self::SumOverflow { column } => {
                write!(f, "sum of column {column} overflows the int8 range")
            }
        }
    }
}

impl std::error::Error for AggregateScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Heap(error) => Some(error),
            Self::UnsupportedColumn { .. } | Self::SumOverflow { .. } => None,
        }
    }
}

impl From<HeapError> for AggregateScanError {
    fn from(error: HeapError) -> Self {
        Self::Heap(error)
    }
}

impl From<rusty_storage::StorageError> for AggregateScanError {
    fn from(error: rusty_storage::StorageError) -> Self {
        Self::Heap(HeapError::from(error))
    }
}

/// The resolved visible tuple an aggregate block should fold.
enum ResolvedAggregateTuple {
    /// A normal item whose projected columns were decoded into the slot buffer.
    Projected,
    /// An older redirect/HOT-chain version, fully decoded by the chain walker.
    Decoded(ScanTuple),
}

/// Running sum for one [`HeapAggregate::Sum`], mirroring the SQL aggregate
/// state's widening rules.
#[derive(Debug, Clone)]
enum DirectSum {
    /// No non-NULL value seen yet.
    Empty,
    /// `int2`/`int4` inputs accumulated in `int8`.
    Integer(i64),
    /// `int8`/`numeric` inputs (or an integer sum widened by one) in numeric.
    Numeric(Numeric),
    /// Floating-point inputs, remembering whether the column was `float4`.
    Float {
        /// Running total in `float8`.
        total: f64,
        /// `true` when the final result must be narrowed to `float4`.
        single: bool,
    },
}

impl DirectSum {
    /// Folds one non-NULL datum into the sum.
    fn add(&mut self, column: usize, value: &Datum) -> Result<(), AggregateScanError> {
        if matches!(value, Datum::Null) {
            return Ok(());
        }
        if matches!(self, Self::Empty) {
            *self = match value {
                Datum::Int2(_) | Datum::Int4(_) => Self::Integer(0),
                Datum::Int8(_) | Datum::Numeric(_) => Self::Numeric(Numeric::zero()),
                Datum::Float4(_) => Self::Float {
                    total: 0.0,
                    single: true,
                },
                Datum::Float8(_) => Self::Float {
                    total: 0.0,
                    single: false,
                },
                other => {
                    return Err(AggregateScanError::UnsupportedColumn {
                        column,
                        type_oid: other.type_oid(),
                    });
                }
            };
        }
        match self {
            Self::Empty => unreachable!("sum state was just initialized"),
            Self::Integer(total) => match value {
                Datum::Int2(v) => {
                    *total = total
                        .checked_add(i64::from(*v))
                        .ok_or(AggregateScanError::SumOverflow { column })?;
                }
                Datum::Int4(v) => {
                    *total = total
                        .checked_add(i64::from(*v))
                        .ok_or(AggregateScanError::SumOverflow { column })?;
                }
                Datum::Int8(v) => {
                    let widened = Numeric::from_i64(*total)
                        .checked_add(&Numeric::from_i64(*v))
                        .map_err(|_| AggregateScanError::SumOverflow { column })?;
                    *self = Self::Numeric(widened);
                }
                Datum::Numeric(v) => {
                    let widened = Numeric::from_i64(*total)
                        .checked_add(v)
                        .map_err(|_| AggregateScanError::SumOverflow { column })?;
                    *self = Self::Numeric(widened);
                }
                Datum::Float4(v) => {
                    *self = Self::Float {
                        total: *total as f64 + f64::from(*v),
                        single: true,
                    };
                }
                Datum::Float8(v) => {
                    *self = Self::Float {
                        total: *total as f64 + *v,
                        single: false,
                    };
                }
                other => {
                    return Err(AggregateScanError::UnsupportedColumn {
                        column,
                        type_oid: other.type_oid(),
                    });
                }
            },
            Self::Numeric(total) => match value {
                Datum::Int2(v) => {
                    *total = total
                        .checked_add(&Numeric::from_i64(i64::from(*v)))
                        .map_err(|_| AggregateScanError::SumOverflow { column })?;
                }
                Datum::Int4(v) => {
                    *total = total
                        .checked_add(&Numeric::from_i64(i64::from(*v)))
                        .map_err(|_| AggregateScanError::SumOverflow { column })?;
                }
                Datum::Int8(v) => {
                    *total = total
                        .checked_add(&Numeric::from_i64(*v))
                        .map_err(|_| AggregateScanError::SumOverflow { column })?;
                }
                Datum::Numeric(v) => {
                    *total = total
                        .checked_add(v)
                        .map_err(|_| AggregateScanError::SumOverflow { column })?;
                }
                Datum::Float4(v) => {
                    *self = Self::Float {
                        total: numeric_to_f64(total) + f64::from(*v),
                        single: false,
                    };
                }
                Datum::Float8(v) => {
                    *self = Self::Float {
                        total: numeric_to_f64(total) + *v,
                        single: false,
                    };
                }
                other => {
                    return Err(AggregateScanError::UnsupportedColumn {
                        column,
                        type_oid: other.type_oid(),
                    });
                }
            },
            Self::Float { total, single } => match value {
                Datum::Int2(v) => *total += f64::from(*v),
                Datum::Int4(v) => *total += f64::from(*v),
                Datum::Int8(v) => *total += *v as f64,
                Datum::Float4(v) => *total += f64::from(*v),
                Datum::Float8(v) => *total += *v,
                Datum::Numeric(v) => {
                    *total += numeric_to_f64(v);
                    *single = false;
                }
                other => {
                    return Err(AggregateScanError::UnsupportedColumn {
                        column,
                        type_oid: other.type_oid(),
                    });
                }
            },
        }
        Ok(())
    }

    /// Produces the final SQL datum for the sum.
    fn finish(&self) -> Datum {
        match self {
            Self::Empty => Datum::Null,
            Self::Integer(total) => Datum::Int8(*total),
            Self::Numeric(total) => Datum::Numeric(total.clone()),
            Self::Float { total, single } => {
                if *single {
                    Datum::Float4(*total as f32)
                } else {
                    Datum::Float8(*total)
                }
            }
        }
    }
}

/// Best-effort numeric to `f64` conversion for mixed numeric/float sums.
fn numeric_to_f64(value: &Numeric) -> f64 {
    value.to_string().parse().unwrap_or(f64::NAN)
}

/// Folds one decoded row's projection slots into every aggregate.
fn fold_aggregate_row(
    aggregates: &[HeapAggregate],
    positions: &[Option<usize>],
    slots: &[Option<Datum>],
    counts: &mut [i64],
    sums: &mut [DirectSum],
) -> Result<(), AggregateScanError> {
    for (index, aggregate) in aggregates.iter().enumerate() {
        match aggregate {
            HeapAggregate::CountStar => {
                counts[index] = counts[index].saturating_add(1);
            }
            HeapAggregate::CountColumn(column) => {
                let position = positions[index].ok_or_else(|| {
                    AggregateScanError::Heap(HeapError::Corrupt(format!(
                        "count column {column} was not projected"
                    )))
                })?;
                match slots.get(position) {
                    Some(Some(Datum::Null)) | Some(None) => {}
                    Some(Some(_)) => counts[index] = counts[index].saturating_add(1),
                    None => {
                        return Err(AggregateScanError::Heap(HeapError::Corrupt(format!(
                            "projection slot {position} is out of range"
                        ))));
                    }
                }
            }
            HeapAggregate::Sum(column) => {
                let position = positions[index].ok_or_else(|| {
                    AggregateScanError::Heap(HeapError::Corrupt(format!(
                        "sum column {column} was not projected"
                    )))
                })?;
                match slots.get(position) {
                    Some(Some(Datum::Null)) | Some(None) => {}
                    Some(Some(value)) => sums[index].add(*column, value)?,
                    None => {
                        return Err(AggregateScanError::Heap(HeapError::Corrupt(format!(
                            "projection slot {position} is out of range"
                        ))));
                    }
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
struct RedirectMeta {
    targets: BTreeSet<usize>,
    history: BTreeSet<usize>,
}

impl RedirectMeta {
    fn collect_from_ids(ids: &[ItemId]) -> Result<Option<Self>, HeapError> {
        let mut meta: Option<Self> = None;
        let count = ids.len();
        for id in ids.iter().copied() {
            if id.flags() != LP_REDIRECT {
                continue;
            }
            let meta = meta.get_or_insert_with(Self::default);
            let raw = usize::from(id.offset());
            if raw < PAGE_HEADER_SIZE {
                return Err(HeapError::Corrupt(
                    "redirect target lies inside the page header".into(),
                ));
            }
            let target = (raw - PAGE_HEADER_SIZE) / ItemId::SIZE;
            if target >= count {
                return Err(HeapError::Corrupt(format!(
                    "redirect target {target} is out of range ({count} items)"
                )));
            }
            meta.targets.insert(target);
            if id.length() != 0 {
                let history = usize::from(id.length() - 1);
                if history >= count {
                    return Err(HeapError::Corrupt(format!(
                        "redirect history {history} is out of range ({count} items)"
                    )));
                }
                meta.history.insert(history);
            }
        }
        Ok(meta)
    }
}

fn percentage(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 * 100.0 / total as f64
    }
}

fn aligned_length(length: usize) -> usize {
    (length + MAXALIGN - 1) & !(MAXALIGN - 1)
}

fn fork_size(path: &Path) -> Result<u64, HeapError> {
    match RelationFile::open(path) {
        Ok(file) => Ok(file.nblocks()? * PAGE_SIZE as u64),
        Err(StorageError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

/// Renders a PostgreSQL-like space report from already collected statistics.
#[must_use]
pub fn render_space_report(
    heap: &HeapStats,
    sizes: &RelationSizes,
    toast: &ToastStats,
    index: Option<&IndexStats>,
) -> String {
    use std::fmt::Write as _;

    let separator = "-----------------------------------------\n";
    let mut out = String::new();
    out.push_str("Heap space report\n");
    out.push_str(separator);
    let _ = writeln!(out, "{:<24} {} bytes", "table length", heap.table_len);
    let _ = writeln!(
        out,
        "{:<24} {} ({} bytes, {:.2}%)",
        "live tuples", heap.tuple_count, heap.tuple_len, heap.tuple_percent
    );
    let _ = writeln!(
        out,
        "{:<24} {} ({} bytes, {:.2}%)",
        "dead tuples", heap.dead_tuple_count, heap.dead_tuple_len, heap.dead_tuple_percent
    );
    let _ = writeln!(
        out,
        "{:<24} {} bytes ({:.2}%)",
        "free space", heap.free_space, heap.free_percent
    );
    out.push_str(separator);
    let _ = writeln!(out, "{:<24} {} bytes", "main fork", sizes.main);
    let _ = writeln!(out, "{:<24} {} bytes", "free space map", sizes.fsm);
    let _ = writeln!(out, "{:<24} {} bytes", "visibility map", sizes.vm);
    let _ = writeln!(out, "{:<24} {} bytes", "toast", sizes.toast);
    let _ = writeln!(out, "{:<24} {} bytes", "toast index", sizes.toast_index);
    let _ = writeln!(out, "{:<24} {} bytes", "total relation size", sizes.total);
    out.push_str(separator);
    let _ = writeln!(out, "{:<24} {}", "toast values", toast.values);
    let _ = writeln!(out, "{:<24} {}", "toast chunks", toast.chunks);
    let _ = writeln!(out, "{:<24} {} bytes", "toast bytes", toast.bytes);
    let _ = writeln!(
        out,
        "{:<24} {:.2}",
        "average chunk size", toast.average_chunk_size
    );
    out.push_str(separator);
    match index {
        Some(index) => {
            let _ = writeln!(out, "{:<24} {}", "btree level", index.level);
            let _ = writeln!(out, "{:<24} {}", "btree pages", index.pages);
            let _ = writeln!(out, "{:<24} {}", "btree leaf pages", index.leaf_pages);
            let _ = writeln!(out, "{:<24} {}", "btree entries", index.entries);
            let _ = writeln!(
                out,
                "{:<24} {:.2}",
                "average item size", index.average_item_size
            );
            let _ = writeln!(out, "{:<24} {:.2}", "btree fill factor", index.fill_factor);
        }
        None => {
            let _ = writeln!(out, "{:<24} (none)", "btree");
        }
    }
    out
}

fn safe_to_prune(header: &HeapTupleHeader, snapshot: &Snapshot, clog: &Clog) -> bool {
    if clog.get_status(header.xmin()) == TransactionStatus::Aborted {
        return true;
    }
    header.has_xmax()
        && clog.get_status(header.xmax()) == TransactionStatus::Committed
        && header.xmax().is_older_than(snapshot.xmin())
}

fn hint_bits_for(header: &HeapTupleHeader, clog: &Clog) -> u8 {
    let mut bits = 0;
    match clog.get_status(header.xmin()) {
        TransactionStatus::Committed => bits |= HINT_XMIN_COMMITTED,
        TransactionStatus::Aborted => bits |= HINT_XMIN_ABORTED,
        _ => {}
    }
    if header.has_xmax() {
        match clog.get_status(header.xmax()) {
            TransactionStatus::Committed => bits |= HINT_XMAX_COMMITTED,
            TransactionStatus::Aborted => bits |= HINT_XMAX_ABORTED,
            _ => {}
        }
    }
    bits
}

fn item_payload<'a>(
    page: &'a Page,
    id: ItemId,
    index: usize,
) -> Result<&'a [u8], HeapError> {
    let start = usize::from(id.offset());
    let end = start
        .checked_add(usize::from(id.length()))
        .ok_or_else(|| HeapError::Corrupt(format!("item {index} range overflows")))?;
    page.as_bytes().get(start..end).ok_or_else(|| {
        HeapError::Corrupt(format!("item {index} is outside the page"))
    })
}

fn project(values: &[Datum], projection: &[usize]) -> Result<Vec<Datum>, HeapError> {
    projection
        .iter()
        .map(|&index| {
            values.get(index).cloned().ok_or_else(|| {
                HeapError::Corrupt(format!(
                    "projection index {index} is out of range ({} attributes)",
                    values.len()
                ))
            })
        })
        .collect()
}

fn compare_datums(left: &Datum, right: &Datum) -> Option<Ordering> {
    match (left, right) {
        (Datum::Bool(a), Datum::Bool(b)) => Some(a.cmp(b)),
        (Datum::Int2(a), Datum::Int2(b)) => Some(a.cmp(b)),
        (Datum::Int4(a), Datum::Int4(b)) => Some(a.cmp(b)),
        (Datum::Int8(a), Datum::Int8(b)) => Some(a.cmp(b)),
        (Datum::Float4(a), Datum::Float4(b)) => a.partial_cmp(b),
        (Datum::Float8(a), Datum::Float8(b)) => a.partial_cmp(b),
        (Datum::Numeric(a), Datum::Numeric(b)) => Some(a.cmp(b)),
        (Datum::Text(a), Datum::Text(b)) => Some(a.cmp(b)),
        (Datum::Bytea(a), Datum::Bytea(b)) => Some(a.cmp(b)),
        (Datum::Date(a), Datum::Date(b)) => Some(a.cmp(b)),
        (Datum::Time(a), Datum::Time(b)) => Some(a.cmp(b)),
        (Datum::Timestamp(a), Datum::Timestamp(b)) => Some(a.cmp(b)),
        (Datum::TimestampTz(a), Datum::TimestampTz(b)) => Some(a.cmp(b)),
        (Datum::Interval(a), Datum::Interval(b)) => {
            Some((a.months, a.days, a.micros).cmp(&(b.months, b.days, b.micros)))
        }
        (Datum::Json(a), Datum::Json(b)) | (Datum::Jsonb(a), Datum::Jsonb(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

#[derive(Default)]
struct ColumnAccumulator {
    null_count: u64,
    min: Option<Datum>,
    max: Option<Datum>,
    counts: Vec<(Datum, u64)>,
}

impl ColumnAccumulator {
    fn observe(&mut self, value: &Datum) {
        if self
            .min
            .as_ref()
            .is_none_or(|min| compare_datums(value, min) == Some(Ordering::Less))
        {
            self.min = Some(value.clone());
        }
        if self
            .max
            .as_ref()
            .is_none_or(|max| compare_datums(value, max) == Some(Ordering::Greater))
        {
            self.max = Some(value.clone());
        }
        if let Some(entry) = self.counts.iter_mut().find(|(seen, _)| seen == value) {
            entry.1 += 1;
        } else if self.counts.len() < MCV_CANDIDATES {
            self.counts.push((value.clone(), 1));
        }
    }

    fn finish(mut self, row_count: u64) -> ColumnStats {
        self.counts.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        self.counts.truncate(MCV_LIMIT);
        let null_fraction = if row_count == 0 {
            0.0
        } else {
            self.null_count as f64 / row_count as f64
        };
        ColumnStats {
            null_fraction,
            min: self.min,
            max: self.max,
            mcv: self.counts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AggregateScanError, ChainProblem, HeapAggregate, HeapStats, HeapTable, IndexHandle,
        IndexMaintenance, IndexSet, IndexStats, IndexStatsSource, MCV_LIMIT, RelationSizes,
        ScanOptions, Tid, compare_datums, render_space_report,
    };
    use crate::error::HeapError;
    use crate::page::redirect_chain;
    use crate::test_support::TempDir;
    use crate::toast::ToastStats;
    use rusty_mvcc::{
        Clog, CommandId, FreezeHorizon, FreezePlan, HeapTupleHeader, MultiXactId,
        RelationFrozenXid, Snapshot, TransactionId, TransactionStatus,
    };
    use rusty_storage::{
        ItemId, LP_DEAD, LP_NORMAL, LP_REDIRECT, MAX_ITEM_SIZE, PAGE_SIZE, Page, RelationFile,
    };
    use rusty_types::Datum;
    use rusty_types::datetime::{Date, Interval, Time, Timestamp};
    use rusty_types::numeric::Numeric;
    use rusty_wal::{Lsn, PAGE_IMAGE_RMID, PageImage, TimelineId, WalReader};
    use std::cmp::Ordering;
    use std::collections::{BTreeMap, BTreeSet};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    fn cid(raw: u32) -> CommandId {
        CommandId::from_u32(raw)
    }

    fn table(dir: &TempDir) -> HeapTable {
        HeapTable::create(dir.join("heap")).unwrap()
    }

    fn snapshot(xmin: u32, xmax: u32, xip: &[u32], curcid: u32) -> Snapshot {
        Snapshot::new(
            xid(xmin),
            xid(xmax),
            xip.iter().copied().map(xid).collect(),
            cid(curcid),
        )
    }

    fn visible_snapshot() -> Snapshot {
        snapshot(1, 10_000, &[], 100)
    }

    fn clog_with(entries: &[(u32, TransactionStatus)]) -> Clog {
        let clog = Clog::in_memory();
        for &(raw, status) in entries {
            clog.set_status(xid(raw), status).unwrap();
        }
        clog
    }

    fn insert(table: &mut HeapTable, clog: &mut Clog, raw_xid: u32, values: &[Datum]) -> Tid {
        let tid = table
            .insert(HeapTupleHeader::new(xid(raw_xid), cid(0)), values)
            .unwrap();
        clog.set_status(xid(raw_xid), TransactionStatus::Committed)
            .unwrap();
        tid
    }

    fn sample_values() -> Vec<Datum> {
        vec![
            Datum::Null,
            Datum::Bool(true),
            Datum::Int2(-7),
            Datum::Int4(123_456),
            Datum::Int8(-9_000_000_000),
            Datum::Float4(1.5),
            Datum::Float8(-2.25),
            Datum::Text("héllo".into()),
            Datum::Bytea(vec![0, 1, 255]),
            Datum::Numeric(Numeric::new(12345, 2).unwrap()),
            Datum::Date(Date::from_days(42)),
            Datum::Time(Time::from_micros(3_600_000_000).unwrap()),
            Datum::Timestamp(Timestamp::from_micros(-1_000)),
            Datum::Interval(Interval::new(1, 2, 3)),
        ]
    }

    #[test]
    fn insert_and_scan_roundtrip_all_types() {
        let dir = TempDir::new("heap_roundtrip");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let values = sample_values();
        let tid = insert(&mut table, &mut clog, 10, &values);
        assert_eq!(tid, Tid::new(0, 0));
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, values);
        assert_eq!(rows[0].tid, tid);
    }

    #[test]
    fn empty_table_scans_and_analyzes_empty() {
        let dir = TempDir::new("heap_empty");
        let table = table(&dir);
        let clog = Clog::in_memory();
        let snap = visible_snapshot();
        assert!(
            table
                .scan(&snap, &clog, TransactionId::INVALID)
                .unwrap()
                .is_empty()
        );
        let stats = table.analyze(&snap, &clog, TransactionId::INVALID).unwrap();
        assert_eq!(stats.row_count, 0);
        assert!(stats.columns.is_empty());
    }

    #[test]
    fn many_rows_span_multiple_pages() {
        let dir = TempDir::new("heap_many");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        for index in 0..600u32 {
            insert(
                &mut table,
                &mut clog,
                10 + index,
                &[
                    Datum::Int4(index as i32),
                    Datum::Text(format!("row-{index:04}")),
                ],
            );
        }
        assert!(table.nblocks() > 1, "600 rows must span pages");
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 600);
        let mut seen: Vec<i32> = rows
            .iter()
            .map(|row| match &row.values[0] {
                Datum::Int4(value) => *value,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..600).collect::<Vec<_>>());
    }

    #[test]
    fn snapshot_hides_in_progress_and_aborted_inserts() {
        let dir = TempDir::new("heap_visibility");
        let table = table(&dir);
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (12, TransactionStatus::Aborted),
        ]);
        for raw in [10, 11, 12] {
            table
                .insert(
                    HeapTupleHeader::new(xid(raw), cid(0)),
                    &[Datum::Int4(raw as i32)],
                )
                .unwrap();
        }
        let rows = table
            .scan(&snapshot(5, 100, &[], 0), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, vec![Datum::Int4(10)]);
    }

    #[test]
    fn snapshot_xip_hides_a_committed_transaction() {
        let dir = TempDir::new("heap_xip");
        let table = table(&dir);
        let clog = clog_with(&[(11, TransactionStatus::Committed)]);
        table
            .insert(HeapTupleHeader::new(xid(11), cid(0)), &[Datum::Int4(1)])
            .unwrap();
        let rows = table
            .scan(&snapshot(5, 100, &[11], 0), &clog, TransactionId::INVALID)
            .unwrap();
        assert!(rows.is_empty());
        let rows = table
            .scan(&snapshot(5, 100, &[], 0), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn own_insert_obeys_the_command_boundary() {
        let dir = TempDir::new("heap_self");
        let table = table(&dir);
        let clog = Clog::in_memory();
        table
            .insert(HeapTupleHeader::new(xid(10), cid(2)), &[Datum::Int4(1)])
            .unwrap();
        let current = xid(10);
        assert!(
            table
                .scan(&snapshot(5, 100, &[], 2), &clog, current)
                .unwrap()
                .is_empty(),
            "the inserting command is still running"
        );
        assert_eq!(
            table
                .scan(&snapshot(5, 100, &[], 3), &clog, current)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn update_keeps_the_old_version_for_an_old_snapshot() {
        let dir = TempDir::new("heap_update_snapshot");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let old_tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let old_snapshot = snapshot(5, 20, &[], 0);
        let new_tid = table
            .update(old_tid, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        assert_ne!(old_tid, new_tid);

        let old_rows = table
            .scan(&old_snapshot, &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(old_rows.len(), 1);
        assert_eq!(old_rows[0].values, vec![Datum::Int4(1)]);
        assert!(old_rows[0].header.is_updated());

        let new_rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(new_rows.len(), 1);
        assert_eq!(new_rows[0].values, vec![Datum::Int4(2)]);
    }

    #[test]
    fn update_is_hot_when_the_page_has_room() {
        let dir = TempDir::new("heap_hot");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let old_tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let new_tid = table
            .update(old_tid, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        assert_eq!(new_tid.block(), old_tid.block());
        assert_ne!(new_tid.offset(), old_tid.offset());
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, vec![Datum::Int4(2)]);
    }

    #[test]
    fn update_appends_a_page_when_the_old_page_is_full() {
        let dir = TempDir::new("heap_non_hot");
        let mut table = table(&dir);
        table.set_toast_threshold(usize::MAX);
        let mut clog = Clog::in_memory();
        let big = Datum::Text("x".repeat(6000));
        let old_tid = insert(&mut table, &mut clog, 10, std::slice::from_ref(&big));
        let new_tid = table.update(old_tid, xid(20), cid(1), &[big]).unwrap();
        assert_ne!(new_tid.block(), old_tid.block());
    }

    #[test]
    fn delete_then_vacuum_reclaims_space() {
        let dir = TempDir::new("heap_vacuum_reclaim");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        assert!(table.delete(tid, xid(20), cid(1)).unwrap());
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let horizon = FreezeHorizon::new(xid(100), xid(50));
        let stats = table
            .vacuum(&horizon, &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(stats.tuples_removed, 1);
        assert_eq!(stats.pages_scanned, 1);
        assert!(table.free_space(0) > 0);
        assert!(
            table
                .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn repeated_delete_is_a_noop() {
        let dir = TempDir::new("heap_delete_twice");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        assert!(table.delete(tid, xid(20), cid(1)).unwrap());
        assert!(!table.delete(tid, xid(20), cid(1)).unwrap());
    }

    #[test]
    fn delete_of_an_out_of_range_tid_is_corrupt() {
        let dir = TempDir::new("heap_delete_bad");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let err = table.delete(Tid::new(0, 7), xid(20), cid(1)).unwrap_err();
        assert!(matches!(err, HeapError::Corrupt(_)), "{err}");
    }

    #[test]
    fn vacuum_freezes_old_tuples() {
        let dir = TempDir::new("heap_freeze");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let horizon = FreezeHorizon::new(xid(100), xid(50));
        let stats = table
            .vacuum(&horizon, &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(stats.tuples_frozen, 1);
        assert!(!stats.horizon_advanced);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].header.is_frozen());
    }

    #[test]
    fn vacuum_removes_aborted_inserts() {
        let dir = TempDir::new("heap_aborted");
        let table = table(&dir);
        let clog = clog_with(&[(10, TransactionStatus::Aborted)]);
        table
            .insert(HeapTupleHeader::new(xid(10), cid(0)), &[Datum::Int4(1)])
            .unwrap();
        let horizon = FreezeHorizon::new(xid(100), xid(50));
        let stats = table
            .vacuum(&horizon, &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(stats.tuples_removed, 1);
        assert!(
            table
                .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn vacuum_keeps_a_tuple_with_an_in_progress_xmax() {
        let dir = TempDir::new("heap_vacuum_xmax");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table.delete(tid, xid(20), cid(1)).unwrap();
        let horizon = FreezeHorizon::new(xid(100), xid(50));
        let stats = table
            .vacuum(&horizon, &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(stats.tuples_removed, 0);
        let rows = table
            .scan(&snapshot(5, 100, &[20], 0), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn vacuum_marks_pages_all_visible() {
        let dir = TempDir::new("heap_vm");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let horizon = FreezeHorizon::new(xid(100), xid(50));
        table
            .vacuum(&horizon, &clog, TransactionId::INVALID)
            .unwrap();
        assert!(table.visibility_map().is_visible(0));
    }

    #[test]
    fn update_then_vacuum_removes_the_old_version() {
        let dir = TempDir::new("heap_update_vacuum");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let old = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let new = table
            .update(old, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let horizon = FreezeHorizon::new(xid(100), xid(50));
        let stats = table
            .vacuum(&horizon, &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(stats.tuples_removed, 1);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, vec![Datum::Int4(2)]);
        assert_ne!(new, old);
    }

    #[test]
    fn large_values_are_toasted_and_roundtrip() {
        let dir = TempDir::new("heap_toast");
        let mut table = table(&dir);
        table.set_toast_threshold(64);
        let mut clog = Clog::in_memory();
        let text = "toast me ".repeat(2_000);
        insert(&mut table, &mut clog, 10, &[Datum::Text(text.clone())]);
        assert!(table.toast_blocks().unwrap() > 1);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, vec![Datum::Text(text)]);
    }

    #[test]
    fn toasted_values_survive_reopen() {
        let dir = TempDir::new("heap_toast_reopen");
        let path = dir.join("heap");
        let text = "persisted toast ".repeat(1_000);
        {
            let mut table = HeapTable::create(&path).unwrap();
            table.set_toast_threshold(32);
            let mut clog = Clog::in_memory();
            insert(&mut table, &mut clog, 10, &[Datum::Text(text.clone())]);
            table.flush().unwrap();
        }
        let table = HeapTable::open(&path).unwrap();
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, vec![Datum::Text(text)]);
    }

    #[test]
    fn analyze_collects_counts_nulls_and_mcv() {
        let dir = TempDir::new("heap_analyze");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let rows = [
            vec![Datum::Int4(1), Datum::Text("a".into())],
            vec![Datum::Int4(2), Datum::Null],
            vec![Datum::Int4(3), Datum::Text("a".into())],
            vec![Datum::Int4(4), Datum::Text("b".into())],
        ];
        for (offset, values) in rows.iter().enumerate() {
            insert(&mut table, &mut clog, 10 + offset as u32, values);
        }
        let stats = table
            .analyze(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(stats.row_count, 4);
        assert_eq!(stats.columns.len(), 2);
        assert_eq!(stats.columns[0].null_fraction, 0.0);
        assert_eq!(stats.columns[0].min, Some(Datum::Int4(1)));
        assert_eq!(stats.columns[0].max, Some(Datum::Int4(4)));
        assert_eq!(stats.columns[1].null_fraction, 0.25);
        assert_eq!(stats.columns[1].mcv.len(), 2);
        assert_eq!(stats.columns[1].mcv[0], (Datum::Text("a".into()), 2));
        assert!(stats.columns[1].mcv.len() <= MCV_LIMIT);
    }

    #[test]
    fn unsupported_types_are_reported() {
        let dir = TempDir::new("heap_unsupported");
        let table = table(&dir);
        let err = table
            .insert(
                HeapTupleHeader::new(xid(10), cid(0)),
                &[Datum::Point(rusty_types::geometry::Point::new(1.0, 2.0))],
            )
            .unwrap_err();
        assert!(matches!(err, HeapError::UnsupportedType(_)), "{err}");
    }

    #[test]
    fn rows_survive_reopen() {
        let dir = TempDir::new("heap_reopen");
        let path = dir.join("heap");
        {
            let mut table = HeapTable::create(&path).unwrap();
            let mut clog = Clog::in_memory();
            for index in 0..5u32 {
                insert(
                    &mut table,
                    &mut clog,
                    10 + index,
                    &[Datum::Int4(index as i32)],
                );
            }
            table.flush().unwrap();
        }
        let table = HeapTable::open(&path).unwrap();
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (11, TransactionStatus::Committed),
            (12, TransactionStatus::Committed),
            (13, TransactionStatus::Committed),
            (14, TransactionStatus::Committed),
        ]);
        assert_eq!(
            table
                .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn fsm_reuses_pages_after_reopen() {
        let dir = TempDir::new("heap_fsm_reopen");
        let path = dir.join("heap");
        let blocks;
        {
            let mut table = HeapTable::create(&path).unwrap();
            let mut clog = Clog::in_memory();
            insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
            blocks = table.nblocks();
            table.flush().unwrap();
        }
        let mut table = HeapTable::open(&path).unwrap();
        assert_eq!(table.nblocks(), blocks);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
        assert_eq!(table.nblocks(), blocks, "the old page had free space");
    }

    #[test]
    fn projection_and_filter_apply_in_order() {
        let dir = TempDir::new("heap_projection");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        for index in 0..5u32 {
            insert(
                &mut table,
                &mut clog,
                10 + index,
                &[Datum::Int4(index as i32), Datum::Text(format!("v{index}"))],
            );
        }
        let filter = |tuple: &super::ScanTuple| match tuple.values[0] {
            Datum::Int4(value) => value >= 2,
            _ => false,
        };
        let options = ScanOptions {
            projection: Some(&[1]),
            filter: Some(&filter),
            ..ScanOptions::default()
        };
        let rows = table
            .scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &options)
            .unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.values[0].clone())
                .collect::<Vec<_>>(),
            vec![
                Datum::Text("v2".into()),
                Datum::Text("v3".into()),
                Datum::Text("v4".into())
            ]
        );
    }

    #[test]
    fn bad_projection_index_is_corrupt() {
        let dir = TempDir::new("heap_projection_bad");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let options = ScanOptions {
            projection: Some(&[3]),
            filter: None,
            ..ScanOptions::default()
        };
        assert!(matches!(
            table.scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &options),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn aggregate_scan_empty_table_returns_zero_and_null() {
        let dir = TempDir::new("heap_agg_empty");
        let table = table(&dir);
        let clog = Clog::in_memory();
        let results = table
            .scan_aggregate(
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &[
                    HeapAggregate::CountStar,
                    HeapAggregate::CountColumn(0),
                    HeapAggregate::Sum(0),
                ],
            )
            .unwrap();
        assert_eq!(results, vec![Datum::Int8(0), Datum::Int8(0), Datum::Null]);
    }

    #[test]
    fn aggregate_scan_count_and_int_sum_with_nulls() {
        let dir = TempDir::new("heap_agg_int");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        // Columns: id int4, v int4 (nullable).
        let rows: &[Option<i32>] = &[Some(10), None, Some(20), Some(-5), None, Some(100)];
        for (index, value) in rows.iter().enumerate() {
            let v = match value {
                Some(v) => Datum::Int4(*v),
                None => Datum::Null,
            };
            insert(
                &mut table,
                &mut clog,
                10 + index as u32,
                &[Datum::Int4(index as i32), v],
            );
        }
        let results = table
            .scan_aggregate(
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &[
                    HeapAggregate::CountStar,
                    HeapAggregate::CountColumn(1),
                    HeapAggregate::Sum(1),
                ],
            )
            .unwrap();
        assert_eq!(results[0], Datum::Int8(6));
        assert_eq!(results[1], Datum::Int8(4));
        // 10 + 20 - 5 + 100 = 125
        assert_eq!(results[2], Datum::Int8(125));
    }

    #[test]
    fn aggregate_scan_supports_int8_float_and_numeric() {
        {
            let dir = TempDir::new("heap_agg_types");
            let mut table = table(&dir);
            let mut clog = Clog::in_memory();
            for (index, value) in [1i64, 2, 3, -4].into_iter().enumerate() {
                insert(
                    &mut table,
                    &mut clog,
                    10 + index as u32,
                    &[Datum::Int8(value)],
                );
            }
            let results = table
                .scan_aggregate(
                    &visible_snapshot(),
                    &clog,
                    TransactionId::INVALID,
                    &[HeapAggregate::Sum(0)],
                )
                .unwrap();
            // sum(int8) widens to numeric, matching the SQL aggregate.
            assert_eq!(results[0], Datum::Numeric(Numeric::from_i64(2)));
        }

        {
            let dir = TempDir::new("heap_agg_float8");
            let mut table = table(&dir);
            let mut clog = Clog::in_memory();
            for (index, value) in [1.5f64, 2.25, -0.75].into_iter().enumerate() {
                insert(
                    &mut table,
                    &mut clog,
                    20 + index as u32,
                    &[Datum::Float8(value)],
                );
            }
            let results = table
                .scan_aggregate(
                    &visible_snapshot(),
                    &clog,
                    TransactionId::INVALID,
                    &[HeapAggregate::Sum(0)],
                )
                .unwrap();
            assert_eq!(results[0], Datum::Float8(3.0));
        }

        {
            let dir = TempDir::new("heap_agg_float4");
            let mut table = table(&dir);
            let mut clog = Clog::in_memory();
            for (index, value) in [1.5f32, 2.5].into_iter().enumerate() {
                insert(
                    &mut table,
                    &mut clog,
                    30 + index as u32,
                    &[Datum::Float4(value)],
                );
            }
            let results = table
                .scan_aggregate(
                    &visible_snapshot(),
                    &clog,
                    TransactionId::INVALID,
                    &[HeapAggregate::Sum(0)],
                )
                .unwrap();
            assert_eq!(results[0], Datum::Float4(4.0));
        }

        {
            let dir = TempDir::new("heap_agg_numeric");
            let mut table = table(&dir);
            let mut clog = Clog::in_memory();
            for (index, value) in [
                Numeric::new(100, 2).unwrap(),
                Numeric::new(250, 2).unwrap(),
            ]
            .into_iter()
            .enumerate()
            {
                insert(
                    &mut table,
                    &mut clog,
                    40 + index as u32,
                    &[Datum::Numeric(value)],
                );
            }
            let results = table
                .scan_aggregate(
                    &visible_snapshot(),
                    &clog,
                    TransactionId::INVALID,
                    &[HeapAggregate::Sum(0)],
                )
                .unwrap();
            assert_eq!(results[0], Datum::Numeric(Numeric::new(350, 2).unwrap()));
        }
    }

    #[test]
    fn aggregate_scan_matches_full_scan() {
        let dir = TempDir::new("heap_agg_match");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let values = [3i32, 7, -2, 15, 0, 42, -9, 11];
        for (index, value) in values.iter().enumerate() {
            let v = if index == 3 {
                Datum::Null
            } else {
                Datum::Int4(*value)
            };
            insert(
                &mut table,
                &mut clog,
                10 + index as u32,
                &[Datum::Int4(index as i32), v],
            );
        }
        let snapshot = visible_snapshot();
        let full = table
            .scan(&snapshot, &clog, TransactionId::INVALID)
            .unwrap();
        let expected_count = full.len() as i64;
        let expected_non_null = full
            .iter()
            .filter(|tuple| !tuple.values[1].is_null())
            .count() as i64;
        let expected_sum: i64 = full
            .iter()
            .filter_map(|tuple| match tuple.values[1] {
                Datum::Int4(v) => Some(i64::from(v)),
                _ => None,
            })
            .sum();

        let results = table
            .scan_aggregate(
                &snapshot,
                &clog,
                TransactionId::INVALID,
                &[
                    HeapAggregate::CountStar,
                    HeapAggregate::CountColumn(1),
                    HeapAggregate::Sum(1),
                ],
            )
            .unwrap();
        assert_eq!(results[0], Datum::Int8(expected_count));
        assert_eq!(results[1], Datum::Int8(expected_non_null));
        assert_eq!(results[2], Datum::Int8(expected_sum));
    }

    #[test]
    fn aggregate_scan_hides_uncommitted_and_aborted() {
        let dir = TempDir::new("heap_agg_vis");
        let table = table(&dir);
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (12, TransactionStatus::Aborted),
        ]);
        for raw in [10u32, 11, 12] {
            table
                .insert(
                    HeapTupleHeader::new(xid(raw), cid(0)),
                    &[Datum::Int4(raw as i32)],
                )
                .unwrap();
        }
        let results = table
            .scan_aggregate(
                &snapshot(5, 100, &[], 0),
                &clog,
                TransactionId::INVALID,
                &[HeapAggregate::CountStar, HeapAggregate::Sum(0)],
            )
            .unwrap();
        assert_eq!(results[0], Datum::Int8(1));
        assert_eq!(results[1], Datum::Int8(10));
    }

    #[test]
    fn aggregate_scan_follows_hot_update_redirect() {
        let dir = TempDir::new("heap_agg_hot");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1), Datum::Int4(100)]);
        let new_tid = table
            .update(tid, xid(20), cid(1), &[Datum::Int4(1), Datum::Int4(250)])
            .unwrap();
        assert_eq!(new_tid.block(), tid.block());
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();

        let results = table
            .scan_aggregate(
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &[
                    HeapAggregate::CountStar,
                    HeapAggregate::Sum(1),
                    HeapAggregate::CountColumn(1),
                ],
            )
            .unwrap();
        assert_eq!(results[0], Datum::Int8(1));
        assert_eq!(results[1], Datum::Int8(250));
        assert_eq!(results[2], Datum::Int8(1));
    }

    #[test]
    fn aggregate_scan_old_snapshot_reads_preserved_version() {
        let dir = TempDir::new("heap_agg_old_snap");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(7)]);
        let old_snapshot = snapshot(5, 20, &[], 0);
        table
            .update(tid, xid(20), cid(1), &[Datum::Int4(99)])
            .unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();

        let old = table
            .scan_aggregate(
                &old_snapshot,
                &clog,
                TransactionId::INVALID,
                &[HeapAggregate::CountStar, HeapAggregate::Sum(0)],
            )
            .unwrap();
        assert_eq!(old, vec![Datum::Int8(1), Datum::Int8(7)]);

        let current = table
            .scan_aggregate(
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &[HeapAggregate::CountStar, HeapAggregate::Sum(0)],
            )
            .unwrap();
        assert_eq!(current, vec![Datum::Int8(1), Datum::Int8(99)]);
    }

    #[test]
    fn aggregate_scan_skips_unprojected_toast_column() {
        let dir = TempDir::new("heap_agg_toast");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let payload = "x".repeat(4096);
        for (index, value) in [10i32, 20, 30].into_iter().enumerate() {
            insert(
                &mut table,
                &mut clog,
                10 + index as u32,
                &[Datum::Int4(value), Datum::Text(payload.clone())],
            );
        }
        let results = table
            .scan_aggregate(
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &[HeapAggregate::CountStar, HeapAggregate::Sum(0)],
            )
            .unwrap();
        assert_eq!(results[0], Datum::Int8(3));
        assert_eq!(results[1], Datum::Int8(60));
    }

    #[test]
    fn aggregate_scan_rejects_non_numeric_sum() {
        let dir = TempDir::new("heap_agg_bad_type");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(
            &mut table,
            &mut clog,
            10,
            &[Datum::Text("not a number".into())],
        );
        let error = table
            .scan_aggregate(
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &[HeapAggregate::Sum(0)],
            )
            .unwrap_err();
        assert!(matches!(
            error,
            AggregateScanError::UnsupportedColumn { column: 0, .. }
        ));
    }

    #[test]
    fn corrupt_page_is_rejected() {
        let dir = TempDir::new("heap_corrupt_page");
        let path = dir.join("heap");
        {
            let mut table = HeapTable::create(&path).unwrap();
            let mut clog = Clog::in_memory();
            insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        }
        let mut relation = RelationFile::open(&path).unwrap();
        let mut page = Page::new();
        page.as_bytes_mut().fill(0xFF);
        relation.write_block(0, &page).unwrap();
        let table = HeapTable::open(&path).unwrap();
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        assert!(matches!(
            table.scan(&visible_snapshot(), &clog, TransactionId::INVALID),
            Err(HeapError::Storage(_))
        ));
    }

    #[test]
    fn corrupt_tuple_is_rejected() {
        let dir = TempDir::new("heap_corrupt_tuple");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let mut page = table.main.read(0).unwrap();
        crate::page::with_item_mut(&mut page, 0, |bytes| {
            bytes[0] = 0xFF;
            Ok(())
        })
        .unwrap();
        table.main.write(0, &page).unwrap();
        assert!(matches!(
            table.scan(&visible_snapshot(), &clog, TransactionId::INVALID),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn wal_page_images_are_logged_before_writes() {
        let dir = TempDir::new("heap_wal");
        let wal_dir = dir.join("wal");
        let path = dir.join("heap");
        {
            let mut table = HeapTable::create(&path).unwrap();
            table.enable_wal(&wal_dir).unwrap();
            let mut clog = Clog::in_memory();
            insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
            assert!(table.wal_write_lsn().is_some());
        }
        let mut reader = WalReader::open(
            &wal_dir,
            TimelineId::FIRST,
            rusty_wal::DEFAULT_SEGMENT_SIZE,
            Lsn::ZERO,
        )
        .unwrap();
        let mut images = 0;
        while let Some(record) = reader.next_record().unwrap() {
            if record.rmid == PAGE_IMAGE_RMID {
                let image = PageImage::decode(&record.payload).unwrap();
                assert_eq!(image.block, 0);
                assert_eq!(image.page.len(), rusty_storage::PAGE_SIZE);
                images += 1;
            }
        }
        assert!(images >= 1, "at least one page image must be logged");
    }

    #[test]
    fn wal_is_optional() {
        let dir = TempDir::new("heap_no_wal");
        let table = table(&dir);
        assert_eq!(table.wal_write_lsn(), None);
    }

    #[test]
    fn tid_display_is_postgresql_style() {
        assert_eq!(Tid::new(3, 7).to_string(), "(3, 7)");
        assert_eq!(Tid::new(3, 7).block(), 3);
        assert_eq!(Tid::new(3, 7).offset(), 7);
    }

    #[test]
    fn datums_compare_within_a_type() {
        assert_eq!(
            compare_datums(&Datum::Int4(1), &Datum::Int4(2)),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_datums(&Datum::Text("b".into()), &Datum::Text("a".into())),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_datums(&Datum::Int4(1), &Datum::Text("1".into())),
            None
        );
        assert_eq!(
            compare_datums(&Datum::Float8(1.0), &Datum::Float8(f64::NAN)),
            None
        );
    }

    #[test]
    fn page_with_redirect_stub_scans_the_target_once() {
        let dir = TempDir::new("heap_redirect");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let mut page = table.main.read(tid.block()).unwrap();
        let second = page
            .insert_item(
                &crate::tuple::encode_tuple(
                    &HeapTupleHeader::new(xid(11), cid(0)),
                    &[Datum::Int4(2)],
                )
                .unwrap(),
            )
            .unwrap();
        crate::page::redirect_item(&mut page, 0, second).unwrap();
        table.main.write(tid.block(), &page).unwrap();
        clog.set_status(xid(11), TransactionStatus::Committed)
            .unwrap();
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, vec![Datum::Int4(2)]);
    }

    #[test]
    fn insert_after_vacuum_reuses_space() {
        let dir = TempDir::new("heap_reuse");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        for index in 0..20u32 {
            insert(
                &mut table,
                &mut clog,
                10 + index,
                &[Datum::Text("x".repeat(500))],
            );
        }
        let first = Tid::new(0, 0);
        table.delete(first, xid(500), cid(1)).unwrap();
        clog.set_status(xid(500), TransactionStatus::Committed)
            .unwrap();
        table
            .vacuum(
                &FreezeHorizon::new(xid(600), xid(550)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let tid = table
            .insert(
                HeapTupleHeader::new(xid(600), cid(0)),
                &[Datum::Text("y".repeat(500))],
            )
            .unwrap();
        assert_eq!(tid.block(), 0, "vacuum made block 0 reusable");
    }

    #[test]
    fn item_flags_stay_normal_after_insert() {
        let dir = TempDir::new("heap_flags");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let page = table.main.read(tid.block()).unwrap();
        let id: ItemId = page.item_id(usize::from(tid.offset())).unwrap();
        assert_eq!(id.flags(), LP_NORMAL);
        assert!(id.length() as usize <= MAX_ITEM_SIZE);
    }

    fn committed_clog(xids: impl IntoIterator<Item = u32>) -> Clog {
        let clog = Clog::in_memory();
        for raw in xids {
            clog.set_status(xid(raw), TransactionStatus::Committed)
                .unwrap();
        }
        clog
    }

    fn all_pages(table: &HeapTable) -> Vec<Vec<u8>> {
        (0..table.nblocks())
            .map(|block| table.main.read(block).unwrap().as_bytes().to_vec())
            .collect()
    }

    fn pages_crc(pages: &[Vec<u8>]) -> u32 {
        let mut bytes = Vec::new();
        for page in pages {
            bytes.extend_from_slice(page);
        }
        rusty_storage::crc32c(&bytes)
    }

    fn replay_heap_wal(wal_dir: &std::path::Path, table: &std::sync::Arc<HeapTable>) {
        use rusty_wal::ResourceManager;
        let mut redo = crate::wal::HeapRedo::new(std::sync::Arc::clone(table));
        let mut reader = WalReader::open(
            wal_dir,
            TimelineId::FIRST,
            rusty_wal::DEFAULT_SEGMENT_SIZE,
            Lsn::ZERO,
        )
        .unwrap();
        while let Some(record) = reader.next_record().unwrap() {
            if record.rmid == crate::wal::HEAP_RMID {
                redo.redo(&record).unwrap();
            }
        }
    }

    /// Replays a relation WAL exactly like the server does during crash
    /// recovery: heap delta records and full-page images in log order.
    /// Returns `(heap records applied, page images applied)`.
    fn replay_heap_wal_full(
        wal_dir: &std::path::Path,
        table: &std::sync::Arc<HeapTable>,
    ) -> (usize, usize) {
        use rusty_wal::ResourceManager;
        let mut heap_redo = crate::wal::HeapRedo::new(std::sync::Arc::clone(table));
        let mut image_redo = crate::wal::HeapPageImageRedo::new(std::sync::Arc::clone(table));
        let mut reader = WalReader::open(
            wal_dir,
            TimelineId::FIRST,
            rusty_wal::DEFAULT_SEGMENT_SIZE,
            Lsn::ZERO,
        )
        .unwrap();
        let mut heap_records = 0;
        let mut images = 0;
        while let Some(record) = reader.next_record().unwrap() {
            match record.rmid {
                crate::wal::HEAP_RMID => {
                    heap_redo.redo(&record).unwrap();
                    heap_records += 1;
                }
                PAGE_IMAGE_RMID => {
                    image_redo.redo(&record).unwrap();
                    images += 1;
                }
                _ => {}
            }
        }
        (heap_records, images)
    }

    #[test]
    fn hot_update_creates_a_redirect_and_history() {
        let dir = TempDir::new("heap_hot_redirect");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let new = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        assert_eq!(new.block(), root.block());
        let page = table.main.read(root.block()).unwrap();
        assert_eq!(
            page.item_id(usize::from(root.offset())).unwrap().flags(),
            LP_REDIRECT
        );
        let chain = redirect_chain(&page, usize::from(root.offset()))
            .unwrap()
            .unwrap();
        assert_eq!(chain.final_index, usize::from(new.offset()));
        assert_eq!(chain.history.len(), 1);
        assert_eq!(page.item_id(chain.history[0]).unwrap().flags(), LP_NORMAL);
    }

    #[test]
    fn hot_index_lookup_serves_both_snapshots() {
        let dir = TempDir::new("heap_hot_lookup");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        let old_snapshot = snapshot(5, 20, &[], 0);
        let old = table
            .fetch_visible(root, &old_snapshot, &clog, TransactionId::INVALID)
            .unwrap()
            .unwrap();
        assert_eq!(old.values, vec![Datum::Int4(1)]);
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let new = table
            .fetch_visible(root, &visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap()
            .unwrap();
        assert_eq!(new.values, vec![Datum::Int4(2)]);
        assert_eq!(new.tid.block(), root.block());
    }

    #[test]
    fn sequential_scan_after_hot_update_returns_one_row() {
        let dir = TempDir::new("heap_hot_scan");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        let old_rows = table
            .scan(&snapshot(5, 20, &[], 0), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(old_rows.len(), 1);
        assert_eq!(old_rows[0].values, vec![Datum::Int4(1)]);
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let new_rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(new_rows.len(), 1);
        assert_eq!(new_rows[0].values, vec![Datum::Int4(2)]);
    }

    #[test]
    fn two_hot_updates_form_one_chain() {
        let dir = TempDir::new("heap_hot_chain");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let first = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        let second = table
            .update(first, xid(30), cid(2), &[Datum::Int4(3)])
            .unwrap();
        let page = table.main.read(root.block()).unwrap();
        let chain = redirect_chain(&page, usize::from(root.offset()))
            .unwrap()
            .unwrap();
        assert_eq!(chain.final_index, usize::from(second.offset()));
        assert_eq!(chain.history.len(), 2);
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        clog.set_status(xid(30), TransactionStatus::Committed)
            .unwrap();
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, vec![Datum::Int4(3)]);
    }

    #[test]
    fn vacuum_prunes_hot_history_and_keeps_the_index_entry() {
        let dir = TempDir::new("heap_hot_vacuum");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let before = table.free_space(0);
        let stats = table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        assert!(stats.tuples_removed >= 1);
        let page = table.main.read(0).unwrap();
        let chain = redirect_chain(&page, usize::from(root.offset()))
            .unwrap()
            .unwrap();
        assert!(chain.history.is_empty(), "history version was pruned");
        assert!(table.free_space(0) > before, "space returned to the FSM");
        let row = table
            .fetch_visible(root, &visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap()
            .unwrap();
        assert_eq!(row.values, vec![Datum::Int4(2)]);
    }

    #[test]
    fn vacuum_removes_a_redirect_whose_target_is_dead() {
        let dir = TempDir::new("heap_hot_redirect_dead");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let new = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        table.delete(new, xid(30), cid(2)).unwrap();
        clog.set_status(xid(30), TransactionStatus::Committed)
            .unwrap();
        table
            .vacuum(
                &FreezeHorizon::new(xid(200), xid(150)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        assert!(
            table
                .fetch_visible(root, &visible_snapshot(), &clog, TransactionId::INVALID)
                .unwrap()
                .is_none()
        );
        let page = table.main.read(0).unwrap();
        assert_eq!(page.item_count(), 0);
    }

    #[test]
    fn shared_heap_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<HeapTable>();
        let dir = TempDir::new("heap_send_sync");
        let shared = HeapTable::with_shared_create(dir.join("heap")).unwrap();
        assert_eq!(shared.nblocks(), 0);
        let owned = HeapTable::open(dir.join("heap")).unwrap();
        let shared_again = owned.into_shared();
        assert_eq!(shared_again.nblocks(), 0);
    }

    #[test]
    fn concurrent_inserts_produce_unique_tids() {
        use std::collections::HashSet;
        use std::sync::Arc;
        let dir = TempDir::new("heap_concurrent_insert");
        let table = Arc::new(table(&dir));
        let mut handles = Vec::new();
        for thread in 0..8u32 {
            let table = Arc::clone(&table);
            handles.push(std::thread::spawn(move || {
                for row in 0..50u32 {
                    let raw = 1000 + thread * 50 + row;
                    table
                        .insert(
                            HeapTupleHeader::new(xid(raw), cid(0)),
                            &[Datum::Int4(thread as i32), Datum::Int4(row as i32)],
                        )
                        .unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let clog = committed_clog(1000..1400);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 400);
        let tids: HashSet<_> = rows.iter().map(|row| row.tid).collect();
        assert_eq!(tids.len(), 400);
        let pairs: HashSet<_> = rows
            .iter()
            .map(|row| match (&row.values[0], &row.values[1]) {
                (Datum::Int4(a), Datum::Int4(b)) => (*a, *b),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(pairs.len(), 400);
    }

    #[test]
    fn concurrent_readers_and_writers_make_progress() {
        use std::collections::HashSet;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        let dir = TempDir::new("heap_concurrent_rw");
        let table = Arc::new(table(&dir));
        let done = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let table = Arc::clone(&table);
            let done = Arc::clone(&done);
            readers.push(std::thread::spawn(move || {
                let clog = committed_clog(2000..2400);
                let snapshot = visible_snapshot();
                while !done.load(AtomicOrdering::Relaxed) {
                    let rows = table
                        .scan(&snapshot, &clog, TransactionId::INVALID)
                        .unwrap();
                    let tids: HashSet<_> = rows.iter().map(|row| row.tid).collect();
                    assert_eq!(tids.len(), rows.len(), "a scan returned a duplicate tid");
                    std::thread::yield_now();
                }
            }));
        }
        let mut writers = Vec::new();
        for thread in 0..4u32 {
            let table = Arc::clone(&table);
            writers.push(std::thread::spawn(move || {
                for row in 0..25u32 {
                    let raw = 2000 + thread * 25 + row;
                    table
                        .insert(
                            HeapTupleHeader::new(xid(raw), cid(0)),
                            &[Datum::Int4(thread as i32)],
                        )
                        .unwrap();
                }
            }));
        }
        for handle in writers {
            handle.join().unwrap();
        }
        done.store(true, AtomicOrdering::Relaxed);
        for handle in readers {
            handle.join().unwrap();
        }
        let rows = table
            .scan(
                &visible_snapshot(),
                &committed_clog(2000..2100),
                TransactionId::INVALID,
            )
            .unwrap();
        assert_eq!(rows.len(), 100);
    }

    #[test]
    fn wal_logs_tuple_records() {
        use crate::wal::{HEAP_RMID, HeapRecord, HeapRecordKind};
        let dir = TempDir::new("heap_wal_records");
        let wal_dir = dir.join("wal");
        let mut table = table(&dir);
        table.enable_wal(&wal_dir).unwrap();
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let new = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        table.delete(new, xid(30), cid(2)).unwrap();
        drop(table);
        let mut reader = WalReader::open(
            &wal_dir,
            TimelineId::FIRST,
            rusty_wal::DEFAULT_SEGMENT_SIZE,
            Lsn::ZERO,
        )
        .unwrap();
        let mut kinds = Vec::new();
        while let Some(record) = reader.next_record().unwrap() {
            if record.rmid == HEAP_RMID {
                kinds.push(HeapRecord::decode(&record.payload).unwrap().kind);
            }
        }
        assert!(kinds.contains(&HeapRecordKind::Insert));
        assert!(kinds.contains(&HeapRecordKind::UpdateHot));
        assert!(kinds.contains(&HeapRecordKind::MarkDeleted));
    }

    #[test]
    fn page_lsn_matches_the_last_heap_record() {
        use crate::wal::HEAP_RMID;
        let dir = TempDir::new("heap_page_lsn");
        let wal_dir = dir.join("wal");
        let mut table = table(&dir);
        table.enable_wal(&wal_dir).unwrap();
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let page_lsn = table.main.read(0).unwrap().lsn();
        let mut reader = WalReader::open(
            &wal_dir,
            TimelineId::FIRST,
            rusty_wal::DEFAULT_SEGMENT_SIZE,
            Lsn::ZERO,
        )
        .unwrap();
        let mut last = 0;
        while let Some(record) = reader.next_record().unwrap() {
            if record.rmid == HEAP_RMID {
                last = record.lsn.as_u64();
            }
        }
        assert_eq!(page_lsn, last);
    }

    #[test]
    fn wal_replay_reproduces_heap_bytes() {
        let dir = TempDir::new("heap_wal_replay");
        let wal_dir = dir.join("wal");
        let path = dir.join("heap");
        let mut table = HeapTable::create(&path).unwrap();
        table.enable_wal(&wal_dir).unwrap();
        let mut clog = Clog::in_memory();
        for index in 0..6u32 {
            insert(
                &mut table,
                &mut clog,
                10 + index,
                &[Datum::Int4(index as i32), Datum::Text(format!("v{index}"))],
            );
        }
        let original = all_pages(&table);
        let original_crc = pages_crc(&original);
        drop(table);

        let replay_path = dir.join("replay");
        let replay = std::sync::Arc::new(HeapTable::create(&replay_path).unwrap());
        replay_heap_wal(&wal_dir, &replay);
        let replayed = all_pages(&replay);
        assert_eq!(replayed, original, "replay must reproduce every page");
        assert_eq!(pages_crc(&replayed), original_crc);

        // Replaying the same WAL again must not change anything.
        replay_heap_wal(&wal_dir, &replay);
        assert_eq!(all_pages(&replay), original);
    }

    #[test]
    fn wal_redo_replays_update_and_delete() {
        let dir = TempDir::new("heap_wal_replay_dml");
        let wal_dir = dir.join("wal");
        let mut table = HeapTable::create(dir.join("heap")).unwrap();
        table.enable_wal(&wal_dir).unwrap();
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let new = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        table.delete(new, xid(30), cid(2)).unwrap();
        let original = all_pages(&table);
        drop(table);

        let replay = std::sync::Arc::new(HeapTable::create(dir.join("replay")).unwrap());
        replay_heap_wal(&wal_dir, &replay);
        assert_eq!(all_pages(&replay), original);
    }

    #[test]
    fn crash_simulation_replays_unflushed_pages() {
        let dir = TempDir::new("heap_crash");
        let wal_dir = dir.join("wal");
        let path = dir.join("heap");
        let mut table = HeapTable::create(&path).unwrap();
        table.enable_wal(&wal_dir).unwrap();
        let mut clog = Clog::in_memory();
        for index in 0..4u32 {
            insert(
                &mut table,
                &mut clog,
                10 + index,
                &[Datum::Int4(index as i32)],
            );
        }
        drop(table);

        // Simulate a crash that lost every data page: the relation is gone
        // while the WAL survived.
        RelationFile::create(&path).unwrap();

        let table = std::sync::Arc::new(HeapTable::open(&path).unwrap());
        assert_eq!(table.nblocks(), 0);
        replay_heap_wal(&wal_dir, &table);
        let clog = committed_clog(10..14);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 4);
        let values: Vec<i32> = rows
            .iter()
            .map(|row| match &row.values[0] {
                Datum::Int4(value) => *value,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(values, vec![0, 1, 2, 3]);
    }

    fn count_page_images_by_block(wal_dir: &std::path::Path) -> BTreeMap<u32, usize> {
        let mut reader = WalReader::open(
            wal_dir,
            TimelineId::FIRST,
            rusty_wal::DEFAULT_SEGMENT_SIZE,
            Lsn::ZERO,
        )
        .unwrap();
        let mut counts = BTreeMap::new();
        while let Some(record) = reader.next_record().unwrap() {
            if record.rmid == PAGE_IMAGE_RMID {
                let image = PageImage::decode(&record.payload).unwrap();
                *counts.entry(image.block).or_default() += 1;
            }
        }
        counts
    }

    #[test]
    fn delete_batch_groups_by_page_and_counts_changes() {
        let dir = TempDir::new("heap_delete_batch");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let mut tids = Vec::new();
        for id in 0..40i32 {
            tids.push(insert(&mut table, &mut clog, 10, &[Datum::Int4(id)]));
        }

        let deleted = table.delete_batch(&tids[0..30], xid(20), cid(1)).unwrap();
        assert_eq!(deleted, 30);

        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        let mut values: Vec<i32> = rows
            .iter()
            .map(|row| match &row.values[0] {
                Datum::Int4(value) => *value,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        values.sort_unstable();
        assert_eq!(values, (30..40).collect::<Vec<_>>());

        let deleted_again = table.delete_batch(&tids[0..30], xid(20), cid(1)).unwrap();
        assert_eq!(deleted_again, 0);
    }

    #[test]
    fn delete_batch_wal_replays_first_change_image_and_all_deletes() {
        let dir = TempDir::new("heap_delete_batch_wal");
        let wal_dir = dir.join("wal");
        let table = std::sync::Arc::new(HeapTable::create(dir.join("heap")).unwrap());
        let mut tids = Vec::new();
        for id in 0..200i32 {
            tids.push(
                table
                    .insert(HeapTupleHeader::new(xid(100), cid(0)), &[Datum::Int4(id)])
                    .unwrap(),
            );
        }

        table.enable_wal(&wal_dir).unwrap();
        let mut requested: Vec<Tid> = tids.iter().step_by(20).take(10).copied().collect();
        requested.reverse();
        let touched_blocks: BTreeSet<u32> = requested.iter().map(|tid| tid.block()).collect();
        assert!(touched_blocks.len() > 1);
        requested.push(requested[0]);
        assert_eq!(
            table.delete_batch(&requested, xid(200), cid(1)).unwrap(),
            10
        );
        table.flush_wal().unwrap();

        let recovered = std::sync::Arc::new(HeapTable::create(dir.join("recovered")).unwrap());
        for id in 0..200i32 {
            recovered
                .insert(HeapTupleHeader::new(xid(100), cid(0)), &[Datum::Int4(id)])
                .unwrap();
        }
        let (records, images) = replay_heap_wal_full(&wal_dir, &recovered);
        assert_eq!(records, touched_blocks.len());
        assert!(records < 10);
        assert_eq!(images, touched_blocks.len());
        let mut reader = WalReader::open(
            &wal_dir,
            TimelineId::FIRST,
            rusty_wal::DEFAULT_SEGMENT_SIZE,
            Lsn::ZERO,
        )
        .unwrap();
        let mut heap_payload_bytes = 0usize;
        while let Some(record) = reader.next_record().unwrap() {
            if record.rmid == crate::wal::HEAP_RMID {
                heap_payload_bytes += record.payload.len();
            }
        }
        let single_delete_bytes = crate::wal::HeapRecord::mark_deleted(0, 0, 200, 200, 1)
            .encode()
            .unwrap()
            .len();
        assert!(
            heap_payload_bytes < single_delete_bytes * 10,
            "multi-delete payloads used {heap_payload_bytes} bytes"
        );
        let image_counts = count_page_images_by_block(&wal_dir);
        assert_eq!(image_counts.len(), touched_blocks.len());
        for block in touched_blocks {
            assert_eq!(image_counts.get(&block), Some(&1));
            assert_eq!(
                table.main.read(block).unwrap().as_bytes(),
                recovered.main.read(block).unwrap().as_bytes()
            );
        }
    }

    #[test]
    fn full_page_image_is_logged_once_per_block_per_wal_generation() {
        let dir = TempDir::new("heap_fpw_once");
        let wal_dir = dir.join("wal");
        let table = HeapTable::create(dir.join("heap")).unwrap();
        table.enable_wal(&wal_dir).unwrap();

        // Small rows pack into the first pages; repeated changes to the same
        // blocks must not emit another image.
        let mut tids = Vec::new();
        for id in 0..40i32 {
            let tid = table
                .insert(
                    HeapTupleHeader::new(xid(100), cid(0)),
                    &[Datum::Int4(id)],
                )
                .unwrap();
            tids.push(tid);
        }
        for (index, tid) in tids.iter().copied().enumerate().take(10) {
            table
                .update(
                    tid,
                    xid(200),
                    cid(1),
                    &[Datum::Int4(index as i32 + 1000)],
                )
                .unwrap();
        }
        for tid in tids.iter().copied().skip(20).take(10) {
            table.delete(tid, xid(300), cid(2)).unwrap();
        }
        table.flush_wal().unwrap();

        let images = count_page_images_by_block(&wal_dir);
        assert!(!images.is_empty(), "the first touch must log an image");
        for (block, count) in &images {
            assert_eq!(
                *count, 1,
                "block {block} logged {count} images, expected exactly one"
            );
        }
        assert_eq!(
            images.len(),
            table.nblocks() as usize,
            "every touched block images once"
        );

        // Re-enabling WAL starts a new generation and rearms imaging.
        let wal_dir_two = dir.join("wal2");
        table.enable_wal(&wal_dir_two).unwrap();
        table
            .insert(
                HeapTupleHeader::new(xid(400), cid(0)),
                &[Datum::Int4(1)],
            )
            .unwrap();
        table.flush_wal().unwrap();
        let images_two = count_page_images_by_block(&wal_dir_two);
        assert_eq!(images_two.get(&0), Some(&1));
    }

    #[test]
    fn wal_records_append_without_flush_and_commit_flush_covers_all() {
        let dir = TempDir::new("heap_commit_flush");
        let wal_dir = dir.join("wal");
        let table = HeapTable::create(dir.join("heap")).unwrap();
        table.enable_wal(&wal_dir).unwrap();
        for id in 0..20i32 {
            table
                .insert(
                    HeapTupleHeader::new(xid(100), cid(0)),
                    &[Datum::Int4(id)],
                )
                .unwrap();
        }
        assert!(table.wal_write_lsn().unwrap().as_u64() > 0);
        assert_eq!(table.wal_flushed_lsn(), Some(Lsn::ZERO));

        let flushed = table.flush_wal().unwrap().unwrap();
        assert_eq!(flushed, table.wal_write_lsn().unwrap());
        assert_eq!(
            table.wal_flushed_lsn(),
            Some(table.wal_write_lsn().unwrap())
        );
        // A second flush has nothing left to sync and reports the same LSN.
        assert_eq!(table.flush_wal().unwrap().unwrap(), flushed);
    }

    #[test]
    fn crash_batch_recovers_committed_insert_update_delete() {
        let dir = TempDir::new("heap_crash_batch");
        let wal_dir = dir.join("wal");
        let path = dir.join("heap");
        let row_count = 120i32;
        let mut expected: BTreeMap<i32, String> = BTreeMap::new();
        {
            let table = HeapTable::create(&path).unwrap();
            table.enable_wal(&wal_dir).unwrap();
            let mut tids: BTreeMap<i32, Tid> = BTreeMap::new();
            for id in 0..row_count {
                let text = format!("value-{id:04}-padding");
                let tid = table
                    .insert(
                        HeapTupleHeader::new(xid(100), cid(0)),
                        &[Datum::Int4(id), Datum::Text(text.clone())],
                    )
                    .unwrap();
                tids.insert(id, tid);
                expected.insert(id, text);
            }
            for id in 20..40i32 {
                let text = format!("updated-{id:04}");
                table
                    .update(
                        tids[&id],
                        xid(200),
                        cid(1),
                        &[Datum::Int4(id), Datum::Text(text.clone())],
                    )
                    .unwrap();
                expected.insert(id, text);
            }
            for id in 60..80i32 {
                table.delete(tids[&id], xid(300), cid(2)).unwrap();
                expected.remove(&id);
            }
            // The commit barrier flushes the whole batch exactly once.
            table.flush_wal().unwrap();
        }

        // Simulate a crash that lost every data page while WAL survived.
        RelationFile::create(&path).unwrap();
        let recovered = std::sync::Arc::new(HeapTable::open(&path).unwrap());
        assert_eq!(recovered.nblocks(), 0);
        let (heap_records, images) = replay_heap_wal_full(&wal_dir, &recovered);
        assert!(heap_records >= row_count as usize);
        assert!(images >= 1);
        assert!(images <= recovered.nblocks() as usize);

        // Every recovered page validates: no torn or partially applied state.
        for block in 0..recovered.nblocks() {
            recovered.read_main(block).unwrap().validate().unwrap();
        }

        let clog = clog_with(&[
            (100, TransactionStatus::Committed),
            (200, TransactionStatus::Committed),
            (300, TransactionStatus::Committed),
        ]);
        let scan = || {
            recovered
                .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
                .unwrap()
        };
        let rows = scan();
        assert_eq!(rows.len(), expected.len());
        let mut seen: BTreeMap<i32, String> = BTreeMap::new();
        let mut tids = std::collections::HashSet::new();
        for row in &rows {
            let id = match &row.values[0] {
                Datum::Int4(value) => *value,
                other => panic!("unexpected id datum {other:?}"),
            };
            let text = match &row.values[1] {
                Datum::Text(value) => value.clone(),
                other => panic!("unexpected text datum {other:?}"),
            };
            assert!(tids.insert(row.tid), "duplicate tid {}", row.tid);
            seen.insert(id, text);
        }
        assert_eq!(seen, expected);

        // Replaying the same WAL again converges to the identical state.
        let pages_before = all_pages(&recovered);
        replay_heap_wal_full(&wal_dir, &recovered);
        assert_eq!(all_pages(&recovered), pages_before);
        assert_eq!(scan().len(), expected.len());
    }

    #[test]
    fn crash_batch_rollback_leaves_no_rows() {
        // An aborted transaction's batch is replayed physically but hidden by
        // the aborted clog status.
        let dir = TempDir::new("heap_crash_rollback");
        let wal_dir = dir.join("wal");
        let path = dir.join("heap");
        {
            let table = HeapTable::create(&path).unwrap();
            table.enable_wal(&wal_dir).unwrap();
            for id in 0..40i32 {
                table
                    .insert(
                        HeapTupleHeader::new(xid(410), cid(0)),
                        &[Datum::Int4(id)],
                    )
                    .unwrap();
            }
            table.flush_wal().unwrap();
        }
        RelationFile::create(&path).unwrap();
        let recovered = std::sync::Arc::new(HeapTable::open(&path).unwrap());
        replay_heap_wal_full(&wal_dir, &recovered);
        let clog = clog_with(&[(410, TransactionStatus::Aborted)]);
        let rows = recovered
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert!(rows.is_empty(), "aborted batch must not survive recovery");

        // Savepoint rollback physically rewrites xmin to an aborted undo xid;
        // the forced undo images must survive the crash and keep rows hidden.
        let dir_two = TempDir::new("heap_crash_savepoint_undo");
        let wal_dir_two = dir_two.join("wal");
        let path_two = dir_two.join("heap");
        {
            let table = HeapTable::create(&path_two).unwrap();
            table.enable_wal(&wal_dir_two).unwrap();
            let mut tids = Vec::new();
            for id in 0..12i32 {
                let tid = table
                    .insert(
                        HeapTupleHeader::new(xid(420), cid(0)),
                        &[Datum::Int4(id)],
                    )
                    .unwrap();
                tids.push(tid);
            }
            for tid in tids {
                table.abort_version_family(tid, xid(421)).unwrap();
            }
            table.flush_wal().unwrap();
        }
        RelationFile::create(&path_two).unwrap();
        let recovered = std::sync::Arc::new(HeapTable::open(&path_two).unwrap());
        replay_heap_wal_full(&wal_dir_two, &recovered);
        let clog = clog_with(&[
            (420, TransactionStatus::Committed),
            (421, TransactionStatus::Aborted),
        ]);
        let rows = recovered
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert!(
            rows.is_empty(),
            "savepoint-undone rows must stay hidden after recovery"
        );
    }

    #[derive(Debug, Clone, PartialEq)]
    enum IndexEvent {
        Insert(Tid),
        Delete(Tid),
        Update {
            old: Tid,
            new: Tid,
            columns: Vec<usize>,
            hot: bool,
        },
    }

    struct RecordingIndex {
        events: std::sync::Arc<std::sync::Mutex<Vec<IndexEvent>>>,
    }

    impl super::IndexMaintenance for RecordingIndex {
        fn on_insert(&mut self, tid: Tid, _values: &[Datum]) {
            self.events.lock().unwrap().push(IndexEvent::Insert(tid));
        }

        fn on_delete(&mut self, tid: Tid) {
            self.events.lock().unwrap().push(IndexEvent::Delete(tid));
        }

        fn on_update(&mut self, old: Tid, new: Tid, updated_columns: &[usize], hot: bool) {
            self.events.lock().unwrap().push(IndexEvent::Update {
                old,
                new,
                columns: updated_columns.to_vec(),
                hot,
            });
        }
    }

    #[test]
    fn index_callbacks_fire_for_insert_hot_update_and_delete() {
        let dir = TempDir::new("heap_index_callbacks");
        let mut table = table(&dir);
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        table.set_index_maintenance(Some(Box::new(RecordingIndex {
            events: std::sync::Arc::clone(&events),
        })));
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let new = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        table.delete(new, xid(30), cid(2)).unwrap();
        let events = events.lock().unwrap();
        assert_eq!(events[0], IndexEvent::Insert(root));
        match &events[1] {
            IndexEvent::Update {
                old,
                new: linked,
                columns,
                hot,
            } => {
                assert_eq!((*old, *linked), (root, new));
                assert_eq!(columns, &vec![0]);
                assert!(*hot);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(events[2], IndexEvent::Delete(new));
    }

    #[test]
    fn index_callbacks_report_a_non_hot_update() {
        let dir = TempDir::new("heap_index_non_hot");
        let mut table = table(&dir);
        table.set_toast_threshold(usize::MAX);
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        table.set_index_maintenance(Some(Box::new(RecordingIndex {
            events: std::sync::Arc::clone(&events),
        })));
        let mut clog = Clog::in_memory();
        let big = Datum::Text("x".repeat(6000));
        let root = insert(&mut table, &mut clog, 10, std::slice::from_ref(&big));
        table.update(root, xid(20), cid(1), &[big]).unwrap();
        let events = events.lock().unwrap();
        match &events[1] {
            IndexEvent::Update { hot, .. } => assert!(!*hot),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn multi_version_chain_serves_old_mid_and_new_snapshots() {
        let dir = TempDir::new("heap_multiversion");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let first = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        table
            .update(first, xid(30), cid(2), &[Datum::Int4(3)])
            .unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();

        let old = table
            .fetch_visible(
                root,
                &snapshot(5, 20, &[], 0),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap()
            .unwrap();
        assert_eq!(old.values, vec![Datum::Int4(1)]);

        let mid = table
            .fetch_visible(
                root,
                &snapshot(5, 30, &[], 0),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap()
            .unwrap();
        assert_eq!(mid.values, vec![Datum::Int4(2)]);

        clog.set_status(xid(30), TransactionStatus::Committed)
            .unwrap();
        let new = table
            .fetch_visible(root, &visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap()
            .unwrap();
        assert_eq!(new.values, vec![Datum::Int4(3)]);
    }

    #[test]
    fn t_ctid_links_every_version_of_a_hot_chain() {
        let dir = TempDir::new("heap_t_ctid");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let first = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        let second = table
            .update(first, xid(30), cid(2), &[Datum::Int4(3)])
            .unwrap();
        let page = table.main.read(0).unwrap();
        let chain = redirect_chain(&page, usize::from(root.offset()))
            .unwrap()
            .unwrap();
        assert_eq!(chain.history.len(), 2);
        assert_eq!(chain.final_index, usize::from(second.offset()));
        let h1 = chain.history[0];
        let h2 = chain.history[1];
        assert_eq!(
            crate::tuple::tuple_ctid(page.get_item(h1).unwrap()).unwrap(),
            Some((0, h2 as u16))
        );
        assert_eq!(
            crate::tuple::tuple_ctid(page.get_item(h2).unwrap()).unwrap(),
            Some((0, chain.final_index as u16))
        );
        assert_eq!(
            crate::tuple::tuple_ctid(page.get_item(chain.final_index).unwrap()).unwrap(),
            None
        );
    }

    #[test]
    fn vacuum_collapses_a_two_level_hot_chain() {
        let dir = TempDir::new("heap_collapse");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let first = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        table
            .update(first, xid(30), cid(2), &[Datum::Int4(3)])
            .unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        clog.set_status(xid(30), TransactionStatus::Committed)
            .unwrap();
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let page = table.main.read(0).unwrap();
        let chain = redirect_chain(&page, usize::from(root.offset()))
            .unwrap()
            .unwrap();
        assert!(chain.history.is_empty());
        let row = table
            .fetch_visible(root, &visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap()
            .unwrap();
        assert_eq!(row.values, vec![Datum::Int4(3)]);
    }

    #[test]
    fn visibility_map_survives_vacuum_and_reopen() {
        let dir = TempDir::new("heap_vm_reopen");
        let path = dir.join("heap");
        let root;
        {
            let mut table = HeapTable::create(&path).unwrap();
            let mut clog = Clog::in_memory();
            root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
            table
                .vacuum(
                    &FreezeHorizon::new(xid(100), xid(5)),
                    &clog,
                    TransactionId::INVALID,
                )
                .unwrap();
        }
        let table = HeapTable::open(&path).unwrap();
        assert!(table.is_all_visible(0));
        let clog = committed_clog([10]);
        let hidden = snapshot(5, 100, &[10], 0);
        assert!(
            table
                .fetch_visible(root, &hidden, &clog, TransactionId::INVALID)
                .unwrap()
                .is_none()
        );
        let trusted = table
            .index_only_fetch(root, &hidden, &clog, TransactionId::INVALID)
            .unwrap()
            .unwrap();
        assert_eq!(trusted.values, vec![Datum::Int4(1)]);
    }

    #[test]
    fn checksum_corruption_is_detected() {
        let dir = TempDir::new("heap_checksum");
        let table = table(&dir);
        table.set_checksums(true);
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        table
            .insert(HeapTupleHeader::new(xid(10), cid(0)), &[Datum::Int4(1)])
            .unwrap();
        assert!(table.main.read(0).unwrap().verify_checksum());
        assert_eq!(
            table
                .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
                .unwrap()
                .len(),
            1
        );
        let mut page = table.main.read(0).unwrap();
        let item = usize::from(page.item_id(0).unwrap().offset());
        let values_start = crate::tuple::TUPLE_HEADER_SIZE + 1 + 8;
        page.as_bytes_mut()[item + values_start] ^= 0xFF;
        table.main.write(0, &page).unwrap();
        assert!(matches!(
            table.scan(&visible_snapshot(), &clog, TransactionId::INVALID),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn checksum_toggle_disables_validation() {
        let dir = TempDir::new("heap_checksum_toggle");
        let table = table(&dir);
        table.set_checksums(true);
        table
            .insert(HeapTupleHeader::new(xid(10), cid(0)), &[Datum::Int4(1)])
            .unwrap();
        let mut page = table.main.read(0).unwrap();
        let item = usize::from(page.item_id(0).unwrap().offset());
        let values_start = crate::tuple::TUPLE_HEADER_SIZE + 1 + 8;
        page.as_bytes_mut()[item + values_start] ^= 0x01;
        table.main.write(0, &page).unwrap();
        assert!(table.read_main(0).is_err());
        table.set_checksums(false);
        assert!(table.read_main(0).is_ok());
    }

    #[test]
    fn vacuum_runs_while_readers_and_writers_use_the_heap() {
        use std::sync::Arc;
        let dir = TempDir::new("heap_vacuum_concurrent");
        let table = Arc::new(table(&dir));
        for index in 0..50u32 {
            table
                .insert(
                    HeapTupleHeader::new(xid(100 + index), cid(0)),
                    &[Datum::Int4(index as i32)],
                )
                .unwrap();
        }
        let mut handles = Vec::new();
        for _ in 0..6 {
            let table = Arc::clone(&table);
            handles.push(std::thread::spawn(move || {
                let clog = committed_clog(100..250);
                let snapshot = visible_snapshot();
                for _ in 0..20 {
                    let rows = table
                        .scan(&snapshot, &clog, TransactionId::INVALID)
                        .unwrap();
                    let tids: std::collections::HashSet<_> =
                        rows.iter().map(|row| row.tid).collect();
                    assert_eq!(tids.len(), rows.len());
                }
            }));
        }
        {
            let table = Arc::clone(&table);
            handles.push(std::thread::spawn(move || {
                let clog = committed_clog(100..250);
                for _ in 0..20 {
                    table
                        .vacuum(
                            &FreezeHorizon::new(xid(1000), xid(900)),
                            &clog,
                            TransactionId::INVALID,
                        )
                        .unwrap();
                }
            }));
        }
        {
            let table = Arc::clone(&table);
            handles.push(std::thread::spawn(move || {
                for index in 0..50u32 {
                    table
                        .insert(
                            HeapTupleHeader::new(xid(200 + index), cid(0)),
                            &[Datum::Int4(1000 + index as i32)],
                        )
                        .unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let clog = committed_clog(100..250);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 100);
    }

    fn toast_lock(table: &HeapTable) -> std::sync::MutexGuard<'_, crate::toast::ToastRelation> {
        table.toast.lock().unwrap()
    }

    #[test]
    fn compressed_text_bytea_and_json_roundtrip() {
        use crate::toast::Compression;
        let dir = TempDir::new("heap_compressed_types");
        let mut table = table(&dir);
        {
            let mut toast = toast_lock(&table);
            for column in 0..3 {
                toast.set_column_compression(column, Compression::Lz4);
            }
        }
        let mut clog = Clog::in_memory();
        let values = vec![
            Datum::Text("compress me ".repeat(1000)),
            Datum::Bytea(vec![7u8; 5000]),
            Datum::Json("{\"key\":\"value\"} ".repeat(500)),
        ];
        insert(&mut table, &mut clog, 10, &values);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, values);
    }

    #[test]
    fn compressed_value_can_stay_inline() {
        use crate::toast::Compression;
        let dir = TempDir::new("heap_inline_compressed");
        let mut table = table(&dir);
        table.set_toast_threshold(10_000);
        toast_lock(&table).set_column_compression(0, Compression::Lz4);
        let mut clog = Clog::in_memory();
        let text = "abcd".repeat(200);
        insert(&mut table, &mut clog, 10, &[Datum::Text(text.clone())]);
        let page = table.main.read(0).unwrap();
        let bytes = page.get_item(0).unwrap();
        let sizes = crate::tuple::tuple_sizes(bytes).unwrap();
        assert_eq!(sizes.external, 0);
        assert!(bytes.len() < text.len(), "the inline value was compressed");
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows[0].values, vec![Datum::Text(text)]);
    }

    #[test]
    fn compressed_value_goes_external_when_large() {
        use crate::toast::Compression;
        let dir = TempDir::new("heap_external_compressed");
        let mut table = table(&dir);
        table.set_toast_threshold(64);
        toast_lock(&table).set_column_compression(0, Compression::Lz4);
        let mut clog = Clog::in_memory();
        let text = "external compressed ".repeat(500);
        insert(&mut table, &mut clog, 10, &[Datum::Text(text.clone())]);
        let page = table.main.read(0).unwrap();
        let sizes = crate::tuple::tuple_sizes(page.get_item(0).unwrap()).unwrap();
        assert!(sizes.external > 0);
        assert!(toast_lock(&table).index_len() > 0);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows[0].values, vec![Datum::Text(text)]);
    }

    #[test]
    fn toast_index_survives_reopen() {
        let dir = TempDir::new("heap_toast_index_reopen");
        let path = dir.join("heap");
        {
            let mut table = HeapTable::create(&path).unwrap();
            table.set_toast_threshold(32);
            let mut clog = Clog::in_memory();
            insert(
                &mut table,
                &mut clog,
                10,
                &[Datum::Text("reopen ".repeat(500))],
            );
            assert!(toast_lock(&table).index_len() > 0);
            table.flush().unwrap();
        }
        let table = HeapTable::open(&path).unwrap();
        assert!(toast_lock(&table).index_len() > 0);
        let clog = committed_clog([10]);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows[0].values, vec![Datum::Text("reopen ".repeat(500))]);
    }

    #[test]
    fn toast_orphans_are_removed_after_delete_and_vacuum() {
        let dir = TempDir::new("heap_toast_delete_vacuum");
        let mut table = table(&dir);
        table.set_toast_threshold(32);
        let mut clog = Clog::in_memory();
        let tid = insert(
            &mut table,
            &mut clog,
            10,
            &[Datum::Text("delete me ".repeat(500))],
        );
        assert!(toast_lock(&table).index_len() > 0);
        table.delete(tid, xid(20), cid(1)).unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        assert_eq!(toast_lock(&table).index_len(), 0);
        assert!(
            table
                .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn toast_orphans_are_removed_after_update_and_vacuum() {
        let dir = TempDir::new("heap_toast_update_vacuum");
        let mut table = table(&dir);
        table.set_toast_threshold(32);
        let mut clog = Clog::in_memory();
        let root = insert(
            &mut table,
            &mut clog,
            10,
            &[Datum::Text("old ".repeat(500))],
        );
        let old_id = crate::tuple::external_ids(table.main.read(0).unwrap().get_item(0).unwrap())
            .unwrap()[0];
        let new = table
            .update(root, xid(20), cid(1), &[Datum::Text("new ".repeat(500))])
            .unwrap();
        let new_page = table.main.read(new.block()).unwrap();
        let new_id =
            crate::tuple::external_ids(new_page.get_item(usize::from(new.offset())).unwrap())
                .unwrap()[0];
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let toast = toast_lock(&table);
        assert!(!toast.contains(old_id));
        assert!(toast.contains(new_id));
    }

    #[test]
    fn fillfactor_range_is_validated() {
        let dir = TempDir::new("heap_fillfactor_validate");
        let table = table(&dir);
        assert_eq!(table.fillfactor(), 100);
        assert!(table.set_fillfactor(9).is_err());
        assert!(table.set_fillfactor(101).is_err());
        table.set_fillfactor(10).unwrap();
        assert_eq!(table.fillfactor(), 10);
        table.set_fillfactor(100).unwrap();
        assert_eq!(table.fillfactor(), 100);
    }

    #[test]
    fn fillfactor_leaves_free_space_on_insert() {
        let dense_dir = TempDir::new("heap_fillfactor_dense");
        let sparse_dir = TempDir::new("heap_fillfactor_sparse");
        let mut dense = table(&dense_dir);
        let mut sparse = table(&sparse_dir);
        sparse.set_fillfactor(50).unwrap();
        let mut clog = Clog::in_memory();
        for index in 0..200u32 {
            insert(
                &mut dense,
                &mut clog,
                10 + index,
                &[Datum::Int4(index as i32)],
            );
        }
        let mut clog = Clog::in_memory();
        for index in 0..200u32 {
            insert(
                &mut sparse,
                &mut clog,
                10 + index,
                &[Datum::Int4(index as i32)],
            );
        }
        let dense_page = dense.main.read(0).unwrap();
        let sparse_page = sparse.main.read(0).unwrap();
        assert!(
            sparse_page.free_space() >= PAGE_SIZE / 2,
            "fillfactor 50 must keep half of page 0 free, got {}",
            sparse_page.free_space()
        );
        assert!(dense_page.free_space() < sparse_page.free_space());
        assert!(sparse.nblocks() > dense.nblocks());
    }

    #[test]
    fn all_visible_flag_and_vm_are_maintained() {
        let dir = TempDir::new("heap_all_visible");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(5)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        assert!(table.page_is_all_visible(0).unwrap());
        assert!(table.is_all_visible(0));
        insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
        assert!(!table.page_is_all_visible(0).unwrap());
        assert!(!table.is_all_visible(0));
    }

    #[test]
    fn all_visible_page_flag_survives_reopen() {
        let dir = TempDir::new("heap_all_visible_reopen");
        let path = dir.join("heap");
        {
            let mut table = HeapTable::create(&path).unwrap();
            let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
            insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
            table
                .vacuum(
                    &FreezeHorizon::new(xid(100), xid(5)),
                    &clog,
                    TransactionId::INVALID,
                )
                .unwrap();
        }
        let table = HeapTable::open(&path).unwrap();
        assert!(table.page_is_all_visible(0).unwrap());
        assert!(table.is_all_visible(0));
    }

    #[test]
    fn all_visible_is_cleared_by_delete() {
        let dir = TempDir::new("heap_all_visible_delete");
        let mut table = table(&dir);
        let mut clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(5)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        assert!(table.is_all_visible(0));
        table.delete(tid, xid(20), cid(1)).unwrap();
        assert!(!table.page_is_all_visible(0).unwrap());
        assert!(!table.is_all_visible(0));
    }

    #[test]
    fn page_compression_covers_insert_update_scan_and_vacuum() {
        use crate::store::PageCompression;
        let dir = TempDir::new("heap_page_compression");
        let mut table = table(&dir);
        table.set_page_compression(PageCompression::Lz4);
        assert_eq!(table.page_compression(), PageCompression::Lz4);
        let mut clog = Clog::in_memory();
        let mut tids = Vec::new();
        for index in 0..120u32 {
            tids.push(insert(
                &mut table,
                &mut clog,
                10 + index,
                &[Datum::Text(format!(
                    "compressible value {index} {}",
                    "abc".repeat(30)
                ))],
            ));
        }
        assert_eq!(
            table
                .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
                .unwrap()
                .len(),
            120
        );
        table
            .update(
                tids[10],
                xid(500),
                cid(1),
                &[Datum::Text("updated ".repeat(50))],
            )
            .unwrap();
        clog.set_status(xid(500), TransactionStatus::Committed)
            .unwrap();
        table.delete(tids[20], xid(501), cid(2)).unwrap();
        clog.set_status(xid(501), TransactionStatus::Committed)
            .unwrap();
        table
            .vacuum(
                &FreezeHorizon::new(xid(600), xid(550)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        assert_eq!(
            table
                .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
                .unwrap()
                .len(),
            119
        );
        let ratio = table.heap_page_compression_ratio().unwrap();
        assert!(ratio.raw_bytes > ratio.stored_bytes, "ratio: {ratio:?}");
        assert!(ratio.ratio < 1.0, "ratio was {}", ratio.ratio);
    }

    #[test]
    fn compression_ratio_is_one_without_compression() {
        let dir = TempDir::new("heap_ratio_raw");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let ratio = table.heap_page_compression_ratio().unwrap();
        assert_eq!(ratio.blocks, 1);
        assert_eq!(ratio.raw_bytes, PAGE_SIZE as u64);
        assert_eq!(ratio.stored_bytes, PAGE_SIZE as u64);
        assert_eq!(ratio.ratio, 1.0);
    }

    #[test]
    fn compression_ratio_of_an_empty_relation_is_one() {
        let dir = TempDir::new("heap_ratio_empty");
        let table = table(&dir);
        let ratio = table.heap_page_compression_ratio().unwrap();
        assert_eq!(ratio.blocks, 0);
        assert_eq!(ratio.raw_bytes, 0);
        assert_eq!(ratio.stored_bytes, 0);
        assert_eq!(ratio.ratio, 1.0);
    }

    #[test]
    fn compressed_wal_replay_reproduces_heap_bytes() {
        use crate::store::PageCompression;
        let dir = TempDir::new("heap_compressed_wal");
        let wal_dir = dir.join("wal");
        let mut table = HeapTable::create(dir.join("heap")).unwrap();
        table.set_page_compression(PageCompression::Lz4);
        table.enable_wal(&wal_dir).unwrap();
        let mut clog = Clog::in_memory();
        let first = insert(
            &mut table,
            &mut clog,
            10,
            &[Datum::Text("wal ".repeat(300))],
        );
        let second = table
            .update(
                first,
                xid(20),
                cid(1),
                &[Datum::Text("wal updated ".repeat(300))],
            )
            .unwrap();
        table.delete(second, xid(30), cid(2)).unwrap();
        let original = all_pages(&table);
        drop(table);

        let replay = std::sync::Arc::new(HeapTable::create(dir.join("replay")).unwrap());
        replay.set_page_compression(PageCompression::Lz4);
        replay_heap_wal(&wal_dir, &replay);
        assert_eq!(all_pages(&replay), original);
    }

    #[test]
    fn empty_table_stats_are_zero() {
        let dir = TempDir::new("heap_stats_empty");
        let table = table(&dir);
        let clog = Clog::in_memory();
        let stats = table
            .table_stats(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(
            stats,
            HeapStats {
                table_len: 0,
                tuple_count: 0,
                tuple_len: 0,
                tuple_percent: 0.0,
                dead_tuple_count: 0,
                dead_tuple_len: 0,
                dead_tuple_percent: 0.0,
                free_space: 0,
                free_percent: 0.0,
            }
        );
    }

    #[test]
    fn heap_stats_after_insert() {
        let dir = TempDir::new("heap_stats_insert");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        for index in 0..3u32 {
            insert(
                &mut table,
                &mut clog,
                10 + index,
                &[Datum::Int4(index as i32)],
            );
        }
        let stats = table
            .table_stats(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(
            stats.table_len,
            u64::from(table.nblocks()) * PAGE_SIZE as u64
        );
        assert_eq!(stats.tuple_count, 3);
        assert!(stats.tuple_len > 0);
        assert_eq!(stats.dead_tuple_count, 0);
        assert_eq!(stats.dead_tuple_len, 0);
        assert!(stats.free_space > 0);
        assert!(stats.tuple_percent > 0.0);
        assert!(stats.free_percent > 0.0);
    }

    #[test]
    fn heap_stats_dead_grows_on_delete_and_shrinks_on_vacuum() {
        let dir = TempDir::new("heap_stats_delete");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let first = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
        insert(&mut table, &mut clog, 12, &[Datum::Int4(3)]);
        table.delete(first, xid(20), cid(1)).unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let before = table
            .table_stats(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(before.tuple_count, 2);
        assert_eq!(before.dead_tuple_count, 1);
        assert!(before.dead_tuple_len > 0);
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let after = table
            .table_stats(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(after.tuple_count, 2);
        assert_eq!(after.dead_tuple_count, 0);
        assert_eq!(after.dead_tuple_len, 0);
        assert!(after.free_space > before.free_space);
    }

    #[test]
    fn heap_stats_count_an_old_version_as_dead_after_update() {
        let dir = TempDir::new("heap_stats_update");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let stats = table
            .table_stats(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(stats.tuple_count, 1);
        assert_eq!(stats.dead_tuple_count, 1);
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let stats = table
            .table_stats(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(stats.dead_tuple_count, 0);
    }

    #[test]
    fn fast_and_full_stats_match_when_vm_is_accurate() {
        let dir = TempDir::new("heap_stats_fast");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        for index in 0..20u32 {
            insert(
                &mut table,
                &mut clog,
                10 + index,
                &[Datum::Int4(index as i32)],
            );
        }
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let full = table
            .table_stats(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        let fast = table
            .table_stats_fast(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(fast, full);
        assert!(table.is_all_visible(0));
    }

    #[test]
    fn page_stats_sum_to_the_page_size() {
        let dir = TempDir::new("heap_page_stats");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        for index in 0..30u32 {
            insert(
                &mut table,
                &mut clog,
                10 + index,
                &[Datum::Text("x".repeat(200))],
            );
        }
        let heap = table
            .table_stats(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        let mut free = 0u64;
        for block in 0..table.nblocks() {
            let page = table.page_stats(block).unwrap();
            assert_eq!(
                page.header_bytes
                    + page.item_id_bytes
                    + page.tuple_bytes
                    + page.dead_bytes
                    + page.free_bytes,
                PAGE_SIZE as u64
            );
            free += page.free_bytes;
        }
        assert_eq!(free, heap.free_space);
        assert_eq!(
            heap.table_len,
            u64::from(table.nblocks()) * PAGE_SIZE as u64
        );
    }

    #[test]
    fn page_stats_count_redirects() {
        let dir = TempDir::new("heap_page_stats_redirect");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        let stats = table.page_stats(0).unwrap();
        assert_eq!(stats.redirect_count, 1);
        assert!(stats.item_count >= 3);
    }

    struct FixedIndex(IndexStats);

    impl IndexStatsSource for FixedIndex {
        fn index_stats(&self) -> IndexStats {
            self.0
        }
    }

    fn fixed_index() -> IndexStats {
        IndexStats {
            level: 1,
            pages: 3,
            leaf_pages: 2,
            entries: 100,
            average_item_size: 32.0,
            fill_factor: 70.0,
        }
    }

    #[test]
    fn index_stats_callback_returns_the_source_stats() {
        let dir = TempDir::new("heap_index_stats");
        let table = table(&dir);
        let expected = fixed_index();
        assert_eq!(table.index_stats(&FixedIndex(expected)), expected);
    }

    #[test]
    fn relation_sizes_report_every_fork() {
        let dir = TempDir::new("heap_relation_sizes");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table.flush().unwrap();
        let sizes = table.relation_sizes().unwrap();
        assert_eq!(sizes.main, u64::from(table.nblocks()) * PAGE_SIZE as u64);
        assert_eq!(sizes.fsm, PAGE_SIZE as u64);
        assert_eq!(sizes.vm, 0);
        assert_eq!(sizes.toast, 0);
        assert_eq!(sizes.toast_index, 0);
        assert_eq!(
            sizes.total,
            sizes.main + sizes.fsm + sizes.vm + sizes.toast + sizes.toast_index
        );

        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let sizes = table.relation_sizes().unwrap();
        assert_eq!(sizes.vm, PAGE_SIZE as u64);

        table.set_toast_threshold(32);
        insert(
            &mut table,
            &mut clog,
            11,
            &[Datum::Text("toast ".repeat(500))],
        );
        let sizes = table.relation_sizes().unwrap();
        assert!(sizes.toast > 0);
        assert!(sizes.toast_index > 0);
    }

    #[test]
    fn total_relation_size_is_the_component_sum() {
        let dir = TempDir::new("heap_total_size");
        let table = table(&dir);
        let sizes = table.relation_sizes().unwrap();
        assert_eq!(table.total_relation_size().unwrap(), sizes.total);
    }

    #[test]
    fn toast_stats_report_values_and_chunks() {
        let dir = TempDir::new("heap_toast_stats");
        let mut table = table(&dir);
        table.set_toast_threshold(32);
        let mut clog = Clog::in_memory();
        insert(
            &mut table,
            &mut clog,
            10,
            &[Datum::Text("stats ".repeat(500))],
        );
        let stats = table.toast_stats().unwrap();
        assert_eq!(stats.values, 1);
        assert!(stats.chunks >= 1);
        assert_eq!(stats.bytes, 3000);
        assert!((stats.average_chunk_size - stats.bytes as f64 / stats.chunks as f64).abs() < 1e-9);
    }

    #[test]
    fn space_report_contains_every_section() {
        let dir = TempDir::new("heap_space_report");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let report = table
            .space_report(
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                Some(&FixedIndex(fixed_index())),
            )
            .unwrap();
        assert!(report.starts_with("Heap space report\n"));
        for section in [
            "table length",
            "live tuples",
            "dead tuples",
            "free space",
            "main fork",
            "free space map",
            "visibility map",
            "toast",
            "toast index",
            "total relation size",
            "toast values",
            "toast chunks",
            "toast bytes",
            "average chunk size",
            "btree level",
            "btree pages",
            "btree leaf pages",
            "btree entries",
            "average item size",
            "btree fill factor",
        ] {
            assert!(report.contains(section), "missing {section} in\n{report}");
        }
    }

    #[test]
    fn space_report_renders_a_golden_table() {
        let heap = HeapStats {
            table_len: 1000,
            tuple_count: 10,
            tuple_len: 500,
            tuple_percent: 50.0,
            dead_tuple_count: 2,
            dead_tuple_len: 100,
            dead_tuple_percent: 10.0,
            free_space: 300,
            free_percent: 30.0,
        };
        let sizes = RelationSizes {
            main: 8192,
            fsm: 4096,
            vm: 2048,
            toast: 16384,
            toast_index: 8192,
            total: 38912,
        };
        let toast = ToastStats {
            values: 4,
            chunks: 10,
            bytes: 40000,
            average_chunk_size: 4000.0,
        };
        let index = fixed_index();
        let report = render_space_report(&heap, &sizes, &toast, Some(&index));
        let expected = "\
Heap space report
-----------------------------------------
table length             1000 bytes
live tuples              10 (500 bytes, 50.00%)
dead tuples              2 (100 bytes, 10.00%)
free space               300 bytes (30.00%)
-----------------------------------------
main fork                8192 bytes
free space map           4096 bytes
visibility map           2048 bytes
toast                    16384 bytes
toast index              8192 bytes
total relation size      38912 bytes
-----------------------------------------
toast values             4
toast chunks             10
toast bytes              40000 bytes
average chunk size       4000.00
-----------------------------------------
btree level              1
btree pages              3
btree leaf pages         2
btree entries            100
average item size        32.00
btree fill factor        70.00
";
        assert_eq!(report, expected);
    }

    #[derive(Clone, Default)]
    struct MockIndex {
        entries: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<Tid>>>>,
        owners: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<Tid, String>>>,
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl MockIndex {
        fn new() -> Self {
            Self::default()
        }

        fn entries(&self) -> std::collections::BTreeMap<String, Vec<Tid>> {
            self.entries.lock().unwrap().clone()
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn record(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl IndexHandle for MockIndex {
        fn on_insert(&mut self, tid: Tid, values: &[Datum]) {
            let key = values.first().map(ToString::to_string).unwrap_or_default();
            let mut entries = self.entries.lock().unwrap();
            let list = entries.entry(key.clone()).or_default();
            if !list.contains(&tid) {
                list.push(tid);
            }
            drop(entries);
            self.owners.lock().unwrap().insert(tid, key);
            self.record(format!("insert {tid}"));
        }

        fn on_delete(&mut self, tid: Tid) {
            if let Some(key) = self.owners.lock().unwrap().remove(&tid) {
                let mut entries = self.entries.lock().unwrap();
                if let Some(list) = entries.get_mut(&key) {
                    list.retain(|entry| *entry != tid);
                    if list.is_empty() {
                        entries.remove(&key);
                    }
                }
            }
            self.record(format!("delete {tid}"));
        }

        fn on_update(&mut self, old: Tid, new: Tid, updated_columns: &[usize], hot: bool) {
            let key = self.owners.lock().unwrap().remove(&old);
            if let Some(key) = key {
                {
                    let mut entries = self.entries.lock().unwrap();
                    if let Some(list) = entries.get_mut(&key) {
                        list.retain(|entry| *entry != old);
                    }
                    entries.entry(key.clone()).or_default().push(new);
                }
                self.owners.lock().unwrap().insert(new, key);
            }
            self.record(format!(
                "update {old}->{new} hot={hot} columns={updated_columns:?}"
            ));
        }
    }

    #[test]
    fn index_set_dispatches_to_every_handle() {
        let first = MockIndex::new();
        let second = MockIndex::new();
        let mut set =
            IndexSet::with_handles(vec![Box::new(first.clone()), Box::new(second.clone())]);
        assert_eq!(set.len(), 2);
        assert!(!set.is_empty());
        let tid = Tid::new(0, 1);
        set.on_insert(tid, &[Datum::Int4(7)]);
        set.on_update(tid, Tid::new(0, 2), &[0], true);
        set.on_delete(Tid::new(0, 2));
        for index in [&first, &second] {
            assert_eq!(index.calls().len(), 3);
            assert!(index.entries().is_empty());
        }
        assert_eq!(first.calls()[0], "insert (0, 1)");
    }

    #[test]
    fn index_set_receives_heap_insert_update_and_delete() {
        let dir = TempDir::new("heap_index_set");
        let mut table = table(&dir);
        let mock = MockIndex::new();
        table.set_index_maintenance(Some(Box::new(IndexSet::with_handles(vec![Box::new(
            mock.clone(),
        )]))));
        let mut clog = Clog::in_memory();
        let tid = insert(
            &mut table,
            &mut clog,
            10,
            &[Datum::Int4(1), Datum::Text("before".into())],
        );
        let new = table
            .update(
                tid,
                xid(20),
                cid(1),
                &[Datum::Int4(1), Datum::Text("after".into())],
            )
            .unwrap();
        table.delete(new, xid(30), cid(2)).unwrap();
        let calls = mock.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].starts_with("insert"));
        assert!(calls[1].contains("hot=true"), "{calls:?}");
        assert!(calls[2].starts_with("delete"));
        assert!(mock.entries().is_empty());
    }

    #[test]
    fn validate_chains_accepts_a_hot_chain() {
        let dir = TempDir::new("heap_chain_valid");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let first = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        table
            .update(first, xid(30), cid(2), &[Datum::Int4(3)])
            .unwrap();
        let report = table.validate_chains().unwrap();
        assert!(report.is_valid(), "{report:?}");
        assert!(report.redirect_chains >= 1);
        assert!(report.versions >= 3);
    }

    #[test]
    fn validate_chains_detects_a_forward_pointer_to_dead() {
        let dir = TempDir::new("heap_chain_dead");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
        let mut page = table.main.read(0).unwrap();
        crate::page::with_item_mut(&mut page, 0, |bytes| {
            crate::tuple::overwrite_ctid(bytes, 0, 1)
        })
        .unwrap();
        page.delete_item(1).unwrap();
        table.main.write(0, &page).unwrap();
        let report = table.validate_chains().unwrap();
        assert!(!report.is_valid());
        assert!(
            report
                .problems
                .iter()
                .any(|problem| matches!(problem, ChainProblem::ForwardPointerDead { .. }))
        );
    }

    #[test]
    fn validate_chains_detects_a_ctid_cycle() {
        let dir = TempDir::new("heap_chain_cycle");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
        let mut page = table.main.read(0).unwrap();
        crate::page::with_item_mut(&mut page, 0, |bytes| {
            crate::tuple::overwrite_ctid(bytes, 0, 1)
        })
        .unwrap();
        crate::page::with_item_mut(&mut page, 1, |bytes| {
            crate::tuple::overwrite_ctid(bytes, 0, 0)
        })
        .unwrap();
        table.main.write(0, &page).unwrap();
        let report = table.validate_chains().unwrap();
        assert!(
            report
                .problems
                .iter()
                .any(|problem| matches!(problem, ChainProblem::CtidCycle { .. }))
        );
    }

    #[test]
    fn validate_chains_detects_a_redirect_to_dead() {
        let dir = TempDir::new("heap_chain_redirect_dead");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
        let mut page = table.main.read(0).unwrap();
        crate::page::set_redirect(&mut page, 0, 1, None).unwrap();
        page.delete_item(1).unwrap();
        table.main.write(0, &page).unwrap();
        let report = table.validate_chains().unwrap();
        assert!(
            report
                .problems
                .iter()
                .any(|problem| matches!(problem, ChainProblem::RedirectTargetDead { .. }))
        );
    }

    #[test]
    fn validate_chains_detects_multiple_roots() {
        let dir = TempDir::new("heap_chain_roots");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
        insert(&mut table, &mut clog, 12, &[Datum::Int4(3)]);
        let mut page = table.main.read(0).unwrap();
        for index in 0..2 {
            crate::page::with_item_mut(&mut page, index, |bytes| {
                crate::tuple::overwrite_ctid(bytes, 0, 2)
            })
            .unwrap();
        }
        table.main.write(0, &page).unwrap();
        let report = table.validate_chains().unwrap();
        assert!(
            report
                .problems
                .iter()
                .any(|problem| matches!(problem, ChainProblem::MultipleRoots { .. }))
        );
    }

    #[test]
    fn vacuum_retargets_a_redirect_to_surviving_history() {
        let dir = TempDir::new("heap_vacuum_retarget");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let new = table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        let mut page = table.main.read(0).unwrap();
        let id = page.item_id(usize::from(new.offset())).unwrap();
        crate::page::set_item_id(
            &mut page,
            usize::from(new.offset()),
            ItemId::encode(id.offset(), id.length(), LP_DEAD).unwrap(),
        )
        .unwrap();
        table.main.write(0, &page).unwrap();

        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(5)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let page = table.main.read(0).unwrap();
        let chain = redirect_chain(&page, usize::from(root.offset()))
            .unwrap()
            .unwrap();
        assert_eq!(
            chain.final_index, 1,
            "redirect points at the surviving history"
        );
        assert!(chain.history.is_empty());
        let row = table
            .fetch_visible(
                root,
                &snapshot(5, 100, &[20], 0),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap()
            .unwrap();
        assert_eq!(row.values, vec![Datum::Int4(1)]);
    }

    #[test]
    fn compressed_page_images_replay_through_the_compression_path() {
        use crate::store::PageCompression;
        let dir = TempDir::new("heap_compressed_page_images");
        let wal_dir = dir.join("wal");
        let mut table = HeapTable::create(dir.join("heap")).unwrap();
        table.set_page_compression(PageCompression::Lz4);
        table.enable_wal(&wal_dir).unwrap();
        let mut clog = Clog::in_memory();
        let first = insert(
            &mut table,
            &mut clog,
            10,
            &[Datum::Text("image ".repeat(200))],
        );
        let second = table
            .update(
                first,
                xid(20),
                cid(1),
                &[Datum::Text("image updated ".repeat(200))],
            )
            .unwrap();
        table.delete(second, xid(30), cid(2)).unwrap();
        let original = all_pages(&table);
        drop(table);

        let replay = std::sync::Arc::new(HeapTable::create(dir.join("replay")).unwrap());
        replay.set_page_compression(PageCompression::Lz4);
        // Recovery replays delta records and first-touch images together;
        // images alone only describe each page's state after its first change.
        let (heap_records, images) = replay_heap_wal_full(&wal_dir, &replay);
        assert!(images > 0, "at least one full-page image must be logged");
        assert!(heap_records > 0, "heap delta records must be replayed");
        assert_eq!(all_pages(&replay), original);
    }

    #[test]
    fn page_image_redo_is_idempotent() {
        let dir = TempDir::new("heap_page_image_idempotent");
        let mut table = HeapTable::create(dir.join("heap")).unwrap();
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let image = table.main.read(0).unwrap();
        let replay = HeapTable::create(dir.join("replay")).unwrap();
        replay.apply_page_image(0, image.as_bytes()).unwrap();
        let once = all_pages(&replay);
        replay.apply_page_image(0, image.as_bytes()).unwrap();
        assert_eq!(all_pages(&replay), once);
    }

    #[test]
    fn concurrent_dml_with_vacuum_keeps_index_entries_resolvable() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use std::sync::{Arc, Mutex};

        let dir = TempDir::new("heap_concurrent_vacuum_index");
        let table = Arc::new(table(&dir));
        let mock = MockIndex::new();
        table.set_index_maintenance(Some(Box::new(IndexSet::with_handles(vec![Box::new(
            mock.clone(),
        )]))));
        let live = Arc::new(Mutex::new(Vec::<Tid>::new()));
        let next_xid = Arc::new(AtomicU32::new(1000));
        let done = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for thread in 0..8u32 {
            let table = Arc::clone(&table);
            let live = Arc::clone(&live);
            let next_xid = Arc::clone(&next_xid);
            workers.push(std::thread::spawn(move || {
                let clog = committed_clog(1000..2000);
                for step in 0..30u32 {
                    let raw = next_xid.fetch_add(1, Ordering::SeqCst);
                    let action = if step % 3 == 2 && live.lock().unwrap().len() > 4 {
                        2
                    } else if step % 3 == 1 {
                        1
                    } else {
                        0
                    };
                    let popped = if action == 0 {
                        None
                    } else {
                        live.lock().unwrap().pop()
                    };
                    match (action, popped) {
                        (0, _) | (_, None) => {
                            let tid = table
                                .insert(
                                    HeapTupleHeader::new(xid(raw), cid(step)),
                                    &[
                                        Datum::Int4((thread * 1000 + step) as i32),
                                        Datum::Text(format!("t{thread}-{step}")),
                                    ],
                                )
                                .unwrap();
                            live.lock().unwrap().push(tid);
                        }
                        (1, Some(tid)) => {
                            let row = table
                                .fetch_visible(
                                    tid,
                                    &visible_snapshot(),
                                    &clog,
                                    TransactionId::INVALID,
                                )
                                .unwrap()
                                .unwrap_or_else(|| {
                                    panic!(
                                        "worker {thread} step {step} cannot fetch live tid {tid}"
                                    )
                                });
                            let key = match &row.values[0] {
                                Datum::Int4(value) => *value,
                                other => panic!("unexpected {other:?}"),
                            };
                            let new = table
                                .update(
                                    tid,
                                    xid(raw),
                                    cid(step),
                                    &[Datum::Int4(key), Datum::Text("updated".into())],
                                )
                                .unwrap();
                            live.lock().unwrap().push(new);
                        }
                        (_, Some(tid)) => {
                            table.delete(tid, xid(raw), cid(step)).unwrap();
                        }
                    }
                }
            }));
        }
        let vacuum = {
            let table = Arc::clone(&table);
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let clog = committed_clog(1000..2000);
                let horizon = FreezeHorizon::new(xid(9000), xid(8500));
                while !done.load(Ordering::Relaxed) {
                    table
                        .vacuum(&horizon, &clog, TransactionId::INVALID)
                        .unwrap();
                    std::thread::yield_now();
                }
            })
        };
        for worker in workers {
            worker.join().unwrap();
        }
        done.store(true, Ordering::Relaxed);
        vacuum.join().unwrap();

        let clog = committed_clog(1000..2000);
        let entries = mock.entries();
        assert!(!entries.is_empty(), "the index saw no inserts");
        for (key, tids) in entries {
            for tid in tids {
                let row = table
                    .fetch_visible(tid, &visible_snapshot(), &clog, TransactionId::INVALID)
                    .unwrap()
                    .unwrap_or_else(|| panic!("index entry {key} -> {tid} does not resolve"));
                assert_eq!(row.values[0].to_string(), key);
            }
        }
        assert!(
            table
                .validate_chains()
                .unwrap()
                .problems
                .iter()
                .all(|problem| !matches!(problem, ChainProblem::RedirectCycle { .. }))
        );
    }

    #[test]
    fn scan_marks_safely_dead_tuple_and_sets_hints() {
        let dir = TempDir::new("heap_scan_prune");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table.delete(tid, xid(20), cid(1)).unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let (rows, counters) = table
            .scan_with_counters(
                &snapshot(25, 100, &[], 0),
                &clog,
                TransactionId::INVALID,
                &ScanOptions::default(),
            )
            .unwrap();
        assert!(rows.is_empty());
        assert_eq!(counters.tuples_scanned, 1);
        assert_eq!(counters.dead_marked, 1);
        assert!(counters.hint_bits_set >= 2);
        let page = table.main.read(0).unwrap();
        assert_eq!(
            page.item_id(usize::from(tid.offset())).unwrap().flags(),
            LP_DEAD
        );
        let bits =
            crate::tuple::hint_bits(page.get_item(usize::from(tid.offset())).unwrap()).unwrap();
        assert_ne!(bits & crate::tuple::HINT_XMIN_COMMITTED, 0);
        assert_ne!(bits & crate::tuple::HINT_XMAX_COMMITTED, 0);
    }

    #[test]
    fn scan_keeps_live_tuples_untouched() {
        let dir = TempDir::new("heap_scan_live");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let (rows, counters) = table
            .scan_with_counters(
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &ScanOptions::default(),
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(counters.tuples_scanned, 1);
        assert_eq!(counters.dead_marked, 0);
        let page = table.main.read(0).unwrap();
        assert_eq!(
            page.item_id(usize::from(tid.offset())).unwrap().flags(),
            LP_NORMAL
        );
    }

    #[test]
    fn scan_does_not_prune_when_an_older_snapshot_may_need_the_tuple() {
        let dir = TempDir::new("heap_scan_unsafe");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table.delete(tid, xid(20), cid(1)).unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        let (_, counters) = table
            .scan_with_counters(
                &snapshot(15, 100, &[], 0),
                &clog,
                TransactionId::INVALID,
                &ScanOptions::default(),
            )
            .unwrap();
        assert_eq!(counters.dead_marked, 0);
        let page = table.main.read(0).unwrap();
        assert_eq!(
            page.item_id(usize::from(tid.offset())).unwrap().flags(),
            LP_NORMAL
        );
    }

    #[test]
    fn scan_prunes_an_aborted_insert() {
        let dir = TempDir::new("heap_scan_aborted");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        clog.set_status(xid(10), TransactionStatus::Aborted)
            .unwrap();
        let (_, counters) = table
            .scan_with_counters(
                &snapshot(5, 100, &[], 0),
                &clog,
                TransactionId::INVALID,
                &ScanOptions::default(),
            )
            .unwrap();
        assert_eq!(counters.dead_marked, 1);
        let page = table.main.read(0).unwrap();
        let bits =
            crate::tuple::hint_bits(page.get_item(usize::from(tid.offset())).unwrap()).unwrap();
        assert_ne!(bits & crate::tuple::HINT_XMIN_ABORTED, 0);
    }

    fn freeze_plan() -> FreezePlan {
        FreezePlan::compute_from(
            xid(200),
            &[RelationFrozenXid::new(1, xid(120), MultiXactId::INVALID)],
            50,
            100,
        )
    }

    #[test]
    fn freeze_plan_freezes_tuples_below_the_cutoff() {
        let dir = TempDir::new("heap_freeze_plan");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        insert(&mut table, &mut clog, 160, &[Datum::Int4(2)]);
        let plan = freeze_plan();
        assert!(!plan.aggressive);
        assert_eq!(plan.cutoff_xid, xid(150));
        let mut reported = Vec::new();
        let stats = table
            .freeze(&plan, 1, &clog, &mut |value| {
                reported.push(value);
                Ok(())
            })
            .unwrap();
        assert_eq!(stats.tuples_frozen, 1);
        assert_eq!(stats.tuples_skipped, 1);
        assert_eq!(stats.new_relfrozenxid, xid(150));
        assert_eq!(reported, vec![xid(150)]);
        let page = table.main.read(0).unwrap();
        assert!(
            crate::tuple::decode_header(page.get_item(0).unwrap())
                .unwrap()
                .is_frozen()
        );
        assert!(
            !crate::tuple::decode_header(page.get_item(1).unwrap())
                .unwrap()
                .is_frozen()
        );
    }

    #[test]
    fn freeze_plan_is_idempotent() {
        let dir = TempDir::new("heap_freeze_idempotent");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let plan = freeze_plan();
        let first = table.freeze(&plan, 1, &clog, &mut |_| Ok(())).unwrap();
        let second = table.freeze(&plan, 1, &clog, &mut |_| Ok(())).unwrap();
        assert_eq!(first.tuples_frozen, 1);
        assert_eq!(second.tuples_frozen, 0);
        assert_eq!(first.new_relfrozenxid, second.new_relfrozenxid);
    }

    #[test]
    fn freeze_skips_aborted_and_in_progress_tuples() {
        let dir = TempDir::new("heap_freeze_skip");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
        clog.set_status(xid(10), TransactionStatus::Aborted)
            .unwrap();
        clog.set_status(xid(11), TransactionStatus::InProgress)
            .unwrap();
        let stats = table
            .freeze(&freeze_plan(), 1, &clog, &mut |_| Ok(()))
            .unwrap();
        assert_eq!(stats.tuples_frozen, 0);
        assert_eq!(stats.tuples_skipped, 2);
    }

    #[test]
    fn freeze_skips_relations_not_in_the_plan() {
        let dir = TempDir::new("heap_freeze_relation");
        let table = table(&dir);
        let clog = Clog::in_memory();
        let mut reported = Vec::new();
        let stats = table
            .freeze(&freeze_plan(), 2, &clog, &mut |value| {
                reported.push(value);
                Ok(())
            })
            .unwrap();
        assert_eq!(stats.pages_scanned, 0);
        assert_eq!(reported, vec![freeze_plan().cutoff_xid]);
    }

    #[test]
    fn freeze_callback_errors_are_reported() {
        let dir = TempDir::new("heap_freeze_callback");
        let table = table(&dir);
        let clog = Clog::in_memory();
        assert!(matches!(
            table.freeze(&freeze_plan(), 1, &clog, &mut |_| Err(HeapError::Corrupt(
                "callback failed".into()
            ))),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn heap_page_items_reports_a_golden_row() {
        let dir = TempDir::new("heap_page_items");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
        let items = table.heap_page_items(0).unwrap();
        assert_eq!(items.len(), 2);
        let golden: Vec<(u16, u8, u32, u32, u32)> = items
            .iter()
            .map(|item| (item.offset, item.flags, item.xmin, item.xmax, item.cid))
            .collect();
        assert_eq!(
            golden,
            vec![(0, LP_NORMAL, 10, 0, 0), (1, LP_NORMAL, 11, 0, 0)]
        );
        assert!(items.iter().all(|item| item.length > 0));
    }

    #[test]
    fn heap_page_items_reports_redirect_fields() {
        let dir = TempDir::new("heap_page_items_redirect");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        let root = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        table
            .update(root, xid(20), cid(1), &[Datum::Int4(2)])
            .unwrap();
        let items = table.heap_page_items(0).unwrap();
        assert_eq!(items[0].flags, LP_REDIRECT);
        assert_eq!(items[0].length, 0);
        assert_eq!(items[0].xmin, 0);
        let history = items
            .iter()
            .find(|item| item.flags == LP_NORMAL && item.xmin == 10)
            .unwrap();
        assert_eq!(history.xmax, 20);
        assert_eq!(history.cid, 1);
        let newest = items
            .iter()
            .find(|item| item.flags == LP_NORMAL && item.xmin == 20)
            .unwrap();
        assert_eq!(newest.xmax, 0);
    }

    #[test]
    fn attribute_checksums_roundtrip() {
        let dir = TempDir::new("heap_attribute_checksums");
        let mut table = table(&dir);
        assert!(!table.attribute_checksums());
        table.set_attribute_checksums(true);
        assert!(table.attribute_checksums());
        let mut clog = Clog::in_memory();
        let values = vec![Datum::Int4(7), Datum::Text("checksummed".into())];
        insert(&mut table, &mut clog, 10, &values);
        let page = table.main.read(0).unwrap();
        let flags = crate::tuple::tuple_flags(page.get_item(0).unwrap()).unwrap();
        assert_ne!(flags & crate::tuple::TUPLE_FLAG_ATTRIBUTE_CHECKSUMS, 0);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows[0].values, values);
    }

    #[test]
    fn attribute_checksum_corruption_is_detected() {
        let dir = TempDir::new("heap_attribute_corrupt");
        let mut table = table(&dir);
        table.set_attribute_checksums(true);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1234)]);
        let mut page = table.main.read(0).unwrap();
        crate::page::with_item_mut(&mut page, 0, |bytes| {
            let values_start = (crate::tuple::TUPLE_HEADER_SIZE + 1 + 8).div_ceil(8) * 8;
            bytes[values_start] ^= 0xFF;
            Ok(())
        })
        .unwrap();
        table.main.write(0, &page).unwrap();
        let err = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap_err();
        assert!(matches!(err, HeapError::Corrupt(_)), "{err}");
        assert!(err.to_string().contains("checksum"), "{err}");
    }

    fn multi_page_table(dir: &TempDir) -> (HeapTable, Clog) {
        let mut table = table(dir);
        let mut clog = Clog::in_memory();
        for index in 0..600u32 {
            insert(
                &mut table,
                &mut clog,
                10 + index,
                &[Datum::Int4(index as i32), Datum::Text("row".into())],
            );
        }
        (table, clog)
    }

    fn unique_blocks(rows: &[super::ScanTuple]) -> std::collections::BTreeSet<u32> {
        rows.iter().map(|row| row.tid.block()).collect()
    }

    #[test]
    fn synchronized_scan_wraps_and_covers_every_row() {
        let dir = TempDir::new("heap_sync_scan");
        let (table, clog) = multi_page_table(&dir);
        assert!(table.nblocks() > 2);
        let options = ScanOptions {
            synchronize_seqscans: true,
            ..ScanOptions::default()
        };
        let first = table
            .scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &options)
            .unwrap();
        assert_eq!(first.len(), 600);
        assert_eq!(unique_blocks(&first).len(), table.nblocks() as usize);
        let start = table.sync_scan_position();
        assert_ne!(start, 0);
        let second = table
            .scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &options)
            .unwrap();
        assert_eq!(second.len(), 600);
        assert_eq!(
            second[0].tid.block(),
            start,
            "the second scan starts near the first"
        );
        assert_eq!(unique_blocks(&second).len(), table.nblocks() as usize);
        let tids: std::collections::HashSet<_> = second.iter().map(|row| row.tid).collect();
        assert_eq!(tids.len(), second.len(), "no duplicate tids within a scan");
    }

    #[test]
    fn synchronized_scan_toggle_off_starts_at_block_zero() {
        let dir = TempDir::new("heap_sync_scan_off");
        let (table, clog) = multi_page_table(&dir);
        let on = ScanOptions {
            synchronize_seqscans: true,
            ..ScanOptions::default()
        };
        table
            .scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &on)
            .unwrap();
        let position = table.sync_scan_position();
        assert_ne!(position, 0);
        let off = ScanOptions::default();
        let rows = table
            .scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &off)
            .unwrap();
        assert_eq!(rows.len(), 600);
        assert_eq!(rows[0].tid.block(), 0);
        assert_eq!(
            table.sync_scan_position(),
            position,
            "the registry is untouched"
        );
    }

    #[test]
    fn two_concurrent_synchronized_scanners_see_every_row() {
        use std::sync::Arc;
        let dir = TempDir::new("heap_sync_scan_threads");
        let (table, clog) = multi_page_table(&dir);
        let table = Arc::new(table);
        let options = ScanOptions {
            synchronize_seqscans: true,
            ..ScanOptions::default()
        };
        let results = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..2 {
                let table = Arc::clone(&table);
                let clog = &clog;
                let options = &options;
                handles.push(scope.spawn(move || {
                    table
                        .scan_with(&visible_snapshot(), clog, TransactionId::INVALID, options)
                        .unwrap()
                }));
            }
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        for rows in results {
            assert_eq!(rows.len(), 600);
            let tids: std::collections::HashSet<_> = rows.iter().map(|row| row.tid).collect();
            assert_eq!(tids.len(), 600);
        }
    }

    #[test]
    fn prefetch_requests_load_following_blocks() {
        let dir = TempDir::new("heap_prefetch");
        let (table, clog) = multi_page_table(&dir);
        assert!(table.nblocks() >= 4);
        let options = ScanOptions {
            prefetch_depth: 3,
            ..ScanOptions::default()
        };
        let (rows, counters) = table
            .scan_with_counters(&visible_snapshot(), &clog, TransactionId::INVALID, &options)
            .unwrap();
        assert_eq!(rows.len(), 600);
        assert!(
            table.main.prefetch_stats().loaded >= 3,
            "following blocks were loaded: {:?}",
            table.main.prefetch_stats()
        );
        assert_eq!(counters.prefetch_hits, table.main.prefetch_stats().hits);
    }

    #[test]
    fn prefetch_toggle_off_records_nothing() {
        let dir = TempDir::new("heap_prefetch_off");
        let (table, clog) = multi_page_table(&dir);
        let (rows, counters) = table
            .scan_with_counters(
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &ScanOptions::default(),
            )
            .unwrap();
        assert_eq!(rows.len(), 600);
        assert_eq!(counters.prefetch_hits, 0);
        assert_eq!(table.main.prefetch_stats(), Default::default());
    }

    #[test]
    fn scan_pin_high_water_mark_is_bounded() {
        let dir = TempDir::new("heap_scan_pins");
        let (table, clog) = multi_page_table(&dir);
        table.main.reset_max_pins();
        let options = ScanOptions {
            prefetch_depth: 4,
            ..ScanOptions::default()
        };
        table
            .scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &options)
            .unwrap();
        assert!(
            table.main.max_pins() <= 1,
            "max pins {}",
            table.main.max_pins()
        );
        assert_eq!(table.main.current_pins(), 0);
    }

    #[test]
    fn parallel_scan_equals_serial_as_a_multiset() {
        use std::sync::Arc;
        let dir = TempDir::new("heap_parallel_multiset");
        let (table, clog) = multi_page_table(&dir);
        let options = ScanOptions {
            prefetch_depth: 2,
            ..ScanOptions::default()
        };
        let serial = table
            .scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &options)
            .unwrap();
        let table = Arc::new(table);
        let mut parallel = table
            .scan_parallel(
                4,
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &options,
                false,
            )
            .unwrap();
        let mut serial = serial;
        let key = |rows: &mut Vec<super::ScanTuple>| {
            rows.sort_by_key(|row| (row.tid.block(), row.tid.offset()));
        };
        key(&mut serial);
        key(&mut parallel);
        assert_eq!(parallel, serial);
    }

    #[test]
    fn parallel_scan_equals_serial_when_ordered() {
        use std::sync::Arc;
        let dir = TempDir::new("heap_parallel_ordered");
        let (table, clog) = multi_page_table(&dir);
        let serial = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        let table = Arc::new(table);
        let parallel = table
            .scan_parallel(
                5,
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &ScanOptions::default(),
                true,
            )
            .unwrap();
        assert_eq!(parallel, serial);
    }

    #[test]
    fn parallel_scan_handles_more_workers_than_blocks() {
        use std::sync::Arc;
        let dir = TempDir::new("heap_parallel_workers");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let serial = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        let table = Arc::new(table);
        let parallel = table
            .scan_parallel(
                16,
                &visible_snapshot(),
                &clog,
                TransactionId::INVALID,
                &ScanOptions::default(),
                true,
            )
            .unwrap();
        assert_eq!(parallel, serial);
    }

    #[test]
    fn parallel_scan_of_an_empty_relation_is_empty() {
        use std::sync::Arc;
        let dir = TempDir::new("heap_parallel_empty");
        let table = Arc::new(table(&dir));
        let clog = Clog::in_memory();
        assert!(
            table
                .scan_parallel(
                    4,
                    &visible_snapshot(),
                    &clog,
                    TransactionId::INVALID,
                    &ScanOptions::default(),
                    true,
                )
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn synchronized_scan_of_an_empty_relation_is_empty() {
        let dir = TempDir::new("heap_sync_empty");
        let table = table(&dir);
        let clog = Clog::in_memory();
        let options = ScanOptions {
            synchronize_seqscans: true,
            ..ScanOptions::default()
        };
        assert!(
            table
                .scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &options)
                .unwrap()
                .is_empty()
        );
        assert_eq!(table.sync_scan_position(), 0);
    }

    #[test]
    fn prefetch_depth_past_the_end_is_harmless() {
        let dir = TempDir::new("heap_prefetch_end");
        let mut table = table(&dir);
        let mut clog = Clog::in_memory();
        insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
        let options = ScanOptions {
            prefetch_depth: 100,
            ..ScanOptions::default()
        };
        let rows = table
            .scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &options)
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn toast_btree_entries_are_removed_after_vacuum() {
        let dir = TempDir::new("heap_toast_btree_vacuum");
        let mut table = table(&dir);
        table.set_toast_threshold(32);
        let mut clog = Clog::in_memory();
        let tid = insert(
            &mut table,
            &mut clog,
            10,
            &[Datum::Text("btree vacuum ".repeat(500))],
        );
        table.delete(tid, xid(20), cid(1)).unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let toast = toast_lock(&table);
        assert_eq!(toast.index_len(), 0);
        assert!(toast.check_index().unwrap().is_ok());
    }

    #[test]
    fn toast_btree_entries_are_removed_after_update() {
        let dir = TempDir::new("heap_toast_btree_update");
        let mut table = table(&dir);
        table.set_toast_threshold(32);
        let mut clog = Clog::in_memory();
        let root = insert(
            &mut table,
            &mut clog,
            10,
            &[Datum::Text("old ".repeat(500))],
        );
        let old_id = crate::tuple::external_ids(table.main.read(0).unwrap().get_item(0).unwrap())
            .unwrap()[0];
        table
            .update(root, xid(20), cid(1), &[Datum::Text("new ".repeat(500))])
            .unwrap();
        clog.set_status(xid(20), TransactionStatus::Committed)
            .unwrap();
        table
            .vacuum(
                &FreezeHorizon::new(xid(100), xid(50)),
                &clog,
                TransactionId::INVALID,
            )
            .unwrap();
        let toast = toast_lock(&table);
        assert!(!toast.contains(old_id));
        assert!(toast.check_index().unwrap().is_ok());
    }

    #[test]
    fn concurrent_toast_writes_from_four_threads() {
        use std::sync::Arc;
        let dir = TempDir::new("heap_toast_concurrent");
        let table = Arc::new(table(&dir));
        table.set_toast_threshold(32);
        let mut handles = Vec::new();
        for thread in 0..4u32 {
            let table = Arc::clone(&table);
            handles.push(std::thread::spawn(move || {
                let text = format!("thread-{thread}-").repeat(500);
                table
                    .insert(
                        HeapTupleHeader::new(xid(1000 + thread), cid(0)),
                        &[Datum::Text(text)],
                    )
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let clog = committed_clog(1000..1004);
        let rows = table
            .scan(&visible_snapshot(), &clog, TransactionId::INVALID)
            .unwrap();
        assert_eq!(rows.len(), 4);
        let texts: std::collections::BTreeSet<String> = rows
            .iter()
            .map(|row| match &row.values[0] {
                Datum::Text(text) => text.clone(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(texts.len(), 4);
        let toast = toast_lock(&table);
        assert!(toast.check_index().unwrap().is_ok());
    }

    #[test]
    fn insert_batch_packs_rows_and_scan_sees_all() {
        let dir = TempDir::new("heap_batch");
        let heap = HeapTable::create(dir.join("heap")).unwrap();
        let rows: Vec<(HeapTupleHeader, Vec<Datum>)> = (0..200)
            .map(|i| {
                (
                    HeapTupleHeader::new(xid(10), cid(0)),
                    vec![Datum::Int4(i), Datum::Text(format!("row-{i}"))],
                )
            })
            .collect();
        let tids = heap.insert_batch(&rows).unwrap();
        assert_eq!(tids.len(), 200);
        // rows should be packed into far fewer pages than one-per-row
        assert!(heap.nblocks() < 20, "nblocks={}", heap.nblocks());
        let clog = committed_clog(10..11);
        let scanned = heap.scan(&visible_snapshot(), &clog, TransactionId::INVALID).unwrap();
        assert_eq!(scanned.len(), 200);
        let mut seen = std::collections::BTreeSet::new();
        for row in &scanned {
            match &row.values[0] {
                Datum::Int4(v) => {
                    seen.insert(*v);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(seen.len(), 200);
    }

    #[test]
    fn batch_insert_multi_insert_wal_replays_identically() {
        use crate::wal::{HEAP_RMID, HeapRecord, HeapRecordKind};

        let dir = TempDir::new("heap_batch_wal");
        let wal_dir = dir.join("wal");
        let path = dir.join("heap");
        let heap = HeapTable::create(&path).unwrap();
        heap.enable_wal(&wal_dir).unwrap();
        let rows: Vec<(HeapTupleHeader, Vec<Datum>)> = (0..8)
            .map(|value| {
                (
                    HeapTupleHeader::new(xid(10), cid(0)),
                    vec![Datum::Int4(value), Datum::Text(format!("row-{value}"))],
                )
            })
            .collect();
        heap.insert_batch(&rows).unwrap();
        let original = all_pages(&heap);
        heap.flush_wal().unwrap();
        drop(heap);

        let mut reader = WalReader::open(
            &wal_dir,
            TimelineId::FIRST,
            rusty_wal::DEFAULT_SEGMENT_SIZE,
            Lsn::ZERO,
        )
        .unwrap();
        let mut kinds = Vec::new();
        while let Some(record) = reader.next_record().unwrap() {
            if record.rmid == HEAP_RMID {
                kinds.push(HeapRecord::decode(&record.payload).unwrap().kind);
            }
        }
        assert_eq!(kinds, vec![HeapRecordKind::MultiInsert]);

        let replay = std::sync::Arc::new(HeapTable::create(dir.join("replay")).unwrap());
        replay_heap_wal_full(&wal_dir, &replay);
        assert_eq!(all_pages(&replay), original);
    }
}
