//! The GIN access method.
//!
//! [`GinIndex`] is an inverted index: a key maps to a posting list of heap tuple
//! identifiers. The key-to-posting mapping lives in a B-tree entry relation,
//! while posting lists and the optional pending list live in the main relation.
//!
//! # Main relation layout
//!
//! * **Block 0** is the metapage: magic, format version, flags, pending-list
//!   head/tail and the pending entry count.
//! * **Posting pages** hold a packed array of `u64` tuple identifiers. The first
//!   posting page of a key is the value stored in the entry tree; extra pages
//!   are chained with `next` links. A list that fits on one page is inline.
//! * **Pending pages** hold `key_len:u16 | key | tid:u64` items. With
//!   `fastupdate` enabled, inserts append here and searches also scan the
//!   pending list until [`GinIndex::gin_clean_pending_list`] folds it into the
//!   posting lists.
//!
//! The entry tree is a [`BTreeIndex`] stored in the sibling relation
//! `<path>.ginentry`. Every key appears there at most once and its value is the
//! first posting page.
//!
//! # Query operators
//!
//! [`GinQuery`] maps the usual operators onto key sets: `@>`, `?` and `?&`
//! require every key (`All`), while `<@`, `?|` and `&&` accept any key (`Any`).
//! [`GinIndex::search_bitmap`] intersects or unions the per-key bitmaps.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rusty_storage::page::{ITEM_ID_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE, Page};

use crate::am::{IndexAm, IndexKind};
use crate::amcheck::CheckReport;
use crate::error::IndexError;
use crate::gin_opclass::GinOpClass;
use crate::index::{BTreeIndex, MAX_KEY_SIZE};
use crate::layout::INVALID_BLOCK;
use crate::pageinspect::{
    FLAG_DIRECTORY, FLAG_PENDING, FLAG_POSTING, IndexItem, IndexStat, PageClass, PageHeaderInfo,
    PageInspect, scan_stat,
};
use crate::stats::GinStats;
use crate::store::Store;
use crate::tid::Tid;

const META_BLOCK: u32 = 0;
const META_MAGIC: u32 = 0x5258_474D;
const FORMAT_VERSION: u32 = 1;
const META_LEN: usize = 32;
const FLAG_FASTUPDATE: u32 = 1;

const PAGE_MAGIC: u32 = 0x5258_4749;
const HEADER_SIZE: usize = 24;

fn capacity() -> usize {
    PAGE_SIZE - PAGE_HEADER_SIZE - HEADER_SIZE
}

fn entry_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".ginentry");
    PathBuf::from(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GinPageKind {
    Posting,
    Pending,
    Free,
}

impl GinPageKind {
    const fn as_u8(self) -> u8 {
        match self {
            Self::Posting => 1,
            Self::Pending => 2,
            Self::Free => 3,
        }
    }

    fn from_u8(value: u8) -> Result<Self, IndexError> {
        match value {
            1 => Ok(Self::Posting),
            2 => Ok(Self::Pending),
            3 => Ok(Self::Free),
            other => Err(IndexError::Corrupt(format!(
                "unknown GIN page kind {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GinPageHeader {
    kind: GinPageKind,
    next: u32,
    count: u32,
}

impl GinPageHeader {
    const fn new(kind: GinPageKind) -> Self {
        Self {
            kind,
            next: INVALID_BLOCK,
            count: 0,
        }
    }
}

fn write_header(page: &mut Page, header: &GinPageHeader) -> Result<(), IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the GIN header size"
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

fn read_header(page: &Page) -> Result<GinPageHeader, IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the GIN header size"
        )));
    }
    let area = &page.as_bytes()[special..];
    let magic = u32::from_le_bytes([area[0], area[1], area[2], area[3]]);
    if magic != PAGE_MAGIC {
        return Err(IndexError::Corrupt(format!(
            "page header magic {magic:#010x} is not a GIN page"
        )));
    }
    Ok(GinPageHeader {
        kind: GinPageKind::from_u8(area[4])?,
        next: u32::from_le_bytes([area[12], area[13], area[14], area[15]]),
        count: u32::from_le_bytes([area[20], area[21], area[22], area[23]]),
    })
}

fn write_page(
    page: &mut Page,
    header: &GinPageHeader,
    items: &[Vec<u8>],
) -> Result<(), IndexError> {
    let used: usize = items
        .iter()
        .map(|item| crate::layout::item_cost(item.len()))
        .sum();
    if used > capacity() {
        return Err(IndexError::Corrupt(
            "page overflow while rebuilding a GIN page".into(),
        ));
    }
    page.init();
    page.set_special((PAGE_SIZE - HEADER_SIZE) as u16);
    page.set_upper((PAGE_SIZE - HEADER_SIZE) as u16);
    for item in items {
        page.insert_item(item)
            .map_err(|err| IndexError::Corrupt(format!("failed to insert GIN item: {err}")))?;
    }
    write_header(page, header)
}

fn read_items(page: &Page) -> Result<Vec<Vec<u8>>, IndexError> {
    let mut items = Vec::with_capacity(page.item_count());
    for index in 0..page.item_count() {
        let item = page
            .get_item(index)
            .map_err(|err| IndexError::Corrupt(format!("GIN item {index}: {err}")))?;
        items.push(item.to_vec());
    }
    Ok(items)
}

fn free_page() -> Result<Page, IndexError> {
    let mut page = Page::new();
    write_page(&mut page, &GinPageHeader::new(GinPageKind::Free), &[])?;
    Ok(page)
}

fn encode_pending_entry(key: &[u8], tid: Tid) -> Vec<u8> {
    let mut payload = Vec::with_capacity(10 + key.len());
    payload.extend_from_slice(&(key.len() as u16).to_le_bytes());
    payload.extend_from_slice(key);
    payload.extend_from_slice(&tid.raw().to_le_bytes());
    payload
}

fn decode_pending_entry(payload: &[u8]) -> Result<(Vec<u8>, Tid), IndexError> {
    if payload.len() < 10 {
        return Err(IndexError::Corrupt(
            "GIN pending item is shorter than 10 bytes".into(),
        ));
    }
    let key_len = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
    if key_len + 10 != payload.len() {
        return Err(IndexError::Corrupt(
            "GIN pending item key length does not match its payload".into(),
        ));
    }
    let key = payload[2..2 + key_len].to_vec();
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&payload[2 + key_len..]);
    Ok((key, Tid::new(u64::from_le_bytes(raw))))
}

fn encode_posting(tids: &[Tid]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(tids.len() * 8);
    for tid in tids {
        payload.extend_from_slice(&tid.raw().to_le_bytes());
    }
    payload
}

fn decode_posting(payload: &[u8]) -> Result<Vec<Tid>, IndexError> {
    if payload.len() % 8 != 0 {
        return Err(IndexError::Corrupt(
            "GIN posting payload is not a multiple of eight bytes".into(),
        ));
    }
    Ok(payload
        .chunks_exact(8)
        .map(|chunk| {
            let mut raw = [0u8; 8];
            raw.copy_from_slice(chunk);
            Tid::new(u64::from_le_bytes(raw))
        })
        .collect())
}

/// Entries and page blocks read from the pending list.
type PendingContents = (Vec<(Vec<u8>, Tid)>, Vec<u32>);

/// The number of tuple identifiers one posting page can hold.
fn posting_capacity() -> usize {
    let mut entries = (capacity() - ITEM_ID_SIZE) / 8;
    while crate::layout::item_cost(entries * 8) > capacity() {
        entries -= 1;
    }
    entries
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GinMeta {
    flags: u32,
    pending_head: u32,
    pending_tail: u32,
    pending_count: u64,
}

impl GinMeta {
    fn fastupdate(&self) -> bool {
        self.flags & FLAG_FASTUPDATE != 0
    }

    fn encode(&self) -> [u8; META_LEN] {
        let mut bytes = [0u8; META_LEN];
        bytes[0..4].copy_from_slice(&META_MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.flags.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.pending_head.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.pending_tail.to_le_bytes());
        bytes[20..28].copy_from_slice(&self.pending_count.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != META_LEN {
            return Err(IndexError::Corrupt(format!(
                "GIN metapage payload is {} bytes, expected {META_LEN}",
                bytes.len()
            )));
        }
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != META_MAGIC {
            return Err(IndexError::Corrupt(format!(
                "metapage magic {magic:#010x} is not a GIN metapage"
            )));
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != FORMAT_VERSION {
            return Err(IndexError::Corrupt(format!(
                "unsupported GIN format version {version}"
            )));
        }
        let mut count = [0u8; 8];
        count.copy_from_slice(&bytes[20..28]);
        Ok(Self {
            flags: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            pending_head: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            pending_tail: u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
            pending_count: u64::from_le_bytes(count),
        })
    }

    fn validate(&self, nblocks: u32) -> Result<(), IndexError> {
        if (self.pending_head == INVALID_BLOCK) != (self.pending_tail == INVALID_BLOCK) {
            return Err(IndexError::Corrupt(
                "GIN pending list has only one of its head and tail".into(),
            ));
        }
        if self.pending_head != INVALID_BLOCK && self.pending_head >= nblocks {
            return Err(IndexError::Corrupt(format!(
                "GIN pending head {} is outside the {nblocks}-block relation",
                self.pending_head
            )));
        }
        if self.pending_tail != INVALID_BLOCK && self.pending_tail >= nblocks {
            return Err(IndexError::Corrupt(format!(
                "GIN pending tail {} is outside the {nblocks}-block relation",
                self.pending_tail
            )));
        }
        Ok(())
    }
}

fn read_meta(store: &mut Store) -> Result<GinMeta, IndexError> {
    let page = store.read(META_BLOCK)?;
    if page.special() != PAGE_SIZE as u16 {
        return Err(IndexError::Corrupt(
            "GIN metapage carries a page header".into(),
        ));
    }
    let payload = page
        .get_item(0)
        .map_err(|err| IndexError::Corrupt(format!("GIN metapage item: {err}")))?;
    GinMeta::decode(payload)
}

fn write_meta(store: &mut Store, meta: &GinMeta) -> Result<(), IndexError> {
    let mut page = Page::new();
    page.init();
    page.insert_item(&meta.encode())
        .map_err(|err| IndexError::Corrupt(format!("GIN metapage insert: {err}")))?;
    store.write(META_BLOCK, &mut page)
}

/// A set of tuple identifiers produced by a GIN search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GinBitmap {
    tids: BTreeSet<u64>,
    recheck: bool,
}

impl GinBitmap {
    /// Returns an empty bitmap.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one tuple identifier.
    pub fn insert(&mut self, tid: Tid) {
        self.tids.insert(tid.raw());
    }

    /// Returns `true` when `tid` is present.
    #[must_use]
    pub fn contains(&self, tid: Tid) -> bool {
        self.tids.contains(&tid.raw())
    }

    /// Returns the number of tuple identifiers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tids.len()
    }

    /// Returns `true` when the bitmap is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tids.is_empty()
    }

    /// Returns `true` when the caller must recheck the exact predicate.
    #[must_use]
    pub fn recheck(&self) -> bool {
        self.recheck
    }

    /// Sets the recheck flag.
    pub fn set_recheck(&mut self, recheck: bool) {
        self.recheck = recheck;
    }

    /// Returns the intersection of two bitmaps.
    #[must_use]
    pub fn and(&self, other: &Self) -> Self {
        Self {
            tids: self.tids.intersection(&other.tids).copied().collect(),
            recheck: self.recheck || other.recheck,
        }
    }

    /// Returns the union of two bitmaps.
    #[must_use]
    pub fn or(&self, other: &Self) -> Self {
        Self {
            tids: self.tids.union(&other.tids).copied().collect(),
            recheck: self.recheck || other.recheck,
        }
    }

    /// Returns the tuple identifiers in ascending order.
    #[must_use]
    pub fn to_tids(&self) -> Vec<Tid> {
        self.tids.iter().copied().map(Tid::new).collect()
    }
}

/// A GIN key query with its boolean combination rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GinQuery {
    /// `@>`: every key must be present.
    Contains(Vec<Vec<u8>>),
    /// `<@`: any key may be present.
    ContainedBy(Vec<Vec<u8>>),
    /// `?`: the key must be present.
    Exists(Vec<u8>),
    /// `?|`: any key may be present.
    ExistsAny(Vec<Vec<u8>>),
    /// `?&`: every key must be present.
    ExistsAll(Vec<Vec<u8>>),
    /// `&&`: any key may be present.
    Overlaps(Vec<Vec<u8>>),
}

impl GinQuery {
    fn parts(&self) -> (&[Vec<u8>], bool) {
        match self {
            Self::Contains(keys) | Self::ExistsAll(keys) => (keys, true),
            Self::ContainedBy(keys) | Self::ExistsAny(keys) | Self::Overlaps(keys) => (keys, false),
            Self::Exists(key) => (std::slice::from_ref(key), true),
        }
    }
}

/// A disk-backed GIN index.
pub struct GinIndex {
    pub(crate) store: Store,
    pub(crate) meta: GinMeta,
    pub(crate) entries: BTreeIndex,
}

impl GinIndex {
    /// Creates a new GIN index at `path`.
    ///
    /// `fastupdate` routes inserts through the pending list. The entry tree is
    /// created in the sibling relation `<path>.ginentry`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] when either relation cannot be created.
    pub fn create(path: impl AsRef<Path>, fastupdate: bool) -> Result<Self, IndexError> {
        let path = path.as_ref();
        let mut store = Store::create(path)?;
        if store.alloc()? != META_BLOCK {
            return Err(IndexError::Corrupt("metapage is not block 0".into()));
        }
        let entries = BTreeIndex::create(entry_path(path), true)?;
        let meta = GinMeta {
            flags: if fastupdate { FLAG_FASTUPDATE } else { 0 },
            pending_head: INVALID_BLOCK,
            pending_tail: INVALID_BLOCK,
            pending_count: 0,
        };
        write_meta(&mut store, &meta)?;
        Ok(Self {
            store,
            meta,
            entries,
        })
    }

    /// Opens an existing GIN index at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] on I/O failure and
    /// [`IndexError::Corrupt`] when the metapage is invalid.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let path = path.as_ref();
        let mut store = Store::open(path)?;
        let meta = read_meta(&mut store)?;
        meta.validate(store.nblocks())?;
        let entries = BTreeIndex::open(entry_path(path))?;
        Ok(Self {
            store,
            meta,
            entries,
        })
    }

    /// Returns `true` when inserts go through the pending list.
    #[must_use]
    pub fn fastupdate(&self) -> bool {
        self.meta.fastupdate()
    }

    /// Returns the number of entries currently in the pending list.
    #[must_use]
    pub fn pending_count(&self) -> u64 {
        self.meta.pending_count
    }

    /// Returns entry-tree and posting statistics.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when the
    /// entry tree or a page cannot be read.
    pub fn stats(&mut self) -> Result<GinStats, IndexError> {
        let mut stats = GinStats {
            entry_keys: self.entries.len()?,
            posting_pages: 0,
            pending_entries: self.meta.pending_count,
            pending_pages: 0,
        };
        for block in 1..self.store.nblocks() {
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            match header.kind {
                GinPageKind::Posting => stats.posting_pages += 1,
                GinPageKind::Pending => stats.pending_pages += 1,
                GinPageKind::Free => {}
            }
        }
        Ok(stats)
    }

    /// Inserts one key/tuple pair.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        self.insert_item(&[key.to_vec()], tid)
    }

    /// Inserts a multi-key item: one tuple identifier for every key.
    ///
    /// Returns `true` when at least one key/tuple pair was new.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn insert_item(&mut self, keys: &[Vec<u8>], tid: Tid) -> Result<bool, IndexError> {
        let mut changed = false;
        for key in keys {
            if key.len() > MAX_KEY_SIZE {
                return Err(IndexError::KeyTooLarge {
                    len: key.len(),
                    max: MAX_KEY_SIZE,
                });
            }
            if self.contains(key, tid)? {
                continue;
            }
            if self.meta.fastupdate() {
                self.append_pending(key, tid)?;
            } else {
                self.insert_posting(key, tid)?;
            }
            changed = true;
        }
        if changed {
            write_meta(&mut self.store, &self.meta)?;
        }
        Ok(changed)
    }

    /// Extracts keys with `opclass` and inserts the resulting multi-key item.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] for a malformed document and the same
    /// errors as [`insert_item`](Self::insert_item).
    pub fn insert_document<O: GinOpClass>(
        &mut self,
        opclass: &O,
        document: &[u8],
        tid: Tid,
    ) -> Result<bool, IndexError> {
        let keys = opclass.extract(document)?;
        self.insert_item(&keys, tid)
    }

    fn contains(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        let heads = self.entries.search(key)?;
        for head in heads {
            let block = u32::try_from(head.raw()).map_err(|_| {
                IndexError::Corrupt("GIN posting head is not a block number".into())
            })?;
            let (tids, _) = self.read_posting_chain(block)?;
            if tids.contains(&tid) {
                return Ok(true);
            }
        }
        let (pending, _) = self.read_pending_entries()?;
        Ok(pending
            .iter()
            .any(|(entry_key, entry_tid)| entry_key == key && *entry_tid == tid))
    }

    fn read_posting_chain(&mut self, head: u32) -> Result<(Vec<Tid>, Vec<u32>), IndexError> {
        let mut block = head;
        let mut seen = BTreeSet::new();
        let mut tids = Vec::new();
        let mut blocks = Vec::new();
        loop {
            if !seen.insert(block) {
                return Err(IndexError::Corrupt(format!(
                    "GIN posting chain at block {block} contains a cycle"
                )));
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != GinPageKind::Posting {
                return Err(IndexError::Corrupt(format!(
                    "GIN posting chain reached a {:?} page at block {block}",
                    header.kind
                )));
            }
            let items = read_items(&page)?;
            if items.len() != 1 {
                return Err(IndexError::Corrupt(format!(
                    "GIN posting page {block} has {} items",
                    items.len()
                )));
            }
            let page_tids = decode_posting(&items[0])?;
            if page_tids.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "GIN posting page {block} has {} entries but its header claims {}",
                    page_tids.len(),
                    header.count
                )));
            }
            tids.extend(page_tids);
            blocks.push(block);
            if header.next == INVALID_BLOCK {
                return Ok((tids, blocks));
            }
            block = header.next;
        }
    }

    fn write_posting_chain(
        &mut self,
        head: u32,
        tids: &[Tid],
        blocks: &[u32],
    ) -> Result<(), IndexError> {
        let capacity = posting_capacity();
        let chunk_count = tids.len().div_ceil(capacity);
        if chunk_count == 0 {
            for block in blocks {
                let mut page = free_page()?;
                self.store.write(*block, &mut page)?;
            }
            return Ok(());
        }
        let mut targets: Vec<u32> = blocks.iter().take(chunk_count).copied().collect();
        while targets.len() < chunk_count {
            targets.push(self.store.alloc()?);
        }
        for block in blocks.iter().skip(chunk_count) {
            let mut page = free_page()?;
            self.store.write(*block, &mut page)?;
        }
        if targets[0] != head {
            return Err(IndexError::Corrupt(
                "GIN posting chain does not start at its head".into(),
            ));
        }
        for (position, chunk) in tids.chunks(capacity).enumerate() {
            let mut page = Page::new();
            let header = GinPageHeader {
                kind: GinPageKind::Posting,
                next: targets.get(position + 1).copied().unwrap_or(INVALID_BLOCK),
                count: chunk.len() as u32,
            };
            write_page(&mut page, &header, &[encode_posting(chunk)])?;
            self.store.write(targets[position], &mut page)?;
        }
        Ok(())
    }

    fn insert_posting(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        let heads = self.entries.search(key)?;
        if heads.is_empty() {
            let head = self.store.alloc()?;
            let mut page = Page::new();
            let header = GinPageHeader {
                kind: GinPageKind::Posting,
                next: INVALID_BLOCK,
                count: 1,
            };
            write_page(&mut page, &header, &[encode_posting(&[tid])])?;
            self.store.write(head, &mut page)?;
            if !self.entries.insert(key, Tid::new(u64::from(head)))? {
                return Err(IndexError::Corrupt(
                    "GIN entry tree rejected a new key".into(),
                ));
            }
            return Ok(true);
        }
        if heads.len() > 1 {
            return Err(IndexError::Corrupt(
                "GIN entry tree holds more than one posting head for a key".into(),
            ));
        }
        let head = u32::try_from(heads[0].raw())
            .map_err(|_| IndexError::Corrupt("GIN posting head is not a block number".into()))?;
        let (mut tids, blocks) = self.read_posting_chain(head)?;
        if tids.contains(&tid) {
            return Ok(false);
        }
        tids.push(tid);
        tids.sort_unstable();
        self.write_posting_chain(head, &tids, &blocks)?;
        Ok(true)
    }

    fn append_pending(&mut self, key: &[u8], tid: Tid) -> Result<(), IndexError> {
        let payload = encode_pending_entry(key, tid);
        if self.meta.pending_tail == INVALID_BLOCK {
            let block = self.store.alloc()?;
            let mut page = Page::new();
            let header = GinPageHeader {
                kind: GinPageKind::Pending,
                next: INVALID_BLOCK,
                count: 1,
            };
            write_page(&mut page, &header, &[payload])?;
            self.store.write(block, &mut page)?;
            self.meta.pending_head = block;
            self.meta.pending_tail = block;
        } else {
            let tail = self.meta.pending_tail;
            let mut page = self.store.read(tail)?;
            let mut header = read_header(&page)?;
            if header.kind != GinPageKind::Pending {
                return Err(IndexError::Corrupt(format!(
                    "GIN pending tail {tail} is not a pending page"
                )));
            }
            if page.free_space() >= crate::layout::item_cost(payload.len()) {
                page.insert_item(&payload)
                    .map_err(|err| IndexError::Corrupt(format!("GIN pending insert: {err}")))?;
                header.count += 1;
                write_header(&mut page, &header)?;
                self.store.write(tail, &mut page)?;
            } else {
                let block = self.store.alloc()?;
                let mut new_page = Page::new();
                let new_header = GinPageHeader {
                    kind: GinPageKind::Pending,
                    next: INVALID_BLOCK,
                    count: 1,
                };
                write_page(&mut new_page, &new_header, &[payload])?;
                self.store.write(block, &mut new_page)?;
                header.next = block;
                write_header(&mut page, &header)?;
                self.store.write(tail, &mut page)?;
                self.meta.pending_tail = block;
            }
        }
        self.meta.pending_count += 1;
        Ok(())
    }

    fn read_pending_entries(&mut self) -> Result<PendingContents, IndexError> {
        let mut block = self.meta.pending_head;
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        let mut blocks = Vec::new();
        while block != INVALID_BLOCK {
            if !seen.insert(block) {
                return Err(IndexError::Corrupt(format!(
                    "GIN pending chain at block {block} contains a cycle"
                )));
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != GinPageKind::Pending {
                return Err(IndexError::Corrupt(format!(
                    "GIN pending chain reached a {:?} page at block {block}",
                    header.kind
                )));
            }
            let items = read_items(&page)?;
            if items.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "GIN pending page {block} has {} entries but its header claims {}",
                    items.len(),
                    header.count
                )));
            }
            for item in items {
                entries.push(decode_pending_entry(&item)?);
            }
            blocks.push(block);
            block = header.next;
        }
        Ok((entries, blocks))
    }

    fn free_pending(&mut self, blocks: &[u32]) -> Result<(), IndexError> {
        for block in blocks {
            let mut page = free_page()?;
            self.store.write(*block, &mut page)?;
        }
        self.meta.pending_head = INVALID_BLOCK;
        self.meta.pending_tail = INVALID_BLOCK;
        self.meta.pending_count = 0;
        Ok(())
    }

    /// Folds the pending list into the posting lists and empties it.
    ///
    /// Returns the number of pending entries that were folded.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    pub fn gin_clean_pending_list(&mut self) -> Result<u64, IndexError> {
        let (entries, blocks) = self.read_pending_entries()?;
        let count = entries.len() as u64;
        for (key, tid) in entries {
            self.insert_posting(&key, tid)?;
        }
        self.free_pending(&blocks)?;
        write_meta(&mut self.store, &self.meta)?;
        Ok(count)
    }

    fn bitmap_for_key(&mut self, key: &[u8]) -> Result<GinBitmap, IndexError> {
        let mut bitmap = GinBitmap::new();
        let heads = self.entries.search(key)?;
        for head in heads {
            let block = u32::try_from(head.raw()).map_err(|_| {
                IndexError::Corrupt("GIN posting head is not a block number".into())
            })?;
            let (tids, _) = self.read_posting_chain(block)?;
            for tid in tids {
                bitmap.insert(tid);
            }
        }
        let (pending, _) = self.read_pending_entries()?;
        for (entry_key, tid) in pending {
            if entry_key == key {
                bitmap.insert(tid);
            }
        }
        Ok(bitmap)
    }

    /// Returns the bitmap matching one key.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn search_bitmap_key(&mut self, key: &[u8]) -> Result<GinBitmap, IndexError> {
        if key.len() > MAX_KEY_SIZE {
            return Err(IndexError::KeyTooLarge {
                len: key.len(),
                max: MAX_KEY_SIZE,
            });
        }
        self.bitmap_for_key(key)
    }

    /// Evaluates a key query, combining per-key bitmaps with AND or OR.
    ///
    /// A query with no keys returns an empty bitmap.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn search_bitmap(&mut self, query: &GinQuery) -> Result<GinBitmap, IndexError> {
        let (keys, all) = query.parts();
        let mut result: Option<GinBitmap> = None;
        for key in keys {
            let bitmap = self.search_bitmap_key(key)?;
            result = Some(match result {
                None => bitmap,
                Some(current) => {
                    if all {
                        current.and(&bitmap)
                    } else {
                        current.or(&bitmap)
                    }
                }
            });
        }
        Ok(result.unwrap_or_default())
    }

    /// Searches a bitmap and marks it for exact-predicate rechecking.
    ///
    /// This is the usual entry point for lossy indexes such as trigram
    /// searches: the bitmap is a superset of the true matches and the caller
    /// must re-evaluate the original `LIKE`, `ILIKE`, `SIMILAR TO` or regex
    /// predicate.
    ///
    /// # Errors
    ///
    /// Same as [`search_bitmap`](Self::search_bitmap).
    pub fn search_bitmap_recheck(&mut self, query: &GinQuery) -> Result<GinBitmap, IndexError> {
        let mut bitmap = self.search_bitmap(query)?;
        bitmap.set_recheck(true);
        Ok(bitmap)
    }

    /// Returns every tuple identifier stored for `key`.
    ///
    /// # Errors
    ///
    /// Same as [`search_bitmap_key`](Self::search_bitmap_key).
    pub fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        Ok(self.search_bitmap_key(key)?.to_tids())
    }

    /// Deletes one key/tuple pair.
    ///
    /// The pending list is folded first so the pair is removed from the posting
    /// list even when `fastupdate` is enabled.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        if key.len() > MAX_KEY_SIZE {
            return Err(IndexError::KeyTooLarge {
                len: key.len(),
                max: MAX_KEY_SIZE,
            });
        }
        if self.meta.pending_count > 0 {
            self.gin_clean_pending_list()?;
        }
        let heads = self.entries.search(key)?;
        if heads.is_empty() {
            return Ok(false);
        }
        if heads.len() > 1 {
            return Err(IndexError::Corrupt(
                "GIN entry tree holds more than one posting head for a key".into(),
            ));
        }
        let head = u32::try_from(heads[0].raw())
            .map_err(|_| IndexError::Corrupt("GIN posting head is not a block number".into()))?;
        let (mut tids, blocks) = self.read_posting_chain(head)?;
        let before = tids.len();
        tids.retain(|entry| *entry != tid);
        if tids.len() == before {
            return Ok(false);
        }
        if tids.is_empty() {
            if !self.entries.delete(key, heads[0])? {
                return Err(IndexError::Corrupt(
                    "GIN entry tree lost a key during delete".into(),
                ));
            }
            for block in blocks {
                let mut page = free_page()?;
                self.store.write(block, &mut page)?;
            }
        } else {
            self.write_posting_chain(head, &tids, &blocks)?;
        }
        Ok(true)
    }

    /// Removes every dead tuple identifier from the posting lists.
    ///
    /// The pending list is folded first. Keys whose posting list becomes empty
    /// are removed from the entry tree. Returns the number of removed entries.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    pub fn vacuum(&mut self, dead: &BTreeSet<u64>) -> Result<u64, IndexError> {
        if self.meta.pending_count > 0 {
            self.gin_clean_pending_list()?;
        }
        let end = vec![0xFFu8; MAX_KEY_SIZE];
        let pairs: Vec<(Vec<u8>, Tid)> = self
            .entries
            .range(&[], &end)?
            .collect::<Result<Vec<_>, _>>()?;
        let mut removed = 0u64;
        for (key, head) in pairs {
            let block = u32::try_from(head.raw()).map_err(|_| {
                IndexError::Corrupt("GIN posting head is not a block number".into())
            })?;
            let (tids, blocks) = self.read_posting_chain(block)?;
            let kept: Vec<Tid> = tids
                .iter()
                .copied()
                .filter(|tid| !dead.contains(&tid.raw()))
                .collect();
            removed += (tids.len() - kept.len()) as u64;
            if kept.is_empty() {
                self.entries.delete(&key, head)?;
                for block in blocks {
                    let mut page = free_page()?;
                    self.store.write(block, &mut page)?;
                }
            } else if kept.len() != tids.len() {
                self.write_posting_chain(block, &kept, &blocks)?;
            }
        }
        Ok(removed)
    }

    /// Validates the GIN structure.
    ///
    /// Checks the metapage, pending chain, entry tree, every posting chain
    /// (cycle-free, counts and sorted tuple identifiers), that no page is shared
    /// between chains, and that every main-relation block is reachable or free.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] describing the first violated invariant,
    /// or [`IndexError::Storage`] on I/O failure.
    pub fn check(&mut self) -> Result<(), IndexError> {
        let on_disk = read_meta(&mut self.store)?;
        if on_disk != self.meta {
            return Err(IndexError::Corrupt(
                "GIN metapage differs from in-memory metadata".into(),
            ));
        }
        self.meta.validate(self.store.nblocks())?;
        self.entries.check()?;

        let mut visited = BTreeSet::new();
        let mut block = self.meta.pending_head;
        let mut pending = 0u64;
        let mut steps = 0u32;
        let mut last_pending = INVALID_BLOCK;
        while block != INVALID_BLOCK {
            if !visited.insert(block) {
                return Err(IndexError::Corrupt(format!(
                    "GIN pending block {block} is reachable more than once"
                )));
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != GinPageKind::Pending {
                return Err(IndexError::Corrupt(format!(
                    "GIN pending chain reached a {:?} page at block {block}",
                    header.kind
                )));
            }
            let items = read_items(&page)?;
            if items.len() as u32 != header.count {
                return Err(IndexError::Corrupt(format!(
                    "GIN pending page {block} has {} entries but its header claims {}",
                    items.len(),
                    header.count
                )));
            }
            for item in items {
                decode_pending_entry(&item)?;
                pending += 1;
            }
            last_pending = block;
            block = header.next;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "GIN pending chain contains a cycle".into(),
                ));
            }
        }
        if self.meta.pending_head != INVALID_BLOCK && last_pending != self.meta.pending_tail {
            return Err(IndexError::Corrupt(format!(
                "GIN pending chain ends at block {last_pending} but the metapage claims {}",
                self.meta.pending_tail
            )));
        }
        if pending != self.meta.pending_count {
            return Err(IndexError::Corrupt(format!(
                "GIN pending list holds {pending} entries but the metapage claims {}",
                self.meta.pending_count
            )));
        }

        let end = vec![0xFFu8; MAX_KEY_SIZE];
        let pairs: Vec<(Vec<u8>, Tid)> = self
            .entries
            .range(&[], &end)?
            .collect::<Result<Vec<_>, _>>()?;
        for (key, head) in pairs {
            if key.len() > MAX_KEY_SIZE {
                return Err(IndexError::Corrupt(format!(
                    "GIN entry tree holds a {}-byte key",
                    key.len()
                )));
            }
            let first = u32::try_from(head.raw()).map_err(|_| {
                IndexError::Corrupt("GIN posting head is not a block number".into())
            })?;
            let (tids, blocks) = self.read_posting_chain(first)?;
            let mut previous: Option<Tid> = None;
            for tid in &tids {
                if previous.is_some_and(|value| value >= *tid) {
                    return Err(IndexError::Corrupt(
                        "GIN posting list for a key is not strictly increasing".into(),
                    ));
                }
                previous = Some(*tid);
            }
            for block in blocks {
                if !visited.insert(block) {
                    return Err(IndexError::Corrupt(format!(
                        "GIN posting block {block} is reachable more than once"
                    )));
                }
            }
        }

        for block in 1..self.store.nblocks() {
            if visited.contains(&block) {
                continue;
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != GinPageKind::Free {
                return Err(IndexError::Corrupt(format!(
                    "GIN block {block} is not reachable from the entry tree or pending list"
                )));
            }
        }
        Ok(())
    }
}

impl GinIndex {
    /// Runs the GIN verification and returns a structured report.
    #[must_use]
    pub fn gin_check(&mut self) -> CheckReport {
        let pages = u64::from(self.store.nblocks());
        let mut report = CheckReport::new(pages, 0);
        crate::amcheck::scan_page_errors(&mut self.store, &mut report);
        match self.check() {
            Ok(()) => {
                report.entries = self.count_entries().unwrap_or(0);
            }
            Err(error) => report.push_error(error),
        }
        report
    }

    fn count_entries(&mut self) -> Result<u64, IndexError> {
        let mut total = self.meta.pending_count;
        let end = vec![0xFFu8; MAX_KEY_SIZE];
        let pairs: Vec<(Vec<u8>, Tid)> = self
            .entries
            .range(&[], &end)?
            .collect::<Result<Vec<_>, _>>()?;
        for (_, head) in pairs {
            let block = u32::try_from(head.raw()).map_err(|_| {
                IndexError::Corrupt("GIN posting head is not a block number".into())
            })?;
            total += self.read_posting_chain(block)?.0.len() as u64;
        }
        Ok(total)
    }
}

impl PageInspect for GinIndex {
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
            GinPageKind::Posting => "posting",
            GinPageKind::Pending => "pending",
            GinPageKind::Free => "free",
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
                .map_err(|err| IndexError::Corrupt(format!("GIN metapage item: {err}")))?;
            return Ok(vec![(0, payload.to_vec(), None, FLAG_DIRECTORY)]);
        }
        let header = read_header(&page)?;
        let mut items = Vec::new();
        match header.kind {
            GinPageKind::Posting => {
                if let Ok(payload) = page.get_item(0) {
                    for (position, tid) in decode_posting(payload)?.into_iter().enumerate() {
                        items.push((position as u32, Vec::new(), Some(tid), FLAG_POSTING));
                    }
                }
            }
            GinPageKind::Pending => {
                for (item, payload) in read_items(&page)?.into_iter().enumerate() {
                    let (key, tid) = decode_pending_entry(&payload)?;
                    items.push((item as u32, key, Some(tid), FLAG_PENDING));
                }
            }
            GinPageKind::Free => {}
        }
        Ok(items)
    }

    fn stat(&mut self) -> Result<IndexStat, IndexError> {
        scan_stat(&mut self.store, IndexKind::Gin, 0, 0, |page| {
            let header = read_header(page)?;
            Ok(match header.kind {
                GinPageKind::Posting | GinPageKind::Pending => PageClass::Leaf,
                GinPageKind::Free => PageClass::Free,
            })
        })
    }
}

impl IndexAm for GinIndex {
    fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        GinIndex::insert(self, key, tid)
    }

    fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        GinIndex::search(self, key)
    }

    fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        GinIndex::delete(self, key, tid)
    }

    fn check(&mut self) -> Result<(), IndexError> {
        GinIndex::check(self)
    }

    fn kind(&self) -> IndexKind {
        IndexKind::Gin
    }
}
