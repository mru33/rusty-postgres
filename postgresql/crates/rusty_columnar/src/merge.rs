//! Streaming k-way merge of columnar parts.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::Arc;

use crate::error::TableError;
use crate::part::Part;
use crate::rowmap::{RowIdMap, StableRowId};
use crate::table::{ColumnarTable, RowId, RowVersion, SortKey, compare_rows, read_group_versions};

struct PartCursor<'a> {
    part: &'a Part,
    blob: Vec<u8>,
    map: &'a RowIdMap,
    group: usize,
    row_base: u64,
    buffer: VecDeque<(StableRowId, RowVersion)>,
}

impl<'a> PartCursor<'a> {
    fn new(part: &'a Part, map: &'a RowIdMap) -> Result<Self, TableError> {
        Ok(Self {
            part,
            blob: part.read_blob()?,
            map,
            group: 0,
            row_base: 0,
            buffer: VecDeque::new(),
        })
    }

    fn load_next_group(&mut self) -> Result<bool, TableError> {
        let footer = self.part.footer();
        let Some(group) = footer.row_groups.get(self.group) else {
            return Ok(false);
        };
        let versions = read_group_versions(
            self.part,
            &self.blob,
            group,
            self.row_base,
            footer.column_count as usize,
        )?;
        for (index, version) in versions.into_iter().enumerate() {
            let physical = RowId {
                part: self.part.id(),
                row: (self.row_base + index as u64) as u32,
            };
            let stable = self
                .map
                .stable_for(physical)
                .ok_or_else(|| TableError::corrupt("part row has no stable id"))?;
            self.buffer.push_back((stable, version));
        }
        self.row_base += group.row_count;
        self.group += 1;
        Ok(!self.buffer.is_empty())
    }

    fn next(&mut self) -> Result<Option<(StableRowId, RowVersion)>, TableError> {
        if self.buffer.is_empty() && !self.load_next_group()? {
            return Ok(None);
        }
        Ok(self.buffer.pop_front())
    }
}

struct HeapEntry {
    stable: StableRowId,
    version: RowVersion,
    source: usize,
    keys: Arc<Vec<SortKey>>,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed for a min-heap.
        compare_rows(&other.version.row, &self.version.row, &self.keys)
            .then_with(|| other.source.cmp(&self.source))
            .then_with(|| other.stable.cmp(&self.stable))
    }
}

/// A k-way merge over parts, yielding one row version at a time.
///
/// The heap holds at most one entry per part, and each part is decoded one row
/// group at a time, so memory is bounded by the open parts' current row groups
/// rather than by every row in every part.
pub struct PartMerge<'a> {
    cursors: Vec<PartCursor<'a>>,
    heap: BinaryHeap<HeapEntry>,
    keys: Arc<Vec<SortKey>>,
    yielded: u64,
}

impl<'a> PartMerge<'a> {
    /// Opens a merge over `parts` ordered by `keys`.
    pub fn open(
        parts: &'a [Part],
        keys: &[SortKey],
        map: &'a RowIdMap,
    ) -> Result<Self, TableError> {
        let keys = Arc::new(keys.to_vec());
        let mut cursors = Vec::with_capacity(parts.len());
        for part in parts {
            cursors.push(PartCursor::new(part, map)?);
        }
        let mut merge = Self {
            cursors,
            heap: BinaryHeap::new(),
            keys,
            yielded: 0,
        };
        for source in 0..merge.cursors.len() {
            if let Some((stable, version)) = merge.cursors[source].next()? {
                merge.heap.push(HeapEntry {
                    stable,
                    version,
                    source,
                    keys: Arc::clone(&merge.keys),
                });
            }
        }
        Ok(merge)
    }

    /// Returns the next row in sort order.
    pub fn next_entry(&mut self) -> Result<Option<(StableRowId, RowVersion)>, TableError> {
        let Some(entry) = self.heap.pop() else {
            return Ok(None);
        };
        if let Some((stable, version)) = self.cursors[entry.source].next()? {
            self.heap.push(HeapEntry {
                stable,
                version,
                source: entry.source,
                keys: Arc::clone(&self.keys),
            });
        }
        self.yielded += 1;
        Ok(Some((entry.stable, entry.version)))
    }

    /// Rows yielded so far.
    pub fn yielded(&self) -> u64 {
        self.yielded
    }

    /// Current heap size, at most the number of parts.
    pub fn heap_len(&self) -> usize {
        self.heap.len()
    }
}

/// Result of writing a merged stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MergeStats {
    /// Rows written.
    pub rows_merged: u64,
    /// Parts emitted.
    pub parts_written: u64,
}

/// Writes a [`PartMerge`] into fresh parts.
pub struct PartMergeWriter<'a> {
    table: &'a mut ColumnarTable,
    target_rows: usize,
}

impl<'a> PartMergeWriter<'a> {
    /// Creates a writer with the table's target row count.
    #[must_use]
    pub fn new(table: &'a mut ColumnarTable) -> Self {
        let target_rows = table.options().target_rows.max(1);
        Self { table, target_rows }
    }

    /// Drains `merge` into parts.
    pub fn write(&mut self, merge: &mut PartMerge<'_>) -> Result<MergeStats, TableError> {
        let mut stats = MergeStats::default();
        let mut buffer = Vec::with_capacity(self.target_rows);
        while let Some(entry) = merge.next_entry()? {
            buffer.push(entry);
            stats.rows_merged += 1;
            if buffer.len() >= self.target_rows {
                self.table.write_entries(std::mem::take(&mut buffer), 0)?;
                stats.parts_written += 1;
            }
        }
        if !buffer.is_empty() {
            self.table.write_entries(buffer, 0)?;
            stats.parts_written += 1;
        }
        Ok(stats)
    }
}
