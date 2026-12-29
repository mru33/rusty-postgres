//! The BRIN (block range index) access method.
//!
//! [`BrinIndex`] summarises ranges of heap blocks. For every range (128 heap
//! blocks by default) it keeps the smallest and largest key seen, the number of
//! null values and the number of non-null values. A range scan first looks at
//! those summaries, returns the ranges that may contain the searched value and
//! hands back a recheck predicate, because a summary is deliberately lossy: a
//! range can match even when no individual row does.
//!
//! # Page format
//!
//! * **Block 0** is the metapage: magic, version, flags, pages per range,
//!   number of ranges, number of indexed values and the revmap head.
//! * **Revmap pages** hold a packed array of `u32` entries. Entry `r` is the
//!   summary block for range `r`, or [`INVALID`](crate::layout::INVALID_BLOCK)
//!   when the range has no summary yet. The revmap is dense in range numbers.
//! * **Summary pages** each hold one encoded range summary.
//!
//! Every page except the metapage has a 24-byte header in its special area
//! with a magic number, a kind, a range or base number, a chain link and an
//! item count. [`rusty_storage`] checksums every page on write and verifies it
//! on read.

use std::collections::BTreeSet;
use std::path::Path;

use rusty_storage::page::{ITEM_ID_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE, Page};

use crate::am::{IndexAm, IndexKind};
use crate::amcheck::CheckReport;
use crate::error::IndexError;
use crate::index::MAX_KEY_SIZE;
use crate::layout::{INVALID_BLOCK, item_cost};
use crate::pageinspect::{
    FLAG_DIRECTORY, FLAG_SUMMARY, IndexItem, IndexStat, PageClass, PageHeaderInfo, PageInspect,
    scan_stat,
};
use crate::stats::BrinStats;
use crate::store::Store;
use crate::tid::Tid;

const META_BLOCK: u32 = 0;
const META_MAGIC: u32 = 0x5258_4252;
const FORMAT_VERSION: u32 = 1;
const META_LEN: usize = 32;

const PAGE_MAGIC: u32 = 0x5258_4252;
const HEADER_SIZE: usize = 24;

/// The default number of heap blocks covered by one BRIN range.
pub const DEFAULT_PAGES_PER_RANGE: u32 = 128;

fn capacity() -> usize {
    PAGE_SIZE - PAGE_HEADER_SIZE - HEADER_SIZE
}

/// The number of `u32` revmap entries a page can hold.
fn revmap_capacity() -> usize {
    let mut entries = (capacity() - ITEM_ID_SIZE) / 4;
    while item_cost(entries * 4) > capacity() {
        entries -= 1;
    }
    entries
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BrinPageKind {
    Summary,
    Revmap,
    Free,
}

impl BrinPageKind {
    const fn as_u8(self) -> u8 {
        match self {
            Self::Summary => 1,
            Self::Revmap => 2,
            Self::Free => 3,
        }
    }

    fn from_u8(value: u8) -> Result<Self, IndexError> {
        match value {
            1 => Ok(Self::Summary),
            2 => Ok(Self::Revmap),
            3 => Ok(Self::Free),
            other => Err(IndexError::Corrupt(format!(
                "unknown BRIN page kind {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BrinPageHeader {
    kind: BrinPageKind,
    index: u32,
    next: u32,
    count: u32,
}

impl BrinPageHeader {
    const fn new(kind: BrinPageKind) -> Self {
        Self {
            kind,
            index: 0,
            next: INVALID_BLOCK,
            count: 0,
        }
    }
}

fn write_header(page: &mut Page, header: &BrinPageHeader) -> Result<(), IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the BRIN header size"
        )));
    }
    let area = &mut page.as_bytes_mut()[special..];
    area[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
    area[4] = header.kind.as_u8();
    area[5] = 0;
    area[6..8].copy_from_slice(&0u16.to_le_bytes());
    area[8..12].copy_from_slice(&header.index.to_le_bytes());
    area[12..16].copy_from_slice(&header.next.to_le_bytes());
    area[16..20].copy_from_slice(&INVALID_BLOCK.to_le_bytes());
    area[20..24].copy_from_slice(&header.count.to_le_bytes());
    Ok(())
}

fn read_header(page: &Page) -> Result<BrinPageHeader, IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the BRIN header size"
        )));
    }
    let area = &page.as_bytes()[special..];
    let magic = u32::from_le_bytes([area[0], area[1], area[2], area[3]]);
    if magic != PAGE_MAGIC {
        return Err(IndexError::Corrupt(format!(
            "page header magic {magic:#010x} is not a BRIN page"
        )));
    }
    Ok(BrinPageHeader {
        kind: BrinPageKind::from_u8(area[4])?,
        index: u32::from_le_bytes([area[8], area[9], area[10], area[11]]),
        next: u32::from_le_bytes([area[12], area[13], area[14], area[15]]),
        count: u32::from_le_bytes([area[20], area[21], area[22], area[23]]),
    })
}

fn write_page(
    page: &mut Page,
    header: &BrinPageHeader,
    items: &[Vec<u8>],
) -> Result<(), IndexError> {
    let used: usize = items.iter().map(|item| item_cost(item.len())).sum();
    if used > capacity() {
        return Err(IndexError::Corrupt(
            "page overflow while rebuilding a BRIN page".into(),
        ));
    }
    page.init();
    page.set_special((PAGE_SIZE - HEADER_SIZE) as u16);
    page.set_upper((PAGE_SIZE - HEADER_SIZE) as u16);
    for item in items {
        page.insert_item(item)
            .map_err(|err| IndexError::Corrupt(format!("failed to insert BRIN item: {err}")))?;
    }
    write_header(page, header)
}

fn read_items(page: &Page) -> Result<Vec<Vec<u8>>, IndexError> {
    let mut items = Vec::with_capacity(page.item_count());
    for index in 0..page.item_count() {
        let item = page
            .get_item(index)
            .map_err(|err| IndexError::Corrupt(format!("BRIN item {index}: {err}")))?;
        items.push(item.to_vec());
    }
    Ok(items)
}

/// The summary kept for one block range.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RangeSummary {
    min: Option<Vec<u8>>,
    max: Option<Vec<u8>>,
    null_count: u64,
    value_count: u64,
}

impl RangeSummary {
    /// Returns an empty summary.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns the smallest non-null key in the range.
    #[must_use]
    pub fn min(&self) -> Option<&[u8]> {
        self.min.as_deref()
    }

    /// Returns the largest non-null key in the range.
    #[must_use]
    pub fn max(&self) -> Option<&[u8]> {
        self.max.as_deref()
    }

    /// Returns the number of null values seen in the range.
    #[must_use]
    pub fn null_count(&self) -> u64 {
        self.null_count
    }

    /// Returns the number of non-null values seen in the range.
    #[must_use]
    pub fn value_count(&self) -> u64 {
        self.value_count
    }

    /// Returns `true` when the range has no values or nulls.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.value_count == 0 && self.null_count == 0
    }

    /// Returns `true` when `key` may fall inside this range.
    #[must_use]
    pub fn may_contain(&self, key: &[u8]) -> bool {
        match (&self.min, &self.max) {
            (Some(min), Some(max)) => min.as_slice() <= key && key <= max.as_slice(),
            _ => false,
        }
    }

    fn add(&mut self, key: Option<&[u8]>) {
        match key {
            Some(key) => {
                if self.min.as_deref().is_none_or(|min| key < min) {
                    self.min = Some(key.to_vec());
                }
                if self.max.as_deref().is_none_or(|max| key > max) {
                    self.max = Some(key.to_vec());
                }
                self.value_count += 1;
            }
            None => self.null_count += 1,
        }
    }

    fn validate(&self) -> Result<(), IndexError> {
        match (self.value_count, &self.min, &self.max) {
            (0, None, None) => {}
            (0, _, _) => {
                return Err(IndexError::Corrupt(
                    "BRIN summary has bounds but no values".into(),
                ));
            }
            (_, Some(min), Some(max)) => {
                if min > max {
                    return Err(IndexError::Corrupt(
                        "BRIN summary minimum is greater than its maximum".into(),
                    ));
                }
            }
            _ => {
                return Err(IndexError::Corrupt(
                    "BRIN summary is missing a bound for its values".into(),
                ));
            }
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let min = self.min.as_deref().unwrap_or(&[]);
        let max = self.max.as_deref().unwrap_or(&[]);
        let mut payload = Vec::with_capacity(21 + min.len() + max.len());
        payload.push(u8::from(self.value_count > 0));
        payload.extend_from_slice(&(min.len() as u16).to_le_bytes());
        payload.extend_from_slice(min);
        payload.extend_from_slice(&(max.len() as u16).to_le_bytes());
        payload.extend_from_slice(max);
        payload.extend_from_slice(&self.null_count.to_le_bytes());
        payload.extend_from_slice(&self.value_count.to_le_bytes());
        payload
    }

    fn decode(payload: &[u8]) -> Result<Self, IndexError> {
        if payload.len() < 21 {
            return Err(IndexError::Corrupt(
                "BRIN summary is shorter than its header".into(),
            ));
        }
        let has_values = payload[0];
        if has_values > 1 {
            return Err(IndexError::Corrupt(
                "BRIN summary has-values flag is not a boolean".into(),
            ));
        }
        let min_len = usize::from(u16::from_le_bytes([payload[1], payload[2]]));
        let min_end = 3 + min_len;
        if min_end + 2 > payload.len() {
            return Err(IndexError::Corrupt(
                "BRIN summary minimum overruns the payload".into(),
            ));
        }
        let min = &payload[3..min_end];
        let max_len = usize::from(u16::from_le_bytes([payload[min_end], payload[min_end + 1]]));
        let max_end = min_end + 2 + max_len;
        if max_end + 16 != payload.len() {
            return Err(IndexError::Corrupt(
                "BRIN summary lengths do not match the payload".into(),
            ));
        }
        let max = &payload[min_end + 2..max_end];
        let mut null = [0u8; 8];
        null.copy_from_slice(&payload[max_end..max_end + 8]);
        let mut values = [0u8; 8];
        values.copy_from_slice(&payload[max_end + 8..max_end + 16]);
        let summary = Self {
            min: (has_values == 1).then(|| min.to_vec()),
            max: (has_values == 1).then(|| max.to_vec()),
            null_count: u64::from_le_bytes(null),
            value_count: u64::from_le_bytes(values),
        };
        if has_values == 0 && summary.value_count != 0 {
            return Err(IndexError::Corrupt(
                "BRIN summary has values but no bounds".into(),
            ));
        }
        summary.validate()?;
        Ok(summary)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BrinMeta {
    pages_per_range: u32,
    range_count: u32,
    ntuples: u64,
    revmap_head: u32,
    flags: u32,
}

impl BrinMeta {
    fn encode(&self) -> [u8; META_LEN] {
        let mut bytes = [0u8; META_LEN];
        bytes[0..4].copy_from_slice(&META_MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.flags.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.pages_per_range.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.range_count.to_le_bytes());
        bytes[20..28].copy_from_slice(&self.ntuples.to_le_bytes());
        bytes[28..32].copy_from_slice(&self.revmap_head.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != META_LEN {
            return Err(IndexError::Corrupt(format!(
                "BRIN metapage payload is {} bytes, expected {META_LEN}",
                bytes.len()
            )));
        }
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != META_MAGIC {
            return Err(IndexError::Corrupt(format!(
                "metapage magic {magic:#010x} is not a BRIN metapage"
            )));
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != FORMAT_VERSION {
            return Err(IndexError::Corrupt(format!(
                "unsupported BRIN format version {version}"
            )));
        }
        let mut ntuples = [0u8; 8];
        ntuples.copy_from_slice(&bytes[20..28]);
        Ok(Self {
            flags: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            pages_per_range: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            range_count: u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
            ntuples: u64::from_le_bytes(ntuples),
            revmap_head: u32::from_le_bytes([bytes[28], bytes[29], bytes[30], bytes[31]]),
        })
    }

    fn validate(&self, nblocks: u32) -> Result<(), IndexError> {
        if self.pages_per_range == 0 {
            return Err(IndexError::Corrupt("BRIN pages per range is zero".into()));
        }
        if self.revmap_head == INVALID_BLOCK || self.revmap_head >= nblocks {
            return Err(IndexError::Corrupt(format!(
                "BRIN revmap head {} is outside the {nblocks}-block relation",
                self.revmap_head
            )));
        }
        Ok(())
    }
}

fn read_meta(store: &mut Store) -> Result<BrinMeta, IndexError> {
    let page = store.read(META_BLOCK)?;
    if page.special() != PAGE_SIZE as u16 {
        return Err(IndexError::Corrupt(
            "BRIN metapage carries a page header".into(),
        ));
    }
    let payload = page
        .get_item(0)
        .map_err(|err| IndexError::Corrupt(format!("BRIN metapage item: {err}")))?;
    BrinMeta::decode(payload)
}

fn write_meta(store: &mut Store, meta: &BrinMeta) -> Result<(), IndexError> {
    let mut page = Page::new();
    page.init();
    page.insert_item(&meta.encode())
        .map_err(|err| IndexError::Corrupt(format!("BRIN metapage insert: {err}")))?;
    store.write(META_BLOCK, &mut page)
}

fn decode_revmap(page: &Page) -> Result<Vec<u32>, IndexError> {
    let payload = page
        .get_item(0)
        .map_err(|err| IndexError::Corrupt(format!("BRIN revmap item: {err}")))?;
    if payload.len() % 4 != 0 {
        return Err(IndexError::Corrupt(
            "BRIN revmap payload is not a multiple of four bytes".into(),
        ));
    }
    Ok(payload
        .chunks_exact(4)
        .map(|chunk| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect())
}

fn encode_revmap(entries: &[u32]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(entries.len() * 4);
    for entry in entries {
        payload.extend_from_slice(&entry.to_le_bytes());
    }
    payload
}

/// One candidate block range returned by a BRIN scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrinRange {
    /// First heap block in the range.
    pub start_block: u32,
    /// Last heap block in the range, inclusive.
    pub end_block: u32,
}

impl BrinRange {
    /// Returns the number of heap blocks in the range.
    #[must_use]
    pub fn block_count(&self) -> u64 {
        u64::from(self.end_block) - u64::from(self.start_block) + 1
    }
}

/// The exact predicate a BRIN scan must apply to every candidate key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrinRecheck {
    lower: Vec<u8>,
    upper: Vec<u8>,
}

impl BrinRecheck {
    /// Returns the inclusive lower bound.
    #[must_use]
    pub fn lower(&self) -> &[u8] {
        &self.lower
    }

    /// Returns the inclusive upper bound.
    #[must_use]
    pub fn upper(&self) -> &[u8] {
        &self.upper
    }

    /// Returns `true` when `key` is inside the scanned interval.
    #[must_use]
    pub fn matches(&self, key: &[u8]) -> bool {
        self.lower.as_slice() <= key && key <= self.upper.as_slice()
    }
}

/// The result of a BRIN range scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrinScan {
    ranges: Vec<BrinRange>,
    recheck: BrinRecheck,
}

impl BrinScan {
    /// Returns the candidate block ranges in heap order.
    #[must_use]
    pub fn ranges(&self) -> &[BrinRange] {
        &self.ranges
    }

    /// Returns the predicate to apply to every key found in the ranges.
    #[must_use]
    pub fn recheck(&self) -> &BrinRecheck {
        &self.recheck
    }

    /// Returns `true` when no range can contain the searched value.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }
}

/// A disk-backed BRIN index.
///
/// The heap block of an entry is the high 32 bits of its [`Tid`], so callers
/// should pack a block number and an offset with [`BrinIndex::make_tid`]. The
/// low 32 bits are not stored by BRIN; the index only summarises block ranges.
pub struct BrinIndex {
    pub(crate) store: Store,
    pub(crate) meta: BrinMeta,
}

impl BrinIndex {
    /// Creates a new BRIN index at `path` with the default range size.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] when the relation cannot be created.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        Self::create_with_pages_per_range(path, DEFAULT_PAGES_PER_RANGE)
    }

    /// Creates a new BRIN index whose ranges cover `pages_per_range` blocks.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when `pages_per_range` is zero and
    /// [`IndexError::Storage`] when the relation cannot be created.
    pub fn create_with_pages_per_range(
        path: impl AsRef<Path>,
        pages_per_range: u32,
    ) -> Result<Self, IndexError> {
        if pages_per_range == 0 {
            return Err(IndexError::Corrupt("BRIN pages per range is zero".into()));
        }
        let mut store = Store::create(path)?;
        if store.alloc()? != META_BLOCK {
            return Err(IndexError::Corrupt("metapage is not block 0".into()));
        }
        let revmap = store.alloc()?;
        let mut page = Page::new();
        let mut header = BrinPageHeader::new(BrinPageKind::Revmap);
        header.index = 0;
        write_page(&mut page, &header, &[encode_revmap(&[])])?;
        store.write(revmap, &mut page)?;
        let meta = BrinMeta {
            pages_per_range,
            range_count: 0,
            ntuples: 0,
            revmap_head: revmap,
            flags: 0,
        };
        write_meta(&mut store, &meta)?;
        Ok(Self { store, meta })
    }

    /// Opens an existing BRIN index at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] on I/O failure and
    /// [`IndexError::Corrupt`] when the metapage is invalid.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let mut store = Store::open(path)?;
        let meta = read_meta(&mut store)?;
        meta.validate(store.nblocks())?;
        Ok(Self { store, meta })
    }

    /// Returns the number of heap blocks covered by one range.
    #[must_use]
    pub fn pages_per_range(&self) -> u32 {
        self.meta.pages_per_range
    }

    /// Returns the number of ranges tracked by the revmap.
    #[must_use]
    pub fn range_count(&self) -> u32 {
        self.meta.range_count
    }

    /// Returns the number of indexed values (including nulls).
    #[must_use]
    pub fn len(&self) -> u64 {
        self.meta.ntuples
    }

    /// Returns `true` when nothing has been inserted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.meta.ntuples == 0
    }

    /// Returns BRIN page and range statistics.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when a page
    /// cannot be read.
    pub fn stats(&mut self) -> Result<BrinStats, IndexError> {
        let mut stats = BrinStats {
            ranges: self.meta.range_count,
            pages_per_range: self.meta.pages_per_range,
            summary_pages: 0,
            revmap_pages: 0,
            values_indexed: self.meta.ntuples,
        };
        for block in 1..self.store.nblocks() {
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            match header.kind {
                BrinPageKind::Summary => stats.summary_pages += 1,
                BrinPageKind::Revmap => stats.revmap_pages += 1,
                BrinPageKind::Free => {}
            }
        }
        Ok(stats)
    }

    /// Extracts the heap block from a tuple identifier.
    #[must_use]
    pub fn heap_block(tid: Tid) -> u32 {
        (tid.raw() >> 32) as u32
    }

    /// Packs a heap block and an offset into a tuple identifier.
    #[must_use]
    pub fn make_tid(heap_block: u32, offset: u16) -> Tid {
        Tid::new((u64::from(heap_block) << 32) | u64::from(offset))
    }

    fn check_key(key: &[u8]) -> Result<(), IndexError> {
        if key.len() > MAX_KEY_SIZE {
            return Err(IndexError::KeyTooLarge {
                len: key.len(),
                max: MAX_KEY_SIZE,
            });
        }
        Ok(())
    }

    fn revmap_get(&mut self, range: u32) -> Result<u32, IndexError> {
        let mut block = self.meta.revmap_head;
        let mut steps = 0u32;
        loop {
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != BrinPageKind::Revmap {
                return Err(IndexError::Corrupt(format!(
                    "block {block} on the BRIN revmap chain is not a revmap page"
                )));
            }
            let entries = decode_revmap(&page)?;
            if entries.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "revmap page {block} has {} entries but its header claims {}",
                    entries.len(),
                    header.count
                )));
            }
            let end = header
                .index
                .checked_add(header.count)
                .ok_or_else(|| IndexError::Corrupt("BRIN revmap range overflow".into()))?;
            if range >= header.index && range < end {
                return Ok(entries[(range - header.index) as usize]);
            }
            if range < header.index || header.next == INVALID_BLOCK {
                return Err(IndexError::Corrupt(format!(
                    "BRIN range {range} has no revmap entry"
                )));
            }
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "BRIN revmap chain contains a cycle".into(),
                ));
            }
        }
    }

    fn revmap_set(&mut self, range: u32, summary: u32) -> Result<(), IndexError> {
        let mut block = self.meta.revmap_head;
        let mut steps = 0u32;
        loop {
            let mut page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != BrinPageKind::Revmap {
                return Err(IndexError::Corrupt(format!(
                    "block {block} on the BRIN revmap chain is not a revmap page"
                )));
            }
            let mut entries = decode_revmap(&page)?;
            if entries.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "revmap page {block} has {} entries but its header claims {}",
                    entries.len(),
                    header.count
                )));
            }
            let end = header
                .index
                .checked_add(header.count)
                .ok_or_else(|| IndexError::Corrupt("BRIN revmap range overflow".into()))?;
            if range >= header.index && range < end {
                entries[(range - header.index) as usize] = summary;
                write_page(&mut page, &header, &[encode_revmap(&entries)])?;
                self.store.write(block, &mut page)?;
                return Ok(());
            }
            if range < header.index || header.next == INVALID_BLOCK {
                return Err(IndexError::Corrupt(format!(
                    "BRIN range {range} has no revmap entry"
                )));
            }
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "BRIN revmap chain contains a cycle".into(),
                ));
            }
        }
    }

    fn revmap_append(&mut self, summary: u32) -> Result<(), IndexError> {
        let mut current = self.meta.revmap_head;
        let mut steps = 0u32;
        loop {
            let mut page = self.store.read(current)?;
            let mut header = read_header(&page)?;
            if header.kind != BrinPageKind::Revmap {
                return Err(IndexError::Corrupt(format!(
                    "block {current} on the BRIN revmap chain is not a revmap page"
                )));
            }
            let mut entries = decode_revmap(&page)?;
            if entries.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "revmap page {current} has {} entries but its header claims {}",
                    entries.len(),
                    header.count
                )));
            }
            if entries.len() < revmap_capacity() {
                entries.push(summary);
                header.count = entries.len() as u32;
                write_page(&mut page, &header, &[encode_revmap(&entries)])?;
                self.store.write(current, &mut page)?;
                return Ok(());
            }
            if header.next == INVALID_BLOCK {
                let new_block = self.store.alloc()?;
                let base = header
                    .index
                    .checked_add(header.count)
                    .ok_or_else(|| IndexError::Corrupt("BRIN revmap range overflow".into()))?;
                let mut new_page = Page::new();
                let mut new_header = BrinPageHeader::new(BrinPageKind::Revmap);
                new_header.index = base;
                new_header.count = 1;
                write_page(&mut new_page, &new_header, &[encode_revmap(&[summary])])?;
                self.store.write(new_block, &mut new_page)?;
                header.next = new_block;
                write_header(&mut page, &header)?;
                self.store.write(current, &mut page)?;
                return Ok(());
            }
            current = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "BRIN revmap chain contains a cycle".into(),
                ));
            }
        }
    }

    fn ensure_range(&mut self, range: u32) -> Result<(), IndexError> {
        while self.meta.range_count <= range {
            self.revmap_append(INVALID_BLOCK)?;
            self.meta.range_count = self
                .meta
                .range_count
                .checked_add(1)
                .ok_or_else(|| IndexError::Corrupt("BRIN range count overflow".into()))?;
        }
        Ok(())
    }

    fn ensure_summary(&mut self, range: u32) -> Result<u32, IndexError> {
        let block = self.revmap_get(range)?;
        if block != INVALID_BLOCK {
            return Ok(block);
        }
        let block = self.store.alloc()?;
        let mut page = Page::new();
        let mut header = BrinPageHeader::new(BrinPageKind::Summary);
        header.index = range;
        header.count = 1;
        write_page(&mut page, &header, &[RangeSummary::empty().encode()])?;
        self.store.write(block, &mut page)?;
        self.revmap_set(range, block)?;
        Ok(block)
    }

    fn update_summary(
        &mut self,
        range: u32,
        update: impl FnOnce(&mut RangeSummary),
    ) -> Result<(), IndexError> {
        self.ensure_range(range)?;
        let block = self.ensure_summary(range)?;
        let mut page = self.store.read(block)?;
        let header = read_header(&page)?;
        if header.kind != BrinPageKind::Summary || header.index != range || header.count != 1 {
            return Err(IndexError::Corrupt(format!(
                "block {block} is not the summary for BRIN range {range}"
            )));
        }
        let items = read_items(&page)?;
        if items.len() != 1 {
            return Err(IndexError::Corrupt(format!(
                "BRIN summary page {block} has {} items",
                items.len()
            )));
        }
        let mut summary = RangeSummary::decode(&items[0])?;
        update(&mut summary);
        summary.validate()?;
        write_page(&mut page, &header, &[summary.encode()])?;
        self.store.write(block, &mut page)
    }

    /// Inserts a key at `heap_block` and updates that range's summary.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn insert_value(&mut self, heap_block: u32, key: &[u8]) -> Result<bool, IndexError> {
        Self::check_key(key)?;
        let range = heap_block / self.meta.pages_per_range;
        self.update_summary(range, |summary| summary.add(Some(key)))?;
        self.meta.ntuples += 1;
        write_meta(&mut self.store, &self.meta)?;
        Ok(true)
    }

    /// Records a null value at `heap_block` and updates that range's summary.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or
    /// I/O errors.
    pub fn insert_null(&mut self, heap_block: u32) -> Result<bool, IndexError> {
        let range = heap_block / self.meta.pages_per_range;
        self.update_summary(range, |summary| summary.add(None))?;
        self.meta.ntuples += 1;
        write_meta(&mut self.store, &self.meta)?;
        Ok(true)
    }

    /// Returns the summary for `range`, or an empty summary when it has none.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when the
    /// revmap or summary page cannot be read.
    pub fn summary(&mut self, range: u32) -> Result<RangeSummary, IndexError> {
        if range >= self.meta.range_count {
            return Ok(RangeSummary::empty());
        }
        let block = self.revmap_get(range)?;
        if block == INVALID_BLOCK {
            return Ok(RangeSummary::empty());
        }
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        if header.kind != BrinPageKind::Summary || header.index != range || header.count != 1 {
            return Err(IndexError::Corrupt(format!(
                "block {block} is not the summary for BRIN range {range}"
            )));
        }
        let items = read_items(&page)?;
        if items.len() != 1 {
            return Err(IndexError::Corrupt(format!(
                "BRIN summary page {block} has {} items",
                items.len()
            )));
        }
        RangeSummary::decode(&items[0])
    }

    /// Scans for keys in `start..=end` and returns candidate block ranges.
    ///
    /// Every returned range may contain a matching key; the caller must apply
    /// [`BrinScan::recheck`] to each key it finds there.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for oversized bounds and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn range_scan(&mut self, start: &[u8], end: &[u8]) -> Result<BrinScan, IndexError> {
        Self::check_key(start)?;
        Self::check_key(end)?;
        let recheck = BrinRecheck {
            lower: start.to_vec(),
            upper: end.to_vec(),
        };
        if start > end {
            return Ok(BrinScan {
                ranges: Vec::new(),
                recheck,
            });
        }
        let mut ranges = Vec::new();
        for range in 0..self.meta.range_count {
            let block = self.revmap_get(range)?;
            if block == INVALID_BLOCK {
                continue;
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != BrinPageKind::Summary || header.index != range || header.count != 1 {
                return Err(IndexError::Corrupt(format!(
                    "block {block} is not the summary for BRIN range {range}"
                )));
            }
            let items = read_items(&page)?;
            if items.len() != 1 {
                return Err(IndexError::Corrupt(format!(
                    "BRIN summary page {block} has {} items",
                    items.len()
                )));
            }
            let summary = RangeSummary::decode(&items[0])?;
            let (Some(min), Some(max)) = (&summary.min, &summary.max) else {
                continue;
            };
            if max.as_slice() < start || min.as_slice() > end {
                continue;
            }
            let start_block = range
                .checked_mul(self.meta.pages_per_range)
                .ok_or_else(|| IndexError::Corrupt("BRIN block range overflow".into()))?;
            let end_block = start_block
                .saturating_add(self.meta.pages_per_range)
                .saturating_sub(1);
            ranges.push(BrinRange {
                start_block,
                end_block,
            });
        }
        Ok(BrinScan { ranges, recheck })
    }

    /// Rebuilds the index from input sorted by heap block.
    ///
    /// Each entry pairs a heap block with an optional key; `None` records a
    /// null. Input must be non-decreasing by heap block. The relation is
    /// truncated after the metapage and rebuilt from scratch.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when the input is unsorted or a key is
    /// oversized, and [`IndexError::Storage`] on I/O failure.
    pub fn summarize(&mut self, sorted: &[(u32, Option<Vec<u8>>)]) -> Result<(), IndexError> {
        for pair in sorted.windows(2) {
            if pair[0].0 > pair[1].0 {
                return Err(IndexError::Corrupt(
                    "BRIN summarize input is not sorted by heap block".into(),
                ));
            }
        }
        for (_, key) in sorted {
            if let Some(key) = key {
                Self::check_key(key)?;
            }
        }

        self.store.truncate(1)?;
        self.meta.range_count = 0;
        self.meta.ntuples = 0;
        let revmap = self.store.alloc()?;
        self.meta.revmap_head = revmap;
        let mut page = Page::new();
        let mut header = BrinPageHeader::new(BrinPageKind::Revmap);
        header.index = 0;
        write_page(&mut page, &header, &[encode_revmap(&[])])?;
        self.store.write(revmap, &mut page)?;

        let mut position = 0usize;
        while position < sorted.len() {
            let range = sorted[position].0 / self.meta.pages_per_range;
            self.ensure_range(range)?;
            let block = self.ensure_summary(range)?;
            let mut summary = RangeSummary::empty();
            while position < sorted.len() && sorted[position].0 / self.meta.pages_per_range == range
            {
                summary.add(sorted[position].1.as_deref());
                position += 1;
            }
            let mut page = Page::new();
            let mut header = BrinPageHeader::new(BrinPageKind::Summary);
            header.index = range;
            header.count = 1;
            write_page(&mut page, &header, &[summary.encode()])?;
            self.store.write(block, &mut page)?;
        }
        self.meta.ntuples = sorted.len() as u64;
        write_meta(&mut self.store, &self.meta)
    }

    /// Adds entries to the existing summaries instead of rebuilding them.
    ///
    /// `sorted` must be non-decreasing by heap block. Each entry updates its
    /// range's minimum, maximum and null count in place.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when the input is unsorted or a key is
    /// oversized and [`IndexError::Storage`] on I/O failure.
    pub fn summarize_incremental(
        &mut self,
        sorted: &[(u32, Option<Vec<u8>>)],
    ) -> Result<(), IndexError> {
        for pair in sorted.windows(2) {
            if pair[0].0 > pair[1].0 {
                return Err(IndexError::Corrupt(
                    "BRIN summarize input is not sorted by heap block".into(),
                ));
            }
        }
        for (block, value) in sorted {
            if let Some(value) = value {
                Self::check_key(value)?;
            }
            let range = *block / self.meta.pages_per_range;
            self.update_summary(range, |summary| summary.add(value.as_deref()))?;
            self.meta.ntuples += 1;
        }
        write_meta(&mut self.store, &self.meta)
    }

    /// Validates every structural invariant of the BRIN index.
    ///
    /// Checks the metapage, the revmap chain (dense, cycle-free, one entry per
    /// range), every summary (range number, bounds, counters), that summaries
    /// are reachable exactly once, that the counters add up, and that every
    /// other block is marked free.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] describing the first violated
    /// invariant, or [`IndexError::Storage`] on I/O failure.
    pub fn check(&mut self) -> Result<(), IndexError> {
        let on_disk = read_meta(&mut self.store)?;
        if on_disk != self.meta {
            return Err(IndexError::Corrupt(
                "BRIN metapage differs from in-memory metadata".into(),
            ));
        }
        self.meta.validate(self.store.nblocks())?;

        let mut visited = BTreeSet::new();
        let mut revmap = Vec::new();
        let mut block = self.meta.revmap_head;
        let mut expected_base = 0u32;
        let mut steps = 0u32;
        while block != INVALID_BLOCK {
            if !visited.insert(block) {
                return Err(IndexError::Corrupt(format!(
                    "BRIN revmap block {block} is reachable more than once"
                )));
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != BrinPageKind::Revmap {
                return Err(IndexError::Corrupt(format!(
                    "block {block} on the BRIN revmap chain is not a revmap page"
                )));
            }
            if header.index != expected_base {
                return Err(IndexError::Corrupt(format!(
                    "BRIN revmap page {block} starts at range {} but {expected_base} was expected",
                    header.index
                )));
            }
            let entries = decode_revmap(&page)?;
            if entries.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "revmap page {block} has {} entries but its header claims {}",
                    entries.len(),
                    header.count
                )));
            }
            if entries.is_empty() && (header.next != INVALID_BLOCK || steps > 0) {
                return Err(IndexError::Corrupt(format!(
                    "BRIN revmap page {block} is empty but not the only page"
                )));
            }
            expected_base = expected_base
                .checked_add(header.count)
                .ok_or_else(|| IndexError::Corrupt("BRIN revmap range overflow".into()))?;
            revmap.extend(entries);
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "BRIN revmap chain contains a cycle".into(),
                ));
            }
        }
        if revmap.len() as u32 != self.meta.range_count {
            return Err(IndexError::Corrupt(format!(
                "BRIN revmap has {} entries but the metapage claims {} ranges",
                revmap.len(),
                self.meta.range_count
            )));
        }

        let mut total = 0u64;
        for (range, summary_block) in revmap.iter().enumerate() {
            if *summary_block == INVALID_BLOCK {
                continue;
            }
            if !visited.insert(*summary_block) {
                return Err(IndexError::Corrupt(format!(
                    "BRIN summary block {summary_block} is reachable more than once"
                )));
            }
            let page = self.store.read(*summary_block)?;
            let header = read_header(&page)?;
            if header.kind != BrinPageKind::Summary {
                return Err(IndexError::Corrupt(format!(
                    "BRIN revmap entry {range} points at a non-summary block {summary_block}"
                )));
            }
            if header.index != range as u32 {
                return Err(IndexError::Corrupt(format!(
                    "BRIN summary block {summary_block} is labelled range {} but is range {range}",
                    header.index
                )));
            }
            if header.count != 1 {
                return Err(IndexError::Corrupt(format!(
                    "BRIN summary block {summary_block} has {} items",
                    header.count
                )));
            }
            let items = read_items(&page)?;
            if items.len() != 1 {
                return Err(IndexError::Corrupt(format!(
                    "BRIN summary block {summary_block} holds {} items",
                    items.len()
                )));
            }
            let summary = RangeSummary::decode(&items[0])?;
            summary.validate()?;
            let count = summary
                .value_count
                .checked_add(summary.null_count)
                .ok_or_else(|| IndexError::Corrupt("BRIN summary count overflow".into()))?;
            total = total
                .checked_add(count)
                .ok_or_else(|| IndexError::Corrupt("BRIN total count overflow".into()))?;
        }
        if total != self.meta.ntuples {
            return Err(IndexError::Corrupt(format!(
                "BRIN summaries cover {total} values but the metapage claims {}",
                self.meta.ntuples
            )));
        }

        for block in 1..self.store.nblocks() {
            if visited.contains(&block) {
                continue;
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != BrinPageKind::Free {
                return Err(IndexError::Corrupt(format!(
                    "BRIN block {block} is not reachable from the revmap"
                )));
            }
        }
        Ok(())
    }
}

impl BrinIndex {
    /// Returns whether `range` currently has a summary.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on I/O or corruption.
    pub fn is_range_summarized(&mut self, range: u32) -> Result<bool, IndexError> {
        if range >= self.meta.range_count {
            return Ok(false);
        }
        Ok(self.revmap_get(range)? != INVALID_BLOCK)
    }

    /// Summarizes a single heap block range from the provided values.
    ///
    /// Each entry is `(heap_block, optional_key)` and must belong to `range`.
    /// Returns `Ok(true)` when a summary was created, or `Ok(false)` when the
    /// range was already summarized.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on I/O, corruption, or invalid input.
    pub fn summarize_range(
        &mut self,
        range: u32,
        values: &[(u32, Option<Vec<u8>>)],
    ) -> Result<bool, IndexError> {
        for (block, key) in values {
            if *block / self.meta.pages_per_range != range {
                return Err(IndexError::Corrupt(format!(
                    "heap block {block} does not belong to BRIN range {range}"
                )));
            }
            if let Some(key) = key {
                Self::check_key(key)?;
            }
        }
        self.ensure_range(range)?;
        let existing = self.revmap_get(range)?;
        if existing != INVALID_BLOCK {
            return Ok(false);
        }
        let block = self.ensure_summary(range)?;
        let mut summary = RangeSummary::empty();
        for (_, key) in values {
            summary.add(key.as_deref());
        }
        let mut page = Page::new();
        let mut header = BrinPageHeader::new(BrinPageKind::Summary);
        header.index = range;
        header.count = 1;
        write_page(&mut page, &header, &[summary.encode()])?;
        self.store.write(block, &mut page)?;
        self.meta.ntuples = self
            .meta
            .ntuples
            .checked_add(values.len() as u64)
            .ok_or_else(|| IndexError::Corrupt("BRIN total count overflow".into()))?;
        write_meta(&mut self.store, &self.meta)?;
        Ok(true)
    }

    /// Removes the summary for `range`.
    ///
    /// Returns `Ok(true)` when a summary existed and was removed.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on I/O or corruption.
    pub fn desummarize_range(&mut self, range: u32) -> Result<bool, IndexError> {
        if range >= self.meta.range_count {
            return Ok(false);
        }
        let block = self.revmap_get(range)?;
        if block == INVALID_BLOCK {
            return Ok(false);
        }
        // Read summary count so we can adjust ntuples.
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        if header.kind != BrinPageKind::Summary || header.index != range || header.count != 1 {
            return Err(IndexError::Corrupt(format!(
                "block {block} is not the summary for BRIN range {range}"
            )));
        }
        let items = read_items(&page)?;
        if items.len() != 1 {
            return Err(IndexError::Corrupt(format!(
                "BRIN summary page {block} has {} items",
                items.len()
            )));
        }
        let summary = RangeSummary::decode(&items[0])?;
        let count = summary
            .value_count
            .checked_add(summary.null_count)
            .ok_or_else(|| IndexError::Corrupt("BRIN summary count overflow".into()))?;
        self.meta.ntuples = self.meta.ntuples.saturating_sub(count);
        self.revmap_set(range, INVALID_BLOCK)?;
        // Mark the old summary page as free.
        let mut free = Page::new();
        let header = BrinPageHeader::new(BrinPageKind::Free);
        write_page(&mut free, &header, &[])?;
        self.store.write(block, &mut free)?;
        write_meta(&mut self.store, &self.meta)?;
        Ok(true)
    }

    /// Runs the BRIN verification and returns a structured report.
    #[must_use]
    pub fn brin_check(&mut self) -> CheckReport {
        let pages = u64::from(self.store.nblocks());
        let entries = self.meta.ntuples;
        let mut report = CheckReport::new(pages, entries);
        crate::amcheck::scan_page_errors(&mut self.store, &mut report);
        if let Err(error) = self.check() {
            report.push_error(error);
        }
        report
    }
}

impl PageInspect for BrinIndex {
    fn page_header(&mut self, block: u32) -> Result<PageHeaderInfo, IndexError> {
        let page = self.store.read(block)?;
        if block == 0 {
            return Ok(PageHeaderInfo::new(
                block,
                "meta",
                page.item_count() as u32,
                &page,
            ));
        }
        let header = read_header(&page)?;
        let kind = match header.kind {
            BrinPageKind::Summary => "summary",
            BrinPageKind::Revmap => "revmap",
            BrinPageKind::Free => "free",
        };
        let mut info = PageHeaderInfo::new(block, kind, page.item_count() as u32, &page);
        info.next = Some(header.next);
        Ok(info)
    }

    fn index_items(&mut self, block: u32) -> Result<Vec<IndexItem>, IndexError> {
        let page = self.store.read(block)?;
        if block == 0 {
            let payload = page
                .get_item(0)
                .map_err(|err| IndexError::Corrupt(format!("BRIN metapage item: {err}")))?;
            return Ok(vec![(0, payload.to_vec(), None, FLAG_DIRECTORY)]);
        }
        let header = read_header(&page)?;
        let mut items = Vec::new();
        match header.kind {
            BrinPageKind::Summary => {
                let payload = page
                    .get_item(0)
                    .map_err(|err| IndexError::Corrupt(format!("BRIN summary item: {err}")))?;
                let summary = RangeSummary::decode(payload)?;
                items.push((0, summary.min().unwrap_or(&[]).to_vec(), None, FLAG_SUMMARY));
            }
            BrinPageKind::Revmap => {
                for (item, entry) in decode_revmap(&page)?.into_iter().enumerate() {
                    items.push((
                        item as u32,
                        (header.index + item as u32).to_le_bytes().to_vec(),
                        Some(Tid::new(u64::from(entry))),
                        FLAG_DIRECTORY,
                    ));
                }
            }
            BrinPageKind::Free => {}
        }
        Ok(items)
    }

    fn stat(&mut self) -> Result<IndexStat, IndexError> {
        let root = self.meta.revmap_head;
        scan_stat(&mut self.store, IndexKind::Brin, root, 0, |page| {
            let header = read_header(page)?;
            Ok(match header.kind {
                BrinPageKind::Summary => PageClass::Leaf,
                BrinPageKind::Revmap => PageClass::Internal,
                BrinPageKind::Free => PageClass::Free,
            })
        })
    }
}

#[cfg(test)]
impl BrinIndex {
    /// Returns the summary block of `range` for tests.
    pub(crate) fn summary_block(&mut self, range: u32) -> Result<u32, IndexError> {
        self.revmap_get(range)
    }
}

impl IndexAm for BrinIndex {
    fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        BrinIndex::insert_value(self, Self::heap_block(tid), key)
    }

    fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        let scan = BrinIndex::range_scan(self, key, key)?;
        Ok(scan
            .ranges()
            .iter()
            .map(|range| Tid::new(u64::from(range.start_block)))
            .collect())
    }

    fn delete(&mut self, _key: &[u8], _tid: Tid) -> Result<bool, IndexError> {
        Err(IndexError::Unsupported(
            "BRIN summaries cannot be updated by delete".into(),
        ))
    }

    fn check(&mut self) -> Result<(), IndexError> {
        BrinIndex::check(self)
    }

    fn kind(&self) -> IndexKind {
        IndexKind::Brin
    }
}
