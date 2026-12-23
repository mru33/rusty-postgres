//! The Bloom access method.
//!
//! [`BloomIndex`] is a signature index for equality queries over a fixed set of
//! columns. Each entry is a bit signature: for every non-null key, two bits in
//! that column's segment are set. A search builds the same signature from the
//! supplied query keys and returns every tuple whose stored signature contains
//! all required bits. Bloom filters can return false positives but never false
//! negatives.
//!
//! # Hashing and bit allocation
//!
//! Keys are hashed with 64-bit FNV-1a, mixed with the column number so equal
//! bytes in different columns do not correlate. For a column with `bits` bits,
//! the two positions are `(hash as u32) % bits` and `((hash >> 32) as u32) %
//! bits`. The signature length is divided as evenly as possible over the
//! columns; a zero-bit column imposes no constraint and therefore matches
//! everything.
//!
//! # Null semantics
//!
//! A null query key matches everything for that column: no bits are tested. A
//! stored null key sets no bits, so it can only produce false positives for an
//! equality query on that column.
//!
//! # Page format
//!
//! * **Block 0** is the metapage: magic, version, signature length, column
//!   count, per-column bit counts, data-chain head and entry count.
//! * **Data pages** hold `signature | tid:u64` items and are chained with
//!   `next` links.
//! * Every page except the metapage has a 24-byte special-area header.

use std::collections::BTreeSet;
use std::path::Path;

use rusty_storage::page::{PAGE_HEADER_SIZE, PAGE_SIZE, Page};

use crate::am::{IndexAm, IndexKind};
use crate::amcheck::CheckReport;
use crate::error::IndexError;
use crate::layout::INVALID_BLOCK;
use crate::pageinspect::{
    FLAG_DIRECTORY, FLAG_LEAF, IndexItem, IndexStat, PageClass, PageHeaderInfo, PageInspect,
    scan_stat,
};
use crate::stats::BloomStats;
use crate::store::Store;
use crate::tid::Tid;

const META_BLOCK: u32 = 0;
const META_MAGIC: u32 = 0x5258_424D;
const FORMAT_VERSION: u32 = 1;
const META_FIXED: usize = 32;

const PAGE_MAGIC: u32 = 0x5258_424C;
const HEADER_SIZE: usize = 24;

/// Default signature length in bits.
pub const DEFAULT_SIGNATURE_BITS: u32 = 256;
/// Default number of indexed columns.
pub const DEFAULT_BLOOM_COLUMNS: u32 = 1;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn capacity() -> usize {
    PAGE_SIZE - PAGE_HEADER_SIZE - HEADER_SIZE
}

fn hash_key(key: &[u8], column: u32) -> u64 {
    let mut hash = FNV_OFFSET;
    for byte in key {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash ^ u64::from(column).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn set_bit(signature: &mut [u8], position: usize) {
    let byte = position / 8;
    let bit = position % 8;
    if let Some(slot) = signature.get_mut(byte) {
        *slot |= 1 << bit;
    }
}

fn popcount(signature: &[u8]) -> u32 {
    signature.iter().map(|byte| byte.count_ones()).sum()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BloomPageKind {
    Data,
    Free,
}

impl BloomPageKind {
    const fn as_u8(self) -> u8 {
        match self {
            Self::Data => 1,
            Self::Free => 2,
        }
    }

    fn from_u8(value: u8) -> Result<Self, IndexError> {
        match value {
            1 => Ok(Self::Data),
            2 => Ok(Self::Free),
            other => Err(IndexError::Corrupt(format!(
                "unknown Bloom page kind {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BloomPageHeader {
    kind: BloomPageKind,
    next: u32,
    count: u32,
}

impl BloomPageHeader {
    const fn new(kind: BloomPageKind) -> Self {
        Self {
            kind,
            next: INVALID_BLOCK,
            count: 0,
        }
    }
}

fn write_header(page: &mut Page, header: &BloomPageHeader) -> Result<(), IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the Bloom header size"
        )));
    }
    let area = &mut page.as_bytes_mut()[special..];
    area[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
    area[4] = header.kind.as_u8();
    area[5] = 0;
    area[6..8].copy_from_slice(&0u16.to_le_bytes());
    area[8..12].copy_from_slice(&0u32.to_le_bytes());
    area[12..16].copy_from_slice(&header.next.to_le_bytes());
    area[16..20].copy_from_slice(&INVALID_BLOCK.to_le_bytes());
    area[20..24].copy_from_slice(&header.count.to_le_bytes());
    Ok(())
}

fn read_header(page: &Page) -> Result<BloomPageHeader, IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the Bloom header size"
        )));
    }
    let area = &page.as_bytes()[special..];
    let magic = u32::from_le_bytes([area[0], area[1], area[2], area[3]]);
    if magic != PAGE_MAGIC {
        return Err(IndexError::Corrupt(format!(
            "page header magic {magic:#010x} is not a Bloom page"
        )));
    }
    Ok(BloomPageHeader {
        kind: BloomPageKind::from_u8(area[4])?,
        next: u32::from_le_bytes([area[12], area[13], area[14], area[15]]),
        count: u32::from_le_bytes([area[20], area[21], area[22], area[23]]),
    })
}

fn write_page(
    page: &mut Page,
    header: &BloomPageHeader,
    items: &[Vec<u8>],
) -> Result<(), IndexError> {
    let used: usize = items
        .iter()
        .map(|item| crate::layout::item_cost(item.len()))
        .sum();
    if used > capacity() {
        return Err(IndexError::Corrupt(
            "page overflow while rebuilding a Bloom page".into(),
        ));
    }
    page.init();
    page.set_special((PAGE_SIZE - HEADER_SIZE) as u16);
    page.set_upper((PAGE_SIZE - HEADER_SIZE) as u16);
    for item in items {
        page.insert_item(item)
            .map_err(|err| IndexError::Corrupt(format!("failed to insert Bloom item: {err}")))?;
    }
    write_header(page, header)
}

fn read_items(page: &Page) -> Result<Vec<Vec<u8>>, IndexError> {
    let mut items = Vec::with_capacity(page.item_count());
    for index in 0..page.item_count() {
        let item = page
            .get_item(index)
            .map_err(|err| IndexError::Corrupt(format!("Bloom item {index}: {err}")))?;
        items.push(item.to_vec());
    }
    Ok(items)
}

fn free_page() -> Result<Page, IndexError> {
    let mut page = Page::new();
    write_page(&mut page, &BloomPageHeader::new(BloomPageKind::Free), &[])?;
    Ok(page)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BloomMeta {
    signature_bits: u32,
    columns: u32,
    data_head: u32,
    nentries: u64,
    bit_counts: Vec<u32>,
}

impl BloomMeta {
    fn signature_bytes(&self) -> usize {
        usize::try_from(self.signature_bits.div_ceil(8)).unwrap_or(0)
    }

    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(META_FIXED + self.bit_counts.len() * 4);
        bytes.extend_from_slice(&META_MAGIC.to_le_bytes());
        bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&self.signature_bits.to_le_bytes());
        bytes.extend_from_slice(&self.columns.to_le_bytes());
        bytes.extend_from_slice(&self.data_head.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&self.nentries.to_le_bytes());
        for count in &self.bit_counts {
            bytes.extend_from_slice(&count.to_le_bytes());
        }
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() < META_FIXED {
            return Err(IndexError::Corrupt(
                "Bloom metapage payload is too short".into(),
            ));
        }
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != META_MAGIC {
            return Err(IndexError::Corrupt(format!(
                "metapage magic {magic:#010x} is not a Bloom metapage"
            )));
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != FORMAT_VERSION {
            return Err(IndexError::Corrupt(format!(
                "unsupported Bloom format version {version}"
            )));
        }
        let signature_bits = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let columns = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let data_head = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let mut count = [0u8; 8];
        count.copy_from_slice(&bytes[24..32]);
        let expected = META_FIXED
            .checked_add(columns as usize * 4)
            .ok_or_else(|| IndexError::Corrupt("Bloom metapage size overflow".into()))?;
        if bytes.len() != expected {
            return Err(IndexError::Corrupt(format!(
                "Bloom metapage has {} bytes but {expected} were expected",
                bytes.len()
            )));
        }
        let mut bit_counts = Vec::with_capacity(columns as usize);
        for position in 0..columns as usize {
            let start = META_FIXED + position * 4;
            bit_counts.push(u32::from_le_bytes([
                bytes[start],
                bytes[start + 1],
                bytes[start + 2],
                bytes[start + 3],
            ]));
        }
        let meta = Self {
            signature_bits,
            columns,
            data_head,
            nentries: u64::from_le_bytes(count),
            bit_counts,
        };
        meta.validate(u32::MAX)?;
        Ok(meta)
    }

    fn validate(&self, nblocks: u32) -> Result<(), IndexError> {
        if self.columns == 0 {
            return Err(IndexError::Corrupt("Bloom index has no columns".into()));
        }
        if self.signature_bits == 0 {
            return Err(IndexError::Corrupt("Bloom signature length is zero".into()));
        }
        if self.bit_counts.len() != self.columns as usize {
            return Err(IndexError::Corrupt(
                "Bloom bit-count array does not match the column count".into(),
            ));
        }
        let total: u64 = self.bit_counts.iter().map(|count| u64::from(*count)).sum();
        if total != u64::from(self.signature_bits) {
            return Err(IndexError::Corrupt(format!(
                "Bloom column bit counts sum to {total} but the signature has {} bits",
                self.signature_bits
            )));
        }
        if self.data_head == INVALID_BLOCK || (nblocks != u32::MAX && self.data_head >= nblocks) {
            return Err(IndexError::Corrupt(format!(
                "Bloom data head {} is outside the relation",
                self.data_head
            )));
        }
        Ok(())
    }
}

fn read_meta(store: &mut Store) -> Result<BloomMeta, IndexError> {
    let page = store.read(META_BLOCK)?;
    if page.special() != PAGE_SIZE as u16 {
        return Err(IndexError::Corrupt(
            "Bloom metapage carries a page header".into(),
        ));
    }
    let payload = page
        .get_item(0)
        .map_err(|err| IndexError::Corrupt(format!("Bloom metapage item: {err}")))?;
    BloomMeta::decode(payload)
}

fn write_meta(store: &mut Store, meta: &BloomMeta) -> Result<(), IndexError> {
    let mut page = Page::new();
    page.init();
    page.insert_item(&meta.encode())
        .map_err(|err| IndexError::Corrupt(format!("Bloom metapage insert: {err}")))?;
    store.write(META_BLOCK, &mut page)
}

/// Optional tuple-identifier filter applied by [`BloomIndex::search`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TidFilter {
    allowed: Option<BTreeSet<u64>>,
}

impl TidFilter {
    /// Accepts every tuple identifier.
    #[must_use]
    pub fn all() -> Self {
        Self::default()
    }

    /// Accepts only the supplied tuple identifiers.
    pub fn only(tids: impl IntoIterator<Item = u64>) -> Self {
        Self {
            allowed: Some(tids.into_iter().collect()),
        }
    }

    /// Returns `true` when `tid` passes the filter.
    #[must_use]
    pub fn allows(&self, tid: Tid) -> bool {
        self.allowed
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&tid.raw()))
    }
}

/// A disk-backed Bloom index.
pub struct BloomIndex {
    pub(crate) store: Store,
    pub(crate) meta: BloomMeta,
}

impl BloomIndex {
    /// Creates a one-column Bloom index with the default signature length.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] when the relation cannot be created.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        Self::create_with(path, DEFAULT_SIGNATURE_BITS, DEFAULT_BLOOM_COLUMNS)
    }

    /// Creates a Bloom index with `length` signature bits over `cols` columns.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] for a zero length or zero columns and
    /// [`IndexError::Storage`] when the relation cannot be created.
    pub fn create_with(path: impl AsRef<Path>, length: u32, cols: u32) -> Result<Self, IndexError> {
        if length == 0 || cols == 0 {
            return Err(IndexError::Corrupt(
                "Bloom signature length and column count must be non-zero".into(),
            ));
        }
        let base = length / cols;
        let extra = length % cols;
        let bit_counts: Vec<u32> = (0..cols)
            .map(|column| base + u32::from(column < extra))
            .collect();
        let mut store = Store::create(path)?;
        if store.alloc()? != META_BLOCK {
            return Err(IndexError::Corrupt("metapage is not block 0".into()));
        }
        let data = store.alloc()?;
        let mut page = Page::new();
        write_page(&mut page, &BloomPageHeader::new(BloomPageKind::Data), &[])?;
        store.write(data, &mut page)?;
        let meta = BloomMeta {
            signature_bits: length,
            columns: cols,
            data_head: data,
            nentries: 0,
            bit_counts,
        };
        write_meta(&mut store, &meta)?;
        Ok(Self { store, meta })
    }

    /// Opens an existing Bloom index at `path`.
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

    /// Returns the signature length in bits.
    #[must_use]
    pub fn signature_bits(&self) -> u32 {
        self.meta.signature_bits
    }

    /// Returns the number of indexed columns.
    #[must_use]
    pub fn columns(&self) -> u32 {
        self.meta.columns
    }

    /// Returns the bits allocated to each column.
    #[must_use]
    pub fn column_bits(&self) -> &[u32] {
        &self.meta.bit_counts
    }

    /// Returns the number of stored signatures.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.meta.nentries
    }

    /// Returns `true` when no signature is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.meta.nentries == 0
    }

    fn signature(&self, keys: &[Option<&[u8]>]) -> Vec<u8> {
        let mut signature = vec![0u8; self.meta.signature_bytes()];
        let mut offset = 0usize;
        for (column, bits) in self.meta.bit_counts.iter().enumerate() {
            if let Some(key) = keys.get(column).copied().flatten()
                && *bits > 0
            {
                let hash = hash_key(key, column as u32);
                let first = (hash as u32 % *bits) as usize;
                let second = ((hash >> 32) as u32 % *bits) as usize;
                set_bit(&mut signature, offset + first);
                set_bit(&mut signature, offset + second);
            }
            offset += *bits as usize;
        }
        signature
    }

    fn signature_from_keys(&self, keys: &[&[u8]]) -> Vec<u8> {
        let keys: Vec<Option<&[u8]>> = keys.iter().map(|key| Some(*key)).collect();
        self.signature(&keys)
    }

    fn signatures_match(stored: &[u8], required: &[u8]) -> bool {
        if stored.len() != required.len() {
            return false;
        }
        stored
            .iter()
            .zip(required)
            .all(|(stored, required)| stored & required == *required)
    }

    fn encode_entry(signature: &[u8], tid: Tid) -> Vec<u8> {
        let mut payload = Vec::with_capacity(signature.len() + 8);
        payload.extend_from_slice(signature);
        payload.extend_from_slice(&tid.raw().to_le_bytes());
        payload
    }

    fn decode_entry(payload: &[u8], signature_bytes: usize) -> Result<(&[u8], Tid), IndexError> {
        if payload.len() != signature_bytes + 8 {
            return Err(IndexError::Corrupt(format!(
                "Bloom entry is {} bytes but {} were expected",
                payload.len(),
                signature_bytes + 8
            )));
        }
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&payload[signature_bytes..]);
        Ok((
            &payload[..signature_bytes],
            Tid::new(u64::from_le_bytes(raw)),
        ))
    }

    /// Inserts a signature built from `keys`.
    ///
    /// Returns `false` when the exact signature/tuple pair already exists.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when there are more keys than columns
    /// and [`IndexError::Storage`] on I/O errors.
    pub fn insert(&mut self, keys: &[&[u8]], tid: Tid) -> Result<bool, IndexError> {
        let keys: Vec<Option<&[u8]>> = keys.iter().map(|key| Some(*key)).collect();
        self.insert_columns(&keys, tid)
    }

    /// Inserts a signature built from per-column optional keys.
    ///
    /// A `None` column sets no bits, matching the null semantics of
    /// [`search`](Self::search). Returns `false` when the exact signature/tuple
    /// pair already exists.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when there are more keys than columns
    /// and [`IndexError::Storage`] on I/O errors.
    pub fn insert_columns(&mut self, keys: &[Option<&[u8]>], tid: Tid) -> Result<bool, IndexError> {
        if keys.len() > self.meta.columns as usize {
            return Err(IndexError::Corrupt(
                "Bloom insert has more keys than indexed columns".into(),
            ));
        }
        let signature = self.signature(keys);
        let payload = Self::encode_entry(&signature, tid);
        let mut block = self.meta.data_head;
        let mut steps = 0u32;
        loop {
            let mut page = self.store.read(block)?;
            let mut header = read_header(&page)?;
            if header.kind != BloomPageKind::Data {
                return Err(IndexError::Corrupt(format!(
                    "Bloom data chain reached a {:?} page at block {block}",
                    header.kind
                )));
            }
            let items = read_items(&page)?;
            if items.iter().any(|item| {
                Self::decode_entry(item, signature.len())
                    .is_ok_and(|(stored, stored_tid)| stored == signature && stored_tid == tid)
            }) {
                return Ok(false);
            }
            if page.free_space() >= crate::layout::item_cost(payload.len()) {
                page.insert_item(&payload)
                    .map_err(|err| IndexError::Corrupt(format!("Bloom insert: {err}")))?;
                header.count += 1;
                write_header(&mut page, &header)?;
                self.store.write(block, &mut page)?;
                self.meta.nentries += 1;
                write_meta(&mut self.store, &self.meta)?;
                return Ok(true);
            }
            if header.next == INVALID_BLOCK {
                let new_block = self.store.alloc()?;
                let mut new_page = Page::new();
                let mut new_header = BloomPageHeader::new(BloomPageKind::Data);
                new_header.count = 1;
                write_page(&mut new_page, &new_header, &[payload])?;
                self.store.write(new_block, &mut new_page)?;
                header.next = new_block;
                write_header(&mut page, &header)?;
                self.store.write(block, &mut page)?;
                self.meta.nentries += 1;
                write_meta(&mut self.store, &self.meta)?;
                return Ok(true);
            }
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "Bloom data chain contains a cycle".into(),
                ));
            }
        }
    }

    /// Searches for signatures matching every supplied key.
    ///
    /// A `None` key matches everything for that column. Results are unique tuple
    /// identifiers in ascending order.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when there are more keys than columns
    /// and [`IndexError::Storage`] on I/O errors.
    pub fn search(
        &mut self,
        keys: &[Option<&[u8]>],
        filter: TidFilter,
    ) -> Result<Vec<Tid>, IndexError> {
        if keys.len() > self.meta.columns as usize {
            return Err(IndexError::Corrupt(
                "Bloom search has more keys than indexed columns".into(),
            ));
        }
        let required = self.signature(keys);
        let signature_bytes = self.meta.signature_bytes();
        let mut result = BTreeSet::new();
        let mut block = self.meta.data_head;
        let mut steps = 0u32;
        loop {
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != BloomPageKind::Data {
                return Err(IndexError::Corrupt(format!(
                    "Bloom data chain reached a {:?} page at block {block}",
                    header.kind
                )));
            }
            for item in read_items(&page)? {
                let (stored, tid) = Self::decode_entry(&item, signature_bytes)?;
                if filter.allows(tid) && Self::signatures_match(stored, &required) {
                    result.insert(tid.raw());
                }
            }
            if header.next == INVALID_BLOCK {
                return Ok(result.into_iter().map(Tid::new).collect());
            }
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "Bloom data chain contains a cycle".into(),
                ));
            }
        }
    }

    /// Deletes one exact signature/tuple pair.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when there are more keys than columns
    /// and [`IndexError::Storage`] on I/O errors.
    pub fn delete(&mut self, keys: &[&[u8]], tid: Tid) -> Result<bool, IndexError> {
        if keys.len() > self.meta.columns as usize {
            return Err(IndexError::Corrupt(
                "Bloom delete has more keys than indexed columns".into(),
            ));
        }
        let signature = self.signature_from_keys(keys);
        let signature_bytes = self.meta.signature_bytes();
        let mut block = self.meta.data_head;
        let mut previous = INVALID_BLOCK;
        let mut steps = 0u32;
        loop {
            let mut page = self.store.read(block)?;
            let mut header = read_header(&page)?;
            if header.kind != BloomPageKind::Data {
                return Err(IndexError::Corrupt(format!(
                    "Bloom data chain reached a {:?} page at block {block}",
                    header.kind
                )));
            }
            let mut items = read_items(&page)?;
            let position = items.iter().position(|item| {
                Self::decode_entry(item, signature_bytes)
                    .is_ok_and(|(stored, stored_tid)| stored == signature && stored_tid == tid)
            });
            if let Some(position) = position {
                items.remove(position);
                if items.is_empty() && block != self.meta.data_head {
                    let mut previous_page = self.store.read(previous)?;
                    let mut previous_header = read_header(&previous_page)?;
                    previous_header.next = header.next;
                    write_header(&mut previous_page, &previous_header)?;
                    self.store.write(previous, &mut previous_page)?;
                    let mut free = free_page()?;
                    self.store.write(block, &mut free)?;
                } else {
                    header.count = items.len() as u32;
                    write_page(&mut page, &header, &items)?;
                    self.store.write(block, &mut page)?;
                }
                self.meta.nentries = self.meta.nentries.saturating_sub(1);
                write_meta(&mut self.store, &self.meta)?;
                return Ok(true);
            }
            if header.next == INVALID_BLOCK {
                return Ok(false);
            }
            previous = block;
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "Bloom data chain contains a cycle".into(),
                ));
            }
        }
    }

    /// Returns signature, page and fill statistics.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when a page
    /// cannot be read.
    pub fn stats(&mut self) -> Result<BloomStats, IndexError> {
        let mut stats = BloomStats {
            pages: u64::from(self.store.nblocks()),
            data_pages: 0,
            free_pages: 0,
            entries: self.meta.nentries,
            signature_bits: self.meta.signature_bits,
            columns: self.meta.columns,
            average_signature_fill: 0.0,
        };
        let signature_bytes = self.meta.signature_bytes();
        let mut set_bits = 0u64;
        let mut signatures = 0u64;
        for block in 1..self.store.nblocks() {
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            match header.kind {
                BloomPageKind::Data => {
                    stats.data_pages += 1;
                    for item in read_items(&page)? {
                        let (signature, _) = Self::decode_entry(&item, signature_bytes)?;
                        set_bits += u64::from(popcount(signature));
                        signatures += 1;
                    }
                }
                BloomPageKind::Free => stats.free_pages += 1,
            }
        }
        if signatures > 0 && self.meta.signature_bits > 0 {
            stats.average_signature_fill =
                set_bits as f64 / (signatures as f64 * f64::from(self.meta.signature_bits));
        }
        Ok(stats)
    }

    /// Validates the Bloom index structure.
    ///
    /// Checks the metapage, column bit allocation, data chain, signature
    /// lengths, duplicate entries, entry count, reachability and cycles.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] describing the first violated invariant,
    /// or [`IndexError::Storage`] on I/O failure.
    pub fn check(&mut self) -> Result<(), IndexError> {
        let on_disk = read_meta(&mut self.store)?;
        if on_disk != self.meta {
            return Err(IndexError::Corrupt(
                "Bloom metapage differs from in-memory metadata".into(),
            ));
        }
        self.meta.validate(self.store.nblocks())?;
        let signature_bytes = self.meta.signature_bytes();
        let mut visited = BTreeSet::new();
        let mut entries = 0u64;
        let mut seen = BTreeSet::new();
        let mut block = self.meta.data_head;
        let mut steps = 0u32;
        loop {
            if !visited.insert(block) {
                return Err(IndexError::Corrupt(format!(
                    "Bloom block {block} is reachable more than once"
                )));
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != BloomPageKind::Data {
                return Err(IndexError::Corrupt(format!(
                    "Bloom data chain reached a {:?} page at block {block}",
                    header.kind
                )));
            }
            let items = read_items(&page)?;
            if items.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "Bloom page {block} has {} items but its header claims {}",
                    items.len(),
                    header.count
                )));
            }
            for item in items {
                let (signature, tid) = Self::decode_entry(&item, signature_bytes)?;
                let max_bits = self.meta.columns * 2;
                if popcount(signature) > max_bits {
                    return Err(IndexError::Corrupt(format!(
                        "Bloom entry in block {block} has too many set bits"
                    )));
                }
                if !seen.insert((signature.to_vec(), tid.raw())) {
                    return Err(IndexError::Corrupt(format!(
                        "Bloom index repeats a signature/tuple pair in block {block}"
                    )));
                }
                entries += 1;
            }
            if header.next == INVALID_BLOCK {
                break;
            }
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "Bloom data chain contains a cycle".into(),
                ));
            }
        }
        if entries != self.meta.nentries {
            return Err(IndexError::Corrupt(format!(
                "Bloom index holds {entries} entries but the metapage claims {}",
                self.meta.nentries
            )));
        }
        for block in 1..self.store.nblocks() {
            if visited.contains(&block) {
                continue;
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != BloomPageKind::Free {
                return Err(IndexError::Corrupt(format!(
                    "Bloom block {block} is not reachable from the data chain"
                )));
            }
        }
        Ok(())
    }

    /// Runs the Bloom verification and returns a structured report.
    #[must_use]
    pub fn bloom_check(&mut self) -> CheckReport {
        let pages = u64::from(self.store.nblocks());
        let entries = self.meta.nentries;
        let mut report = CheckReport::new(pages, entries);
        crate::amcheck::scan_page_errors(&mut self.store, &mut report);
        if let Err(error) = self.check() {
            report.push_error(error);
        }
        report
    }
}

impl IndexAm for BloomIndex {
    fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        BloomIndex::insert(self, &[key], tid)
    }

    fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        BloomIndex::search(self, &[Some(key)], TidFilter::all())
    }

    fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        BloomIndex::delete(self, &[key], tid)
    }

    fn check(&mut self) -> Result<(), IndexError> {
        BloomIndex::check(self)
    }

    fn kind(&self) -> IndexKind {
        IndexKind::Bloom
    }
}

impl PageInspect for BloomIndex {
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
            BloomPageKind::Data => "data",
            BloomPageKind::Free => "free",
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
                .map_err(|err| IndexError::Corrupt(format!("Bloom metapage item: {err}")))?;
            return Ok(vec![(0, payload.to_vec(), None, FLAG_DIRECTORY)]);
        }
        let header = read_header(&page)?;
        let signature_bytes = self.meta.signature_bytes();
        let mut items = Vec::new();
        if header.kind == BloomPageKind::Data {
            for (item, payload) in read_items(&page)?.into_iter().enumerate() {
                let (signature, tid) = Self::decode_entry(&payload, signature_bytes)?;
                items.push((item as u32, signature.to_vec(), Some(tid), FLAG_LEAF));
            }
        }
        Ok(items)
    }

    fn stat(&mut self) -> Result<IndexStat, IndexError> {
        let root = self.meta.data_head;
        scan_stat(&mut self.store, IndexKind::Bloom, root, 0, |page| {
            let header = read_header(page)?;
            Ok(match header.kind {
                BloomPageKind::Data => PageClass::Leaf,
                BloomPageKind::Free => PageClass::Free,
            })
        })
    }
}

#[cfg(test)]
impl BloomIndex {
    /// Returns the block number of the first data page for tests.
    pub(crate) fn data_head_block(&self) -> u32 {
        self.meta.data_head
    }
}
