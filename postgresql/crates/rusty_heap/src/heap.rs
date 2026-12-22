//! The heap table access method.
//!
//! [`HeapTable`] stores MVCC tuples in slotted pages of a [`rusty_storage`]
//! relation. It keeps a free space map so inserts reuse holes, a visibility map
//! stub for vacuum, and a toast relation for large values.
//!
//! Every tuple mutation follows the same sequence: read the page, change it,
//! optionally write a full page image to the WAL, then write the page through
//! to the relation file. Readers resolve visibility with
//! [`rusty_mvcc::HeapTupleHeader::visibility`] against a snapshot and the
//! commit log.

use std::cmp::Ordering;
use std::fmt;
use std::path::{Path, PathBuf};

use rusty_mvcc::{
    Clog, CommandId, FreezeHorizon, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus,
    VacuumStats, Visibility,
};
use rusty_storage::{ItemId, LP_DEAD, LP_NORMAL, LP_REDIRECT, LP_UNUSED, MAX_ITEM_SIZE, Page};
use rusty_types::Datum;
use rusty_wal::{PAGE_IMAGE_RMID, PageImage, WalConfig, WalWriter};

use crate::error::HeapError;
use crate::fsm::FreeSpaceMap;
use crate::page::{init_page, prune_page, resolve_item, set_item_id, with_item_mut};
use crate::store::{PageStore, fork_path};
use crate::toast::ToastRelation;
use crate::tuple::{decode_header, decode_tuple_with, encode_tuple_external, overwrite_header};
use crate::vm::VisibilityMap;

/// Suffix of the free space map fork.
pub const FSM_FORK_SUFFIX: &str = ".fsm";
/// Suffix of the visibility map fork (reserved; the stub is in memory only).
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
    pub filter: Option<&'a dyn Fn(&ScanTuple) -> bool>,
}

impl fmt::Debug for ScanOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanOptions")
            .field("projection", &self.projection)
            .field("filter", &self.filter.map(|_| "<callback>"))
            .finish()
    }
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

/// A heap relation.
pub struct HeapTable {
    path: PathBuf,
    main: PageStore,
    toast: ToastRelation,
    fsm: FreeSpaceMap,
    vm: VisibilityMap,
    nblocks: u32,
    toast_threshold: usize,
    wal: Option<WalWriter>,
}

impl fmt::Debug for HeapTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeapTable")
            .field("path", &self.path)
            .field("nblocks", &self.nblocks)
            .field("toast_threshold", &self.toast_threshold)
            .field("wal", &self.wal.is_some())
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
        Ok(Self {
            path,
            main,
            toast,
            fsm,
            vm: VisibilityMap::new(),
            nblocks: 0,
            toast_threshold: DEFAULT_TOAST_THRESHOLD,
            wal: None,
        })
    }

    /// Opens an existing heap relation and its forks.
    ///
    /// A missing FSM or toast fork is created. The visibility map is not
    /// persisted yet and starts empty.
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
        Ok(Self {
            path,
            main,
            toast,
            fsm,
            vm: VisibilityMap::new(),
            nblocks,
            toast_threshold: DEFAULT_TOAST_THRESHOLD,
            wal: None,
        })
    }

    /// Returns the main relation path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the number of heap blocks.
    #[must_use]
    pub fn nblocks(&self) -> u32 {
        self.nblocks
    }

    /// Returns the visibility map stub.
    #[must_use]
    pub fn visibility_map(&self) -> &VisibilityMap {
        &self.vm
    }

    /// Returns the recorded free space of `block`.
    #[must_use]
    pub fn free_space(&self, block: u32) -> u16 {
        self.fsm.get(block)
    }

    /// Returns the payload size above which values are stored out of line.
    #[must_use]
    pub fn toast_threshold(&self) -> usize {
        self.toast_threshold
    }

    /// Changes the toast threshold.
    pub fn set_toast_threshold(&mut self, threshold: usize) {
        self.toast_threshold = threshold;
    }

    /// Returns the toast relation.
    #[must_use]
    pub fn toast(&self) -> &ToastRelation {
        &self.toast
    }

    /// Starts writing full page images to a WAL in `dir`.
    ///
    /// Every heap page write after this call is logged (and flushed) before
    /// the page itself is written.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Wal`] when the WAL cannot be created.
    pub fn enable_wal(&mut self, dir: impl AsRef<Path>) -> Result<(), HeapError> {
        self.wal = Some(WalWriter::create(dir, WalConfig::default())?);
        Ok(())
    }

    /// Stops writing WAL records.
    pub fn disable_wal(&mut self) {
        self.wal = None;
    }

    /// Returns the WAL write position, or `None` when WAL is disabled.
    #[must_use]
    pub fn wal_write_lsn(&self) -> Option<rusty_wal::Lsn> {
        self.wal.as_ref().map(WalWriter::write_lsn)
    }

    /// Flushes the FSM and any cached pages.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a fork cannot be written.
    pub fn flush(&mut self) -> Result<(), HeapError> {
        self.main.flush()?;
        self.toast.flush()?;
        self.fsm.flush()?;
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
    pub fn insert(&mut self, header: HeapTupleHeader, values: &[Datum]) -> Result<Tid, HeapError> {
        let threshold = self.toast_threshold;
        let encoded = encode_tuple_external(&header, values, threshold, &mut self.toast)?;
        if encoded.len() > MAX_ITEM_SIZE {
            return Err(HeapError::TooLarge);
        }
        let needed = encoded.len() + ItemId::SIZE;
        let block = self.find_or_extend(needed)?;
        let mut page = self.main.read(block)?;
        let index = page.insert_item(&encoded)?;
        let free = u16::try_from(page.free_space()).unwrap_or(u16::MAX);
        self.write_page(block, &page, header.xmin())?;
        self.fsm.set(block, free);
        Ok(Tid::new(
            block,
            u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
        ))
    }

    /// Updates the tuple at `tid`: inserts a new version and marks the old one
    /// updated by `xmax` in command `cid`.
    ///
    /// A HOT-style attempt is made first: when the old page still has room,
    /// the new version is placed on the same page in a single page write.
    /// Otherwise the old version is marked and the new one goes wherever the
    /// free space map points.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] for an invalid `tid`,
    /// [`HeapError::TooLarge`] when the new tuple cannot fit on a page and
    /// [`HeapError`] for storage, toast or WAL failures.
    pub fn update(
        &mut self,
        tid: Tid,
        xmax: TransactionId,
        cid: CommandId,
        values: &[Datum],
    ) -> Result<Tid, HeapError> {
        let mut page = self.main.read(tid.block)?;
        let old_index = resolve_item(&page, usize::from(tid.offset))?;
        let old_id = page.item_id(old_index)?;
        if old_id.is_unused() {
            return Err(HeapError::Corrupt(format!(
                "update target {tid} is an unused line pointer"
            )));
        }
        decode_header(page.get_item(old_index)?)?;

        let new_header = HeapTupleHeader::new(xmax, cid);
        let threshold = self.toast_threshold;
        let encoded = encode_tuple_external(&new_header, values, threshold, &mut self.toast)?;
        if encoded.len() > MAX_ITEM_SIZE {
            return Err(HeapError::TooLarge);
        }
        let needed = encoded.len() + ItemId::SIZE;

        if page.free_space() >= needed {
            let new_index = page.insert_item(&encoded)?;
            with_item_mut(&mut page, old_index, |bytes| {
                let mut header = decode_header(bytes)?;
                header.mark_updated(xmax, cid);
                overwrite_header(bytes, &header)
            })?;
            let free = u16::try_from(page.free_space()).unwrap_or(u16::MAX);
            self.write_page(tid.block, &page, xmax)?;
            self.fsm.set(tid.block, free);
            return Ok(Tid::new(
                tid.block,
                u16::try_from(new_index).map_err(|_| HeapError::TooLarge)?,
            ));
        }

        with_item_mut(&mut page, old_index, |bytes| {
            let mut header = decode_header(bytes)?;
            header.mark_updated(xmax, cid);
            overwrite_header(bytes, &header)
        })?;
        let free = u16::try_from(page.free_space()).unwrap_or(u16::MAX);
        self.write_page(tid.block, &page, xmax)?;
        self.fsm.set(tid.block, free);

        let block = self.find_or_extend(needed)?;
        let mut page = self.main.read(block)?;
        let index = page.insert_item(&encoded)?;
        let free = u16::try_from(page.free_space()).unwrap_or(u16::MAX);
        self.write_page(block, &page, xmax)?;
        self.fsm.set(block, free);
        Ok(Tid::new(
            block,
            u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
        ))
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
    pub fn delete(
        &mut self,
        tid: Tid,
        xmax: TransactionId,
        cid: CommandId,
    ) -> Result<bool, HeapError> {
        let mut page = self.main.read(tid.block)?;
        let index = resolve_item(&page, usize::from(tid.offset))?;
        let id = page.item_id(index)?;
        if id.is_unused() {
            return Ok(false);
        }
        let mut changed = false;
        with_item_mut(&mut page, index, |bytes| {
            let mut header = decode_header(bytes)?;
            if header.has_xmax() {
                return Ok(());
            }
            header.mark_deleted(xmax, cid);
            overwrite_header(bytes, &header)?;
            changed = true;
            Ok(())
        })?;
        if changed {
            self.write_page(tid.block, &page, xmax)?;
        }
        Ok(changed)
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
    /// Only tuples whose MVCC visibility is
    /// [`Visibility::Visible`] are returned. The filter runs on the full tuple;
    /// the projection runs afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] when a page or tuple is malformed or a
    /// projection index is out of range, and [`HeapError`] for toast or storage
    /// failures.
    pub fn scan_with(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
        options: &ScanOptions<'_>,
    ) -> Result<Vec<ScanTuple>, HeapError> {
        let mut tuples = Vec::new();
        for block in 0..self.nblocks {
            let page = self.main.read(block)?;
            page.validate()?;
            let count = page.item_count();
            for index in 0..count {
                let id = page.item_id(index)?;
                if id.flags() != LP_NORMAL {
                    continue;
                }
                let bytes = page.get_item(index)?;
                let (header, values) = decode_tuple_with(bytes, &self.toast)?;
                if header.visibility(snapshot, clog, current_xid) != Visibility::Visible {
                    continue;
                }
                let mut tuple = ScanTuple {
                    tid: Tid::new(
                        block,
                        u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
                    ),
                    header,
                    values,
                };
                if let Some(filter) = options.filter
                    && !filter(&tuple)
                {
                    continue;
                }
                if let Some(projection) = options.projection {
                    tuple.values = project(&tuple.values, projection)?;
                }
                tuples.push(tuple);
            }
        }
        Ok(tuples)
    }

    /// Vacuum pass: freezes old tuples, removes dead ones, compacts pages and
    /// updates the visibility map stub.
    ///
    /// A tuple is dead when its inserting transaction aborted, or when its
    /// `xmax` committed and is older than `horizon.oldest_xmin()`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page is corrupt or a write fails.
    pub fn vacuum(
        &mut self,
        horizon: &FreezeHorizon,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<VacuumStats, HeapError> {
        let mut stats = VacuumStats::new();
        for block in 0..self.nblocks {
            stats.pages_scanned += 1;
            let mut page = self.main.read(block)?;
            page.validate()?;
            let count = page.item_count();
            let mut removed = 0u64;
            for index in 0..count {
                let id = page.item_id(index)?;
                if id.flags() == LP_UNUSED || id.flags() == LP_REDIRECT {
                    continue;
                }
                stats.tuples_scanned += 1;
                let mut header = decode_header(page.get_item(index)?)?;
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
                    set_item_id(&mut page, index, marker)?;
                    removed += 1;
                } else if !header.is_frozen() && horizon.can_freeze(header.xmin()) {
                    header.mark_frozen();
                    with_item_mut(&mut page, index, |bytes| overwrite_header(bytes, &header))?;
                    stats.record_frozen();
                }
            }
            let pruned = prune_page(&mut page, |_| Ok(false))?;
            stats.tuples_removed += removed + pruned.tuples_pruned;
            stats.dead_item_ids_pruned += pruned.dead_items_removed;
            let free = u16::try_from(page.free_space()).unwrap_or(u16::MAX);
            self.fsm.set(block, free);
            let all_visible =
                removed == 0 && pruned.dead_items_removed == 0 && pruned.redirects_removed == 0;
            if all_visible {
                self.vm.set_visible(block);
            } else {
                self.vm.clear(block);
            }
            self.write_page(block, &page, current_xid)?;
        }
        // Advancing the oldest-xmin horizon is the caller's decision; this
        // stub never claims it moved.
        stats.horizon_advanced = false;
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

    fn find_or_extend(&mut self, needed: usize) -> Result<u32, HeapError> {
        for _ in 0..=self.fsm.len() {
            let Some(block) = self.fsm.find(needed) else {
                break;
            };
            if block >= self.nblocks {
                self.fsm.remove(block);
                continue;
            }
            let page = self.main.read(block)?;
            if page.free_space() >= needed {
                return Ok(block);
            }
            self.fsm
                .set(block, u16::try_from(page.free_space()).unwrap_or(u16::MAX));
        }
        let page = init_page();
        let block = self.main.append(&page)?;
        self.nblocks = self.nblocks.checked_add(1).ok_or(HeapError::TooLarge)?;
        self.fsm
            .set(block, u16::try_from(page.free_space()).unwrap_or(u16::MAX));
        Ok(block)
    }

    fn write_page(&mut self, block: u32, page: &Page, xid: TransactionId) -> Result<(), HeapError> {
        if let Some(wal) = self.wal.as_mut() {
            let image = PageImage {
                block,
                page: page.as_bytes().to_vec(),
            };
            wal.append(xid.as_u32(), PAGE_IMAGE_RMID, 0, &image.encode())?;
            wal.flush()?;
        }
        self.main.write(block, page)
    }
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
    use super::{HeapTable, MCV_LIMIT, ScanOptions, Tid, compare_datums};
    use crate::error::HeapError;
    use crate::test_support::TempDir;
    use rusty_mvcc::{
        Clog, CommandId, FreezeHorizon, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus,
    };
    use rusty_storage::{ItemId, LP_NORMAL, MAX_ITEM_SIZE, Page, RelationFile};
    use rusty_types::Datum;
    use rusty_types::datetime::{Date, Interval, Time, Timestamp};
    use rusty_types::numeric::Numeric;
    use rusty_wal::{Lsn, PAGE_IMAGE_RMID, PageImage, TimelineId, WalReader};
    use std::cmp::Ordering;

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
        let mut clog = Clog::in_memory();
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
        let mut table = table(&dir);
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
        let mut table = table(&dir);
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
        let mut table = table(&dir);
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
        let mut table = table(&dir);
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
        assert!(table.toast().nblocks().unwrap() > 1);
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
        let mut table = table(&dir);
        let err = table
            .insert(
                HeapTupleHeader::new(xid(10), cid(0)),
                &[Datum::Array(vec![Datum::Int4(1)])],
            )
            .unwrap_err();
        assert!(matches!(err, HeapError::UnsupportedType(0)), "{err}");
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
        };
        assert!(matches!(
            table.scan_with(&visible_snapshot(), &clog, TransactionId::INVALID, &options),
            Err(HeapError::Corrupt(_))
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
}
