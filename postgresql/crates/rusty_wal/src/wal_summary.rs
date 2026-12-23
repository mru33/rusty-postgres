//! WAL summarisation.
//!
//! For each WAL segment the summarizer records which relations and block
//! ranges were touched.  Summaries are persisted as checksummed files next to
//! a directory the caller controls, so an incremental recovery or a base
//! backup can ask "which blocks changed between these LSNs?" without replaying
//! every record.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusty_storage::crc32c;

use crate::error::WalError;
use crate::fpi::{FPI_IMAGE, FPI_RMID, FullPageImage};
use crate::fsutil::write_atomic;
use crate::lsn::Lsn;
use crate::record::WalRecord;
use crate::segment::SegmentNaming;
use crate::wal_records::{HEAP_RMID, HeapRecord};

const SUMMARY_MAGIC: u32 = 0x5355_4D31;
const SUMMARY_VERSION: u16 = 1;

/// A half-open range of block numbers (`start..end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BlockRange {
    /// First block in the range.
    pub start: u32,
    /// One past the last block in the range.
    pub end: u32,
}

impl BlockRange {
    /// Creates a range, rejecting `end < start`.
    pub fn new(start: u32, end: u32) -> Result<Self, WalError> {
        if end < start {
            return Err(WalError::InvalidConfig(format!(
                "block range {start}..{end} is inverted"
            )));
        }
        Ok(Self { start, end })
    }

    /// A range containing one block.
    pub fn single(block: u32) -> Self {
        Self {
            start: block,
            end: block.saturating_add(1),
        }
    }

    /// Number of blocks covered.
    pub fn len(&self) -> u32 {
        self.end - self.start
    }

    /// Whether the range is empty.
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Whether `block` is covered.
    pub fn contains(&self, block: u32) -> bool {
        block >= self.start && block < self.end
    }
}

fn merge_range(ranges: &mut Vec<BlockRange>, new: BlockRange) {
    let mut start = new.start;
    let mut end = new.end;
    let mut merged = Vec::with_capacity(ranges.len() + 1);
    let mut inserted = false;
    for range in ranges.drain(..) {
        if range.end < start {
            merged.push(range);
        } else if range.start > end {
            if !inserted {
                merged.push(BlockRange { start, end });
                inserted = true;
            }
            merged.push(range);
        } else {
            start = start.min(range.start);
            end = end.max(range.end);
        }
    }
    if !inserted {
        merged.push(BlockRange { start, end });
    }
    merged.sort_unstable();
    *ranges = merged;
}

/// What one WAL segment contributed to the summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentSummary {
    segment: u64,
    start_lsn: Lsn,
    end_lsn: Lsn,
    relations: BTreeMap<u32, Vec<BlockRange>>,
}

impl SegmentSummary {
    /// Creates an empty summary for `segment` starting at `start_lsn`.
    pub fn new(segment: u64, start_lsn: Lsn) -> Self {
        Self {
            segment,
            start_lsn,
            end_lsn: start_lsn,
            relations: BTreeMap::new(),
        }
    }

    /// Segment number.
    pub fn segment(&self) -> u64 {
        self.segment
    }

    /// Lowest LSN observed.
    pub fn start_lsn(&self) -> Lsn {
        self.start_lsn
    }

    /// Highest LSN observed.
    pub fn end_lsn(&self) -> Lsn {
        self.end_lsn
    }

    /// Relation to merged block ranges.
    pub fn relations(&self) -> &BTreeMap<u32, Vec<BlockRange>> {
        &self.relations
    }

    /// Block ranges recorded for a relation.
    pub fn blocks(&self, rel: u32) -> &[BlockRange] {
        self.relations.get(&rel).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Extends the LSN window with `lsn`.
    pub fn observe_lsn(&mut self, lsn: Lsn) {
        self.start_lsn = self.start_lsn.min(lsn);
        self.end_lsn = self.end_lsn.max(lsn);
    }

    /// Records a block touch.
    pub fn add_block(&mut self, rel: u32, block: u32) {
        self.add_range(rel, BlockRange::single(block));
    }

    /// Records a block range, merging it with existing ranges.
    pub fn add_range(&mut self, rel: u32, range: BlockRange) {
        merge_range(self.relations.entry(rel).or_default(), range);
    }

    /// Encodes the summary with its trailing CRC32C.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&SUMMARY_MAGIC.to_le_bytes());
        out.extend_from_slice(&SUMMARY_VERSION.to_le_bytes());
        out.extend_from_slice(&self.segment.to_le_bytes());
        out.extend_from_slice(&self.start_lsn.as_u64().to_le_bytes());
        out.extend_from_slice(&self.end_lsn.as_u64().to_le_bytes());
        out.extend_from_slice(&(self.relations.len() as u16).to_le_bytes());
        for (rel, ranges) in &self.relations {
            out.extend_from_slice(&rel.to_le_bytes());
            out.extend_from_slice(&(ranges.len() as u16).to_le_bytes());
            for range in ranges {
                out.extend_from_slice(&range.start.to_le_bytes());
                out.extend_from_slice(&range.end.to_le_bytes());
            }
        }
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decodes and verifies a summary.
    pub fn decode(bytes: &[u8]) -> Result<Self, WalError> {
        if bytes.len() < 4 {
            return Err(WalError::corrupt("WAL summary is truncated"));
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
        let stored = u32::from_le_bytes(crc_bytes.try_into().expect("four-byte slice"));
        if crc32c(body) != stored {
            return Err(WalError::corrupt("WAL summary checksum mismatch"));
        }
        let mut cursor = Cursor::new(body);
        let magic = cursor.u32()?;
        if magic != SUMMARY_MAGIC {
            return Err(WalError::corrupt(format!(
                "WAL summary magic {magic:#010X} is not {SUMMARY_MAGIC:#010X}"
            )));
        }
        let version = cursor.u16()?;
        if version != SUMMARY_VERSION {
            return Err(WalError::corrupt(format!(
                "WAL summary version {version} is not {SUMMARY_VERSION}"
            )));
        }
        let segment = cursor.u64()?;
        let start_lsn = Lsn::new(cursor.u64()?);
        let end_lsn = Lsn::new(cursor.u64()?);
        if end_lsn < start_lsn {
            return Err(WalError::corrupt("WAL summary LSN window is inverted"));
        }
        let relation_count = cursor.u16()? as usize;
        let mut relations = BTreeMap::new();
        for _ in 0..relation_count {
            let rel = cursor.u32()?;
            let range_count = cursor.u16()? as usize;
            let mut ranges: Vec<BlockRange> = Vec::with_capacity(range_count);
            for _ in 0..range_count {
                let start = cursor.u32()?;
                let end = cursor.u32()?;
                if end < start {
                    return Err(WalError::corrupt("WAL summary block range is inverted"));
                }
                if let Some(previous) = ranges.last()
                    && start < previous.end
                {
                    return Err(WalError::corrupt("WAL summary block ranges overlap"));
                }
                ranges.push(BlockRange { start, end });
            }
            relations.insert(rel, ranges);
        }
        if !cursor.is_empty() {
            return Err(WalError::corrupt("trailing bytes in WAL summary"));
        }
        Ok(Self {
            segment,
            start_lsn,
            end_lsn,
            relations,
        })
    }
}

/// Builds and persists per-segment summaries.
pub struct WalSummarizer {
    dir: PathBuf,
    naming: SegmentNaming,
    summaries: BTreeMap<u64, SegmentSummary>,
}

impl WalSummarizer {
    /// Creates an empty summarizer writing under `dir`.
    pub fn new(dir: impl Into<PathBuf>, naming: SegmentNaming) -> Self {
        Self {
            dir: dir.into(),
            naming,
            summaries: BTreeMap::new(),
        }
    }

    /// The summary directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Segment numbers currently loaded.
    pub fn segments(&self) -> Vec<u64> {
        self.summaries.keys().copied().collect()
    }

    /// The summary for one segment.
    pub fn summary(&self, segment: u64) -> Option<&SegmentSummary> {
        self.summaries.get(&segment)
    }

    /// All loaded summaries.
    pub fn summaries(&self) -> impl Iterator<Item = &SegmentSummary> {
        self.summaries.values()
    }

    /// Records that `rel`/`block` was touched at `lsn`.
    pub fn observe_block(&mut self, lsn: Lsn, rel: u32, block: u32) {
        let segment = self.naming.segment_number(lsn);
        let summary = self
            .summaries
            .entry(segment)
            .or_insert_with(|| SegmentSummary::new(segment, lsn));
        summary.observe_lsn(lsn);
        summary.add_block(rel, block);
    }

    /// Records block references from a heap or FPI record.
    ///
    /// FPI records carry only a block number, so they are attributed to
    /// relation `0`.  Returns `false` for record types the summarizer does not
    /// understand.
    pub fn observe_record(&mut self, record: &WalRecord) -> Result<bool, WalError> {
        match record.rmid {
            HEAP_RMID => {
                let heap = HeapRecord::from_record(record)?;
                self.observe_block(record.lsn, heap.rel, heap.block);
                Ok(true)
            }
            FPI_RMID if record.info == FPI_IMAGE => {
                let image = FullPageImage::decode(&record.payload)?;
                self.observe_block(record.lsn, 0, image.block());
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Merged block ranges for every relation touched in `[start, end)`.
    pub fn merged_for_range(&self, start: Lsn, end: Lsn) -> BTreeMap<u32, Vec<BlockRange>> {
        let mut merged: BTreeMap<u32, Vec<BlockRange>> = BTreeMap::new();
        if end <= start {
            return merged;
        }
        for summary in self
            .summaries
            .values()
            .filter(|summary| summary.end_lsn >= start && summary.start_lsn < end)
        {
            for (rel, ranges) in &summary.relations {
                let target = merged.entry(*rel).or_default();
                for range in ranges {
                    merge_range(target, *range);
                }
            }
        }
        merged
    }

    /// Relations and block ranges changed in `[prev_lsn, target_lsn)`, ready
    /// for an incremental base backup.
    pub fn incremental_backup_range(
        &self,
        prev_lsn: Lsn,
        target_lsn: Lsn,
    ) -> Vec<(u32, Vec<BlockRange>)> {
        self.merged_for_range(prev_lsn, target_lsn)
            .into_iter()
            .collect()
    }

    /// File path for one segment summary.
    pub fn summary_path(&self, segment: u64) -> PathBuf {
        self.dir.join(format!("{segment:08X}.summary"))
    }

    /// Persists one loaded summary atomically.
    pub fn persist_segment(&self, segment: u64) -> Result<bool, WalError> {
        let Some(summary) = self.summaries.get(&segment) else {
            return Ok(false);
        };
        fs::create_dir_all(&self.dir)?;
        write_atomic(&self.summary_path(segment), &summary.encode())?;
        Ok(true)
    }

    /// Persists every loaded summary.
    pub fn persist(&self) -> Result<usize, WalError> {
        let mut written = 0;
        for segment in self.summaries.keys().copied().collect::<Vec<_>>() {
            if self.persist_segment(segment)? {
                written += 1;
            }
        }
        Ok(written)
    }

    /// Loads every `*.summary` file in the directory.
    pub fn load_all(&mut self) -> Result<usize, WalError> {
        let read_dir = match fs::read_dir(&self.dir) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(WalError::Io(err)),
        };
        let mut loaded = 0;
        for entry in read_dir {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(base) = name.strip_suffix(".summary") else {
                continue;
            };
            if base.len() != 8 || !base.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            let bytes = fs::read(entry.path())?;
            let summary = SegmentSummary::decode(&bytes)?;
            let expected = u64::from_str_radix(base, 16)
                .map_err(|_| WalError::corrupt("invalid WAL summary file name"))?;
            if summary.segment != expected {
                return Err(WalError::corrupt(format!(
                    "WAL summary file {name} contains segment {}",
                    summary.segment
                )));
            }
            self.summaries.insert(summary.segment, summary);
            loaded += 1;
        }
        Ok(loaded)
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn is_empty(&self) -> bool {
        self.position == self.bytes.len()
    }

    fn bytes(&mut self, len: usize) -> Result<&'a [u8], WalError> {
        if self.bytes.len() - self.position < len {
            return Err(WalError::corrupt("truncated WAL summary"));
        }
        let start = self.position;
        self.position += len;
        Ok(&self.bytes[start..self.position])
    }

    fn u16(&mut self) -> Result<u16, WalError> {
        let bytes = self.bytes(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, WalError> {
        let bytes = self.bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, WalError> {
        let bytes = self.bytes(8)?;
        Ok(u64::from_le_bytes(
            bytes.try_into().expect("eight-byte slice"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockRange, SegmentSummary, WalSummarizer};
    use crate::lsn::Lsn;
    use crate::segment::SegmentNaming;
    use crate::test_support::TempDir;
    use crate::timeline::TimelineId;
    use crate::wal_records::{HEAP_INSERT, HeapRecord};

    fn naming() -> SegmentNaming {
        SegmentNaming::new(TimelineId::FIRST, 64).unwrap()
    }

    #[test]
    fn block_ranges_merge_adjacent_and_overlapping() {
        let mut ranges = Vec::new();
        super::merge_range(&mut ranges, BlockRange::single(5));
        super::merge_range(&mut ranges, BlockRange::single(6));
        super::merge_range(&mut ranges, BlockRange::single(7));
        super::merge_range(&mut ranges, BlockRange::single(10));
        super::merge_range(&mut ranges, BlockRange::new(8, 12).unwrap());
        assert_eq!(ranges, [BlockRange { start: 5, end: 12 }]);
        assert!(BlockRange::new(4, 3).is_err());
        assert_eq!(BlockRange::single(3).len(), 1);
        assert!(BlockRange::single(3).contains(3));
        assert!(!BlockRange::single(3).contains(4));
    }

    #[test]
    fn summarizer_tracks_per_segment_ranges() {
        let dir = TempDir::new("summary_ranges");
        let mut summarizer = WalSummarizer::new(dir.path(), naming());
        summarizer.observe_block(Lsn::new(0), 7, 5);
        summarizer.observe_block(Lsn::new(10), 7, 6);
        summarizer.observe_block(Lsn::new(20), 7, 9);
        summarizer.observe_block(Lsn::new(30), 8, 1);
        let summary = summarizer.summary(0).unwrap();
        assert_eq!(summary.segment(), 0);
        assert_eq!(summary.start_lsn(), Lsn::new(0));
        assert_eq!(summary.end_lsn(), Lsn::new(30));
        assert_eq!(
            summary.blocks(7),
            [
                BlockRange { start: 5, end: 7 },
                BlockRange { start: 9, end: 10 }
            ]
        );
        assert_eq!(summary.blocks(8), [BlockRange::single(1)]);
        let merged = summarizer.merged_for_range(Lsn::new(0), Lsn::new(31));
        assert_eq!(merged[&7].len(), 2);
        assert!(
            summarizer
                .merged_for_range(Lsn::new(100), Lsn::new(200))
                .is_empty()
        );
    }

    #[test]
    fn summaries_persist_and_load() {
        let dir = TempDir::new("summary_persist");
        let mut summarizer = WalSummarizer::new(dir.path(), naming());
        summarizer.observe_block(Lsn::new(0), 1, 2);
        summarizer.observe_block(Lsn::new(64), 1, 3);
        assert_eq!(summarizer.persist().unwrap(), 2);
        let mut loaded = WalSummarizer::new(dir.path(), naming());
        assert_eq!(loaded.load_all().unwrap(), 2);
        assert_eq!(loaded.segments(), vec![0, 1]);
        assert_eq!(
            loaded.summary(1).unwrap().blocks(1),
            [BlockRange::single(3)]
        );
    }

    #[test]
    fn summary_corruption_is_detected() {
        let dir = TempDir::new("summary_corrupt");
        let mut summarizer = WalSummarizer::new(dir.path(), naming());
        summarizer.observe_block(Lsn::new(0), 1, 2);
        summarizer.persist().unwrap();
        let path = summarizer.summary_path(0);
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        let mut loaded = WalSummarizer::new(dir.path(), naming());
        assert!(loaded.load_all().unwrap_err().is_corrupt());
    }

    #[test]
    fn incremental_backup_range_filters_by_lsn_window() {
        let dir = TempDir::new("summary_incremental");
        let mut summarizer = WalSummarizer::new(dir.path(), naming());
        summarizer.observe_block(Lsn::new(0), 1, 5);
        summarizer.observe_block(Lsn::new(10), 1, 6);
        summarizer.observe_block(Lsn::new(70), 2, 9);
        summarizer.persist().unwrap();

        let mut loaded = WalSummarizer::new(dir.path(), naming());
        loaded.load_all().unwrap();
        assert_eq!(
            loaded.incremental_backup_range(Lsn::ZERO, Lsn::new(64)),
            vec![(1, vec![BlockRange { start: 5, end: 7 }])]
        );
        let all = loaded.incremental_backup_range(Lsn::ZERO, Lsn::new(200));
        assert_eq!(all.len(), 2);
        assert_eq!(all[0], (1, vec![BlockRange { start: 5, end: 7 }]));
        assert_eq!(all[1], (2, vec![BlockRange::single(9)]));
        assert!(
            loaded
                .incremental_backup_range(Lsn::new(100), Lsn::new(200))
                .is_empty()
        );
    }

    #[test]
    fn incremental_range_merges_ranges_across_segments() {
        let dir = TempDir::new("summary_merge_segments");
        let mut summarizer = WalSummarizer::new(dir.path(), naming());
        summarizer.observe_block(Lsn::new(0), 3, 1);
        summarizer.observe_block(Lsn::new(64), 3, 2);
        summarizer.observe_block(Lsn::new(70), 3, 5);
        let all = summarizer.incremental_backup_range(Lsn::ZERO, Lsn::new(200));
        assert_eq!(
            all,
            vec![(
                3,
                vec![BlockRange { start: 1, end: 3 }, BlockRange::single(5)]
            )]
        );
    }

    #[test]
    fn heap_records_feed_the_summarizer() {
        let dir = TempDir::new("summary_heap");
        let mut summarizer = WalSummarizer::new(dir.path(), naming());
        let heap = HeapRecord {
            rel: 9,
            block: 4,
            tuple: b"x".to_vec(),
        };
        let record = heap.to_record(Lsn::new(5), 1, HEAP_INSERT);
        assert!(summarizer.observe_record(&record).unwrap());
        assert_eq!(
            summarizer.summary(0).unwrap().blocks(9),
            [BlockRange::single(4)]
        );
        let other = crate::record::WalRecord::new(Lsn::new(6), 1, 99, 0, Vec::new());
        assert!(!summarizer.observe_record(&other).unwrap());
        let encoded = SegmentSummary::new(3, Lsn::new(7));
        assert_eq!(SegmentSummary::decode(&encoded.encode()).unwrap(), encoded);
    }
}
