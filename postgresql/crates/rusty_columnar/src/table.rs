//! The columnar table access method.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;
use rusty_types::Datum;

use crate::bitmap::DeleteVector;
use crate::column::{self, ColumnKind, ZoneMap, check_count, put_u32, put_u64};
use crate::error::TableError;
use crate::part::{
    self, ChunkDescriptor, PART_VERSION, Part, PartFooter, PartStats, RowGroupDirectory,
};
use crate::predicate::Predicate;

/// A table row: one datum per column.
pub type Row = Vec<Datum>;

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

/// Configuration of a columnar table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableOptions {
    /// Rows per row group and per flushed part.
    pub target_rows: usize,
    /// Default batch size for scans.
    pub batch_size: usize,
}

impl Default for TableOptions {
    fn default() -> Self {
        Self {
            target_rows: 65_536,
            batch_size: 1_024,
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
    /// Per-column statistics.
    pub columns: Vec<ColumnAnalysis>,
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
}

#[derive(Debug, Default)]
struct RowStore {
    rows: Vec<Option<Row>>,
}

impl RowStore {
    fn insert(&mut self, row: Row) -> u32 {
        let index = self.rows.len() as u32;
        self.rows.push(Some(row));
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

    fn live_rows(&self) -> impl Iterator<Item = (u32, &Row)> {
        self.rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.as_ref().map(|row| (index as u32, row)))
    }

    fn live_count(&self) -> usize {
        self.rows.iter().filter(|row| row.is_some()).count()
    }

    fn deleted_count(&self) -> usize {
        self.rows.iter().filter(|row| row.is_none()).count()
    }

    fn clear(&mut self) {
        self.rows.clear();
    }
}

const META_MAGIC: [u8; 8] = *b"RCMETA01";

/// A columnar table backed by relation-file parts and an in-memory row store.
#[derive(Debug)]
pub struct ColumnarTable {
    path: PathBuf,
    column_count: usize,
    options: TableOptions,
    parts: Vec<Part>,
    row_store: RowStore,
    next_part_id: u64,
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
        write_meta(&path, column_count, options)?;
        Ok(Self {
            path,
            column_count,
            options,
            parts: Vec::new(),
            row_store: RowStore::default(),
            next_part_id: 1,
        })
    }

    /// Opens an existing table directory.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, TableError> {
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
            let part = Part::open(id, entry.path())?;
            next_part_id = next_part_id.max(id + 1);
            parts.push(part);
        }
        parts.sort_by_key(Part::id);
        Ok(Self {
            path,
            column_count,
            options,
            parts,
            row_store: RowStore::default(),
            next_part_id,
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
        self.options
    }

    /// Table directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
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

    fn write_part_rows(&mut self, rows: &[Row]) -> Result<usize, TableError> {
        if rows.is_empty() {
            return Ok(0);
        }
        let (data, footer) = self.build_part(rows)?;
        let blob = part::assemble_part(&data, &footer);
        let id = self.next_part_id;
        self.next_part_id += 1;
        let path = self.part_path(id);
        part::write_part_bytes(&path, &blob)?;
        let stored = Part::open(id, &path)?;
        self.parts.push(stored);
        Ok(rows.len())
    }

    fn build_part(&self, rows: &[Row]) -> Result<(Vec<u8>, PartFooter), TableError> {
        let mut data = Vec::new();
        let mut row_groups = Vec::new();
        let mut first_row = 0u64;
        for chunk_rows in rows.chunks(self.options.target_rows.max(1)) {
            let mut chunks = Vec::with_capacity(self.column_count);
            for column in 0..self.column_count {
                let values: Vec<Datum> = chunk_rows.iter().map(|row| row[column].clone()).collect();
                let encoded = column::encode_chunk(&values)?;
                let data_offset = data.len() as u64;
                data.extend_from_slice(&encoded.payload);
                chunks.push(ChunkDescriptor {
                    column: column as u32,
                    kind: encoded.kind,
                    recipe: encoded.recipe,
                    lz4: encoded.lz4,
                    data_offset,
                    raw_len: encoded.raw_len,
                    encoded_len: encoded.encoded_len,
                    stored_len: encoded.payload.len() as u64,
                    null_count: encoded.null_count,
                    zone_map: encoded.zone_map,
                });
            }
            let row_count = chunk_rows.len() as u64;
            row_groups.push(RowGroupDirectory {
                first_row,
                row_count,
                chunks,
            });
            first_row += row_count;
        }
        let footer = PartFooter {
            version: PART_VERSION,
            column_count: self.column_count as u32,
            total_rows: rows.len() as u64,
            row_groups,
            delete_vector: DeleteVector::new(rows.len()),
        };
        Ok((data, footer))
    }

    /// Flushes every live row-store row into parts.
    pub fn flush(&mut self) -> Result<usize, TableError> {
        let rows: Vec<Row> = self
            .row_store
            .live_rows()
            .map(|(_, row)| row.clone())
            .collect();
        if rows.is_empty() {
            self.row_store.clear();
            return Ok(0);
        }
        let flushed = self.write_part_rows(&rows)?;
        self.row_store.clear();
        Ok(flushed)
    }

    /// Merges all parts and row-store rows into fresh parts, dropping deleted
    /// rows.
    pub fn compact(&mut self) -> Result<CompactionStats, TableError> {
        self.flush()?;
        let parts_before = self.parts.len() as u64;
        let bytes_before: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_before: u64 = self.parts.iter().map(Part::row_count).sum();
        let mut rows = Vec::new();
        for part in &self.parts {
            rows.extend(read_part_rows(part, self.column_count, true)?);
        }
        for part in &self.parts {
            std::fs::remove_file(part.path())?;
        }
        self.parts.clear();
        self.write_part_rows(&rows)?;
        let bytes_after: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let rows_after = rows.len() as u64;
        Ok(CompactionStats {
            parts_before,
            parts_after: self.parts.len() as u64,
            rows_before,
            rows_after,
            rows_removed: rows_before.saturating_sub(rows_after),
            bytes_before,
            bytes_after,
        })
    }

    /// Appends rows directly to the row store without flushing.
    fn append_row_store(&mut self, rows: &[Row]) -> Result<Vec<RowId>, TableError> {
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            self.validate_row(row)?;
            let index = self.row_store.insert(row.clone());
            ids.push(RowId {
                part: RowId::ROW_STORE,
                row: index,
            });
        }
        Ok(ids)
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
                let mut pruned = false;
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
                if pruned {
                    stats.row_groups_pruned += 1;
                    row_base += group.row_count;
                    continue;
                }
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
                    for column_values in &decoded {
                        match &column_values[row_index] {
                            Some(value) => values.push(value.clone()),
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

        for (index, row) in self.row_store.live_rows() {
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
        self.append_row_store(rows)
    }

    fn update(&mut self, updates: &[(RowId, Row)]) -> Result<usize, TableError> {
        for (_, row) in updates {
            self.validate_row(row)?;
        }
        let ids: Vec<RowId> = updates.iter().map(|(id, _)| *id).collect();
        self.delete(&ids)?;
        let rows: Vec<Row> = updates.iter().map(|(_, row)| row.clone()).collect();
        self.append_row_store(&rows)?;
        Ok(updates.len())
    }

    fn delete(&mut self, ids: &[RowId]) -> Result<usize, TableError> {
        let mut deleted = 0;
        let mut per_part: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
        for id in ids {
            if id.is_row_store() {
                if self.row_store.delete(id.row) {
                    deleted += 1;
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
            {
                let part = &mut self.parts[index];
                let total = part.row_count() as usize;
                let delete_vector = &mut part.footer_mut().delete_vector;
                for row in rows {
                    let row = row as usize;
                    if row >= total {
                        return Err(TableError::NotFound(format!("row {row} in part {part_id}")));
                    }
                    if !delete_vector.get(row) {
                        delete_vector.set(row, true);
                        deleted += 1;
                    }
                }
            }
            self.parts[index].rewrite_footer()?;
        }
        Ok(deleted)
    }

    fn vacuum(&mut self) -> Result<VacuumStats, TableError> {
        let bytes_before: u64 = self.parts.iter().map(Part::stored_bytes).sum();
        let mut rewritten = 0;
        let mut removed = 0;
        let mut index = 0;
        while index < self.parts.len() {
            if self.parts[index].footer().delete_vector.is_clear() {
                index += 1;
                continue;
            }
            let old = &self.parts[index];
            let deleted = old.footer().delete_vector.count_ones() as u64;
            let rows = read_part_rows(old, self.column_count, true)?;
            let old_path = old.path().to_path_buf();
            std::fs::remove_file(&old_path)?;
            let target = self.options.target_rows.max(1);
            let mut new_parts = Vec::new();
            for chunk in rows.chunks(target) {
                let (data, footer) = self.build_part(chunk)?;
                let blob = part::assemble_part(&data, &footer);
                let id = self.next_part_id;
                self.next_part_id += 1;
                let path = self.part_path(id);
                part::write_part_bytes(&path, &blob)?;
                new_parts.push(Part::open(id, &path)?);
            }
            self.parts.remove(index);
            for (offset, part) in new_parts.into_iter().enumerate() {
                self.parts.insert(index + offset, part);
            }
            rewritten += 1;
            removed += deleted;
            index += 1;
        }
        let bytes_after: u64 = self.parts.iter().map(Part::stored_bytes).sum();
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
        let mut row_count = 0u64;
        let mut nulls = vec![0u64; self.column_count];
        let mut distinct: Vec<BTreeSet<String>> =
            (0..self.column_count).map(|_| BTreeSet::new()).collect();
        let mut min: Vec<Option<String>> = vec![None; self.column_count];
        let mut max: Vec<Option<String>> = vec![None; self.column_count];
        while let Some(batch) = scan.next_batch()? {
            for row in &batch.rows {
                row_count += 1;
                for (index, value) in row.iter().enumerate() {
                    let column = batch.columns[index];
                    if value.is_null() {
                        nulls[column] += 1;
                        continue;
                    }
                    let text = value.to_string();
                    distinct[column].insert(text.clone());
                    if min[column].as_ref().is_none_or(|bound| text < *bound) {
                        min[column] = Some(text.clone());
                    }
                    if max[column].as_ref().is_none_or(|bound| text > *bound) {
                        max[column] = Some(text);
                    }
                }
            }
        }
        let columns = (0..self.column_count)
            .map(|column| ColumnAnalysis {
                column,
                null_count: nulls[column],
                distinct: distinct[column].len() as u64,
                min: min[column].take(),
                max: max[column].take(),
            })
            .collect();
        Ok(AnalyzeStats { row_count, columns })
    }
}

fn read_part_rows(
    part: &Part,
    column_count: usize,
    skip_deleted: bool,
) -> Result<Vec<Row>, TableError> {
    let blob = part.read_blob()?;
    let footer = part.footer();
    let mut rows = Vec::new();
    let mut row_base = 0u64;
    for group in &footer.row_groups {
        let mut decoded = Vec::with_capacity(column_count);
        for chunk in &group.chunks {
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
            decoded.push(column::decode_chunk(
                column::ChunkMeta {
                    column: chunk.column as usize,
                    kind: chunk.kind,
                    recipe: chunk.recipe,
                    block_lz4: chunk.lz4,
                    null_count: chunk.null_count as usize,
                    row_count: group.row_count as usize,
                    payload: bytes,
                },
                None,
                &[],
            )?);
        }
        for row_index in 0..group.row_count as usize {
            let global = row_base + row_index as u64;
            if skip_deleted && footer.delete_vector.get(global as usize) {
                continue;
            }
            let mut row = Vec::with_capacity(column_count);
            for values in &decoded {
                row.push(
                    values[row_index]
                        .clone()
                        .ok_or_else(|| TableError::corrupt("missing column value"))?,
                );
            }
            rows.push(row);
        }
        row_base += group.row_count;
    }
    Ok(rows)
}

fn part_id_from_name(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("part-")?.strip_suffix(".rcp")?;
    rest.parse().ok()
}

fn write_meta(path: &Path, column_count: usize, options: TableOptions) -> Result<(), TableError> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&META_MAGIC);
    put_u32(&mut bytes, column_count as u32);
    put_u64(&mut bytes, options.target_rows as u64);
    put_u64(&mut bytes, options.batch_size as u64);
    let checksum = crc32c(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    std::fs::write(path.join("table.meta"), bytes)?;
    Ok(())
}

fn read_meta(path: &Path) -> Result<(usize, TableOptions), TableError> {
    let bytes = std::fs::read(path.join("table.meta"))?;
    if bytes.len() < 8 + 4 + 8 + 8 + 4 {
        return Err(TableError::corrupt("table metadata is truncated"));
    }
    let mut cursor = 0;
    if bytes[..8] != META_MAGIC {
        return Err(TableError::corrupt("bad table metadata magic"));
    }
    cursor += 8;
    let column_count = u32::from_le_bytes([
        bytes[cursor],
        bytes[cursor + 1],
        bytes[cursor + 2],
        bytes[cursor + 3],
    ]) as usize;
    cursor += 4;
    let target_rows = u64::from_le_bytes(bytes[cursor..cursor + 8].try_into().expect("8 bytes"));
    cursor += 8;
    let batch_size = u64::from_le_bytes(bytes[cursor..cursor + 8].try_into().expect("8 bytes"));
    cursor += 8;
    let stored = u32::from_le_bytes([
        bytes[cursor],
        bytes[cursor + 1],
        bytes[cursor + 2],
        bytes[cursor + 3],
    ]);
    if crc32c(&bytes[..cursor]) != stored {
        return Err(TableError::corrupt("table metadata checksum mismatch"));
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
        },
    ))
}
