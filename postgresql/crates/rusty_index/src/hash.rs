//! The hash access method.
//!
//! [`HashIndex`] is a disk-backed, bucketed hash table over byte-encoded keys.
//! It stores a metapage, a directory of primary bucket blocks, one primary page
//! per bucket and overflow pages chained from each primary page.
//!
//! # Hashing
//!
//! Keys are hashed with 64-bit FNV-1a: start from the FNV offset basis
//! `0xcbf29ce484222325`, xor each byte and multiply by the FNV prime
//! `0x100000001b3` modulo 2^64. FNV-1a is simple, dependency-free and spreads
//! short keys well enough for a bucketed index. The low 32 bits of the hash
//! select a bucket.
//!
//! # Bucket doubling
//!
//! The table grows one bucket at a time. While `max_bucket < high_mask` the
//! table is in the middle of a doubling round: a hash's low bits select bucket
//! `hash & high_mask`, but values above `max_bucket` fold back to
//! `hash & low_mask` because that bucket has not been split yet. When a new
//! bucket starts a round, `low_mask` becomes the old `high_mask` and
//! `high_mask` doubles. Splitting bucket `new_bucket & low_mask` moves exactly
//! the entries whose folded bucket is the new one, so no entry ever has to be
//! searched in two places.
//!
//! # Page format
//!
//! Every non-metapage page has a 24-byte header in its special area with a
//! magic number, a kind, a bucket or base number, chain links and an item
//! count. Bucket and overflow pages hold `key_len:u16 | key | tid:u64` items.
//! Directory pages hold one packed array of `u32` primary block numbers.
//! [`rusty_storage`] checksums every page on write and verifies it on read.

use std::collections::BTreeSet;
use std::path::Path;

use rusty_storage::page::{ITEM_ID_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE, Page};
use rusty_wal::WalWriter;

use crate::am::{IndexAm, IndexKind};
use crate::amcheck::CheckReport;
use crate::error::IndexError;
use crate::hash_wal::{HASH_RMID, HashWalOp};
use crate::index::MAX_KEY_SIZE;
use crate::layout::{INVALID_BLOCK, item_cost};
use crate::pageinspect::{
    FLAG_BUCKET, FLAG_DIRECTORY, FLAG_OVERFLOW, IndexItem, IndexStat, PageClass, PageHeaderInfo,
    PageInspect, scan_stat,
};
use crate::stats::HashStats;
use crate::store::Store;
use crate::tid::Tid;

const META_BLOCK: u32 = 0;
const META_MAGIC: u32 = 0x5258_484D;
const FORMAT_VERSION: u32 = 1;
const META_LEN: usize = 40;
const FLAG_UNIQUE: u32 = 1;
const DEFAULT_FILL_FACTOR: u32 = 4;
const INITIAL_BUCKETS: u32 = 2;

const PAGE_MAGIC: u32 = 0x5258_4849;
const HEADER_SIZE: usize = 24;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Entries and page blocks read from one bucket chain.
type BucketContents = (Vec<(Vec<u8>, Tid)>, Vec<u32>);

/// Hashes a key with 64-bit FNV-1a.
fn hash_bytes(key: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET;
    for byte in key {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn capacity() -> usize {
    PAGE_SIZE - PAGE_HEADER_SIZE - HEADER_SIZE
}

/// The number of `u32` entries a directory page can hold.
fn directory_capacity() -> usize {
    let mut entries = (capacity() - ITEM_ID_SIZE) / 4;
    while item_cost(entries * 4) > capacity() {
        entries -= 1;
    }
    entries
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HashPageKind {
    Bucket,
    Overflow,
    Directory,
    Free,
}

impl HashPageKind {
    const fn as_u8(self) -> u8 {
        match self {
            Self::Bucket => 1,
            Self::Overflow => 2,
            Self::Directory => 3,
            Self::Free => 4,
        }
    }

    fn from_u8(value: u8) -> Result<Self, IndexError> {
        match value {
            1 => Ok(Self::Bucket),
            2 => Ok(Self::Overflow),
            3 => Ok(Self::Directory),
            4 => Ok(Self::Free),
            other => Err(IndexError::Corrupt(format!(
                "unknown hash page kind {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HashPageHeader {
    kind: HashPageKind,
    bucket: u32,
    next: u32,
    prev: u32,
    count: u32,
}

impl HashPageHeader {
    const fn new(kind: HashPageKind) -> Self {
        Self {
            kind,
            bucket: 0,
            next: INVALID_BLOCK,
            prev: INVALID_BLOCK,
            count: 0,
        }
    }
}

fn write_header(page: &mut Page, header: &HashPageHeader) -> Result<(), IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the hash header size"
        )));
    }
    let area = &mut page.as_bytes_mut()[special..];
    area[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
    area[4] = header.kind.as_u8();
    area[5] = 0;
    area[6..8].copy_from_slice(&0u16.to_le_bytes());
    area[8..12].copy_from_slice(&header.bucket.to_le_bytes());
    area[12..16].copy_from_slice(&header.next.to_le_bytes());
    area[16..20].copy_from_slice(&header.prev.to_le_bytes());
    area[20..24].copy_from_slice(&header.count.to_le_bytes());
    Ok(())
}

fn read_header(page: &Page) -> Result<HashPageHeader, IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the hash header size"
        )));
    }
    let area = &page.as_bytes()[special..];
    let magic = u32::from_le_bytes([area[0], area[1], area[2], area[3]]);
    if magic != PAGE_MAGIC {
        return Err(IndexError::Corrupt(format!(
            "page header magic {magic:#010x} is not a hash page"
        )));
    }
    Ok(HashPageHeader {
        kind: HashPageKind::from_u8(area[4])?,
        bucket: u32::from_le_bytes([area[8], area[9], area[10], area[11]]),
        next: u32::from_le_bytes([area[12], area[13], area[14], area[15]]),
        prev: u32::from_le_bytes([area[16], area[17], area[18], area[19]]),
        count: u32::from_le_bytes([area[20], area[21], area[22], area[23]]),
    })
}

fn write_page(
    page: &mut Page,
    header: &HashPageHeader,
    items: &[Vec<u8>],
) -> Result<(), IndexError> {
    let used: usize = items.iter().map(|item| item_cost(item.len())).sum();
    if used > capacity() {
        return Err(IndexError::Corrupt(
            "page overflow while rebuilding a hash page".into(),
        ));
    }
    page.init();
    page.set_special((PAGE_SIZE - HEADER_SIZE) as u16);
    page.set_upper((PAGE_SIZE - HEADER_SIZE) as u16);
    for item in items {
        page.insert_item(item)
            .map_err(|err| IndexError::Corrupt(format!("failed to insert hash item: {err}")))?;
    }
    write_header(page, header)
}

fn read_items(page: &Page) -> Result<Vec<Vec<u8>>, IndexError> {
    let mut items = Vec::with_capacity(page.item_count());
    for index in 0..page.item_count() {
        let item = page
            .get_item(index)
            .map_err(|err| IndexError::Corrupt(format!("hash item {index}: {err}")))?;
        items.push(item.to_vec());
    }
    Ok(items)
}

fn encode_entry(key: &[u8], tid: Tid) -> Vec<u8> {
    let mut payload = Vec::with_capacity(10 + key.len());
    payload.extend_from_slice(&(key.len() as u16).to_le_bytes());
    payload.extend_from_slice(key);
    payload.extend_from_slice(&tid.raw().to_le_bytes());
    payload
}

fn decode_entry(payload: &[u8]) -> Result<(Vec<u8>, Tid), IndexError> {
    if payload.len() < 10 {
        return Err(IndexError::Corrupt(
            "hash item is shorter than 10 bytes".into(),
        ));
    }
    let key_len = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
    if key_len + 10 != payload.len() {
        return Err(IndexError::Corrupt(
            "hash item key length does not match its payload".into(),
        ));
    }
    let key = payload[2..2 + key_len].to_vec();
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&payload[2 + key_len..]);
    Ok((key, Tid::new(u64::from_le_bytes(raw))))
}

fn read_entries(page: &Page) -> Result<Vec<(Vec<u8>, Tid)>, IndexError> {
    read_items(page)?
        .iter()
        .map(|item| decode_entry(item))
        .collect()
}

fn free_page() -> Result<Page, IndexError> {
    let mut page = Page::new();
    write_page(&mut page, &HashPageHeader::new(HashPageKind::Free), &[])?;
    Ok(page)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HashMeta {
    max_bucket: u32,
    high_mask: u32,
    low_mask: u32,
    ntuples: u64,
    directory_head: u32,
    fill_factor: u32,
    flags: u32,
}

impl HashMeta {
    fn unique(&self) -> bool {
        self.flags & FLAG_UNIQUE != 0
    }

    fn encode(&self) -> [u8; META_LEN] {
        let mut bytes = [0u8; META_LEN];
        bytes[0..4].copy_from_slice(&META_MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.flags.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.max_bucket.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.high_mask.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.low_mask.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.ntuples.to_le_bytes());
        bytes[32..36].copy_from_slice(&self.directory_head.to_le_bytes());
        bytes[36..40].copy_from_slice(&self.fill_factor.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != META_LEN {
            return Err(IndexError::Corrupt(format!(
                "hash metapage payload is {} bytes, expected {META_LEN}",
                bytes.len()
            )));
        }
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != META_MAGIC {
            return Err(IndexError::Corrupt(format!(
                "metapage magic {magic:#010x} is not a hash metapage"
            )));
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != FORMAT_VERSION {
            return Err(IndexError::Corrupt(format!(
                "unsupported hash format version {version}"
            )));
        }
        let mut ntuples = [0u8; 8];
        ntuples.copy_from_slice(&bytes[24..32]);
        Ok(Self {
            flags: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            max_bucket: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            high_mask: u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
            low_mask: u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
            ntuples: u64::from_le_bytes(ntuples),
            directory_head: u32::from_le_bytes([bytes[32], bytes[33], bytes[34], bytes[35]]),
            fill_factor: u32::from_le_bytes([bytes[36], bytes[37], bytes[38], bytes[39]]),
        })
    }

    fn validate(&self, nblocks: u32) -> Result<(), IndexError> {
        if self.high_mask & self.high_mask.wrapping_add(1) != 0 {
            return Err(IndexError::Corrupt(format!(
                "hash high mask {:#010x} is not a run of low bits",
                self.high_mask
            )));
        }
        if self.low_mask != self.high_mask >> 1 {
            return Err(IndexError::Corrupt(
                "hash low mask is not half of the high mask".into(),
            ));
        }
        if self.max_bucket < self.low_mask || self.max_bucket > self.high_mask {
            return Err(IndexError::Corrupt(format!(
                "hash max bucket {} is outside {}..={}",
                self.max_bucket, self.low_mask, self.high_mask
            )));
        }
        if self.max_bucket == u32::MAX {
            return Err(IndexError::Corrupt(
                "hash bucket count is not representable".into(),
            ));
        }
        if self.fill_factor == 0 {
            return Err(IndexError::Corrupt("hash fill factor is zero".into()));
        }
        if self.directory_head == INVALID_BLOCK || self.directory_head >= nblocks {
            return Err(IndexError::Corrupt(format!(
                "hash directory head {} is outside the {nblocks}-block relation",
                self.directory_head
            )));
        }
        Ok(())
    }
}

fn read_meta(store: &mut Store) -> Result<HashMeta, IndexError> {
    let page = store.read(META_BLOCK)?;
    if page.special() != PAGE_SIZE as u16 {
        return Err(IndexError::Corrupt(
            "hash metapage carries a page header".into(),
        ));
    }
    let payload = page
        .get_item(0)
        .map_err(|err| IndexError::Corrupt(format!("hash metapage item: {err}")))?;
    HashMeta::decode(payload)
}

fn write_meta(store: &mut Store, meta: &HashMeta) -> Result<(), IndexError> {
    let mut page = Page::new();
    page.init();
    page.insert_item(&meta.encode())
        .map_err(|err| IndexError::Corrupt(format!("hash metapage insert: {err}")))?;
    store.write(META_BLOCK, &mut page)
}

fn decode_directory(page: &Page) -> Result<Vec<u32>, IndexError> {
    let payload = page
        .get_item(0)
        .map_err(|err| IndexError::Corrupt(format!("hash directory item: {err}")))?;
    if payload.len() % 4 != 0 {
        return Err(IndexError::Corrupt(
            "hash directory payload is not a multiple of four bytes".into(),
        ));
    }
    Ok(payload
        .chunks_exact(4)
        .map(|chunk| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect())
}

fn encode_directory(entries: &[u32]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(entries.len() * 4);
    for entry in entries {
        payload.extend_from_slice(&entry.to_le_bytes());
    }
    payload
}

/// A disk-backed hash index.
///
/// Entries with equal keys are kept in one bucket and returned in ascending
/// tuple-identifier order. A unique index rejects a second entry with the same
/// key; a non-unique index rejects only an exact `(key, tid)` duplicate.
pub struct HashIndex {
    pub(crate) store: Store,
    pub(crate) meta: HashMeta,
    pub(crate) wal: Option<WalWriter>,
}

/// An iterator over every `(key, tid)` pair in a [`HashIndex`].
pub struct HashIter {
    entries: std::vec::IntoIter<(Vec<u8>, Tid)>,
}

impl Iterator for HashIter {
    type Item = (Vec<u8>, Tid);

    fn next(&mut self) -> Option<Self::Item> {
        self.entries.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.entries.size_hint()
    }
}

impl ExactSizeIterator for HashIter {
    fn len(&self) -> usize {
        self.entries.len()
    }
}

impl HashIndex {
    /// Creates a new, empty hash index at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] when the relation cannot be created.
    pub fn create(path: impl AsRef<Path>, unique: bool) -> Result<Self, IndexError> {
        Self::create_with_fill_factor(path, unique, DEFAULT_FILL_FACTOR)
    }

    /// Creates a new hash index with an explicit bucket fill factor.
    ///
    /// The table splits a bucket whenever the entry count exceeds
    /// `fill_factor` times the number of live buckets.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when `fill_factor` is zero and
    /// [`IndexError::Storage`] when the relation cannot be created.
    pub fn create_with_fill_factor(
        path: impl AsRef<Path>,
        unique: bool,
        fill_factor: u32,
    ) -> Result<Self, IndexError> {
        if fill_factor == 0 {
            return Err(IndexError::Corrupt("hash fill factor is zero".into()));
        }
        let mut store = Store::create(path)?;
        if store.alloc()? != META_BLOCK {
            return Err(IndexError::Corrupt("metapage is not block 0".into()));
        }
        let directory = store.alloc()?;
        let mut directory_page = Page::new();
        let mut directory_header = HashPageHeader::new(HashPageKind::Directory);
        directory_header.bucket = 0;
        directory_header.count = INITIAL_BUCKETS;
        let mut primary = Vec::with_capacity(INITIAL_BUCKETS as usize);
        for _ in 0..INITIAL_BUCKETS {
            primary.push(store.alloc()?);
        }
        write_page(
            &mut directory_page,
            &directory_header,
            &[encode_directory(&primary)],
        )?;
        store.write(directory, &mut directory_page)?;
        for bucket in 0..INITIAL_BUCKETS {
            let mut page = Page::new();
            let mut header = HashPageHeader::new(HashPageKind::Bucket);
            header.bucket = bucket;
            write_page(&mut page, &header, &[])?;
            store.write(primary[bucket as usize], &mut page)?;
        }
        let meta = HashMeta {
            max_bucket: INITIAL_BUCKETS - 1,
            high_mask: INITIAL_BUCKETS - 1,
            low_mask: (INITIAL_BUCKETS >> 1) - 1,
            ntuples: 0,
            directory_head: directory,
            fill_factor,
            flags: if unique { FLAG_UNIQUE } else { 0 },
        };
        write_meta(&mut store, &meta)?;
        Ok(Self {
            store,
            meta,
            wal: None,
        })
    }

    /// Opens an existing hash index at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] on I/O failure and
    /// [`IndexError::Corrupt`] when the metapage is invalid.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let mut store = Store::open(path)?;
        let meta = read_meta(&mut store)?;
        meta.validate(store.nblocks())?;
        Ok(Self {
            store,
            meta,
            wal: None,
        })
    }

    /// Attaches a WAL writer so later mutations are logged before being applied.
    pub fn attach_wal(&mut self, wal: WalWriter) {
        self.wal = Some(wal);
    }

    /// Returns `true` when a WAL writer is attached.
    #[must_use]
    pub fn has_wal(&self) -> bool {
        self.wal.is_some()
    }

    /// Flushes the attached WAL writer, if any.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when the WAL flush fails.
    pub fn flush_wal(&mut self) -> Result<(), IndexError> {
        if let Some(wal) = self.wal.as_mut() {
            wal.flush()
                .map_err(|error| IndexError::Corrupt(format!("hash WAL flush: {error}")))?;
        }
        Ok(())
    }

    fn log_wal(&mut self, op: &HashWalOp) -> Result<(), IndexError> {
        if let Some(wal) = self.wal.as_mut() {
            wal.append(0, HASH_RMID, op.info(), &op.encode())
                .map_err(|error| IndexError::Corrupt(format!("hash WAL append: {error}")))?;
        }
        Ok(())
    }

    /// Returns `true` when the index enforces key uniqueness.
    #[must_use]
    pub fn is_unique(&self) -> bool {
        self.meta.unique()
    }

    /// Returns the number of stored entries.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.meta.ntuples
    }

    /// Returns `true` when the index holds no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.meta.ntuples == 0
    }

    /// Returns bucket, chain and fill statistics.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when a bucket
    /// chain cannot be read.
    pub fn stats(&mut self) -> Result<HashStats, IndexError> {
        let buckets = self.bucket_count();
        let mut used_buckets = 0u32;
        let mut overflow_pages = 0u64;
        let mut used_bytes = 0u64;
        for bucket in 0..buckets {
            let (entries, blocks) = self.chain_contents(bucket)?;
            if !entries.is_empty() {
                used_buckets += 1;
            }
            overflow_pages += blocks.len().saturating_sub(1) as u64;
            for block in blocks {
                let page = self.store.read(block)?;
                used_bytes += (capacity() - page.free_space()) as u64;
            }
        }
        let chain_pages = u64::from(buckets) + overflow_pages;
        Ok(HashStats {
            buckets,
            used_buckets,
            overflow_pages,
            entries: self.meta.ntuples,
            average_chain: if buckets == 0 {
                0.0
            } else {
                self.meta.ntuples as f64 / f64::from(buckets)
            },
            fill_factor: if chain_pages == 0 {
                0.0
            } else {
                used_bytes as f64 / (chain_pages * capacity() as u64) as f64
            },
        })
    }

    /// Iterates over every stored `(key, tid)` pair in key order.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when a bucket
    /// chain cannot be read.
    pub fn iter(&mut self) -> Result<HashIter, IndexError> {
        let mut entries = Vec::new();
        for bucket in 0..=self.meta.max_bucket {
            let (mut found, _) = self.chain_contents(bucket)?;
            entries.append(&mut found);
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
        Ok(HashIter {
            entries: entries.into_iter(),
        })
    }

    /// Removes every entry whose tuple identifier is in `dead`.
    ///
    /// The public iterator supplies the keys, so no separate key hints are
    /// needed. Returns the number of removed entries.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    pub fn vacuum(&mut self, dead: &BTreeSet<u64>) -> Result<u64, IndexError> {
        if dead.is_empty() {
            return Ok(0);
        }
        let entries: Vec<(Vec<u8>, Tid)> = self.iter()?.collect();
        let mut removed = 0u64;
        for (key, tid) in entries {
            if dead.contains(&tid.raw()) && self.delete(&key, tid)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Returns the number of live buckets.
    #[must_use]
    pub fn bucket_count(&self) -> u32 {
        self.meta.max_bucket + 1
    }

    /// Returns the high and low bucket masks used during a doubling round.
    #[must_use]
    pub fn masks(&self) -> (u32, u32) {
        (self.meta.high_mask, self.meta.low_mask)
    }

    /// Returns the hash of `key` (64-bit FNV-1a).
    #[must_use]
    pub fn hash(key: &[u8]) -> u64 {
        hash_bytes(key)
    }

    /// Returns the bucket a hash value currently maps to.
    #[must_use]
    pub fn bucket_for_hash(&self, hash: u64) -> u32 {
        let low = hash as u32;
        let bucket = low & self.meta.high_mask;
        if bucket > self.meta.max_bucket {
            low & self.meta.low_mask
        } else {
            bucket
        }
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

    fn bucket_for(&self, key: &[u8]) -> u32 {
        self.bucket_for_hash(hash_bytes(key))
    }

    fn directory_entry(&mut self, bucket: u32) -> Result<u32, IndexError> {
        let mut block = self.meta.directory_head;
        let mut steps = 0u32;
        loop {
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != HashPageKind::Directory {
                return Err(IndexError::Corrupt(format!(
                    "block {block} on the hash directory chain is not a directory"
                )));
            }
            let entries = decode_directory(&page)?;
            if entries.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "directory page {block} has {} entries but its header claims {}",
                    entries.len(),
                    header.count
                )));
            }
            let end = header
                .bucket
                .checked_add(header.count)
                .ok_or_else(|| IndexError::Corrupt("hash directory range overflow".into()))?;
            if bucket >= header.bucket && bucket < end {
                return Ok(entries[(bucket - header.bucket) as usize]);
            }
            if bucket < header.bucket || header.next == INVALID_BLOCK {
                return Err(IndexError::Corrupt(format!(
                    "hash bucket {bucket} has no directory entry"
                )));
            }
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "hash directory chain contains a cycle".into(),
                ));
            }
        }
    }

    fn directory_append(&mut self, block: u32) -> Result<(), IndexError> {
        let mut current = self.meta.directory_head;
        let mut steps = 0u32;
        loop {
            let mut page = self.store.read(current)?;
            let mut header = read_header(&page)?;
            if header.kind != HashPageKind::Directory {
                return Err(IndexError::Corrupt(format!(
                    "block {current} on the hash directory chain is not a directory"
                )));
            }
            let mut entries = decode_directory(&page)?;
            if entries.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "directory page {current} has {} entries but its header claims {}",
                    entries.len(),
                    header.count
                )));
            }
            if entries.len() < directory_capacity() {
                entries.push(block);
                header.count = entries.len() as u32;
                write_page(&mut page, &header, &[encode_directory(&entries)])?;
                self.store.write(current, &mut page)?;
                return Ok(());
            }
            if header.next == INVALID_BLOCK {
                let new_block = self.store.alloc()?;
                let base = header
                    .bucket
                    .checked_add(header.count)
                    .ok_or_else(|| IndexError::Corrupt("hash directory range overflow".into()))?;
                let mut new_page = Page::new();
                let mut new_header = HashPageHeader::new(HashPageKind::Directory);
                new_header.bucket = base;
                new_header.count = 1;
                write_page(
                    &mut new_page,
                    &new_header,
                    &[encode_directory(std::slice::from_ref(&block))],
                )?;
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
                    "hash directory chain contains a cycle".into(),
                ));
            }
        }
    }

    /// Walks one bucket chain and returns its entries and page blocks.
    fn chain_contents(&mut self, bucket: u32) -> Result<BucketContents, IndexError> {
        let primary = self.directory_entry(bucket)?;
        let mut block = primary;
        let mut previous = INVALID_BLOCK;
        let mut entries = Vec::new();
        let mut blocks = Vec::new();
        let mut steps = 0u32;
        loop {
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            match header.kind {
                HashPageKind::Bucket | HashPageKind::Overflow => {}
                other => {
                    return Err(IndexError::Corrupt(format!(
                        "bucket {bucket} chain reached a {other:?} page"
                    )));
                }
            }
            if header.bucket != bucket {
                return Err(IndexError::Corrupt(format!(
                    "bucket {bucket} chain reached a page labelled bucket {}",
                    header.bucket
                )));
            }
            if header.prev != previous {
                return Err(IndexError::Corrupt(format!(
                    "bucket {bucket} chain has a broken back link at block {block}"
                )));
            }
            entries.extend(read_entries(&page)?);
            blocks.push(block);
            if header.next == INVALID_BLOCK {
                return Ok((entries, blocks));
            }
            previous = block;
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(format!(
                    "bucket {bucket} overflow chain contains a cycle"
                )));
            }
        }
    }

    fn bucket_contains(&mut self, bucket: u32, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        let (entries, _) = self.chain_contents(bucket)?;
        let unique = self.meta.unique();
        Ok(entries
            .iter()
            .any(|(entry_key, entry_tid)| entry_key == key && (unique || *entry_tid == tid)))
    }

    /// Inserts into a bucket without duplicate checking or changing `ntuples`.
    fn insert_raw(&mut self, bucket: u32, key: &[u8], tid: Tid) -> Result<(), IndexError> {
        let payload = encode_entry(key, tid);
        let mut block = self.directory_entry(bucket)?;
        let mut steps = 0u32;
        loop {
            let mut page = self.store.read(block)?;
            let mut header = read_header(&page)?;
            if header.bucket != bucket {
                return Err(IndexError::Corrupt(format!(
                    "bucket {bucket} chain reached a page labelled bucket {}",
                    header.bucket
                )));
            }
            if header.kind != HashPageKind::Bucket && header.kind != HashPageKind::Overflow {
                return Err(IndexError::Corrupt(format!(
                    "bucket {bucket} chain reached a {:?} page",
                    header.kind
                )));
            }
            if page.free_space() >= item_cost(payload.len()) {
                page.insert_item(&payload)
                    .map_err(|err| IndexError::Corrupt(format!("hash insert: {err}")))?;
                header.count += 1;
                write_header(&mut page, &header)?;
                self.store.write(block, &mut page)?;
                return Ok(());
            }
            if header.next == INVALID_BLOCK {
                let new_block = self.store.alloc()?;
                let mut new_page = Page::new();
                let mut new_header = HashPageHeader::new(HashPageKind::Overflow);
                new_header.bucket = bucket;
                new_header.prev = block;
                new_header.count = 1;
                write_page(&mut new_page, &new_header, &[payload])?;
                self.store.write(new_block, &mut new_page)?;
                header.next = new_block;
                write_header(&mut page, &header)?;
                self.store.write(block, &mut page)?;
                return Ok(());
            }
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(format!(
                    "bucket {bucket} overflow chain contains a cycle"
                )));
            }
        }
    }

    fn maybe_split(&mut self) -> Result<(), IndexError> {
        let buckets = u64::from(self.meta.max_bucket) + 1;
        let limit = buckets * u64::from(self.meta.fill_factor);
        if self.meta.ntuples <= limit {
            return Ok(());
        }
        self.split()
    }

    pub(crate) fn split_once(&mut self) -> Result<(), IndexError> {
        self.split()
    }

    fn split(&mut self) -> Result<(), IndexError> {
        let new_bucket = self
            .meta
            .max_bucket
            .checked_add(1)
            .ok_or_else(|| IndexError::Corrupt("hash bucket number overflow".into()))?;
        if new_bucket > self.meta.high_mask {
            self.meta.low_mask = self.meta.high_mask;
            self.meta.high_mask = (self.meta.high_mask << 1) | 1;
        }
        self.meta.max_bucket = new_bucket;
        let old_bucket = new_bucket & self.meta.low_mask;
        let (entries, blocks) = self.chain_contents(old_bucket)?;
        let primary = blocks[0];

        let mut empty = Page::new();
        let mut empty_header = HashPageHeader::new(HashPageKind::Bucket);
        empty_header.bucket = old_bucket;
        write_page(&mut empty, &empty_header, &[])?;
        self.store.write(primary, &mut empty)?;
        for block in &blocks[1..] {
            let mut page = free_page()?;
            self.store.write(*block, &mut page)?;
        }

        let new_primary = self.store.alloc()?;
        let mut new_page = Page::new();
        let mut new_header = HashPageHeader::new(HashPageKind::Bucket);
        new_header.bucket = new_bucket;
        write_page(&mut new_page, &new_header, &[])?;
        self.store.write(new_primary, &mut new_page)?;
        self.directory_append(new_primary)?;

        for (key, tid) in entries {
            let bucket = self.bucket_for(&key);
            self.insert_raw(bucket, &key, tid)?;
        }
        Ok(())
    }

    /// Inserts `(key, tid)` and reports whether it was stored.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        Self::check_key(key)?;
        let bucket = self.bucket_for(key);
        if self.bucket_contains(bucket, key, tid)? {
            return Ok(false);
        }
        self.log_wal(&HashWalOp::Insert {
            key: key.to_vec(),
            tid,
        })?;
        let before = self.meta.max_bucket;
        self.insert_raw(bucket, key, tid)?;
        self.meta.ntuples += 1;
        self.maybe_split()?;
        if self.meta.max_bucket > before {
            self.log_wal(&HashWalOp::Split {
                new_bucket: self.meta.max_bucket,
            })?;
        }
        write_meta(&mut self.store, &self.meta)?;
        Ok(true)
    }

    /// Returns every tuple identifier stored for `key`, sorted ascending.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        Self::check_key(key)?;
        let bucket = self.bucket_for(key);
        let (entries, _) = self.chain_contents(bucket)?;
        let mut result: Vec<Tid> = entries
            .into_iter()
            .filter_map(|(entry_key, tid)| (entry_key == key).then_some(tid))
            .collect();
        result.sort_unstable();
        Ok(result)
    }

    /// Deletes one entry and reports whether anything was removed.
    ///
    /// A unique index matches on the key alone; a non-unique index removes only
    /// the exact `(key, tid)` pair.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        Self::check_key(key)?;
        let bucket = self.bucket_for(key);
        let unique = self.meta.unique();
        let mut block = self.directory_entry(bucket)?;
        let mut previous = INVALID_BLOCK;
        let mut steps = 0u32;
        loop {
            let mut page = self.store.read(block)?;
            let mut header = read_header(&page)?;
            if header.bucket != bucket {
                return Err(IndexError::Corrupt(format!(
                    "bucket {bucket} chain reached a page labelled bucket {}",
                    header.bucket
                )));
            }
            let entries = read_entries(&page)?;
            let position = entries.iter().position(|(entry_key, entry_tid)| {
                entry_key == key && (unique || *entry_tid == tid)
            });
            if let Some(position) = position {
                let mut remaining = entries;
                remaining.remove(position);
                if header.kind == HashPageKind::Overflow && remaining.is_empty() {
                    if header.next != INVALID_BLOCK {
                        let mut next_page = self.store.read(header.next)?;
                        let mut next_header = read_header(&next_page)?;
                        next_header.prev = previous;
                        write_header(&mut next_page, &next_header)?;
                        self.store.write(header.next, &mut next_page)?;
                    }
                    let mut previous_page = self.store.read(previous)?;
                    let mut previous_header = read_header(&previous_page)?;
                    previous_header.next = header.next;
                    write_header(&mut previous_page, &previous_header)?;
                    self.store.write(previous, &mut previous_page)?;
                    let mut free = free_page()?;
                    self.store.write(block, &mut free)?;
                } else {
                    let items: Vec<Vec<u8>> = remaining
                        .iter()
                        .map(|(entry_key, entry_tid)| encode_entry(entry_key, *entry_tid))
                        .collect();
                    header.count = items.len() as u32;
                    write_page(&mut page, &header, &items)?;
                    self.store.write(block, &mut page)?;
                }
                self.log_wal(&HashWalOp::Delete {
                    key: key.to_vec(),
                    tid,
                })?;
                self.meta.ntuples = self.meta.ntuples.saturating_sub(1);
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
                return Err(IndexError::Corrupt(format!(
                    "bucket {bucket} overflow chain contains a cycle"
                )));
            }
        }
    }

    /// Validates every structural invariant of the hash index.
    ///
    /// Checks the metapage, the directory chain, every bucket and overflow
    /// chain (no cycles or shared pages, consistent back links), that every
    /// entry maps to its bucket, that entry counts agree, and that every block
    /// is either reachable or marked free.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] describing the first violated
    /// invariant, or [`IndexError::Storage`] on I/O failure.
    pub fn check(&mut self) -> Result<(), IndexError> {
        let on_disk = read_meta(&mut self.store)?;
        if on_disk != self.meta {
            return Err(IndexError::Corrupt(
                "hash metapage differs from in-memory metadata".into(),
            ));
        }
        self.meta.validate(self.store.nblocks())?;

        let mut visited = BTreeSet::new();
        let mut directory = Vec::new();
        let mut block = self.meta.directory_head;
        let mut steps = 0u32;
        let mut expected_base = 0u32;
        while block != INVALID_BLOCK {
            if !visited.insert(block) {
                return Err(IndexError::Corrupt(format!(
                    "hash directory block {block} is reachable more than once"
                )));
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != HashPageKind::Directory {
                return Err(IndexError::Corrupt(format!(
                    "block {block} on the hash directory chain is not a directory"
                )));
            }
            if header.bucket != expected_base {
                return Err(IndexError::Corrupt(format!(
                    "hash directory page {block} starts at bucket {} but {expected_base} was expected",
                    header.bucket
                )));
            }
            let entries = decode_directory(&page)?;
            if entries.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "directory page {block} has {} entries but its header claims {}",
                    entries.len(),
                    header.count
                )));
            }
            if entries.is_empty() {
                return Err(IndexError::Corrupt(format!(
                    "hash directory page {block} is empty"
                )));
            }
            expected_base = expected_base
                .checked_add(header.count)
                .ok_or_else(|| IndexError::Corrupt("hash directory range overflow".into()))?;
            directory.extend(entries);
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "hash directory chain contains a cycle".into(),
                ));
            }
        }
        if directory.len() as u32 != self.meta.max_bucket + 1 {
            return Err(IndexError::Corrupt(format!(
                "hash directory has {} buckets but the metapage claims {}",
                directory.len(),
                self.meta.max_bucket + 1
            )));
        }

        let mut total = 0u64;
        for bucket in 0..=self.meta.max_bucket {
            let mut block = directory[bucket as usize];
            let mut previous = INVALID_BLOCK;
            let mut keys = BTreeSet::new();
            let mut pairs = BTreeSet::new();
            let mut steps = 0u32;
            loop {
                if block >= self.store.nblocks() {
                    return Err(IndexError::Corrupt(format!(
                        "hash bucket {bucket} points at block {block} outside the relation"
                    )));
                }
                if !visited.insert(block) {
                    return Err(IndexError::Corrupt(format!(
                        "hash block {block} is reachable more than once"
                    )));
                }
                let page = self.store.read(block)?;
                let header = read_header(&page)?;
                match header.kind {
                    HashPageKind::Bucket | HashPageKind::Overflow => {}
                    other => {
                        return Err(IndexError::Corrupt(format!(
                            "bucket {bucket} chain reached a {other:?} page"
                        )));
                    }
                }
                if header.kind == HashPageKind::Bucket && block != directory[bucket as usize] {
                    return Err(IndexError::Corrupt(format!(
                        "bucket {bucket} has a second primary page {block}"
                    )));
                }
                if header.bucket != bucket {
                    return Err(IndexError::Corrupt(format!(
                        "bucket {bucket} chain reached a page labelled bucket {}",
                        header.bucket
                    )));
                }
                if header.prev != previous {
                    return Err(IndexError::Corrupt(format!(
                        "bucket {bucket} chain has a broken back link at block {block}"
                    )));
                }
                let entries = read_entries(&page)?;
                if entries.len() as u32 != header.count {
                    return Err(IndexError::Corrupt(format!(
                        "hash page {block} has {} entries but its header claims {}",
                        entries.len(),
                        header.count
                    )));
                }
                for (key, tid) in &entries {
                    if key.len() > MAX_KEY_SIZE {
                        return Err(IndexError::Corrupt(format!(
                            "hash page {block} holds a {}-byte key",
                            key.len()
                        )));
                    }
                    if self.bucket_for(key) != bucket {
                        return Err(IndexError::Corrupt(format!(
                            "hash entry in bucket {bucket} maps to bucket {}",
                            self.bucket_for(key)
                        )));
                    }
                    if self.meta.unique() && !keys.insert(key.clone()) {
                        return Err(IndexError::Corrupt(format!(
                            "unique hash index repeats a key in bucket {bucket}"
                        )));
                    }
                    if !pairs.insert((key.clone(), *tid)) {
                        return Err(IndexError::Corrupt(format!(
                            "hash index repeats a (key, tid) pair in bucket {bucket}"
                        )));
                    }
                    total += 1;
                }
                if header.next == INVALID_BLOCK {
                    break;
                }
                previous = block;
                block = header.next;
                steps += 1;
                if steps > self.store.nblocks() {
                    return Err(IndexError::Corrupt(format!(
                        "bucket {bucket} overflow chain contains a cycle"
                    )));
                }
            }
        }
        if total != self.meta.ntuples {
            return Err(IndexError::Corrupt(format!(
                "hash index holds {total} entries but the metapage claims {}",
                self.meta.ntuples
            )));
        }

        for block in 1..self.store.nblocks() {
            if visited.contains(&block) {
                continue;
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != HashPageKind::Free {
                return Err(IndexError::Corrupt(format!(
                    "hash block {block} is not reachable from the directory"
                )));
            }
        }
        Ok(())
    }
}

impl HashIndex {
    /// Runs the hash verification and returns a structured report.
    #[must_use]
    pub fn hash_check(&mut self) -> CheckReport {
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

impl PageInspect for HashIndex {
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
            HashPageKind::Bucket => "bucket",
            HashPageKind::Overflow => "overflow",
            HashPageKind::Directory => "directory",
            HashPageKind::Free => "free",
        };
        let mut info = PageHeaderInfo::new(block, kind, page.item_count() as u32, &page);
        info.left = Some(header.prev);
        info.right = Some(header.next);
        info.next = Some(header.next);
        Ok(info)
    }

    fn index_items(&mut self, block: u32) -> Result<Vec<IndexItem>, IndexError> {
        let page = self.store.read(block)?;
        if block == 0 {
            let payload = page
                .get_item(0)
                .map_err(|err| IndexError::Corrupt(format!("hash metapage item: {err}")))?;
            return Ok(vec![(0, payload.to_vec(), None, FLAG_DIRECTORY)]);
        }
        let header = read_header(&page)?;
        let mut items = Vec::new();
        match header.kind {
            HashPageKind::Bucket | HashPageKind::Overflow => {
                let flag = if header.kind == HashPageKind::Bucket {
                    FLAG_BUCKET
                } else {
                    FLAG_OVERFLOW
                };
                for (item, (key, tid)) in read_entries(&page)?.into_iter().enumerate() {
                    items.push((item as u32, key, Some(tid), flag));
                }
            }
            HashPageKind::Directory => {
                for (item, entry) in decode_directory(&page)?.into_iter().enumerate() {
                    items.push((
                        item as u32,
                        entry.to_le_bytes().to_vec(),
                        None,
                        FLAG_DIRECTORY,
                    ));
                }
            }
            HashPageKind::Free => {}
        }
        Ok(items)
    }

    fn stat(&mut self) -> Result<IndexStat, IndexError> {
        scan_stat(&mut self.store, IndexKind::Hash, 0, 0, |page| {
            let header = read_header(page)?;
            Ok(match header.kind {
                HashPageKind::Bucket | HashPageKind::Overflow => PageClass::Leaf,
                HashPageKind::Directory => PageClass::Internal,
                HashPageKind::Free => PageClass::Free,
            })
        })
    }
}

#[cfg(test)]
impl HashIndex {
    /// Returns the primary page block of `bucket` for tests.
    pub(crate) fn primary_block(&mut self, bucket: u32) -> Result<u32, IndexError> {
        self.directory_entry(bucket)
    }
}

impl IndexAm for HashIndex {
    fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        HashIndex::insert(self, key, tid)
    }

    fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        HashIndex::search(self, key)
    }

    fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        HashIndex::delete(self, key, tid)
    }

    fn check(&mut self) -> Result<(), IndexError> {
        HashIndex::check(self)
    }

    fn kind(&self) -> IndexKind {
        IndexKind::Hash
    }
}
