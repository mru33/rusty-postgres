//! The columnar table access method.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusty_mvcc::{
    Clog, CommandId, FreezeHorizon, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus,
    Visibility,
};
use rusty_storage::crc32c;
use rusty_types::Datum;
use rusty_wal::{Lsn, WalConfig, WalWriter};

use crate::aggregate::{Aggregate, ChunkAggregate, ChunkAggregator};
use crate::bitmap::DeleteVector;
use crate::bloom::{BloomFilter, DEFAULT_FALSE_POSITIVE_RATE};
use crate::column::{
    self, ColumnKind, CompressionPolicy, ZoneMap, ZoneValue, check_count, put_u32, put_u64,
};
use crate::error::TableError;
use crate::index::{IndexHandle, IndexMaintenance, IndexOperation};
use crate::part::{
    self, ChunkDescriptor, MvccChunks, PART_VERSION, Part, PartFooter, PartStats, RowGroupDirectory,
};
use crate::part_codec::{NoEncryption, PartCodec};
use crate::predicate::{Key, Predicate};
use crate::rowmap::{RowIdMap, StableRowId};
use crate::statistics::TableStatistics;
use crate::token::{TokenIndex, TokenQuery};
use crate::wal::{COLUMNAR_RMID, ColumnarRecord, ColumnarSnapshot};

/// A table row: one datum per column.
pub type Row = Vec<Datum>;

/// One row version with its MVCC metadata.
///
/// A version is visible while its inserting transaction is visible and its
/// deleting transaction is not. The same fields back row-store rows and the
/// per-row-group metadata arrays in parts.
#[derive(Debug, Clone, PartialEq)]
pub struct RowVersion {
    /// The row values.
    pub row: Row,
    /// Inserting transaction id.
    pub xmin: TransactionId,
    /// Deleting or updating transaction id, or [`TransactionId::INVALID`].
    pub xmax: TransactionId,
    /// Command id of the last change.
    pub cid: CommandId,
}

impl RowVersion {
    /// Creates a row version.
    #[must_use]
    pub fn new(row: Row, xmin: TransactionId, xmax: TransactionId, cid: CommandId) -> Self {
        Self {
            row,
            xmin,
            xmax,
            cid,
        }
    }

    /// Creates a version inserted by the non-MVCC API.
    ///
    /// Such a row is frozen, so it is visible to every snapshot.
    #[must_use]
    pub fn legacy(row: Row) -> Self {
        Self {
            row,
            xmin: TransactionId::FROZEN,
            xmax: TransactionId::INVALID,
            cid: CommandId::FIRST,
        }
    }

    /// Builds the equivalent heap tuple header.
    ///
    /// A frozen `xmin` sets the frozen flag. A valid `xmax` is recorded as a
    /// deletion (updates and deletes have the same visibility rules).
    #[must_use]
    pub fn header(&self) -> HeapTupleHeader {
        let mut header = HeapTupleHeader::new(self.xmin, self.cid);
        if self.xmin == TransactionId::FROZEN {
            header.mark_frozen();
        }
        if self.xmax.is_valid() {
            header.mark_deleted(self.xmax, self.cid);
        }
        header
    }
}

/// Snapshot and transaction status used by an MVCC scan.
pub struct MvccScan<'a> {
    /// Snapshot that decides which transactions are in progress.
    pub snapshot: &'a Snapshot,
    /// Commit log that decides committed versus aborted.
    pub clog: &'a Clog,
    /// Transaction performing the scan, or [`TransactionId::INVALID`].
    pub current_xid: TransactionId,
    /// Optional index-provided stable row ids.
    pub candidates: Option<&'a [StableRowId]>,
}

impl<'a> MvccScan<'a> {
    /// Creates a scan context.
    #[must_use]
    pub fn new(snapshot: &'a Snapshot, clog: &'a Clog, current_xid: TransactionId) -> Self {
        Self {
            snapshot,
            clog,
            current_xid,
            candidates: None,
        }
    }

    /// Restricts the scan to stable row ids supplied by an index.
    #[must_use]
    pub fn with_candidates(mut self, candidates: &'a [StableRowId]) -> Self {
        self.candidates = Some(candidates);
        self
    }
}

/// A source of transaction outcomes for vacuum and background compaction.
pub trait TransactionStatusSource {
    /// Returns the recorded status of `xid`.
    fn transaction_status(&self, xid: TransactionId) -> TransactionStatus;
}

impl TransactionStatusSource for Clog {
    fn transaction_status(&self, xid: TransactionId) -> TransactionStatus {
        self.get_status(xid)
    }
}

/// A thread-safe copy of the transaction statuses a compaction job needs.
///
/// The commit log owns non-`Send` sync hooks, so a worker thread receives this
/// snapshot instead of a reference to the log itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClogSnapshot {
    statuses: BTreeMap<u32, TransactionStatus>,
}

impl ClogSnapshot {
    /// Creates an empty snapshot; unknown ids read as in progress.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one status.
    pub fn insert(&mut self, xid: TransactionId, status: TransactionStatus) {
        self.statuses.insert(xid.as_u32(), status);
    }

    /// Builds a snapshot by querying `clog` for each id.
    #[must_use]
    pub fn from_clog(clog: &Clog, xids: impl IntoIterator<Item = TransactionId>) -> Self {
        let mut snapshot = Self::new();
        for xid in xids {
            snapshot.insert(xid, clog.get_status(xid));
        }
        snapshot
    }
}

impl TransactionStatusSource for ClogSnapshot {
    fn transaction_status(&self, xid: TransactionId) -> TransactionStatus {
        self.statuses
            .get(&xid.as_u32())
            .copied()
            .unwrap_or(TransactionStatus::InProgress)
    }
}

/// Result of [`ColumnarTable::vacuum_mvcc`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MvccVacuumStats {
    /// Row groups before vacuum.
    pub row_groups_before: u64,
    /// Row groups after vacuum.
    pub row_groups_after: u64,
    /// Rows removed as dead or aborted.
    pub rows_removed: u64,
    /// Rows whose `xmin` was frozen.
    pub rows_frozen: u64,
    /// Aborted `xmax` markers cleared.
    pub xmax_cleared: u64,
    /// Delete-vector entries removed.
    pub delete_entries_removed: u64,
    /// Stored bytes before vacuum.
    pub bytes_before: u64,
    /// Stored bytes after vacuum.
    pub bytes_after: u64,
}

/// Identifier of one row.
///
/// Row-store rows use [`RowId::ROW_STORE`] as their part id. Flushing,
/// compacting or vacuuming a source invalidates the identifiers that pointed
/// into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RowId {
    /// Part id, or [`RowId::ROW_STORE`] for the in-memory front.
    pub part: u64,
    /// Row position inside the part or row store.
    pub row: u32,
}

impl RowId {
    /// Part id used by rows that still live in the row-store front.
    pub const ROW_STORE: u64 = 0;

    /// Returns `true` when this row lives in the row-store front.
    #[must_use]
    pub fn is_row_store(self) -> bool {
        self.part == Self::ROW_STORE
    }
}

/// Direction of one sort key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortDirection {
    /// Ascending order.
    #[default]
    Asc,
    /// Descending order.
    Desc,
}

/// Where nulls appear in one sort key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NullsOrder {
    /// Nulls before every non-null value.
    First,
    /// Nulls after every non-null value.
    #[default]
    Last,
}

/// One column of a table's sort order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortKey {
    /// Column index.
    pub column: usize,
    /// Ascending or descending.
    pub direction: SortDirection,
    /// Null placement.
    pub nulls: NullsOrder,
}

impl SortKey {
    /// Ascending, nulls last.
    #[must_use]
    pub fn asc(column: usize) -> Self {
        Self {
            column,
            direction: SortDirection::Asc,
            nulls: NullsOrder::Last,
        }
    }

    /// Descending, nulls last.
    #[must_use]
    pub fn desc(column: usize) -> Self {
        Self {
            column,
            direction: SortDirection::Desc,
            nulls: NullsOrder::Last,
        }
    }

    /// Replaces the null placement.
    #[must_use]
    pub fn with_nulls(mut self, nulls: NullsOrder) -> Self {
        self.nulls = nulls;
        self
    }

    fn tag(self) -> (u8, u8) {
        (
            match self.direction {
                SortDirection::Asc => 0,
                SortDirection::Desc => 1,
            },
            match self.nulls {
                NullsOrder::First => 0,
                NullsOrder::Last => 1,
            },
        )
    }

    fn from_tags(column: usize, direction: u8, nulls: u8) -> Result<Self, TableError> {
        let direction = match direction {
            0 => SortDirection::Asc,
            1 => SortDirection::Desc,
            _ => return Err(TableError::corrupt("invalid sort direction")),
        };
        let nulls = match nulls {
            0 => NullsOrder::First,
            1 => NullsOrder::Last,
            _ => return Err(TableError::corrupt("invalid nulls order")),
        };
        Ok(Self {
            column,
            direction,
            nulls,
        })
    }
}

/// Configuration of a columnar table.
#[derive(Debug, Clone, PartialEq)]
pub struct TableOptions {
    /// Rows per row group and per flushed part.
    pub target_rows: usize,
    /// Default batch size for scans.
    pub batch_size: usize,
    /// Sort keys applied when parts are written.
    pub sorted_by: Vec<SortKey>,
    /// Policy for the optional LZ4 block stage.
    pub compression: CompressionPolicy,
    /// Minimum fractional saving required by [`CompressionPolicy::Auto`].
    pub min_compression_gain: f64,
}

impl Default for TableOptions {
    fn default() -> Self {
        Self {
            target_rows: 65_536,
            batch_size: 1_024,
            sorted_by: Vec::new(),
            compression: CompressionPolicy::Auto,
            min_compression_gain: 0.0,
        }
    }
}

/// Callback deciding whether a chunk's zone map can contain matching rows.
pub type ZoneFilter = Box<dyn Fn(usize, &ZoneMap) -> bool>;
/// Callback deciding whether a decoded value passes a predicate.
pub type ValueFilter = Box<dyn Fn(usize, &Datum) -> bool>;

/// A scan request with projection, batching and optional pruning filters.
pub struct ScanRequest {
    /// Columns to read and return, in output order.
    pub columns: Vec<usize>,
    /// Maximum rows per returned batch.
    pub batch_size: usize,
    /// Chunk-level pruning callback. Returning `false` skips the whole row
    /// group for that column.
    pub zone_filter: Option<ZoneFilter>,
    /// Value-level filtering callback. Rows with a rejected value are dropped.
    pub value_filter: Option<ValueFilter>,
    /// Structured predicates per column, eligible for encoded-domain pushdown.
    pub predicates: Vec<(usize, Predicate)>,
    /// Token queries per column, eligible for token-index pruning.
    pub token_queries: Vec<(usize, TokenQuery)>,
}

impl ScanRequest {
    /// Requests every column.
    #[must_use]
    pub fn all(column_count: usize) -> Self {
        Self::project(&(0..column_count).collect::<Vec<_>>())
    }

    /// Requests a subset of columns.
    #[must_use]
    pub fn project(columns: &[usize]) -> Self {
        Self {
            columns: columns.to_vec(),
            batch_size: TableOptions::default().batch_size,
            zone_filter: None,
            value_filter: None,
            predicates: Vec::new(),
            token_queries: Vec::new(),
        }
    }

    /// Sets the batch size.
    #[must_use]
    pub fn with_batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size.max(1);
        self
    }

    /// Installs a zone-map pruning callback.
    #[must_use]
    pub fn with_zone_filter(mut self, filter: impl Fn(usize, &ZoneMap) -> bool + 'static) -> Self {
        self.zone_filter = Some(Box::new(filter));
        self
    }

    /// Installs a value filtering callback.
    #[must_use]
    pub fn with_value_filter(mut self, filter: impl Fn(usize, &Datum) -> bool + 'static) -> Self {
        self.value_filter = Some(Box::new(filter));
        self
    }

    /// Installs a structured predicate for a column.
    ///
    /// Predicates can be evaluated inside dictionary, RLE and frame-of-reference
    /// chunks before values are materialized; the same predicate is also applied
    /// to row-store rows and to chunks that cannot answer it directly.
    #[must_use]
    pub fn with_predicate(mut self, column: usize, predicate: Predicate) -> Self {
        self.predicates.push((column, predicate));
        self
    }

    /// Installs a token query for a text column.
    ///
    /// The token index can prune whole chunks; the query is also evaluated per
    /// row so results are exact.
    #[must_use]
    pub fn with_token_query(mut self, column: usize, query: TokenQuery) -> Self {
        self.token_queries.push((column, query));
        self
    }
}

/// One batch returned by a [`TableScan`].
#[derive(Debug, Clone, PartialEq)]
pub struct RowBatch {
    /// Columns present in every returned row, in output order.
    pub columns: Vec<usize>,
    /// Returned rows.
    pub rows: Vec<Row>,
    /// Identifiers of the returned rows.
    pub row_ids: Vec<RowId>,
}

/// Counters describing what a scan actually did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanStats {
    /// Row groups examined.
    pub row_groups_scanned: u64,
    /// Row groups skipped by zone-map pruning.
    pub row_groups_pruned: u64,
    /// Column chunks decoded.
    pub chunks_decoded: u64,
    /// Columns whose chunks were decoded, in the order they were read.
    pub columns_decoded: Vec<usize>,
    /// Rows returned.
    pub rows_returned: u64,
    /// Rows dropped by the delete vector or a value filter.
    pub rows_filtered: u64,
    /// Chunks skipped by zone-map pruning.
    pub zone_map_pruned_chunks: u64,
    /// Chunks skipped by Bloom-filter pruning.
    pub bloom_pruned_chunks: u64,
    /// Chunks skipped by token-index pruning.
    pub token_index_pruned_chunks: u64,
    /// Chunks a scan expects to read after pruning.
    pub estimated_chunks_read: u64,
    /// Rows a scan expects to examine after pruning.
    pub estimated_rows_read: u64,
}

/// Result of [`ColumnarTable::aggregate_column_mvcc`].
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateScanResult {
    /// Aggregated value over the visible rows.
    pub value: ChunkAggregate,
    /// Pruning and decoding counters gathered while aggregating.
    pub stats: ScanStats,
}

/// Iterator of row batches.
pub trait TableScan {
    /// Returns the next batch, or `None` at the end of the scan.
    fn next_batch(&mut self) -> Result<Option<RowBatch>, TableError>;

    /// Returns the counters gathered so far.
    fn stats(&self) -> &ScanStats;
}

struct VecScan {
    batches: std::vec::IntoIter<RowBatch>,
    stats: ScanStats,
}

impl TableScan for VecScan {
    fn next_batch(&mut self) -> Result<Option<RowBatch>, TableError> {
        Ok(self.batches.next())
    }

    fn stats(&self) -> &ScanStats {
        &self.stats
    }
}

/// Hooks a heap-style table access method exposes.
pub trait TableAm {
    /// Starts a scan.
    fn scan(&self, request: &ScanRequest) -> Result<Box<dyn TableScan + '_>, TableError>;
    /// Inserts rows and returns their identifiers.
    fn insert(&mut self, rows: &[Row]) -> Result<Vec<RowId>, TableError>;
    /// Replaces rows; updates are deletes plus inserts in the row store.
    fn update(&mut self, updates: &[(RowId, Row)]) -> Result<usize, TableError>;
    /// Marks rows deleted.
    fn delete(&mut self, ids: &[RowId]) -> Result<usize, TableError>;
    /// Reclaims deleted space.
    fn vacuum(&mut self) -> Result<VacuumStats, TableError>;
    /// Collects column statistics.
    fn analyze(&mut self) -> Result<AnalyzeStats, TableError>;
}

/// Result of [`ColumnarTable::vacuum`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VacuumStats {
    /// Parts rewritten.
    pub parts_rewritten: u64,
    /// Rows removed.
    pub rows_removed: u64,
    /// Stored bytes before vacuum.
    pub bytes_before: u64,
    /// Stored bytes after vacuum.
    pub bytes_after: u64,
    /// Deleted rows still waiting in the row store.
    pub row_store_deleted: u64,
}

/// Statistics for one column from [`ColumnarTable::analyze`].
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnAnalysis {
    /// Column index.
    pub column: usize,
    /// Null values seen.
    pub null_count: u64,
    /// Distinct non-null values, compared by text representation.
    pub distinct: u64,
    /// Smallest value text, if any.
    pub min: Option<String>,
    /// Largest value text, if any.
    pub max: Option<String>,
}

/// Result of [`ColumnarTable::analyze`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AnalyzeStats {
    /// Live rows examined.
    pub row_count: u64,
    /// Per-column summary.
    pub columns: Vec<ColumnAnalysis>,
    /// Full planner statistics written to the part footers.
    pub statistics: TableStatistics,
}

/// Result of [`ColumnarTable::compact`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompactionStats {
    /// Parts before compaction.
    pub parts_before: u64,
    /// Parts after compaction.
    pub parts_after: u64,
    /// Rows before compaction, including deleted rows.
    pub rows_before: u64,
    /// Live rows after compaction.
    pub rows_after: u64,
    /// Deleted rows dropped.
    pub rows_removed: u64,
    /// Stored bytes before compaction.
    pub bytes_before: u64,
    /// Stored bytes after compaction.
    pub bytes_after: u64,
    /// Parts folded into others by this run.
    pub parts_merged: u64,
    /// Parts removed entirely.
    pub parts_removed: u64,
    /// Row versions written to fresh parts.
    pub rows_rewritten: u64,
}

/// Tuning knobs for background compaction.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionOptions {
    /// Minimum number of parts before a merge runs.
    pub min_parts: usize,
    /// Dead-row fraction that makes a part worth rewriting.
    pub dead_fraction: f64,
}

impl Default for CompactionOptions {
    fn default() -> Self {
        Self {
            min_parts: 2,
            dead_fraction: 0.2,
        }
    }
}

/// Counters returned by a bulk write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BulkStats {
    /// Rows appended.
    pub rows_written: u64,
    /// Parts written.
    pub parts_written: u64,
}

/// A buffered writer for large row streams.
///
/// Rows accumulate in memory and are written as row groups when the buffer
/// reaches the table's target row count, so a bulk load creates a bounded
/// number of parts instead of one part per row.
pub struct BulkWriter<'a> {
    table: &'a mut ColumnarTable,
    buffer: Vec<(StableRowId, RowVersion)>,
    xid: TransactionId,
    cid: CommandId,
    rows_written: u64,
    parts_written: u64,
}

impl<'a> BulkWriter<'a> {
    /// Creates a writer that tags rows with `xid` and `cid`.
    #[must_use]
    pub fn new(table: &'a mut ColumnarTable, xid: TransactionId, cid: CommandId) -> Self {
        Self {
            table,
            buffer: Vec::new(),
            xid,
            cid,
            rows_written: 0,
            parts_written: 0,
        }
    }

    /// Buffers one row, flushing when the target size is reached.
    pub fn append(&mut self, row: &Row) -> Result<(), TableError> {
        self.table.validate_row(row)?;
        let stable = self.table.row_id_map.reserve();
        self.buffer.push((
            stable,
            RowVersion::new(row.clone(), self.xid, TransactionId::INVALID, self.cid),
        ));
        self.rows_written += 1;
        if self.buffer.len() >= self.table.options.target_rows.max(1) {
            self.flush()?;
        }
        Ok(())
    }

    /// Buffers several rows.
    pub fn append_many(&mut self, rows: &[Row]) -> Result<(), TableError> {
        for row in rows {
            self.append(row)?;
        }
        Ok(())
    }

    /// Writes the buffered rows as parts now.
    pub fn flush(&mut self) -> Result<(), TableError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        sort_entries(&mut self.buffer, &self.table.options.sorted_by);
        let target = self.table.options.target_rows.max(1);
        let entries = std::mem::take(&mut self.buffer);
        for chunk in entries.chunks(target) {
            let versions: Vec<RowVersion> =
                chunk.iter().map(|(_, version)| version.clone()).collect();
            let Some(part) = self.table.create_part_versions(&versions, 0)? else {
                continue;
            };
            for (offset, (stable, _)) in chunk.iter().enumerate() {
                self.table.row_id_map.set(
                    *stable,
                    RowId {
                        part: part.id(),
                        row: offset as u32,
                    },
                );
            }
            self.table.parts.push(part);
            self.parts_written += 1;
        }
        self.table.persist_row_map()?;
        Ok(())
    }

    /// Flushes and returns the counters.
    pub fn finish(mut self) -> Result<BulkStats, TableError> {
        self.flush()?;
        self.table.log_wal_snapshot()?;
        Ok(BulkStats {
            rows_written: self.rows_written,
            parts_written: self.parts_written,
        })
    }
}

#[derive(Debug)]
struct StoredRow {
    stable: StableRowId,
    version: RowVersion,
}

#[derive(Debug, Default)]
struct RowStore {
    rows: Vec<Option<StoredRow>>,
}

impl RowStore {
    fn insert(&mut self, version: RowVersion, stable: StableRowId) -> u32 {
        let index = self.rows.len() as u32;
        self.rows.push(Some(StoredRow { stable, version }));
        index
    }

    fn delete(&mut self, index: u32) -> bool {
        match self.rows.get_mut(index as usize) {
            Some(slot @ Some(_)) => {
                *slot = None;
                true
            }
            _ => false,
        }
    }

    fn stable_at(&self, index: u32) -> Option<StableRowId> {
        self.rows
            .get(index as usize)?
            .as_ref()
            .map(|stored| stored.stable)
    }

    fn row_at(&self, index: u32) -> Option<&Row> {
        self.rows
            .get(index as usize)?
            .as_ref()
            .map(|stored| &stored.version.row)
    }

    fn mark_deleted(&mut self, index: u32, xmax: TransactionId, cid: CommandId) -> bool {
        match self.rows.get_mut(index as usize) {
            Some(Some(stored)) if !stored.version.xmax.is_valid() => {
                stored.version.xmax = xmax;
                stored.version.cid = cid;
                true
            }
            _ => false,
        }
    }

    /// Removes the deletion/update marker from a row-store version.
    fn clear_xmax(&mut self, index: u32) -> bool {
        match self.rows.get_mut(index as usize) {
            Some(Some(stored)) if stored.version.xmax.is_valid() => {
                stored.version.xmax = TransactionId::INVALID;
                // The single `cid` field was overwritten by the undone delete or
                // update; reset it to the first command so the row is visible to
                // the current transaction.
                stored.version.cid = CommandId::FIRST;
                true
            }
            _ => false,
        }
    }

    fn versions(&self) -> impl Iterator<Item = (u32, StableRowId, &RowVersion)> {
        self.rows.iter().enumerate().filter_map(|(index, stored)| {
            stored
                .as_ref()
                .map(|stored| (index as u32, stored.stable, &stored.version))
        })
    }

    fn live_count(&self) -> usize {
        self.rows.iter().filter(|stored| stored.is_some()).count()
    }

    fn deleted_count(&self) -> usize {
        self.rows.iter().filter(|stored| stored.is_none()).count()
    }

    fn clear(&mut self) {
        self.rows.clear();
    }

    /// Drops empty slots at the end of the store.
    ///
    /// Deletions leave holes so live row positions stay stable. Once the tail
    /// is empty those slots can never be addressed again, and keeping them
    /// would let the high-water mark grow without bound across delete/insert
    /// cycles that never flush.
    fn truncate_trailing_empty(&mut self) {
        while self.rows.last().is_some_and(Option::is_none) {
            self.rows.pop();
        }
    }
}

const META_MAGIC: [u8; 8] = *b"RCMETA01";

/// A columnar table backed by relation-file parts and an in-memory row store.
pub struct ColumnarTable {
    path: PathBuf,
    column_count: usize,
    options: TableOptions,
    parts: Vec<Part>,
    row_store: RowStore,
    row_id_map: RowIdMap,
    indexes: IndexMaintenance,
    pending_index: BTreeMap<u32, Vec<StableRowId>>,
    codec: Arc<dyn PartCodec>,
    next_part_id: u64,
    wal: Option<WalWriter>,
}

impl std::fmt::Debug for ColumnarTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColumnarTable")
            .field("path", &self.path)
            .field("column_count", &self.column_count)
            .field("parts", &self.parts.len())
            .field("row_store_rows", &self.row_store.live_count())
            .field("wal", &self.wal.is_some())
            .finish_non_exhaustive()
    }
}

impl ColumnarTable {
    /// Creates a table directory.
    pub fn create(
        path: impl AsRef<Path>,
        column_count: usize,
        options: TableOptions,
    ) -> Result<Self, TableError> {
        if column_count == 0 {
            return Err(TableError::invalid_row("a table needs at least one column"));
        }
        let path = path.as_ref().to_path_buf();
        std::fs::create_dir_all(&path)?;
        write_meta(&path, column_count, &options)?;
        let row_id_map = RowIdMap::new();
        std::fs::write(path.join("rowids.map"), row_id_map.encode())?;
        Ok(Self {
            path,
            column_count,
            options,
            parts: Vec::new(),
            row_store: RowStore::default(),
            row_id_map,
            indexes: IndexMaintenance::new(),
            pending_index: BTreeMap::new(),
            codec: Arc::new(NoEncryption),
            next_part_id: 1,
            wal: None,
        })
    }

    /// Opens an existing table directory.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, TableError> {
        Self::open_with_codec(path, Arc::new(NoEncryption))
    }

    /// Opens an existing table directory with a part codec.
    pub fn open_with_codec(
        path: impl AsRef<Path>,
        codec: Arc<dyn PartCodec>,
    ) -> Result<Self, TableError> {
        let path = path.as_ref().to_path_buf();
        let (column_count, options) = read_meta(&path)?;
        let mut parts = Vec::new();
        let mut next_part_id = 1u64;
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(id) = part_id_from_name(name) else {
                continue;
            };
            let part = Part::open_with_codec(id, entry.path(), Arc::clone(&codec))?;
            next_part_id = next_part_id.max(id + 1);
            parts.push(part);
        }
        parts.sort_by_key(Part::id);
        let row_id_map = match std::fs::read(path.join("rowids.map")) {
            Ok(bytes) => RowIdMap::decode(&bytes)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => RowIdMap::new(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self {
            path,
            column_count,
            options,
            parts,
            row_store: RowStore::default(),
            row_id_map,
            indexes: IndexMaintenance::new(),
            pending_index: BTreeMap::new(),
            codec,
            next_part_id,
            wal: None,
        })
    }

    /// Number of columns.
    #[must_use]
    pub fn column_count(&self) -> usize {
        self.column_count
    }

    /// Table options.
    #[must_use]
    pub fn options(&self) -> TableOptions {
        self.options.clone()
    }

    /// Table directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Starts writing columnar WAL records to the WAL in `dir`.
    ///
    /// Every logical mutation logs a full-state snapshot before returning.
    ///
    /// # Errors
    ///
    /// Returns [`TableError::Wal`] when the WAL cannot be created.
    pub fn enable_wal(&mut self, dir: impl AsRef<Path>) -> Result<(), TableError> {
        let writer = WalWriter::create(dir, WalConfig::default())?;
        self.wal = Some(writer);
        Ok(())
    }

    /// Stops writing columnar WAL records.
    pub fn disable_wal(&mut self) {
        self.wal = None;
    }

    /// Returns the WAL write position, or `None` when WAL is disabled.
    #[must_use]
    pub fn wal_write_lsn(&self) -> Option<Lsn> {
        self.wal.as_ref().map(WalWriter::write_lsn)
    }

    fn snapshot_entries(&self) -> Result<Vec<(StableRowId, RowVersion)>, TableError> {
        let mut entries = self.collect_part_entries()?;
        for (_, stable, version) in self.row_store.versions() {
            entries.push((stable, version.clone()));
        }
        Ok(entries)
    }

    /// Logs one full-state snapshot when WAL is enabled.
    fn log_wal_snapshot(&mut self) -> Result<(), TableError> {
        if self.wal.is_none() {
            return Ok(());
        }
        let entries = self.snapshot_entries()?;
        let column_count = u32::try_from(self.column_count)
            .map_err(|_| TableError::corrupt("column count does not fit u32"))?;
        let record = ColumnarRecord::Snapshot(ColumnarSnapshot {
            column_count,
            next_stable: self.row_id_map.next(),
            rows: entries,
        });
        let payload = record.encode()?;
        let Some(writer) = self.wal.as_mut() else {
            return Ok(());
        };
        writer.append(0, COLUMNAR_RMID, record.info(), &payload)?;
        writer.flush()?;
        Ok(())
    }

    /// Replaces the table's logical contents with a decoded WAL snapshot.
    ///
    /// Existing part files are removed, the row-store front is rebuilt with
    /// the snapshot's versions and stable ids, and the state is persisted as
    /// a fresh part so the data directory matches the WAL state.
    pub(crate) fn restore_wal_snapshot(
        &mut self,
        snapshot: &ColumnarSnapshot,
    ) -> Result<(), TableError> {
        if snapshot.column_count as usize != self.column_count {
            return Err(TableError::corrupt(format!(
                "columnar WAL snapshot has {} columns, table has {}",
                snapshot.column_count, self.column_count
            )));
        }
        for (_, version) in &snapshot.rows {
            self.validate_row(&version.row)?;
        }
        let next_stable = snapshot
            .rows
            .iter()
            .map(|(stable, _)| stable.as_u64().saturating_add(1))
            .chain(std::iter::once(snapshot.next_stable))
            .max()
            .unwrap_or(1)
            .max(1);
        for part in &self.parts {
            match std::fs::remove_file(part.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.parts.clear();
        self.row_store.clear();
        self.row_id_map.reset(next_stable);
        for (stable, version) in &snapshot.rows {
            if self.row_id_map.get(*stable).is_some() {
                return Err(TableError::corrupt(
                    "duplicate stable row id in WAL snapshot",
                ));
            }
            let index = u32::try_from(self.row_store.rows.len())
                .map_err(|_| TableError::corrupt("too many rows in WAL snapshot"))?;
            let physical = RowId {
                part: RowId::ROW_STORE,
                row: index,
            };
            self.row_id_map.set(*stable, physical);
            let inserted = self.row_store.insert(version.clone(), *stable);
            debug_assert_eq!(inserted, index);
        }
        self.persist_row_map()?;
        if !self.row_store.rows.is_empty() {
            self.flush()?;
        }
        Ok(())
    }

    /// Installs the codec used for subsequent part writes.
    ///
    /// Existing parts are not re-encrypted; rewrite them with `reencode` after
    /// changing the codec when they must use the new one.
    pub fn set_part_codec(&mut self, codec: Arc<dyn PartCodec>) {
        self.codec = codec;
    }

    /// The codec used for part I/O.
    #[must_use]
    pub fn part_codec(&self) -> &dyn PartCodec {
        self.codec.as_ref()
    }

    /// Stored parts, ordered by id.
    #[must_use]
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// Number of stored parts.
    #[must_use]
    pub fn part_count(&self) -> usize {
        self.parts.len()
    }

    /// Number of live rows in the row-store front.
    #[must_use]
    pub fn row_store_rows(&self) -> usize {
        self.row_store.live_count()
    }

    /// Per-part statistics.
    #[must_use]
    pub fn part_stats(&self) -> Vec<PartStats> {
        self.parts.iter().map(Part::stats).collect()
    }

    /// Stable row id map for index integration.
    #[must_use]
    pub fn row_id_map(&self) -> &RowIdMap {
        &self.row_id_map
    }

    /// Registers a secondary index handle.
    pub fn register_index(&mut self, handle: Box<dyn IndexHandle>) {
        self.indexes.register(handle);
    }

    /// Number of registered index handles.
    #[must_use]
    pub fn index_count(&self) -> usize {
        self.indexes.len()
    }

    fn record_index_change(
        &mut self,
        operation: IndexOperation,
        xid: TransactionId,
        stable: StableRowId,
        old_row: Option<&Row>,
        new_row: Option<&Row>,
    ) -> Result<(), TableError> {
        self.indexes.notify(
            operation,
            xid,
            stable,
            old_row.map(Vec::as_slice),
            new_row.map(Vec::as_slice),
        )?;
        if matches!(
            operation,
            IndexOperation::Insert | IndexOperation::Update | IndexOperation::Delete
        ) {
            self.pending_index
                .entry(xid.as_u32())
                .or_default()
                .push(stable);
        }
        Ok(())
    }

    fn finish_index_transaction(
        &mut self,
        xid: TransactionId,
        committed: bool,
    ) -> Result<(), TableError> {
        let pending = self.pending_index.remove(&xid.as_u32()).unwrap_or_default();
        let unique: BTreeSet<StableRowId> = pending.into_iter().collect();
        for stable in unique {
            self.indexes.notify(
                if committed {
                    IndexOperation::Commit
                } else {
                    IndexOperation::Abort
                },
                xid,
                stable,
                None,
                None,
            )?;
        }
        Ok(())
    }

    /// Replays index entries from authoritative part and row-store state.
    ///
    /// Register handles first, then call this after a reopen or a crash. The
    /// replay emits [`IndexOperation::Rebuild`] for every stored version.
    pub fn rebuild_indexes(&mut self) -> Result<(), TableError> {
        let mut events: Vec<(StableRowId, Row)> = Vec::new();
        for part in &self.parts {
            for (index, version) in read_part_versions(part, self.column_count)?
                .into_iter()
                .enumerate()
            {
                let physical = RowId {
                    part: part.id(),
                    row: index as u32,
                };
                if let Some(stable) = self.row_id_map.stable_for(physical) {
                    events.push((stable, version.row));
                }
            }
        }
        for (_, stable, version) in self.row_store.versions() {
            events.push((stable, version.row.clone()));
        }
        for (stable, row) in events {
            self.indexes.notify(
                IndexOperation::Rebuild,
                TransactionId::INVALID,
                stable,
                None,
                Some(&row),
            )?;
        }
        Ok(())
    }

    fn persist_row_map(&self) -> Result<(), TableError> {
        std::fs::write(
            self.path.join("rowids.map"),
            self.row_id_map.without_row_store().encode(),
        )?;
        Ok(())
    }

    /// Planner statistics stored in the part footers, if `ANALYZE` has run.
    #[must_use]
    pub fn statistics(&self) -> Option<&TableStatistics> {
        self.parts
            .iter()
            .find_map(|part| part.footer().statistics.as_ref())
    }

    fn part_path(&self, id: u64) -> PathBuf {
        self.path.join(format!("part-{id:020}.rcp"))
    }

    fn validate_row(&self, row: &Row) -> Result<(), TableError> {
        if row.len() != self.column_count {
            return Err(TableError::invalid_row(format!(
                "expected {} columns, got {}",
                self.column_count,
                row.len()
            )));
        }
        for value in row {
            let _ = ColumnKind::of(value)?;
        }
        Ok(())
    }

    fn create_part_versions(
        &mut self,
        versions: &[RowVersion],
        vacuum_horizon: u32,
    ) -> Result<Option<Part>, TableError> {
        if versions.is_empty() {
            return Ok(None);
        }
        let (data, footer) = self.build_part(versions, vacuum_horizon)?;
        let blob = part::assemble_part_with_codec(&data, &footer, self.codec.as_ref())?;
        let id = self.next_part_id;
        self.next_part_id += 1;
        let path = self.part_path(id);
        part::write_part_bytes(&path, &blob)?;
        Ok(Some(Part::open_with_codec(
            id,
            &path,
            Arc::clone(&self.codec),
        )?))
    }

    fn build_part(
        &self,
        versions: &[RowVersion],
        vacuum_horizon: u32,
    ) -> Result<(Vec<u8>, PartFooter), TableError> {
        let mut ordered = versions.to_vec();
        sort_versions(&mut ordered, &self.options.sorted_by);
        let mut data = Vec::new();
        let mut row_groups = Vec::new();
        let mut first_row = 0u64;
        for chunk_versions in ordered.chunks(self.options.target_rows.max(1)) {
            let mut chunks = Vec::with_capacity(self.column_count);
            for column in 0..self.column_count {
                let values: Vec<Datum> = chunk_versions
                    .iter()
                    .map(|version| version.row[column].clone())
                    .collect();
                let encoded = column::encode_chunk_with(
                    &values,
                    self.options.compression,
                    self.options.min_compression_gain,
                )?;
                let bloom = build_bloom(encoded.kind, &values);
                let token_index = build_token_index(encoded.kind, &values);
                chunks.push(append_encoded(
                    &mut data,
                    column as u32,
                    encoded,
                    bloom,
                    token_index,
                ));
            }
            let xmin: Vec<u32> = chunk_versions
                .iter()
                .map(|version| version.xmin.as_u32())
                .collect();
            let xmax: Vec<u32> = chunk_versions
                .iter()
                .map(|version| version.xmax.as_u32())
                .collect();
            let cid: Vec<u32> = chunk_versions
                .iter()
                .map(|version| version.cid.as_u32())
                .collect();
            let base = self.column_count as u32;
            let mvcc = MvccChunks {
                xmin: encode_meta(&mut data, base, &xmin)?,
                xmax: encode_meta(&mut data, base + 1, &xmax)?,
                cid: encode_meta(&mut data, base + 2, &cid)?,
            };
            let row_count = chunk_versions.len() as u64;
            row_groups.push(RowGroupDirectory {
                first_row,
                row_count,
                chunks,
                mvcc: Some(mvcc),
            });
            first_row += row_count;
        }
        let mut delete_vector = DeleteVector::new(ordered.len());
        for (index, version) in ordered.iter().enumerate() {
            if version.xmax.is_valid() {
                delete_vector.mark(index, version.xmax.as_u32());
            }
        }
        let footer = PartFooter {
            version: PART_VERSION,
            column_count: self.column_count as u32,
            total_rows: ordered.len() as u64,
            vacuum_horizon,
            codec: 0,
            key_id: 0,
            nonce: [0; 12],
            row_groups,
            delete_vector,
            statistics: None,
        };
        Ok((data, footer))
    }

    /// Flushes every row-store version into parts.
    pub fn flush(&mut self) -> Result<usize, TableError> {
        let mut entries: Vec<(StableRowId, RowVersion)> = self
            .row_store
            .versions()
            .map(|(_, stable, version)| (stable, version.clone()))
            .collect();
        if entries.is_empty() {
            self.row_store.clear();
            return Ok(0);
        }
        sort_entries(&mut entries, &self.options.sorted_by);
        let versions: Vec<RowVersion> =
            entries.iter().map(|(_, version)| version.clone()).collect();
        let part = self
            .create_part_versions(&versions, 0)?
            .ok_or_else(|| TableError::corrupt("empty flush produced no part"))?;
        for (offset, (stable, _)) in entries.iter().enumerate() {
            self.row_id_map.set(
                *stable,
                RowId {
                    part: part.id(),
                    row: offset as u32,
                },
            );
        }
        self.parts.push(part);
        self.row_store.clear();
        self.persist_row_map()?;
        Ok(entries.len())
    }

    /// Merges all parts and row-store versions into fresh parts.
    ///
    /// Rows deleted through the non-MVCC API are dropped. Versions with a
    /// real `xmax` are preserved so older snapshots keep seeing them; use
    /// [`ColumnarTable::vacuum_mvcc`] to reclaim those.
    pub fn compact(&mut self) -> Result<CompactionStats, TableError> {
        self.flush()?;
        let parts_before = self.parts.len() as u64;
        let bytes_before: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_before: u64 = self.parts.iter().map(Part::row_count).sum();
        let entries = self.collect_part_entries()?;
        let mut removed = Vec::new();
        let kept: Vec<(StableRowId, RowVersion)> = entries
            .into_iter()
            .filter(|(stable, version)| {
                if version.xmax == TransactionId::FROZEN {
                    removed.push(*stable);
                    false
                } else {
                    true
                }
            })
            .collect();
        for part in &self.parts {
            std::fs::remove_file(part.path())?;
        }
        self.parts.clear();
        self.write_entries(kept.clone(), 0)?;
        self.retain_stable(&kept)?;
        for stable in removed {
            self.indexes.notify(
                IndexOperation::Vacuum,
                TransactionId::INVALID,
                stable,
                None,
                None,
            )?;
        }
        let bytes_after: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_after = kept.len() as u64;
        let parts_after = self.parts.len() as u64;
        self.log_wal_snapshot()?;
        Ok(CompactionStats {
            parts_before,
            parts_after,
            rows_before,
            rows_after,
            rows_removed: rows_before.saturating_sub(rows_after),
            bytes_before,
            bytes_after,
            parts_merged: parts_before.saturating_sub(parts_after),
            parts_removed: 0,
            rows_rewritten: rows_after,
        })
    }

    /// Rewrites every part sorted by `columns` (ascending, nulls last).
    pub fn cluster(&mut self, columns: &[usize]) -> Result<CompactionStats, TableError> {
        let keys: Vec<SortKey> = columns.iter().copied().map(SortKey::asc).collect();
        self.cluster_by(&keys)
    }

    /// Rewrites every part with an explicit per-column sort order.
    pub fn cluster_by(&mut self, keys: &[SortKey]) -> Result<CompactionStats, TableError> {
        for key in keys {
            if key.column >= self.column_count {
                return Err(TableError::invalid_row(format!(
                    "cluster column {} is out of range",
                    key.column
                )));
            }
        }
        self.flush()?;
        let parts_before = self.parts.len() as u64;
        let bytes_before: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_before: u64 = self.parts.iter().map(Part::row_count).sum();
        let entries = self.collect_part_entries()?;
        let mut removed = Vec::new();
        let kept: Vec<(StableRowId, RowVersion)> = entries
            .into_iter()
            .filter(|(stable, version)| {
                if version.xmax == TransactionId::FROZEN {
                    removed.push(*stable);
                    false
                } else {
                    true
                }
            })
            .collect();
        for part in &self.parts {
            std::fs::remove_file(part.path())?;
        }
        self.parts.clear();
        self.options.sorted_by = keys.to_vec();
        write_meta(&self.path, self.column_count, &self.options)?;
        self.write_entries(kept.clone(), 0)?;
        self.retain_stable(&kept)?;
        for stable in removed {
            self.indexes.notify(
                IndexOperation::Vacuum,
                TransactionId::INVALID,
                stable,
                None,
                None,
            )?;
        }
        let bytes_after: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_after = kept.len() as u64;
        let parts_after = self.parts.len() as u64;
        self.log_wal_snapshot()?;
        Ok(CompactionStats {
            parts_before,
            parts_after,
            rows_before,
            rows_after,
            rows_removed: rows_before.saturating_sub(rows_after),
            bytes_before,
            bytes_after,
            parts_merged: parts_before.saturating_sub(parts_after),
            parts_removed: 0,
            rows_rewritten: rows_after,
        })
    }

    /// Rewrites every part with a new compression policy.
    ///
    /// `min_gain` is the fractional saving required by
    /// [`CompressionPolicy::Auto`] and is ignored by the other policies.
    pub fn reencode(
        &mut self,
        compression: CompressionPolicy,
        min_gain: f64,
    ) -> Result<CompactionStats, TableError> {
        if !min_gain.is_finite() || !(0.0..=1.0).contains(&min_gain) {
            return Err(TableError::invalid_row(
                "minimum compression gain must be between 0 and 1",
            ));
        }
        self.flush()?;
        let parts_before = self.parts.len() as u64;
        let bytes_before: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_before: u64 = self.parts.iter().map(Part::row_count).sum();
        let entries = self.collect_part_entries()?;
        for part in &self.parts {
            std::fs::remove_file(part.path())?;
        }
        self.parts.clear();
        self.options.compression = compression;
        self.options.min_compression_gain = min_gain;
        write_meta(&self.path, self.column_count, &self.options)?;
        self.write_entries(entries.clone(), 0)?;
        self.retain_stable(&entries)?;
        let bytes_after: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_after = entries.len() as u64;
        let parts_after = self.parts.len() as u64;
        self.log_wal_snapshot()?;
        Ok(CompactionStats {
            parts_before,
            parts_after,
            rows_before,
            rows_after,
            rows_removed: rows_before.saturating_sub(rows_after),
            bytes_before,
            bytes_after,
            parts_merged: parts_before.saturating_sub(parts_after),
            parts_removed: 0,
            rows_rewritten: rows_after,
        })
    }

    /// Compacts in the background style: folds the row store, reclaims dead
    /// rows under `horizon`, and merges parts when enough of them exist.
    pub fn compact_background(
        &mut self,
        horizon: TransactionId,
        statuses: &dyn TransactionStatusSource,
        options: &CompactionOptions,
    ) -> Result<CompactionStats, TableError> {
        let parts_before = self.parts.len() as u64;
        let bytes_before: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_before: u64 = self.parts.iter().map(Part::row_count).sum::<u64>()
            + self.row_store.live_count() as u64;
        self.flush()?;
        let parts_after_flush = self.parts.len() as u64;

        let needs_vacuum = self.parts.iter().any(|part| {
            let rows = part.row_count() as f64;
            let dead = part.footer().delete_vector.count_ones() as f64;
            rows > 0.0 && dead / rows > options.dead_fraction
        });
        if needs_vacuum {
            self.vacuum_mvcc_statuses(horizon, statuses)?;
        }
        let parts_after_vacuum = self.parts.len() as u64;

        let mut parts_merged = 0;
        if self.parts.len() >= options.min_parts.max(2) {
            let entries = self.collect_part_entries()?;
            for part in &self.parts {
                std::fs::remove_file(part.path())?;
            }
            self.parts.clear();
            self.write_entries(entries.clone(), horizon.as_u32())?;
            self.retain_stable(&entries)?;
            parts_merged = parts_after_vacuum.saturating_sub(self.parts.len() as u64);
        }
        let parts_after = self.parts.len() as u64;
        let bytes_after: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_after = self.parts.iter().map(Part::row_count).sum::<u64>()
            + self.row_store.live_count() as u64;
        self.log_wal_snapshot()?;
        Ok(CompactionStats {
            parts_before,
            parts_after,
            rows_before,
            rows_after,
            rows_removed: rows_before.saturating_sub(rows_after),
            bytes_before,
            bytes_after,
            parts_merged,
            parts_removed: parts_after_flush.saturating_sub(parts_after_vacuum),
            rows_rewritten: rows_after,
        })
    }

    /// Computes the vacuum horizon from live snapshots.
    ///
    /// The oldest bound is the minimum of every snapshot's `xmin` and its
    /// in-progress ids. With no snapshots the fallback is
    /// [`TransactionId::FIRST_NORMAL`], which reclaims aborted inserts and
    /// legacy deletes but no committed deletion.
    #[must_use]
    pub fn vacuum_horizon(snapshots: &[Snapshot]) -> FreezeHorizon {
        let oldest = snapshots
            .iter()
            .map(|snapshot| {
                let mut oldest = snapshot.xmin();
                for &xid in snapshot.xip() {
                    if xid.is_older_than(oldest) {
                        oldest = xid;
                    }
                }
                oldest
            })
            .min_by(|left, right| {
                if left.is_older_than(*right) {
                    Ordering::Less
                } else if right.is_older_than(*left) {
                    Ordering::Greater
                } else {
                    Ordering::Equal
                }
            })
            .unwrap_or(TransactionId::FIRST_NORMAL);
        FreezeHorizon::new(oldest, oldest)
    }

    /// Vacuums using the horizon derived from live snapshots.
    pub fn vacuum_mvcc_from_snapshots(
        &mut self,
        snapshots: &[Snapshot],
        clog: &Clog,
    ) -> Result<MvccVacuumStats, TableError> {
        let horizon = Self::vacuum_horizon(snapshots);
        self.vacuum_mvcc(horizon.oldest_xmin(), clog)
    }

    fn collect_part_entries(&self) -> Result<Vec<(StableRowId, RowVersion)>, TableError> {
        let reverse: BTreeMap<RowId, StableRowId> = self
            .row_id_map
            .entries()
            .map(|(stable, row)| (row, stable))
            .collect();
        let mut entries = Vec::new();
        let mut placeholder = u64::MAX;
        for part in &self.parts {
            for (index, version) in read_part_versions(part, self.column_count)?
                .into_iter()
                .enumerate()
            {
                let physical = RowId {
                    part: part.id(),
                    row: index as u32,
                };
                let stable = reverse.get(&physical).copied().unwrap_or_else(|| {
                    let stable = StableRowId::from_u64(placeholder);
                    placeholder = placeholder.wrapping_sub(1);
                    stable
                });
                entries.push((stable, version));
            }
        }
        Ok(entries)
    }

    pub(crate) fn write_entries(
        &mut self,
        mut entries: Vec<(StableRowId, RowVersion)>,
        horizon: u32,
    ) -> Result<usize, TableError> {
        if entries.is_empty() {
            return Ok(0);
        }
        sort_entries(&mut entries, &self.options.sorted_by);
        let versions: Vec<RowVersion> =
            entries.iter().map(|(_, version)| version.clone()).collect();
        let part = self
            .create_part_versions(&versions, horizon)?
            .ok_or_else(|| TableError::corrupt("non-empty rewrite produced no part"))?;
        for (offset, (stable, _)) in entries.iter().enumerate() {
            self.row_id_map.set(
                *stable,
                RowId {
                    part: part.id(),
                    row: offset as u32,
                },
            );
        }
        self.parts.push(part);
        Ok(entries.len())
    }

    fn retain_stable(&mut self, entries: &[(StableRowId, RowVersion)]) -> Result<(), TableError> {
        let kept: std::collections::BTreeSet<StableRowId> =
            entries.iter().map(|(stable, _)| *stable).collect();
        let row_store: std::collections::BTreeSet<StableRowId> = self
            .row_id_map
            .entries()
            .filter(|(_, row)| row.part == RowId::ROW_STORE)
            .map(|(stable, _)| stable)
            .collect();
        self.row_id_map
            .retain(|stable| kept.contains(&stable) || row_store.contains(&stable));
        self.persist_row_map()
    }

    /// Appends row versions directly to the row store without flushing.
    fn append_row_store(&mut self, versions: &[RowVersion]) -> Result<Vec<RowId>, TableError> {
        let mut ids = Vec::with_capacity(versions.len());
        for version in versions {
            self.validate_row(&version.row)?;
            let physical = RowId {
                part: RowId::ROW_STORE,
                row: self.row_store.rows.len() as u32,
            };
            let stable = self.row_id_map.allocate(physical);
            let index = self.row_store.insert(version.clone(), stable);
            debug_assert_eq!(index, physical.row);
            ids.push(physical);
        }
        Ok(ids)
    }

    /// Starts an MVCC scan: only versions visible to `context` are returned.
    ///
    /// Delete-vector entries carry their `xmax`, so a row position is never
    /// treated as dead without consulting the snapshot and commit log.
    pub fn scan_mvcc(
        &self,
        request: &ScanRequest,
        context: &MvccScan<'_>,
    ) -> Result<Box<dyn TableScan + '_>, TableError> {
        for &column in &request.columns {
            if column >= self.column_count {
                return Err(TableError::invalid_row(format!(
                    "projected column {column} is out of range"
                )));
            }
        }
        for (column, _) in &request.predicates {
            if *column >= self.column_count {
                return Err(TableError::invalid_row(format!(
                    "predicate column {column} is out of range"
                )));
            }
        }
        for (column, _) in &request.token_queries {
            if *column >= self.column_count {
                return Err(TableError::invalid_row(format!(
                    "token column {column} is out of range"
                )));
            }
        }
        let batch_size = request.batch_size.max(1);
        let mut batches: Vec<RowBatch> = Vec::new();
        let mut stats = ScanStats::default();
        let mut pending_rows: Vec<Row> = Vec::new();
        let mut pending_ids: Vec<RowId> = Vec::new();
        let mut predicates_by_column: BTreeMap<usize, Vec<Predicate>> = BTreeMap::new();
        for (column, predicate) in &request.predicates {
            predicates_by_column
                .entry(*column)
                .or_default()
                .push(predicate.clone());
        }

        for part in &self.parts {
            let blob = part.read_blob()?;
            let footer = part.footer();
            let mut row_base = 0u64;
            for group in &footer.row_groups {
                stats.row_groups_scanned += 1;
                if prune_row_group(group, request, &mut stats)? {
                    row_base += group.row_count;
                    continue;
                }
                stats.estimated_chunks_read += request.columns.len() as u64;
                stats.estimated_rows_read += group.row_count;
                let mut decoded: Vec<Vec<Option<Datum>>> =
                    Vec::with_capacity(request.columns.len());
                for &column in &request.columns {
                    let chunk = group
                        .chunks
                        .get(column)
                        .ok_or_else(|| TableError::corrupt("missing chunk in row group"))?;
                    let predicates = predicates_by_column
                        .get(&column)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    decoded.push(column::decode_chunk(
                        column::ChunkMeta {
                            column,
                            kind: chunk.kind,
                            recipe: chunk.recipe,
                            block_lz4: chunk.lz4,
                            null_count: chunk.null_count as usize,
                            row_count: group.row_count as usize,
                            payload: chunk_bytes(&blob, chunk)?,
                        },
                        request.value_filter.as_deref(),
                        predicates,
                    )?);
                    stats.chunks_decoded += 1;
                    stats.columns_decoded.push(column);
                }
                let mvcc = group
                    .mvcc
                    .as_ref()
                    .ok_or_else(|| TableError::corrupt("row group has no MVCC metadata"))?;
                let row_count = group.row_count as usize;
                let all_visible_hint = footer.delete_vector.is_clear()
                    && chunk_all_zero(&mvcc.xmax)
                    && chunk_all_const_u32(&mvcc.xmin, TransactionId::FROZEN.as_u32());
                let (xmin, xmax_meta, cid_meta) = if all_visible_hint {
                    (Vec::new(), Vec::new(), Vec::new())
                } else {
                    (
                        decode_meta(&blob, &mvcc.xmin, row_count)?,
                        decode_meta(&blob, &mvcc.xmax, row_count)?,
                        decode_meta(&blob, &mvcc.cid, row_count)?,
                    )
                };
                for row_index in 0..row_count {
                    let global_row = row_base + row_index as u64;
                    if let Some(candidates) = context.candidates {
                        let physical = RowId {
                            part: part.id(),
                            row: global_row as u32,
                        };
                        if !self
                            .row_id_map
                            .stable_for(physical)
                            .is_some_and(|stable| candidates.contains(&stable))
                        {
                            stats.rows_filtered += 1;
                            continue;
                        }
                    }
                    if !all_visible_hint {
                        let mut row_xmax = TransactionId::from_u32(xmax_meta[row_index]);
                        if let Some(delete_xmax) = footer.delete_vector.xmax(global_row as usize) {
                            if row_xmax.is_valid() && row_xmax.as_u32() != delete_xmax {
                                return Err(TableError::corrupt(
                                    "delete vector xmax disagrees with row metadata",
                                ));
                            }
                            if !row_xmax.is_valid() {
                                row_xmax = TransactionId::from_u32(delete_xmax);
                            }
                        }
                        let version = RowVersion::new(
                            Vec::new(),
                            TransactionId::from_u32(xmin[row_index]),
                            row_xmax,
                            CommandId::from_u32(cid_meta[row_index]),
                        );
                        if !version_visible(&version, context) {
                            stats.rows_filtered += 1;
                            continue;
                        }
                    }
                    let mut values = Vec::with_capacity(request.columns.len());
                    let mut keep = true;
                    for column_values in &mut decoded {
                        match column_values[row_index].take() {
                            Some(value) => values.push(value),
                            None => {
                                keep = false;
                                break;
                            }
                        }
                    }
                    if !keep {
                        stats.rows_filtered += 1;
                        continue;
                    }
                    if !row_matches_token_queries(request, &request.columns, &values) {
                        stats.rows_filtered += 1;
                        continue;
                    }
                    pending_rows.push(values);
                    pending_ids.push(RowId {
                        part: part.id(),
                        row: global_row as u32,
                    });
                    if pending_rows.len() >= batch_size {
                        stats.rows_returned += pending_rows.len() as u64;
                        batches.push(RowBatch {
                            columns: request.columns.clone(),
                            rows: std::mem::take(&mut pending_rows),
                            row_ids: std::mem::take(&mut pending_ids),
                        });
                    }
                }
                row_base += group.row_count;
            }
        }

        for (index, stable, version) in self.row_store.versions() {
            if let Some(candidates) = context.candidates {
                if !candidates.contains(&stable) {
                    stats.rows_filtered += 1;
                    continue;
                }
            }
            if !version_visible(version, context) {
                stats.rows_filtered += 1;
                continue;
            }
            let mut values = Vec::with_capacity(request.columns.len());
            let mut keep = true;
            for &column in &request.columns {
                let value = version
                    .row
                    .get(column)
                    .ok_or_else(|| TableError::corrupt("row store row is too short"))?;
                for (_, predicate) in request
                    .predicates
                    .iter()
                    .filter(|(target, _)| *target == column)
                {
                    if !predicate.matches(value) {
                        keep = false;
                        break;
                    }
                }
                if !keep {
                    break;
                }
                if let Some(filter) = &request.value_filter {
                    if !filter(column, value) {
                        keep = false;
                        break;
                    }
                }
                values.push(value.clone());
            }
            if !keep {
                stats.rows_filtered += 1;
                continue;
            }
            if !row_matches_token_queries(request, &request.columns, &values) {
                stats.rows_filtered += 1;
                continue;
            }
            pending_rows.push(values);
            pending_ids.push(RowId {
                part: RowId::ROW_STORE,
                row: index,
            });
            if pending_rows.len() >= batch_size {
                stats.rows_returned += pending_rows.len() as u64;
                batches.push(RowBatch {
                    columns: request.columns.clone(),
                    rows: std::mem::take(&mut pending_rows),
                    row_ids: std::mem::take(&mut pending_ids),
                });
            }
        }

        if !pending_rows.is_empty() {
            stats.rows_returned += pending_rows.len() as u64;
            batches.push(RowBatch {
                columns: request.columns.clone(),
                rows: pending_rows,
                row_ids: pending_ids,
            });
        }
        Ok(Box::new(VecScan {
            batches: batches.into_iter(),
            stats,
        }))
    }

    /// Aggregates one column over rows visible to `context`.
    ///
    /// Each row group contributes a single column chunk folded by the
    /// vectorized aggregate kernel, so no row vector is built. Groups are
    /// pruned with the same zone maps, Bloom filters and token indexes as
    /// [`scan_mvcc`](Self::scan_mvcc). A group whose rows are all visible and
    /// unfiltered is folded directly from its encoded value codes; other
    /// groups decode one column and fold only visible, predicate-matching
    /// cells. The optional `filter` is evaluated per row and also drives
    /// zone-map pruning.
    ///
    /// # Errors
    ///
    /// Returns an error for an out-of-range column, a corrupt chunk or an
    /// aggregate undefined for the column type.
    pub fn aggregate_column_mvcc(
        &self,
        column: usize,
        op: Aggregate,
        filter: Option<&Predicate>,
        context: &MvccScan<'_>,
    ) -> Result<AggregateScanResult, TableError> {
        if column >= self.column_count {
            return Err(TableError::invalid_row(format!(
                "aggregate column {column} is out of range"
            )));
        }
        let mut request = ScanRequest::project(&[column]);
        if let Some(predicate) = filter {
            request = request.with_predicate(column, predicate.clone());
        }
        let mut stats = ScanStats::default();
        let mut aggregator = ChunkAggregator::new(op);

        for part in &self.parts {
            let blob = part.read_blob()?;
            let footer = part.footer();
            let mut row_base = 0u64;
            for group in &footer.row_groups {
                stats.row_groups_scanned += 1;
                if prune_row_group(group, &request, &mut stats)? {
                    row_base += group.row_count;
                    continue;
                }
                stats.estimated_chunks_read += 1;
                stats.estimated_rows_read += group.row_count;

                let mvcc = group
                    .mvcc
                    .as_ref()
                    .ok_or_else(|| TableError::corrupt("row group has no MVCC metadata"))?;
                let all_visible_hint = footer.delete_vector.is_clear()
                    && chunk_all_zero(&mvcc.xmax)
                    && chunk_all_const_u32(&mvcc.xmin, TransactionId::FROZEN.as_u32());
                let chunk = group
                    .chunks
                    .get(column)
                    .ok_or_else(|| TableError::corrupt("missing chunk in row group"))?;

                // COUNT without a filter can use row-group metadata.
                if filter.is_none() && op == Aggregate::Count && all_visible_hint {
                    let non_null = group.row_count.saturating_sub(chunk.null_count);
                    aggregator.merge(ChunkAggregate::Count(non_null))?;
                    stats.chunks_decoded += 1;
                    stats.columns_decoded.push(column);
                    row_base += group.row_count;
                    continue;
                }

                let visibility = if all_visible_hint {
                    Vec::new()
                } else {
                    group_visibility(&blob, group, &footer.delete_vector, row_base, context)?
                };
                let all_visible = all_visible_hint || visibility.iter().all(|v| *v);

                if filter.is_none() && op == Aggregate::Count {
                    let non_null = group.row_count.saturating_sub(chunk.null_count);
                    if all_visible {
                        aggregator.merge(ChunkAggregate::Count(non_null))?;
                        stats.chunks_decoded += 1;
                        stats.columns_decoded.push(column);
                        row_base += group.row_count;
                        continue;
                    }
                    if chunk.null_count == 0 {
                        let visible_count = visibility.iter().filter(|v| **v).count() as u64;
                        stats.rows_filtered += group.row_count - visible_count;
                        aggregator.merge(ChunkAggregate::Count(visible_count))?;
                        stats.chunks_decoded += 1;
                        stats.columns_decoded.push(column);
                        row_base += group.row_count;
                        continue;
                    }
                    // Mixed visibility and nulls: count without decoding values.
                }

                let meta = column::ChunkMeta {
                    column,
                    kind: chunk.kind,
                    recipe: chunk.recipe,
                    block_lz4: chunk.lz4,
                    null_count: chunk.null_count as usize,
                    row_count: group.row_count as usize,
                    payload: chunk_bytes(&blob, chunk)?,
                };

                if filter.is_none() && all_visible {
                    let result = column::aggregate_encoded_chunk(meta, op)?;
                    aggregator.merge(result)?;
                } else if filter.is_none() {
                    let result = column::aggregate_encoded_chunk_masked(meta, op, &visibility)?;
                    if op == Aggregate::Count {
                        if let ChunkAggregate::Count(n) = result {
                            stats.rows_filtered += group.row_count - n;
                        }
                    } else {
                        let visible_rows = visibility.iter().filter(|v| **v).count() as u64;
                        stats.rows_filtered += group.row_count - visible_rows;
                    }
                    aggregator.merge(result)?;
                } else {
                    let predicates: Vec<Predicate> = filter.into_iter().cloned().collect();
                    let decoded = column::decode_chunk(meta, None, &predicates)?;
                    if all_visible {
                        let mut passed = 0u64;
                        for cell in decoded {
                            if let Some(value) = cell {
                                passed += 1;
                                aggregator.add_value(&value)?;
                            }
                        }
                        stats.rows_filtered += group.row_count - passed;
                    } else {
                        for (row_index, cell) in decoded.into_iter().enumerate() {
                            if !visibility[row_index] {
                                stats.rows_filtered += 1;
                                continue;
                            }
                            match cell {
                                Some(value) => {
                                    aggregator.add_value(&value)?;
                                }
                                None => {
                                    stats.rows_filtered += 1;
                                }
                            }
                        }
                    }
                }
                stats.chunks_decoded += 1;
                stats.columns_decoded.push(column);
                row_base += group.row_count;
            }
        }

        for (_, _, version) in self.row_store.versions() {
            if !version_visible(version, context) {
                stats.rows_filtered += 1;
                continue;
            }
            let value = version
                .row
                .get(column)
                .ok_or_else(|| TableError::corrupt("row store row is too short"))?;
            if let Some(predicate) = filter {
                if !predicate.matches(value) {
                    stats.rows_filtered += 1;
                    continue;
                }
            }
            aggregator.add_value(value)?;
        }

        Ok(AggregateScanResult {
            value: aggregator.finish(),
            stats,
        })
    }

    /// Returns the identifiers of rows visible to a snapshot.
    ///
    /// This is the index-integration entry point: an index can hand back
    /// candidate tids, and this method decides which ones the snapshot sees.
    pub fn visible_tids(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Result<Vec<RowId>, TableError> {
        let context = MvccScan::new(snapshot, clog, current_xid);
        let request = ScanRequest::project(&[]);
        let mut scan = self.scan_mvcc(&request, &context)?;
        let mut tids = Vec::new();
        while let Some(batch) = scan.next_batch()? {
            tids.extend(batch.row_ids);
        }
        Ok(tids)
    }

    /// Records `xid` as committed in the commit log.
    pub fn commit(&mut self, xid: TransactionId, clog: &mut Clog) -> Result<(), TableError> {
        clog.set_status(xid, TransactionStatus::Committed)?;
        self.finish_index_transaction(xid, true)
    }

    /// Records `xid` as aborted in the commit log.
    pub fn abort(&mut self, xid: TransactionId, clog: &mut Clog) -> Result<(), TableError> {
        clog.set_status(xid, TransactionStatus::Aborted)?;
        self.finish_index_transaction(xid, false)
    }

    /// Reclaims versions that are dead below `horizon`.
    ///
    /// A version is removed when its inserting transaction aborted, when it was
    /// deleted by a committed transaction older than the horizon, or when it
    /// carries a legacy committed deletion. Aborted `xmax` markers are cleared
    /// instead, and committed versions older than the horizon with no deletion
    /// are frozen. Row groups that become empty disappear with their part.
    pub fn vacuum_mvcc(
        &mut self,
        horizon: TransactionId,
        clog: &Clog,
    ) -> Result<MvccVacuumStats, TableError> {
        self.vacuum_mvcc_statuses(horizon, clog)
    }

    /// Vacuums using any transaction status source.
    pub fn vacuum_mvcc_statuses(
        &mut self,
        horizon: TransactionId,
        statuses: &dyn TransactionStatusSource,
    ) -> Result<MvccVacuumStats, TableError> {
        let bytes_before: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let mut stats = MvccVacuumStats {
            bytes_before,
            ..MvccVacuumStats::default()
        };
        let mut removed_stable = Vec::new();

        for slot in &mut self.row_store.rows {
            let Some(stored) = slot else {
                continue;
            };
            let xmin_status = if stored.version.xmin == TransactionId::FROZEN {
                TransactionStatus::Committed
            } else {
                statuses.transaction_status(stored.version.xmin)
            };
            let dead = xmin_status == TransactionStatus::Aborted
                || stored.version.xmax == TransactionId::FROZEN
                || (stored.version.xmax.is_valid()
                    && statuses.transaction_status(stored.version.xmax)
                        == TransactionStatus::Committed
                    && stored.version.xmax.is_older_than(horizon));
            if dead {
                let stable = stored.stable;
                *slot = None;
                self.row_id_map.remove(stable);
                removed_stable.push(stable);
                stats.rows_removed += 1;
                continue;
            }
            if stored.version.xmax.is_valid()
                && stored.version.xmax != TransactionId::FROZEN
                && statuses.transaction_status(stored.version.xmax) == TransactionStatus::Aborted
            {
                stored.version.xmax = TransactionId::INVALID;
                stats.xmax_cleared += 1;
            }
            if xmin_status == TransactionStatus::Committed
                && stored.version.xmax == TransactionId::INVALID
                && stored.version.xmin != TransactionId::FROZEN
                && stored.version.xmin.is_older_than(horizon)
            {
                stored.version.xmin = TransactionId::FROZEN;
                stats.rows_frozen += 1;
            }
        }
        self.row_store.truncate_trailing_empty();

        stats.row_groups_before = self
            .parts
            .iter()
            .map(|part| part.footer().row_groups.len() as u64)
            .sum();
        let old_delete_entries: u64 = self
            .parts
            .iter()
            .map(|part| part.footer().delete_vector.count_ones() as u64)
            .sum();
        let entries = self.collect_part_entries()?;
        let mut kept = Vec::with_capacity(entries.len());
        for (stable, mut version) in entries {
            let xmin_status = if version.xmin == TransactionId::FROZEN {
                TransactionStatus::Committed
            } else {
                statuses.transaction_status(version.xmin)
            };
            if xmin_status == TransactionStatus::Aborted {
                removed_stable.push(stable);
                stats.rows_removed += 1;
                continue;
            }
            if version.xmax == TransactionId::FROZEN {
                removed_stable.push(stable);
                stats.rows_removed += 1;
                continue;
            }
            if version.xmax.is_valid() {
                match statuses.transaction_status(version.xmax) {
                    TransactionStatus::Aborted => {
                        version.xmax = TransactionId::INVALID;
                        stats.xmax_cleared += 1;
                    }
                    TransactionStatus::Committed => {
                        if version.xmax.is_older_than(horizon) {
                            removed_stable.push(stable);
                            stats.rows_removed += 1;
                            continue;
                        }
                    }
                    TransactionStatus::InProgress | TransactionStatus::SubCommitted => {}
                }
            }
            if xmin_status == TransactionStatus::Committed
                && version.xmax == TransactionId::INVALID
                && version.xmin != TransactionId::FROZEN
                && version.xmin.is_older_than(horizon)
            {
                version.xmin = TransactionId::FROZEN;
                stats.rows_frozen += 1;
            }
            kept.push((stable, version));
        }
        for part in &self.parts {
            std::fs::remove_file(part.path())?;
        }
        self.parts.clear();
        self.write_entries(kept.clone(), horizon.as_u32())?;
        self.retain_stable(&kept)?;
        for stable in removed_stable {
            self.indexes.notify(
                IndexOperation::Vacuum,
                TransactionId::INVALID,
                stable,
                None,
                None,
            )?;
        }
        let new_delete_entries: u64 = self
            .parts
            .iter()
            .map(|part| part.footer().delete_vector.count_ones() as u64)
            .sum();
        stats.delete_entries_removed = old_delete_entries.saturating_sub(new_delete_entries);

        stats.row_groups_after = self
            .parts
            .iter()
            .map(|part| part.footer().row_groups.len() as u64)
            .sum();
        stats.bytes_after = self.parts.iter().map(Part::stored_bytes).sum();
        self.log_wal_snapshot()?;
        Ok(stats)
    }

    /// Inserts versions tagged with a transaction id and command id.
    pub fn insert_mvcc(
        &mut self,
        xid: TransactionId,
        cid: CommandId,
        rows: &[Row],
    ) -> Result<Vec<RowId>, TableError> {
        if !xid.is_normal() {
            return Err(TableError::invalid_row("insert requires a normal xid"));
        }
        let versions: Vec<RowVersion> = rows
            .iter()
            .map(|row| RowVersion::new(row.clone(), xid, TransactionId::INVALID, cid))
            .collect();
        let ids = self.append_row_store(&versions)?;
        let events: Vec<(StableRowId, Row)> = ids
            .iter()
            .zip(rows.iter())
            .filter_map(|(id, row)| {
                self.row_id_map
                    .stable_for(*id)
                    .map(|stable| (stable, row.clone()))
            })
            .collect();
        for (stable, row) in events {
            self.record_index_change(IndexOperation::Insert, xid, stable, None, Some(&row))?;
        }
        self.log_wal_snapshot()?;
        Ok(ids)
    }

    fn mark_deleted_mvcc(
        &mut self,
        xid: TransactionId,
        cid: CommandId,
        ids: &[RowId],
    ) -> Result<Vec<(RowId, StableRowId, Row)>, TableError> {
        let mut affected = Vec::new();
        let mut per_part: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
        for id in ids {
            if id.is_row_store() {
                if self.row_store.mark_deleted(id.row, xid, cid) {
                    if let (Some(stable), Some(row)) = (
                        self.row_store.stable_at(id.row),
                        self.row_store.row_at(id.row),
                    ) {
                        affected.push((*id, stable, row.clone()));
                    }
                }
            } else {
                per_part.entry(id.part).or_default().push(id.row);
            }
        }
        for (part_id, rows) in per_part {
            let index = self
                .parts
                .iter()
                .position(|part| part.id() == part_id)
                .ok_or_else(|| TableError::NotFound(format!("part {part_id}")))?;
            let versions = read_part_versions(&self.parts[index], self.column_count)?;
            let old: Vec<(u32, Row)> = rows
                .iter()
                .map(|&row| {
                    let version = versions.get(row as usize).ok_or_else(|| {
                        TableError::NotFound(format!("row {row} in part {part_id}"))
                    })?;
                    Ok((row, version.row.clone()))
                })
                .collect::<Result<_, TableError>>()?;
            let mut marked = Vec::with_capacity(old.len());
            {
                let part = &mut self.parts[index];
                let total = part.row_count() as usize;
                let delete_vector = &mut part.footer_mut().delete_vector;
                for &(row, _) in &old {
                    let row = row as usize;
                    if row >= total {
                        return Err(TableError::NotFound(format!("row {row} in part {part_id}")));
                    }
                    marked.push(delete_vector.mark(row, xid.as_u32()));
                }
            }
            self.parts[index].rewrite_footer()?;
            for ((row, old_row), newly) in old.into_iter().zip(marked) {
                if !newly {
                    continue;
                }
                let physical = RowId { part: part_id, row };
                if let Some(stable) = self.row_id_map.stable_for(physical) {
                    affected.push((physical, stable, old_row));
                }
            }
        }
        Ok(affected)
    }

    /// Marks versions deleted by `xid`, keeping their position for visibility.
    pub fn delete_mvcc(
        &mut self,
        xid: TransactionId,
        cid: CommandId,
        ids: &[RowId],
    ) -> Result<usize, TableError> {
        if !xid.is_normal() {
            return Err(TableError::invalid_row("delete requires a normal xid"));
        }
        let affected = self.mark_deleted_mvcc(xid, cid, ids)?;
        for (_, stable, row) in &affected {
            self.record_index_change(IndexOperation::Delete, xid, *stable, Some(row), None)?;
        }
        self.log_wal_snapshot()?;
        Ok(affected.len())
    }

    /// Marks the old version deleted and inserts the new version for each
    /// update, all tagged with `xid`.
    pub fn update_mvcc(
        &mut self,
        xid: TransactionId,
        cid: CommandId,
        updates: &[(RowId, Row)],
    ) -> Result<usize, TableError> {
        for (_, row) in updates {
            self.validate_row(row)?;
        }
        let ids: Vec<RowId> = updates.iter().map(|(id, _)| *id).collect();
        let affected = self.mark_deleted_mvcc(xid, cid, &ids)?;
        let old: BTreeMap<RowId, (StableRowId, Row)> = affected
            .into_iter()
            .map(|(id, stable, row)| (id, (stable, row)))
            .collect();
        let versions: Vec<RowVersion> = updates
            .iter()
            .map(|(_, row)| RowVersion::new(row.clone(), xid, TransactionId::INVALID, cid))
            .collect();
        let new_ids = self.append_row_store(&versions)?;
        for ((id, new_row), new_id) in updates.iter().zip(new_ids) {
            if let Some((old_stable, old_row)) = old.get(id) {
                self.record_index_change(
                    IndexOperation::Update,
                    xid,
                    *old_stable,
                    Some(old_row),
                    Some(new_row),
                )?;
            }
            if let Some(stable) = self.row_id_map.stable_for(new_id) {
                self.record_index_change(IndexOperation::Insert, xid, stable, None, Some(new_row))?;
            }
        }
        self.log_wal_snapshot()?;
        Ok(updates.len())
    }

    /// Hides row versions inserted after a savepoint.
    ///
    /// Row-store versions and part delete vectors are marked with
    /// [`TransactionId::FROZEN`], which [`scan_mvcc`](Self::scan_mvcc) never
    /// returns.
    ///
    /// # Errors
    ///
    /// Returns [`TableError::NotFound`] when a row id does not exist.
    pub fn undo_insert(&mut self, ids: &[RowId]) -> Result<usize, TableError> {
        let mut changed = 0;
        let mut per_part: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
        for id in ids {
            if id.is_row_store() {
                if self
                    .row_store
                    .mark_deleted(id.row, TransactionId::FROZEN, CommandId::MAX)
                {
                    changed += 1;
                }
            } else {
                per_part.entry(id.part).or_default().push(id.row);
            }
        }
        for (part_id, rows) in per_part {
            let index = self
                .parts
                .iter()
                .position(|part| part.id() == part_id)
                .ok_or_else(|| TableError::NotFound(format!("part {part_id}")))?;
            let part = &mut self.parts[index];
            let total = part.row_count() as usize;
            for row in rows {
                let row = row as usize;
                if row >= total {
                    return Err(TableError::NotFound(format!("row {row} in part {part_id}")));
                }
                if part
                    .footer_mut()
                    .delete_vector
                    .mark(row, TransactionId::FROZEN.as_u32())
                {
                    changed += 1;
                }
            }
            part.rewrite_footer()?;
        }
        self.log_wal_snapshot()?;
        Ok(changed)
    }

    /// Clears deletion/update markers set after a savepoint.
    ///
    /// # Errors
    ///
    /// Returns [`TableError::NotFound`] when a row id does not exist.
    pub fn undo_delete(&mut self, ids: &[RowId]) -> Result<usize, TableError> {
        let mut changed = 0;
        let mut per_part: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
        for id in ids {
            if id.is_row_store() {
                if self.row_store.clear_xmax(id.row) {
                    changed += 1;
                }
            } else {
                per_part.entry(id.part).or_default().push(id.row);
            }
        }
        for (part_id, rows) in per_part {
            let index = self
                .parts
                .iter()
                .position(|part| part.id() == part_id)
                .ok_or_else(|| TableError::NotFound(format!("part {part_id}")))?;
            let part = &mut self.parts[index];
            let total = part.row_count() as usize;
            let mut part_changed = false;
            for row in rows {
                let row = row as usize;
                if row >= total {
                    return Err(TableError::NotFound(format!("row {row} in part {part_id}")));
                }
                if part.footer_mut().delete_vector.remove(row) {
                    changed += 1;
                    part_changed = true;
                }
            }
            if part_changed {
                part.rewrite_footer()?;
            }
        }
        self.log_wal_snapshot()?;
        Ok(changed)
    }
}

impl TableAm for ColumnarTable {
    fn scan(&self, request: &ScanRequest) -> Result<Box<dyn TableScan + '_>, TableError> {
        for &column in &request.columns {
            if column >= self.column_count {
                return Err(TableError::invalid_row(format!(
                    "projected column {column} is out of range"
                )));
            }
        }
        for (column, _) in &request.predicates {
            if *column >= self.column_count {
                return Err(TableError::invalid_row(format!(
                    "predicate column {column} is out of range"
                )));
            }
        }
        for (column, _) in &request.token_queries {
            if *column >= self.column_count {
                return Err(TableError::invalid_row(format!(
                    "token column {column} is out of range"
                )));
            }
        }
        let batch_size = request.batch_size.max(1);
        let mut batches: Vec<RowBatch> = Vec::new();
        let mut stats = ScanStats::default();
        let mut pending_rows: Vec<Row> = Vec::new();
        let mut pending_ids: Vec<RowId> = Vec::new();

        for part in &self.parts {
            let blob = part.read_blob()?;
            let footer = part.footer();
            let mut row_base = 0u64;
            for group in &footer.row_groups {
                stats.row_groups_scanned += 1;
                if prune_row_group(group, request, &mut stats)? {
                    row_base += group.row_count;
                    continue;
                }
                stats.estimated_chunks_read += request.columns.len() as u64;
                stats.estimated_rows_read += group.row_count;
                let mut decoded: Vec<Vec<Option<Datum>>> =
                    Vec::with_capacity(request.columns.len());
                for &column in &request.columns {
                    let chunk = group
                        .chunks
                        .get(column)
                        .ok_or_else(|| TableError::corrupt("missing chunk in row group"))?;
                    let start = usize::try_from(chunk.data_offset)
                        .map_err(|_| TableError::corrupt("chunk offset does not fit"))?;
                    let len = usize::try_from(chunk.stored_len)
                        .map_err(|_| TableError::corrupt("chunk length does not fit"))?;
                    let end = start
                        .checked_add(len)
                        .ok_or_else(|| TableError::corrupt("chunk range overflow"))?;
                    let bytes = blob
                        .get(start..end)
                        .ok_or_else(|| TableError::corrupt("chunk range outside part"))?;
                    let predicates: Vec<Predicate> = request
                        .predicates
                        .iter()
                        .filter(|(target, _)| *target == column)
                        .map(|(_, predicate)| predicate.clone())
                        .collect();
                    decoded.push(column::decode_chunk(
                        column::ChunkMeta {
                            column,
                            kind: chunk.kind,
                            recipe: chunk.recipe,
                            block_lz4: chunk.lz4,
                            null_count: chunk.null_count as usize,
                            row_count: group.row_count as usize,
                            payload: bytes,
                        },
                        request.value_filter.as_deref(),
                        &predicates,
                    )?);
                    stats.chunks_decoded += 1;
                    stats.columns_decoded.push(column);
                }
                for row_index in 0..group.row_count as usize {
                    let global_row = row_base + row_index as u64;
                    if footer.delete_vector.get(global_row as usize) {
                        stats.rows_filtered += 1;
                        continue;
                    }
                    let mut values = Vec::with_capacity(request.columns.len());
                    let mut keep = true;
                    for column_values in &mut decoded {
                        match column_values[row_index].take() {
                            Some(value) => values.push(value),
                            None => {
                                keep = false;
                                break;
                            }
                        }
                    }
                    if !keep {
                        stats.rows_filtered += 1;
                        continue;
                    }
                    if !row_matches_token_queries(request, &request.columns, &values) {
                        stats.rows_filtered += 1;
                        continue;
                    }
                    pending_rows.push(values);
                    pending_ids.push(RowId {
                        part: part.id(),
                        row: global_row as u32,
                    });
                    if pending_rows.len() >= batch_size {
                        stats.rows_returned += pending_rows.len() as u64;
                        batches.push(RowBatch {
                            columns: request.columns.clone(),
                            rows: std::mem::take(&mut pending_rows),
                            row_ids: std::mem::take(&mut pending_ids),
                        });
                    }
                }
                row_base += group.row_count;
            }
        }

        for (index, _, version) in self.row_store.versions() {
            let row = &version.row;
            let mut values = Vec::with_capacity(request.columns.len());
            let mut keep = true;
            for &column in &request.columns {
                let value = row
                    .get(column)
                    .ok_or_else(|| TableError::corrupt("row store row is too short"))?;
                for (_, predicate) in request
                    .predicates
                    .iter()
                    .filter(|(target, _)| *target == column)
                {
                    if !predicate.matches(value) {
                        keep = false;
                        break;
                    }
                }
                if !keep {
                    break;
                }
                if let Some(filter) = &request.value_filter {
                    if !filter(column, value) {
                        keep = false;
                        break;
                    }
                }
                values.push(value.clone());
            }
            if !keep {
                stats.rows_filtered += 1;
                continue;
            }
            if !row_matches_token_queries(request, &request.columns, &values) {
                stats.rows_filtered += 1;
                continue;
            }
            pending_rows.push(values);
            pending_ids.push(RowId {
                part: RowId::ROW_STORE,
                row: index,
            });
            if pending_rows.len() >= batch_size {
                stats.rows_returned += pending_rows.len() as u64;
                batches.push(RowBatch {
                    columns: request.columns.clone(),
                    rows: std::mem::take(&mut pending_rows),
                    row_ids: std::mem::take(&mut pending_ids),
                });
            }
        }

        if !pending_rows.is_empty() {
            stats.rows_returned += pending_rows.len() as u64;
            batches.push(RowBatch {
                columns: request.columns.clone(),
                rows: pending_rows,
                row_ids: pending_ids,
            });
        }
        Ok(Box::new(VecScan {
            batches: batches.into_iter(),
            stats,
        }))
    }

    fn insert(&mut self, rows: &[Row]) -> Result<Vec<RowId>, TableError> {
        let versions: Vec<RowVersion> = rows.iter().cloned().map(RowVersion::legacy).collect();
        let ids = self.append_row_store(&versions)?;
        self.log_wal_snapshot()?;
        Ok(ids)
    }

    fn update(&mut self, updates: &[(RowId, Row)]) -> Result<usize, TableError> {
        for (_, row) in updates {
            self.validate_row(row)?;
        }
        let ids: Vec<RowId> = updates.iter().map(|(id, _)| *id).collect();
        self.delete(&ids)?;
        let versions: Vec<RowVersion> = updates
            .iter()
            .map(|(_, row)| RowVersion::legacy(row.clone()))
            .collect();
        self.append_row_store(&versions)?;
        self.log_wal_snapshot()?;
        Ok(updates.len())
    }

    fn delete(&mut self, ids: &[RowId]) -> Result<usize, TableError> {
        let mut deleted = 0;
        let mut per_part: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
        let mut removed_stable = Vec::new();
        for id in ids {
            if id.is_row_store() {
                let stable = self.row_store.stable_at(id.row);
                if self.row_store.delete(id.row) {
                    if let Some(stable) = stable {
                        self.row_id_map.remove(stable);
                        removed_stable.push(stable);
                    }
                    deleted += 1;
                }
            } else {
                per_part.entry(id.part).or_default().push(id.row);
            }
        }
        self.row_store.truncate_trailing_empty();
        for stable in removed_stable {
            self.indexes.notify(
                IndexOperation::Vacuum,
                TransactionId::INVALID,
                stable,
                None,
                None,
            )?;
        }
        for (part_id, rows) in per_part {
            let index = self
                .parts
                .iter()
                .position(|part| part.id() == part_id)
                .ok_or_else(|| TableError::NotFound(format!("part {part_id}")))?;
            {
                let part = &mut self.parts[index];
                let total = part.row_count() as usize;
                let delete_vector = &mut part.footer_mut().delete_vector;
                for row in rows {
                    let row = row as usize;
                    if row >= total {
                        return Err(TableError::NotFound(format!("row {row} in part {part_id}")));
                    }
                    if delete_vector.mark(row, TransactionId::FROZEN.as_u32()) {
                        deleted += 1;
                    }
                }
            }
            self.parts[index].rewrite_footer()?;
        }
        self.log_wal_snapshot()?;
        Ok(deleted)
    }

    fn vacuum(&mut self) -> Result<VacuumStats, TableError> {
        let bytes_before: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let parts_before = self.parts.len() as u64;
        let needs_rewrite = self
            .parts
            .iter()
            .any(|part| !part.footer().delete_vector.is_clear());
        let mut rewritten = 0;
        let mut removed = 0;
        if needs_rewrite {
            let entries = self.collect_part_entries()?;
            let mut removed_stable = Vec::new();
            let kept: Vec<(StableRowId, RowVersion)> = entries
                .iter()
                .filter(|(stable, version)| {
                    if version.xmax == TransactionId::FROZEN {
                        removed_stable.push(*stable);
                        false
                    } else {
                        true
                    }
                })
                .cloned()
                .collect();
            removed = (entries.len() - kept.len()) as u64;
            for part in &self.parts {
                std::fs::remove_file(part.path())?;
            }
            self.parts.clear();
            self.write_entries(kept.clone(), 0)?;
            self.retain_stable(&kept)?;
            for stable in removed_stable {
                self.indexes.notify(
                    IndexOperation::Vacuum,
                    TransactionId::INVALID,
                    stable,
                    None,
                    None,
                )?;
            }
            rewritten = parts_before;
        }
        let bytes_after: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        self.log_wal_snapshot()?;
        Ok(VacuumStats {
            parts_rewritten: rewritten,
            rows_removed: removed,
            bytes_before,
            bytes_after,
            row_store_deleted: self.row_store.deleted_count() as u64,
        })
    }

    fn analyze(&mut self) -> Result<AnalyzeStats, TableError> {
        let request =
            ScanRequest::all(self.column_count).with_batch_size(self.options.batch_size.max(1));
        let mut scan = self.scan(&request)?;
        let mut column_values: Vec<Vec<Datum>> = vec![Vec::new(); self.column_count];
        while let Some(batch) = scan.next_batch()? {
            for row in &batch.rows {
                for (index, value) in row.iter().enumerate() {
                    column_values[batch.columns[index]].push(value.clone());
                }
            }
        }
        drop(scan);
        let statistics = TableStatistics::from_columns(&column_values);
        let row_count = statistics.row_count;
        let columns = statistics
            .columns
            .iter()
            .map(|column| ColumnAnalysis {
                column: column.column,
                null_count: column_values[column.column]
                    .iter()
                    .filter(|value| value.is_null())
                    .count() as u64,
                distinct: column.distinct_count,
                min: column.min.clone(),
                max: column.max.clone(),
            })
            .collect();
        if !self.parts.is_empty() {
            for part in &mut self.parts {
                part.footer_mut().statistics = Some(statistics.clone());
                part.rewrite_footer()?;
            }
        }
        Ok(AnalyzeStats {
            row_count,
            columns,
            statistics,
        })
    }
}

enum BloomKey<'a> {
    U64(u64),
    Bytes(&'a [u8]),
}

fn bloom_key(datum: &Datum) -> Option<BloomKey<'_>> {
    match datum {
        Datum::Bool(value) => Some(BloomKey::U64(u64::from(*value))),
        Datum::Int2(value) => Some(BloomKey::U64(i64::from(*value) as u64)),
        Datum::Int4(value) => Some(BloomKey::U64(i64::from(*value) as u64)),
        Datum::Int8(value) => Some(BloomKey::U64(*value as u64)),
        Datum::Float4(value) => Some(BloomKey::U64(u64::from(value.to_bits()))),
        Datum::Float8(value) => Some(BloomKey::U64(value.to_bits())),
        Datum::Text(value) | Datum::Json(value) | Datum::Jsonb(value) => {
            Some(BloomKey::Bytes(value.as_bytes()))
        }
        Datum::Bytea(value) => Some(BloomKey::Bytes(value)),
        _ => None,
    }
}

fn build_bloom(kind: ColumnKind, values: &[Datum]) -> Option<BloomFilter> {
    let mut bloom = BloomFilter::new(values.len(), DEFAULT_FALSE_POSITIVE_RATE);
    let mut inserted = false;
    for value in values {
        if let Some(key) = bloom_key(value) {
            match key {
                BloomKey::U64(code) => bloom.insert_u64(kind.tag(), code),
                BloomKey::Bytes(bytes) => bloom.insert(kind.tag(), bytes),
            }
            inserted = true;
        }
    }
    inserted.then_some(bloom)
}

fn build_token_index(kind: ColumnKind, values: &[Datum]) -> Option<TokenIndex> {
    if !matches!(
        kind,
        ColumnKind::Text | ColumnKind::Json | ColumnKind::Jsonb
    ) {
        return None;
    }
    let entries = values
        .iter()
        .enumerate()
        .filter_map(|(row, value)| match value {
            Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text) => {
                Some((row as u32, text.clone()))
            }
            _ => None,
        });
    Some(TokenIndex::build(values.len() as u32, entries))
}

fn bloom_prunes(group: &RowGroupDirectory, request: &ScanRequest) -> bool {
    for &column in &request.columns {
        let Some(chunk) = group.chunks.get(column) else {
            continue;
        };
        let Some(bloom) = &chunk.bloom else {
            continue;
        };
        for (target, predicate) in &request.predicates {
            if *target != column {
                continue;
            }
            let Predicate::Eq(literal) = predicate else {
                continue;
            };
            let present = match bloom_key(literal) {
                Some(BloomKey::U64(code)) => bloom.might_contain_u64(chunk.kind.tag(), code),
                Some(BloomKey::Bytes(bytes)) => bloom.might_contain(chunk.kind.tag(), bytes),
                None => true,
            };
            if !present {
                return true;
            }
        }
    }
    false
}

fn zone_key(value: &ZoneValue) -> Option<Key> {
    match value {
        ZoneValue::Bool(value) => Some(Key::Bool(*value)),
        ZoneValue::Int(value) => Some(Key::Int(*value)),
        ZoneValue::Float(value) => Some(Key::Float(*value)),
        ZoneValue::Text(value) => Some(Key::Text(value.clone())),
    }
}

fn compare_keys(left: &Key, right: &Key) -> Option<Ordering> {
    left.compare(right).ok().flatten()
}

fn strictly_below(left: &Key, right: &Key) -> bool {
    match compare_keys(left, right) {
        Some(ordering) => ordering == Ordering::Less,
        None => true,
    }
}

fn at_or_below(left: &Key, right: &Key) -> bool {
    match compare_keys(left, right) {
        Some(ordering) => ordering != Ordering::Greater,
        None => true,
    }
}

fn strictly_above(left: &Key, right: &Key) -> bool {
    match compare_keys(left, right) {
        Some(ordering) => ordering == Ordering::Greater,
        None => true,
    }
}

fn at_or_above(left: &Key, right: &Key) -> bool {
    match compare_keys(left, right) {
        Some(ordering) => ordering != Ordering::Less,
        None => true,
    }
}

/// Returns `false` only when the zone map proves that no row can match.
fn zone_may_match(predicate: &Predicate, zone: &ZoneMap) -> bool {
    match predicate {
        Predicate::IsNull => return true,
        Predicate::IsNotNull => return !zone.is_empty(),
        _ => {}
    }
    if zone.is_empty() {
        return false;
    }
    let (Some(min), Some(max)) = (
        zone.min.as_ref().and_then(zone_key),
        zone.max.as_ref().and_then(zone_key),
    ) else {
        return true;
    };
    match predicate {
        Predicate::Eq(literal) => match Key::of_datum(literal) {
            Some(key) => at_or_above(&key, &min) && at_or_below(&key, &max),
            None => true,
        },
        Predicate::Lt(literal) => match Key::of_datum(literal) {
            Some(key) => strictly_below(&min, &key),
            None => true,
        },
        Predicate::Le(literal) => match Key::of_datum(literal) {
            Some(key) => at_or_below(&min, &key),
            None => true,
        },
        Predicate::Gt(literal) => match Key::of_datum(literal) {
            Some(key) => strictly_above(&max, &key),
            None => true,
        },
        Predicate::Ge(literal) => match Key::of_datum(literal) {
            Some(key) => at_or_above(&max, &key),
            None => true,
        },
        Predicate::Between(low, high) => match (Key::of_datum(low), Key::of_datum(high)) {
            (Some(low), Some(high)) => at_or_above(&max, &low) && at_or_below(&min, &high),
            _ => true,
        },
        Predicate::LikePrefix(prefix) => match (&min, &max) {
            (Key::Text(min), Key::Text(max)) => {
                let prefix = prefix.as_str();
                !(prefix > max.as_str() || (prefix < min.as_str() && !min.starts_with(prefix)))
            }
            _ => true,
        },
        Predicate::In(values) => values
            .iter()
            .any(|value| zone_may_match(&Predicate::Eq(value.clone()), zone)),
        Predicate::IsNull | Predicate::IsNotNull => true,
    }
}

/// Applies zone-map, token-index and Bloom pruning to one row group.
///
/// Updates the matching counters in `stats` and returns `true` when the whole
/// group can be skipped. The counter attribution (Bloom versus token versus
/// zone map) follows the order in which the prune reasons are evaluated.
fn prune_row_group(
    group: &RowGroupDirectory,
    request: &ScanRequest,
    stats: &mut ScanStats,
) -> Result<bool, TableError> {
    let mut pruned = false;
    let mut bloom_pruned = false;
    let mut token_pruned = false;
    if let Some(filter) = &request.zone_filter {
        for &column in &request.columns {
            let Some(chunk) = group.chunks.get(column) else {
                return Err(TableError::corrupt("missing chunk in row group"));
            };
            if !filter(column, &chunk.zone_map) {
                pruned = true;
                break;
            }
        }
    }
    if !pruned && predicates_prune_zone(group, request) {
        pruned = true;
    }
    if !pruned && token_prunes(group, request) {
        pruned = true;
        token_pruned = true;
    }
    if !pruned && bloom_prunes(group, request) {
        pruned = true;
        bloom_pruned = true;
    }
    if pruned {
        stats.row_groups_pruned += 1;
        let chunks = request.columns.len() as u64;
        if bloom_pruned {
            stats.bloom_pruned_chunks += chunks;
        } else if token_pruned {
            stats.token_index_pruned_chunks += chunks;
        } else {
            stats.zone_map_pruned_chunks += chunks;
        }
    }
    Ok(pruned)
}

fn predicates_prune_zone(group: &RowGroupDirectory, request: &ScanRequest) -> bool {
    for &column in &request.columns {
        let Some(chunk) = group.chunks.get(column) else {
            continue;
        };
        for (target, predicate) in &request.predicates {
            if *target == column && !zone_may_match(predicate, &chunk.zone_map) {
                return true;
            }
        }
    }
    false
}

fn token_prunes(group: &RowGroupDirectory, request: &ScanRequest) -> bool {
    for &column in &request.columns {
        let Some(chunk) = group.chunks.get(column) else {
            continue;
        };
        let Some(index) = &chunk.token_index else {
            continue;
        };
        for (target, query) in &request.token_queries {
            if *target == column && !index.may_match(query) {
                return true;
            }
        }
    }
    false
}

fn row_matches_token_queries(request: &ScanRequest, columns: &[usize], values: &[Datum]) -> bool {
    for (target, query) in &request.token_queries {
        let Some(position) = columns.iter().position(|column| column == target) else {
            continue;
        };
        let matches = match values.get(position) {
            Some(Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text)) => query.matches(text),
            _ => true,
        };
        if !matches {
            return false;
        }
    }
    true
}

fn compare_datum(left: &Datum, right: &Datum) -> Ordering {
    if let (Some(left_key), Some(right_key)) = (Key::of_datum(left), Key::of_datum(right)) {
        if let Ok(Some(ordering)) = left_key.compare(&right_key) {
            return ordering;
        }
    }
    left.to_string().cmp(&right.to_string())
}

fn compare_sort_value(left: &Datum, right: &Datum, key: &SortKey) -> Ordering {
    match (left.is_null(), right.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => match key.nulls {
            NullsOrder::First => Ordering::Less,
            NullsOrder::Last => Ordering::Greater,
        },
        (false, true) => match key.nulls {
            NullsOrder::First => Ordering::Greater,
            NullsOrder::Last => Ordering::Less,
        },
        (false, false) => {
            let ordering = compare_datum(left, right);
            match key.direction {
                SortDirection::Asc => ordering,
                SortDirection::Desc => ordering.reverse(),
            }
        }
    }
}

pub(crate) fn compare_rows(left: &Row, right: &Row, keys: &[SortKey]) -> Ordering {
    for key in keys {
        let ordering = match (left.get(key.column), right.get(key.column)) {
            (Some(left), Some(right)) => compare_sort_value(left, right, key),
            (None, None) => Ordering::Equal,
            (None, _) => Ordering::Less,
            (_, None) => Ordering::Greater,
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

fn sort_versions(versions: &mut [RowVersion], keys: &[SortKey]) {
    if keys.is_empty() {
        return;
    }
    versions.sort_by(|left, right| compare_rows(&left.row, &right.row, keys));
}

fn sort_entries(entries: &mut [(StableRowId, RowVersion)], keys: &[SortKey]) {
    if keys.is_empty() {
        return;
    }
    entries.sort_by(|left, right| compare_rows(&left.1.row, &right.1.row, keys));
}

fn chunk_bytes<'a>(blob: &'a [u8], chunk: &ChunkDescriptor) -> Result<&'a [u8], TableError> {
    let start = usize::try_from(chunk.data_offset)
        .map_err(|_| TableError::corrupt("chunk offset does not fit"))?;
    let len = usize::try_from(chunk.stored_len)
        .map_err(|_| TableError::corrupt("chunk length does not fit"))?;
    let end = start
        .checked_add(len)
        .ok_or_else(|| TableError::corrupt("chunk range overflow"))?;
    blob.get(start..end)
        .ok_or_else(|| TableError::corrupt("chunk range outside part"))
}

fn decode_meta_u32(
    blob: &[u8],
    chunk: &ChunkDescriptor,
    row_count: usize,
) -> Result<Vec<u32>, TableError> {
    let payload = chunk_bytes(blob, chunk)?;
    let decompressed;
    let payload = if chunk.lz4 {
        decompressed = crate::lz4::decompress(payload)?;
        decompressed.as_slice()
    } else {
        payload
    };
    if chunk.null_count != 0 {
        return Err(TableError::corrupt("null in MVCC metadata"));
    }
    if row_count == 0 {
        return Ok(Vec::new());
    }
    let codec = chunk
        .recipe
        .inner_codec()
        .ok_or_else(|| TableError::corrupt("meta chunk recipe has no integer codec"))?;
    let codes = codec.decode(payload)?;
    if codes.len() != row_count {
        return Err(TableError::corrupt("MVCC metadata count mismatch"));
    }
    let mut out = Vec::with_capacity(row_count);
    for code in codes {
        let raw = code as i64;
        out.push(
            u32::try_from(raw)
                .map_err(|_| TableError::corrupt("MVCC metadata does not fit u32"))?,
        );
    }
    Ok(out)
}

fn decode_meta(
    blob: &[u8],
    chunk: &ChunkDescriptor,
    row_count: usize,
) -> Result<Vec<u32>, TableError> {
    decode_meta_u32(blob, chunk, row_count)
}

fn read_part_versions(part: &Part, column_count: usize) -> Result<Vec<RowVersion>, TableError> {
    let blob = part.read_blob()?;
    let footer = part.footer();
    let mut versions = Vec::new();
    let mut row_base = 0u64;
    for group in &footer.row_groups {
        versions.extend(read_group_versions(
            part,
            &blob,
            group,
            row_base,
            column_count,
        )?);
        if versions.len() > crate::MAX_VALUES {
            return Err(TableError::corrupt("too many row versions"));
        }
        row_base += group.row_count;
    }
    Ok(versions)
}

pub(crate) fn read_group_versions(
    part: &Part,
    blob: &[u8],
    group: &RowGroupDirectory,
    row_base: u64,
    column_count: usize,
) -> Result<Vec<RowVersion>, TableError> {
    let footer = part.footer();
    let row_count = group.row_count as usize;
    let mut decoded = Vec::with_capacity(column_count);
    for chunk in &group.chunks {
        decoded.push(column::decode_chunk(
            column::ChunkMeta {
                column: chunk.column as usize,
                kind: chunk.kind,
                recipe: chunk.recipe,
                block_lz4: chunk.lz4,
                null_count: chunk.null_count as usize,
                row_count,
                payload: chunk_bytes(blob, chunk)?,
            },
            None,
            &[],
        )?);
    }
    let mvcc = group
        .mvcc
        .as_ref()
        .ok_or_else(|| TableError::corrupt("row group has no MVCC metadata"))?;
    let xmin = decode_meta(blob, &mvcc.xmin, row_count)?;
    let xmax = decode_meta(blob, &mvcc.xmax, row_count)?;
    let cid = decode_meta(blob, &mvcc.cid, row_count)?;
    let mut versions = Vec::with_capacity(row_count);
    for row_index in 0..row_count {
        let mut row = Vec::with_capacity(column_count);
        for values in &decoded {
            row.push(
                values[row_index]
                    .clone()
                    .ok_or_else(|| TableError::corrupt("missing column value"))?,
            );
        }
        let global = row_base + row_index as u64;
        let mut xmax = TransactionId::from_u32(xmax[row_index]);
        if let Some(delete_xmax) = footer.delete_vector.xmax(global as usize) {
            if xmax.is_valid() && xmax.as_u32() != delete_xmax {
                return Err(TableError::corrupt(
                    "delete vector xmax disagrees with row metadata",
                ));
            }
            if !xmax.is_valid() {
                xmax = TransactionId::from_u32(delete_xmax);
            }
        }
        versions.push(RowVersion::new(
            row,
            TransactionId::from_u32(xmin[row_index]),
            xmax,
            CommandId::from_u32(cid[row_index]),
        ));
    }
    Ok(versions)
}

/// Computes MVCC visibility for every row of a row group.
///
/// The delete vector's `xmax` is reconciled with the stored metadata exactly
/// as in [`ColumnarTable::scan_mvcc`], including the corruption check when the
/// two disagree.
fn chunk_all_zero(chunk: &ChunkDescriptor) -> bool {
    chunk.null_count == 0
        && matches!(chunk.zone_map.min, Some(ZoneValue::Int(0)))
        && matches!(chunk.zone_map.max, Some(ZoneValue::Int(0)))
}

fn chunk_all_const_u32(chunk: &ChunkDescriptor, value: u32) -> bool {
    chunk.null_count == 0
        && matches!(chunk.zone_map.min, Some(ZoneValue::Int(min)) if min == i64::from(value))
        && matches!(chunk.zone_map.max, Some(ZoneValue::Int(max)) if max == i64::from(value))
}

fn group_visibility(
    blob: &[u8],
    group: &RowGroupDirectory,
    delete_vector: &DeleteVector,
    row_base: u64,
    context: &MvccScan<'_>,
) -> Result<Vec<bool>, TableError> {
    let mvcc = group
        .mvcc
        .as_ref()
        .ok_or_else(|| TableError::corrupt("row group has no MVCC metadata"))?;
    let row_count = group.row_count as usize;
    if row_count == 0 {
        return Ok(Vec::new());
    }

    // Fast path: bulk/legacy rows are frozen with no xmax and no deletes.
    if delete_vector.is_clear()
        && chunk_all_zero(&mvcc.xmax)
        && chunk_all_const_u32(&mvcc.xmin, TransactionId::FROZEN.as_u32())
    {
        return Ok(vec![true; row_count]);
    }

    let xmin = decode_meta_u32(blob, &mvcc.xmin, row_count)?;
    let xmax = decode_meta_u32(blob, &mvcc.xmax, row_count)?;
    let cid = decode_meta_u32(blob, &mvcc.cid, row_count)?;
    let mut visible = Vec::with_capacity(row_count);
    for row_index in 0..row_count {
        let global_row = row_base + row_index as u64;
        let mut row_xmax = TransactionId::from_u32(xmax[row_index]);
        if let Some(delete_xmax) = delete_vector.xmax(global_row as usize) {
            if row_xmax.is_valid() && row_xmax.as_u32() != delete_xmax {
                return Err(TableError::corrupt(
                    "delete vector xmax disagrees with row metadata",
                ));
            }
            if !row_xmax.is_valid() {
                row_xmax = TransactionId::from_u32(delete_xmax);
            }
        }
        let version = RowVersion::new(
            Vec::new(),
            TransactionId::from_u32(xmin[row_index]),
            row_xmax,
            CommandId::from_u32(cid[row_index]),
        );
        visible.push(version_visible(&version, context));
    }
    Ok(visible)
}

fn version_visible(version: &RowVersion, context: &MvccScan<'_>) -> bool {
    if version.xmax == TransactionId::FROZEN {
        return false;
    }
    matches!(
        version
            .header()
            .visibility(context.snapshot, context.clog, context.current_xid),
        Visibility::Visible
    )
}

fn append_encoded(
    data: &mut Vec<u8>,
    column: u32,
    encoded: column::EncodedChunk,
    bloom: Option<crate::bloom::BloomFilter>,
    token_index: Option<crate::token::TokenIndex>,
) -> ChunkDescriptor {
    let data_offset = data.len() as u64;
    data.extend_from_slice(&encoded.payload);
    ChunkDescriptor {
        column,
        kind: encoded.kind,
        recipe: encoded.recipe,
        lz4: encoded.lz4,
        data_offset,
        raw_len: encoded.raw_len,
        encoded_len: encoded.encoded_len,
        stored_len: encoded.payload.len() as u64,
        null_count: encoded.null_count,
        zone_map: encoded.zone_map,
        bloom,
        token_index,
    }
}

fn encode_meta(
    data: &mut Vec<u8>,
    column: u32,
    values: &[u32],
) -> Result<ChunkDescriptor, TableError> {
    let datums: Vec<Datum> = values
        .iter()
        .map(|&value| Datum::Int8(i64::from(value)))
        .collect();
    let encoded = column::encode_chunk(&datums)?;
    Ok(append_encoded(data, column, encoded, None, None))
}

fn part_id_from_name(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("part-")?.strip_suffix(".rcp")?;
    rest.parse().ok()
}

fn write_meta(path: &Path, column_count: usize, options: &TableOptions) -> Result<(), TableError> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&META_MAGIC);
    put_u32(&mut bytes, column_count as u32);
    put_u64(&mut bytes, options.target_rows as u64);
    put_u64(&mut bytes, options.batch_size as u64);
    put_u64(&mut bytes, options.sorted_by.len() as u64);
    for key in &options.sorted_by {
        put_u32(&mut bytes, key.column as u32);
        let (direction, nulls) = key.tag();
        bytes.push(direction);
        bytes.push(nulls);
    }
    bytes.push(options.compression.tag());
    put_u64(&mut bytes, options.min_compression_gain.to_bits());
    let checksum = crc32c(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    std::fs::write(path.join("table.meta"), bytes)?;
    Ok(())
}

fn take_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, TableError> {
    let end = cursor
        .checked_add(4)
        .ok_or_else(|| TableError::corrupt("metadata offset overflow"))?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| TableError::corrupt("table metadata is truncated"))?;
    let array: [u8; 4] = slice
        .try_into()
        .map_err(|_| TableError::corrupt("table metadata is truncated"))?;
    *cursor = end;
    Ok(u32::from_le_bytes(array))
}

fn take_u64(bytes: &[u8], cursor: &mut usize) -> Result<u64, TableError> {
    let end = cursor
        .checked_add(8)
        .ok_or_else(|| TableError::corrupt("metadata offset overflow"))?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| TableError::corrupt("table metadata is truncated"))?;
    let array: [u8; 8] = slice
        .try_into()
        .map_err(|_| TableError::corrupt("table metadata is truncated"))?;
    *cursor = end;
    Ok(u64::from_le_bytes(array))
}

fn read_meta(path: &Path) -> Result<(usize, TableOptions), TableError> {
    let bytes = std::fs::read(path.join("table.meta"))?;
    if bytes.len() < 8 + 4 + 8 + 8 + 8 + 4 {
        return Err(TableError::corrupt("table metadata is truncated"));
    }
    if bytes[..8] != META_MAGIC {
        return Err(TableError::corrupt("bad table metadata magic"));
    }
    let mut cursor = 8;
    let column_count = take_u32(&bytes, &mut cursor)? as usize;
    let target_rows = take_u64(&bytes, &mut cursor)?;
    let batch_size = take_u64(&bytes, &mut cursor)?;
    let sorted_count = take_u64(&bytes, &mut cursor)?;
    let sorted_count = usize::try_from(sorted_count)
        .map_err(|_| TableError::corrupt("sorted column count does not fit"))?;
    check_count(sorted_count)?;
    let mut sorted_by = Vec::with_capacity(sorted_count);
    for _ in 0..sorted_count {
        let column = take_u32(&bytes, &mut cursor)? as usize;
        if column >= column_count {
            return Err(TableError::corrupt("sorted column is out of range"));
        }
        let direction = *bytes
            .get(cursor)
            .ok_or_else(|| TableError::corrupt("table metadata is truncated"))?;
        cursor += 1;
        let nulls = *bytes
            .get(cursor)
            .ok_or_else(|| TableError::corrupt("table metadata is truncated"))?;
        cursor += 1;
        sorted_by.push(SortKey::from_tags(column, direction, nulls)?);
    }
    let compression_byte = *bytes
        .get(cursor)
        .ok_or_else(|| TableError::corrupt("table metadata is truncated"))?;
    cursor += 1;
    let compression = CompressionPolicy::from_tag(compression_byte)?;
    let min_gain_bits = take_u64(&bytes, &mut cursor)?;
    let min_gain = f64::from_bits(min_gain_bits);
    let min_compression_gain = if min_gain.is_finite() && (0.0..=1.0).contains(&min_gain) {
        min_gain
    } else {
        0.0
    };
    let stored = take_u32(&bytes, &mut cursor)?;
    if crc32c(&bytes[..cursor - 4]) != stored {
        return Err(TableError::corrupt("table metadata checksum mismatch"));
    }
    if cursor != bytes.len() {
        return Err(TableError::corrupt("trailing bytes in table metadata"));
    }
    check_count(column_count)?;
    if column_count == 0 {
        return Err(TableError::corrupt("table metadata declares no columns"));
    }
    Ok((
        column_count,
        TableOptions {
            target_rows: usize::try_from(target_rows).unwrap_or(65_536).max(1),
            batch_size: usize::try_from(batch_size).unwrap_or(1_024).max(1),
            sorted_by,
            compression,
            min_compression_gain,
        },
    ))
}
