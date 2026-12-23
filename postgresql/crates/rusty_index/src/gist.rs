//! The GiST access method.
//!
//! [`GistIndex`] is a balanced, extensible search tree. Internal pages hold
//! downlinks whose keys are the bounding union of everything below them; leaf
//! pages hold compressed keys and heap tuple identifiers. Search descends only
//! into subtrees whose bounding key is consistent with the query and reports a
//! recheck flag for every leaf match because a bounding key can over-approximate
//! the entries it covers.
//!
//! # Tuple format
//!
//! * A **leaf** item is `key_len:u16 | compressed key | tid:u64`.
//! * An **internal** item is `child:u32 | key_len:u16 | compressed key |
//!   unused tid:u64`.
//!
//! Multi-byte fields are little-endian. The key encoding is owned by the
//! [`OpClass`]: the index only calls [`OpClass::compress`] before storing a key
//! and [`OpClass::decompress`] after reading one.
//!
//! # Page header
//!
//! Every page has a 24-byte special-area header with a magic number, a kind
//! (leaf, internal or free), the tree level, sibling links and an item count.
//! [`rusty_storage`] checksums pages on write and verifies them on read.

use std::collections::BTreeSet;
use std::marker::PhantomData;
use std::path::Path;

use rusty_storage::page::{PAGE_HEADER_SIZE, PAGE_SIZE, Page};

use crate::am::{IndexAm, IndexKind};
use crate::amcheck::CheckReport;
use crate::error::IndexError;
use crate::layout::{self, INVALID_BLOCK, InternalEntry, LeafEntry, Separator, item_cost};
use crate::pageinspect::{
    FLAG_DIRECTORY, FLAG_INTERNAL, FLAG_LEAF, IndexItem, IndexStat, PageClass, PageHeaderInfo,
    PageInspect, scan_stat,
};
use crate::stats::GistStats;
use crate::store::Store;
use crate::tid::Tid;

const META_BLOCK: u32 = 0;
const META_MAGIC: u32 = 0x5258_4754;
const FORMAT_VERSION: u32 = 1;
const META_LEN: usize = 24;

const PAGE_MAGIC: u32 = 0x5258_4753;
const HEADER_SIZE: usize = 24;

fn capacity() -> usize {
    PAGE_SIZE - PAGE_HEADER_SIZE - HEADER_SIZE
}

fn used(items: &[Vec<u8>]) -> usize {
    items.iter().map(|item| item_cost(item.len())).sum()
}

fn fits(items: &[Vec<u8>]) -> bool {
    used(items) <= capacity()
}

/// The operator class that gives a GiST index its key semantics.
///
/// A GiST index never interprets a key itself: it asks the opclass for
/// consistency, bounding unions, split decisions and serialisation.
pub trait OpClass {
    /// The in-memory key type.
    type Key: Clone + PartialEq;

    /// Returns `true` when an entry with `key` may match `query`.
    ///
    /// `query` is the raw byte string supplied to
    /// [`GistIndex::search_matches`].
    fn consistent(key: &Self::Key, query: &[u8]) -> bool;

    /// Returns `true` when two keys are structurally the same.
    fn same(left: &Self::Key, right: &Self::Key) -> bool;

    /// Returns the bounding key that covers every key in `keys`.
    ///
    /// `keys` is never empty.
    fn union(keys: &[Self::Key]) -> Self::Key;

    /// Returns the cost of adding `new_key` to a subtree bounded by `key`.
    fn penalty(key: &Self::Key, new_key: &Self::Key) -> f64;

    /// Splits `keys` into two non-empty groups.
    fn picksplit(keys: &[Self::Key]) -> (Vec<Self::Key>, Vec<Self::Key>);

    /// Serialises a key for storage.
    fn compress(key: &Self::Key) -> Vec<u8>;

    /// Deserialises a stored key.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when the bytes are not a valid key.
    fn decompress(bytes: &[u8]) -> Result<Self::Key, IndexError>;

    /// Returns `true` when two keys are semantically equal.
    fn equal(left: &Self::Key, right: &Self::Key) -> bool;

    /// Returns `true` when a leaf match must be rechecked against the heap.
    fn recheck(_key: &Self::Key, _query: &[u8]) -> bool {
        true
    }
}

/// An `int4range`-style range key.
///
/// The lower bound is inclusive. The upper bound is inclusive when
/// `inclusive` is true and exclusive otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeKey {
    /// Lower bound, inclusive.
    pub lower: i32,
    /// Upper bound.
    pub upper: i32,
    /// Whether the upper bound is inclusive.
    pub inclusive: bool,
}

impl RangeKey {
    /// Creates a range.
    #[must_use]
    pub const fn new(lower: i32, upper: i32, inclusive: bool) -> Self {
        Self {
            lower,
            upper,
            inclusive,
        }
    }

    /// Returns `true` when the range is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.lower > self.upper || (self.lower == self.upper && !self.inclusive)
    }

    /// Returns `true` when `value` is inside the range.
    #[must_use]
    pub const fn contains_value(&self, value: i32) -> bool {
        value >= self.lower && (value < self.upper || (self.inclusive && value == self.upper))
    }

    /// Returns `true` when the two ranges overlap.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        i64::from(self.lower) <= other.effective_upper()
            && i64::from(other.lower) <= self.effective_upper()
    }

    /// Returns `true` when `self` contains every point of `other`.
    #[must_use]
    pub fn contains_range(&self, other: &Self) -> bool {
        if other.is_empty() {
            return true;
        }
        if self.is_empty() {
            return false;
        }
        self.lower <= other.lower && self.effective_upper() >= other.effective_upper()
    }

    /// Returns `true` when every point of `self` is below `other`.
    #[must_use]
    pub fn strictly_left_of(&self, other: &Self) -> bool {
        !self.is_empty() && !other.is_empty() && self.effective_upper() < i64::from(other.lower)
    }

    /// Returns `true` when every point of `self` is above `other`.
    #[must_use]
    pub fn strictly_right_of(&self, other: &Self) -> bool {
        !self.is_empty() && !other.is_empty() && i64::from(self.lower) > other.effective_upper()
    }

    fn effective_upper(&self) -> i64 {
        if self.inclusive {
            i64::from(self.upper)
        } else {
            i64::from(self.upper) - 1
        }
    }

    /// Encodes the range as nine bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(9);
        bytes.extend_from_slice(&self.lower.to_le_bytes());
        bytes.extend_from_slice(&self.upper.to_le_bytes());
        bytes.push(u8::from(self.inclusive));
        bytes
    }

    /// Decodes a range from nine bytes.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when the input is not nine bytes or the
    /// inclusive flag is not a boolean.
    pub fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != 9 {
            return Err(IndexError::Corrupt(
                "range key is not nine bytes long".into(),
            ));
        }
        let lower = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let upper = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        match bytes[8] {
            0 => Ok(Self::new(lower, upper, false)),
            1 => Ok(Self::new(lower, upper, true)),
            other => Err(IndexError::Corrupt(format!(
                "range inclusive flag {other} is not a boolean"
            ))),
        }
    }
}

/// The range operators understood by [`RangeOpClass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeOp {
    /// `&&`: ranges overlap.
    Overlaps,
    /// `@>`: the indexed range contains the query range.
    Contains,
    /// `<<`: the indexed range is strictly left of the query range.
    Left,
    /// `>>`: the indexed range is strictly right of the query range.
    Right,
}

impl RangeOp {
    const fn code(self) -> u8 {
        match self {
            Self::Overlaps => b'&',
            Self::Contains => b'@',
            Self::Left => b'<',
            Self::Right => b'>',
        }
    }

    fn from_code(code: u8) -> Result<Self, IndexError> {
        match code {
            b'&' => Ok(Self::Overlaps),
            b'@' => Ok(Self::Contains),
            b'<' => Ok(Self::Left),
            b'>' => Ok(Self::Right),
            other => Err(IndexError::Corrupt(format!(
                "unknown range operator code {other}"
            ))),
        }
    }
}

/// Encodes a range query as one operator byte followed by the range.
#[must_use]
pub fn range_query(op: RangeOp, range: &RangeKey) -> Vec<u8> {
    let mut query = Vec::with_capacity(10);
    query.push(op.code());
    query.extend_from_slice(&range.encode());
    query
}

fn decode_range_query(query: &[u8]) -> Result<(RangeOp, RangeKey), IndexError> {
    if query.len() != 10 {
        return Err(IndexError::Corrupt(
            "range query is not ten bytes long".into(),
        ));
    }
    Ok((
        RangeOp::from_code(query[0])?,
        RangeKey::decode(&query[1..])?,
    ))
}

/// The concrete GiST opclass for [`RangeKey`] values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RangeOpClass;

impl OpClass for RangeOpClass {
    type Key = RangeKey;

    fn consistent(key: &Self::Key, query: &[u8]) -> bool {
        let Ok((op, range)) = decode_range_query(query) else {
            return false;
        };
        match op {
            RangeOp::Overlaps => key.overlaps(&range),
            RangeOp::Contains => key.contains_range(&range),
            RangeOp::Left => !range.is_empty() && i64::from(key.lower) < range.effective_upper(),
            RangeOp::Right => !range.is_empty() && key.effective_upper() > i64::from(range.lower),
        }
    }

    fn same(left: &Self::Key, right: &Self::Key) -> bool {
        left == right
    }

    fn union(keys: &[Self::Key]) -> Self::Key {
        let lower = keys.iter().map(|key| key.lower).min().unwrap_or(0);
        let upper = keys.iter().map(|key| key.upper).max().unwrap_or(0);
        let inclusive = keys.iter().any(|key| key.upper == upper && key.inclusive);
        RangeKey::new(lower, upper, inclusive)
    }

    fn penalty(key: &Self::Key, new_key: &Self::Key) -> f64 {
        if key.contains_range(new_key) {
            return 0.0;
        }
        let union = Self::union(&[*key, *new_key]);
        let old_size = i64::from(key.upper) - i64::from(key.lower) + 1;
        let new_size = i64::from(union.upper) - i64::from(union.lower) + 1;
        (new_size - old_size).max(0) as f64
    }

    fn picksplit(keys: &[Self::Key]) -> (Vec<Self::Key>, Vec<Self::Key>) {
        let mut sorted = keys.to_vec();
        sorted.sort_by_key(|key| (key.lower, key.upper, key.inclusive));
        let middle = sorted.len() / 2;
        let right = sorted.split_off(middle);
        (sorted, right)
    }

    fn compress(key: &Self::Key) -> Vec<u8> {
        key.encode()
    }

    fn decompress(bytes: &[u8]) -> Result<Self::Key, IndexError> {
        RangeKey::decode(bytes)
    }

    fn equal(left: &Self::Key, right: &Self::Key) -> bool {
        left == right
    }

    fn recheck(_key: &Self::Key, query: &[u8]) -> bool {
        matches!(
            decode_range_query(query),
            Ok((RangeOp::Left | RangeOp::Right, _))
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GistPageKind {
    Leaf,
    Internal,
    Free,
}

impl GistPageKind {
    const fn as_u8(self) -> u8 {
        match self {
            Self::Leaf => 1,
            Self::Internal => 2,
            Self::Free => 3,
        }
    }

    fn from_u8(value: u8) -> Result<Self, IndexError> {
        match value {
            1 => Ok(Self::Leaf),
            2 => Ok(Self::Internal),
            3 => Ok(Self::Free),
            other => Err(IndexError::Corrupt(format!(
                "unknown GiST page kind {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GistPageHeader {
    kind: GistPageKind,
    level: u16,
    right: u32,
    left: u32,
    count: u32,
}

impl GistPageHeader {
    const fn new(kind: GistPageKind, level: u16) -> Self {
        Self {
            kind,
            level,
            right: INVALID_BLOCK,
            left: INVALID_BLOCK,
            count: 0,
        }
    }
}

fn write_header(page: &mut Page, header: &GistPageHeader) -> Result<(), IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the GiST header size"
        )));
    }
    let area = &mut page.as_bytes_mut()[special..];
    area[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
    area[4] = header.kind.as_u8();
    area[5] = 0;
    area[6..8].copy_from_slice(&header.level.to_le_bytes());
    area[8..12].copy_from_slice(&header.right.to_le_bytes());
    area[12..16].copy_from_slice(&header.left.to_le_bytes());
    area[16..20].copy_from_slice(&header.count.to_le_bytes());
    area[20..24].copy_from_slice(&0u32.to_le_bytes());
    Ok(())
}

fn read_header(page: &Page) -> Result<GistPageHeader, IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the GiST header size"
        )));
    }
    let area = &page.as_bytes()[special..];
    let magic = u32::from_le_bytes([area[0], area[1], area[2], area[3]]);
    if magic != PAGE_MAGIC {
        return Err(IndexError::Corrupt(format!(
            "page header magic {magic:#010x} is not a GiST page"
        )));
    }
    Ok(GistPageHeader {
        kind: GistPageKind::from_u8(area[4])?,
        level: u16::from_le_bytes([area[6], area[7]]),
        right: u32::from_le_bytes([area[8], area[9], area[10], area[11]]),
        left: u32::from_le_bytes([area[12], area[13], area[14], area[15]]),
        count: u32::from_le_bytes([area[16], area[17], area[18], area[19]]),
    })
}

fn write_page(
    page: &mut Page,
    header: &GistPageHeader,
    items: &[Vec<u8>],
) -> Result<(), IndexError> {
    if !fits(items) {
        return Err(IndexError::Corrupt(
            "page overflow while rebuilding a GiST page".into(),
        ));
    }
    page.init();
    page.set_special((PAGE_SIZE - HEADER_SIZE) as u16);
    page.set_upper((PAGE_SIZE - HEADER_SIZE) as u16);
    for item in items {
        page.insert_item(item)
            .map_err(|err| IndexError::Corrupt(format!("failed to insert GiST item: {err}")))?;
    }
    let mut header = header.clone();
    header.count = items.len() as u32;
    write_header(page, &header)
}

fn init_empty(page: &mut Page, header: &GistPageHeader) -> Result<(), IndexError> {
    write_page(page, header, &[])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GistMeta {
    root: u32,
    level: u32,
    nentries: u64,
}

impl GistMeta {
    fn encode(&self) -> [u8; META_LEN] {
        let mut bytes = [0u8; META_LEN];
        bytes[0..4].copy_from_slice(&META_MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.root.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.level.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.nentries.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != META_LEN {
            return Err(IndexError::Corrupt(format!(
                "GiST metapage payload is {} bytes, expected {META_LEN}",
                bytes.len()
            )));
        }
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != META_MAGIC {
            return Err(IndexError::Corrupt(format!(
                "metapage magic {magic:#010x} is not a GiST metapage"
            )));
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != FORMAT_VERSION {
            return Err(IndexError::Corrupt(format!(
                "unsupported GiST format version {version}"
            )));
        }
        let mut count = [0u8; 8];
        count.copy_from_slice(&bytes[16..24]);
        Ok(Self {
            root: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            level: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            nentries: u64::from_le_bytes(count),
        })
    }
}

fn read_meta(store: &mut Store) -> Result<GistMeta, IndexError> {
    let page = store.read(META_BLOCK)?;
    if page.special() != PAGE_SIZE as u16 {
        return Err(IndexError::Corrupt(
            "GiST metapage carries a page header".into(),
        ));
    }
    let payload = page
        .get_item(0)
        .map_err(|err| IndexError::Corrupt(format!("GiST metapage item: {err}")))?;
    GistMeta::decode(payload)
}

fn write_meta(store: &mut Store, meta: &GistMeta) -> Result<(), IndexError> {
    let mut page = Page::new();
    page.init();
    page.insert_item(&meta.encode())
        .map_err(|err| IndexError::Corrupt(format!("GiST metapage insert: {err}")))?;
    store.write(META_BLOCK, &mut page)
}

/// One GiST search hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GistMatch {
    /// Heap tuple identifier.
    pub tid: Tid,
    /// Whether the heap must recheck the match.
    pub recheck: bool,
}

enum InsertOutcome<K> {
    Done {
        inserted: bool,
        key: K,
    },
    Split {
        inserted: bool,
        left_key: K,
        right: u32,
        right_key: K,
    },
}

impl<K> InsertOutcome<K> {
    fn inserted(&self) -> bool {
        match self {
            Self::Done { inserted, .. } | Self::Split { inserted, .. } => *inserted,
        }
    }
}

struct DeleteOutcome<K> {
    deleted: bool,
    key: Option<K>,
}

/// A disk-backed GiST index parameterised by an [`OpClass`].
pub struct GistIndex<O: OpClass> {
    pub(crate) store: Store,
    pub(crate) meta: GistMeta,
    _opclass: PhantomData<O>,
}

impl<O: OpClass> GistIndex<O> {
    /// Creates a new, empty GiST index at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] when the relation cannot be created.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let mut store = Store::create(path)?;
        if store.alloc()? != META_BLOCK {
            return Err(IndexError::Corrupt("metapage is not block 0".into()));
        }
        let root = store.alloc()?;
        let mut page = Page::new();
        init_empty(&mut page, &GistPageHeader::new(GistPageKind::Leaf, 0))?;
        store.write(root, &mut page)?;
        let meta = GistMeta {
            root,
            level: 0,
            nentries: 0,
        };
        write_meta(&mut store, &meta)?;
        Ok(Self {
            store,
            meta,
            _opclass: PhantomData,
        })
    }

    /// Opens an existing GiST index at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] on I/O failure and
    /// [`IndexError::Corrupt`] when the metapage is invalid.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let mut store = Store::open(path)?;
        let meta = read_meta(&mut store)?;
        if meta.root == INVALID_BLOCK || meta.root >= store.nblocks() {
            return Err(IndexError::Corrupt(format!(
                "GiST root {} is outside the {}-block relation",
                meta.root,
                store.nblocks()
            )));
        }
        if meta.level > u32::from(u16::MAX) {
            return Err(IndexError::Corrupt(
                "GiST level exceeds the page-header limit".into(),
            ));
        }
        Ok(Self {
            store,
            meta,
            _opclass: PhantomData,
        })
    }

    /// Returns the tree level (a leaf root is level zero).
    #[must_use]
    pub fn level(&self) -> u32 {
        self.meta.level
    }

    #[cfg(test)]
    pub(crate) fn root_block(&self) -> u32 {
        self.meta.root
    }

    /// Returns the number of stored entries.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.meta.nentries
    }

    /// Returns `true` when the index holds no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.meta.nentries == 0
    }

    /// Returns page, entry and fanout statistics.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when a page
    /// cannot be read.
    pub fn stats(&mut self) -> Result<GistStats, IndexError> {
        let mut internal_pages = 0u64;
        let mut children = 0u64;
        for block in 1..self.store.nblocks() {
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind == GistPageKind::Internal {
                internal_pages += 1;
                children += page.item_count() as u64;
            }
        }
        Ok(GistStats {
            pages: u64::from(self.store.nblocks()),
            entries: self.meta.nentries,
            average_fanout: if internal_pages == 0 {
                0.0
            } else {
                children as f64 / internal_pages as f64
            },
            depth: self.meta.level,
        })
    }

    /// Inserts a typed key and tuple identifier.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    pub fn insert_key(&mut self, key: &O::Key, tid: Tid) -> Result<bool, IndexError> {
        let outcome = self.insert_at(self.meta.root, key, tid)?;
        let inserted = outcome.inserted();
        if let InsertOutcome::Split {
            left_key,
            right,
            right_key,
            ..
        } = outcome
        {
            let new_level = self
                .meta
                .level
                .checked_add(1)
                .filter(|level| *level <= u32::from(u16::MAX))
                .ok_or_else(|| IndexError::Corrupt("GiST is too deep".into()))?;
            let new_root = self.store.alloc()?;
            let items = vec![
                self.encode_internal(self.meta.root, &left_key),
                self.encode_internal(right, &right_key),
            ];
            let header = GistPageHeader::new(GistPageKind::Internal, new_level as u16);
            let mut page = Page::new();
            write_page(&mut page, &header, &items)?;
            self.store.write(new_root, &mut page)?;
            self.meta.root = new_root;
            self.meta.level = new_level;
        }
        if inserted {
            self.meta.nentries += 1;
        }
        write_meta(&mut self.store, &self.meta)?;
        Ok(inserted)
    }

    fn encode_internal(&self, child: u32, key: &O::Key) -> Vec<u8> {
        layout::encode_internal(
            child,
            &Separator {
                key: O::compress(key),
                tid: Tid::new(0),
            },
        )
    }

    fn decode_internal(&self, entry: &InternalEntry) -> Result<(u32, O::Key), IndexError> {
        Ok((entry.child, O::decompress(&entry.high.key)?))
    }

    fn insert_at(
        &mut self,
        block: u32,
        key: &O::Key,
        tid: Tid,
    ) -> Result<InsertOutcome<O::Key>, IndexError> {
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        match header.kind {
            GistPageKind::Leaf => self.insert_leaf(block, page, header, key, tid),
            GistPageKind::Internal => self.insert_internal(block, page, header, key, tid),
            GistPageKind::Free => Err(IndexError::Corrupt(format!(
                "GiST insert reached free block {block}"
            ))),
        }
    }

    fn insert_leaf(
        &mut self,
        block: u32,
        mut page: Page,
        header: GistPageHeader,
        key: &O::Key,
        tid: Tid,
    ) -> Result<InsertOutcome<O::Key>, IndexError> {
        let mut entries = self.read_leaf_entries(&page)?;
        if entries
            .iter()
            .any(|(entry_key, entry_tid)| O::equal(entry_key, key) && *entry_tid == tid)
        {
            return Ok(InsertOutcome::Done {
                inserted: false,
                key: O::union(
                    &entries
                        .iter()
                        .map(|(key, _)| key.clone())
                        .collect::<Vec<_>>(),
                ),
            });
        }
        entries.push((key.clone(), tid));
        let items = self.encode_leaf_entries(&entries);
        if fits(&items) {
            write_page(&mut page, &header, &items)?;
            self.store.write(block, &mut page)?;
            Ok(InsertOutcome::Done {
                inserted: true,
                key: O::union(&keys_of(&entries)),
            })
        } else {
            self.split_leaf(block, &header, entries)
        }
    }

    fn split_leaf(
        &mut self,
        block: u32,
        header: &GistPageHeader,
        entries: Vec<(O::Key, Tid)>,
    ) -> Result<InsertOutcome<O::Key>, IndexError> {
        let (left, right) = split_by_picksplit::<O, _>(&entries, |(key, _)| key.clone())?;
        let left_key = O::union(&keys_of(&left));
        let right_key = O::union(&keys_of(&right));
        let right_block = self.store.alloc()?;
        let left_header = GistPageHeader {
            kind: GistPageKind::Leaf,
            level: header.level,
            right: right_block,
            left: header.left,
            count: 0,
        };
        let right_header = GistPageHeader {
            kind: GistPageKind::Leaf,
            level: header.level,
            right: header.right,
            left: block,
            count: 0,
        };
        let mut left_page = Page::new();
        write_page(
            &mut left_page,
            &left_header,
            &self.encode_leaf_entries(&left),
        )?;
        self.store.write(block, &mut left_page)?;
        let mut right_page = Page::new();
        write_page(
            &mut right_page,
            &right_header,
            &self.encode_leaf_entries(&right),
        )?;
        self.store.write(right_block, &mut right_page)?;
        if header.right != INVALID_BLOCK {
            self.set_left_link(header.right, right_block)?;
        }
        Ok(InsertOutcome::Split {
            inserted: true,
            left_key,
            right: right_block,
            right_key,
        })
    }

    fn insert_internal(
        &mut self,
        block: u32,
        mut page: Page,
        header: GistPageHeader,
        key: &O::Key,
        tid: Tid,
    ) -> Result<InsertOutcome<O::Key>, IndexError> {
        let mut entries = self.read_internal_entries(&page)?;
        if entries.is_empty() {
            return Err(IndexError::Corrupt(format!(
                "GiST internal page {block} has no downlinks"
            )));
        }
        let position = entries
            .iter()
            .enumerate()
            .min_by(
                |(left_pos, (left_block, left_key)), (right_pos, (right_block, right_key))| {
                    O::penalty(left_key, key)
                        .total_cmp(&O::penalty(right_key, key))
                        .then_with(|| left_block.cmp(right_block))
                        .then_with(|| left_pos.cmp(right_pos))
                },
            )
            .map(|(position, _)| position)
            .unwrap_or(0);
        let child = entries[position].0;
        let outcome = self.insert_at(child, key, tid)?;
        let inserted = outcome.inserted();
        match outcome {
            InsertOutcome::Done { key, .. } => entries[position].1 = key,
            InsertOutcome::Split {
                left_key,
                right,
                right_key,
                ..
            } => {
                entries[position].1 = left_key;
                entries.insert(position + 1, (right, right_key));
            }
        }
        let items: Vec<Vec<u8>> = entries
            .iter()
            .map(|(child, key)| self.encode_internal(*child, key))
            .collect();
        if fits(&items) {
            write_page(&mut page, &header, &items)?;
            self.store.write(block, &mut page)?;
            Ok(InsertOutcome::Done {
                inserted,
                key: O::union(
                    &entries
                        .iter()
                        .map(|(_, key)| key.clone())
                        .collect::<Vec<_>>(),
                ),
            })
        } else {
            self.split_internal(block, &header, entries, inserted)
        }
    }

    fn split_internal(
        &mut self,
        block: u32,
        header: &GistPageHeader,
        entries: Vec<(u32, O::Key)>,
        inserted: bool,
    ) -> Result<InsertOutcome<O::Key>, IndexError> {
        let (left, right) = split_by_picksplit::<O, _>(&entries, |(_, key)| key.clone())?;
        let left_key = O::union(&left.iter().map(|(_, key)| key.clone()).collect::<Vec<_>>());
        let right_key = O::union(&right.iter().map(|(_, key)| key.clone()).collect::<Vec<_>>());
        let right_block = self.store.alloc()?;
        let left_header = GistPageHeader {
            kind: GistPageKind::Internal,
            level: header.level,
            right: right_block,
            left: header.left,
            count: 0,
        };
        let right_header = GistPageHeader {
            kind: GistPageKind::Internal,
            level: header.level,
            right: header.right,
            left: block,
            count: 0,
        };
        let left_items: Vec<Vec<u8>> = left
            .iter()
            .map(|(child, key)| self.encode_internal(*child, key))
            .collect();
        let right_items: Vec<Vec<u8>> = right
            .iter()
            .map(|(child, key)| self.encode_internal(*child, key))
            .collect();
        let mut left_page = Page::new();
        write_page(&mut left_page, &left_header, &left_items)?;
        self.store.write(block, &mut left_page)?;
        let mut right_page = Page::new();
        write_page(&mut right_page, &right_header, &right_items)?;
        self.store.write(right_block, &mut right_page)?;
        if header.right != INVALID_BLOCK {
            self.set_left_link(header.right, right_block)?;
        }
        Ok(InsertOutcome::Split {
            inserted,
            left_key,
            right: right_block,
            right_key,
        })
    }

    fn set_left_link(&mut self, block: u32, left: u32) -> Result<(), IndexError> {
        let mut page = self.store.read(block)?;
        let mut header = read_header(&page)?;
        header.left = left;
        write_header(&mut page, &header)?;
        self.store.write(block, &mut page)
    }

    fn read_leaf_entries(&self, page: &Page) -> Result<Vec<(O::Key, Tid)>, IndexError> {
        let mut entries = Vec::with_capacity(page.item_count());
        for index in 0..page.item_count() {
            let payload = page
                .get_item(index)
                .map_err(|err| IndexError::Corrupt(format!("GiST leaf item {index}: {err}")))?;
            let entry: LeafEntry = layout::decode_leaf(payload)?;
            entries.push((O::decompress(&entry.key)?, entry.tid));
        }
        Ok(entries)
    }

    fn read_internal_entries(&self, page: &Page) -> Result<Vec<(u32, O::Key)>, IndexError> {
        let mut entries = Vec::with_capacity(page.item_count());
        for index in 0..page.item_count() {
            let payload = page
                .get_item(index)
                .map_err(|err| IndexError::Corrupt(format!("GiST internal item {index}: {err}")))?;
            let entry = layout::decode_internal(payload)?;
            entries.push(self.decode_internal(&entry)?);
        }
        Ok(entries)
    }

    fn encode_leaf_entries(&self, entries: &[(O::Key, Tid)]) -> Vec<Vec<u8>> {
        entries
            .iter()
            .map(|(key, tid)| layout::encode_leaf(&O::compress(key), *tid))
            .collect()
    }

    /// Searches for entries consistent with the raw query bytes.
    ///
    /// Every hit carries a recheck flag supplied by the opclass.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    pub fn search_matches(&mut self, query: &[u8]) -> Result<Vec<GistMatch>, IndexError> {
        let mut matches = Vec::new();
        self.search_at(self.meta.root, self.meta.level as u16, query, &mut matches)?;
        Ok(matches)
    }

    fn search_at(
        &mut self,
        block: u32,
        expected_level: u16,
        query: &[u8],
        matches: &mut Vec<GistMatch>,
    ) -> Result<(), IndexError> {
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        if header.level != expected_level {
            return Err(IndexError::Corrupt(format!(
                "GiST block {block} has level {} but {expected_level} was expected",
                header.level
            )));
        }
        match header.kind {
            GistPageKind::Leaf => {
                for (key, tid) in self.read_leaf_entries(&page)? {
                    if O::consistent(&key, query) {
                        matches.push(GistMatch {
                            tid,
                            recheck: O::recheck(&key, query),
                        });
                    }
                }
                Ok(())
            }
            GistPageKind::Internal => {
                let child_level = expected_level.checked_sub(1).ok_or_else(|| {
                    IndexError::Corrupt(format!("GiST internal block {block} is at level 0"))
                })?;
                let entries = self.read_internal_entries(&page)?;
                for (child, key) in entries {
                    if O::consistent(&key, query) {
                        self.search_at(child, child_level, query, matches)?;
                    }
                }
                Ok(())
            }
            GistPageKind::Free => Err(IndexError::Corrupt(format!(
                "GiST search reached free block {block}"
            ))),
        }
    }

    /// Deletes one typed key/tuple pair.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    pub fn delete_key(&mut self, key: &O::Key, tid: Tid) -> Result<bool, IndexError> {
        let outcome = self.delete_at(self.meta.root, key, tid)?;
        let deleted = outcome.deleted;
        if outcome.key.is_none() || self.meta.level > 0 {
            self.collapse_root(outcome.key.is_none())?;
        }
        if deleted {
            self.meta.nentries = self.meta.nentries.saturating_sub(1);
        }
        write_meta(&mut self.store, &self.meta)?;
        Ok(deleted)
    }

    fn delete_at(
        &mut self,
        block: u32,
        key: &O::Key,
        tid: Tid,
    ) -> Result<DeleteOutcome<O::Key>, IndexError> {
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        match header.kind {
            GistPageKind::Leaf => self.delete_leaf(block, page, header, key, tid),
            GistPageKind::Internal => self.delete_internal(block, page, header, key, tid),
            GistPageKind::Free => Err(IndexError::Corrupt(format!(
                "GiST delete reached free block {block}"
            ))),
        }
    }

    fn delete_leaf(
        &mut self,
        block: u32,
        mut page: Page,
        header: GistPageHeader,
        key: &O::Key,
        tid: Tid,
    ) -> Result<DeleteOutcome<O::Key>, IndexError> {
        let mut entries = self.read_leaf_entries(&page)?;
        let position = entries
            .iter()
            .position(|(entry_key, entry_tid)| O::equal(entry_key, key) && *entry_tid == tid);
        let Some(position) = position else {
            return Ok(DeleteOutcome {
                deleted: false,
                key: Some(O::union(&keys_of(&entries))),
            });
        };
        entries.remove(position);
        if entries.is_empty() {
            write_page(&mut page, &header, &[])?;
            self.store.write(block, &mut page)?;
            return Ok(DeleteOutcome {
                deleted: true,
                key: None,
            });
        }
        let items = self.encode_leaf_entries(&entries);
        write_page(&mut page, &header, &items)?;
        self.store.write(block, &mut page)?;
        Ok(DeleteOutcome {
            deleted: true,
            key: Some(O::union(&keys_of(&entries))),
        })
    }

    fn delete_internal(
        &mut self,
        block: u32,
        mut page: Page,
        header: GistPageHeader,
        key: &O::Key,
        tid: Tid,
    ) -> Result<DeleteOutcome<O::Key>, IndexError> {
        let mut entries = self.read_internal_entries(&page)?;
        let mut deleted = false;
        let mut position = 0usize;
        while position < entries.len() {
            if deleted {
                position += 1;
                continue;
            }
            let (child, _) = entries[position];
            let outcome = self.delete_at(child, key, tid)?;
            deleted = outcome.deleted;
            match outcome.key {
                Some(child_key) => {
                    entries[position].1 = child_key;
                    position += 1;
                }
                None => {
                    let mut free = Page::new();
                    init_empty(&mut free, &GistPageHeader::new(GistPageKind::Free, 0))?;
                    self.store.write(child, &mut free)?;
                    entries.remove(position);
                }
            }
        }
        if entries.is_empty() {
            write_page(&mut page, &header, &[])?;
            self.store.write(block, &mut page)?;
            return Ok(DeleteOutcome { deleted, key: None });
        }
        let items: Vec<Vec<u8>> = entries
            .iter()
            .map(|(child, key)| self.encode_internal(*child, key))
            .collect();
        write_page(&mut page, &header, &items)?;
        self.store.write(block, &mut page)?;
        Ok(DeleteOutcome {
            deleted,
            key: Some(O::union(
                &entries
                    .iter()
                    .map(|(_, key)| key.clone())
                    .collect::<Vec<_>>(),
            )),
        })
    }

    fn collapse_root(&mut self, reset: bool) -> Result<(), IndexError> {
        if reset {
            let root = self.meta.root;
            let mut page = Page::new();
            init_empty(&mut page, &GistPageHeader::new(GistPageKind::Leaf, 0))?;
            self.store.write(root, &mut page)?;
            self.meta.level = 0;
            return Ok(());
        }
        loop {
            if self.meta.level == 0 {
                return Ok(());
            }
            let page = self.store.read(self.meta.root)?;
            let header = read_header(&page)?;
            if header.kind != GistPageKind::Internal {
                return Err(IndexError::Corrupt(
                    "GiST root kind does not match its level".into(),
                ));
            }
            let entries = self.read_internal_entries(&page)?;
            if entries.len() != 1 {
                return Ok(());
            }
            let child = entries[0].0;
            let root = self.meta.root;
            let mut free = Page::new();
            init_empty(&mut free, &GistPageHeader::new(GistPageKind::Free, 0))?;
            self.store.write(root, &mut free)?;
            self.meta.root = child;
            self.meta.level -= 1;
        }
    }

    /// Validates every structural invariant of the GiST index.
    ///
    /// Checks the metapage, levels, downlink unions, leaf/tuple uniqueness,
    /// sibling links, reachability, cycles and entry counts.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] describing the first violated invariant,
    /// or [`IndexError::Storage`] on I/O failure.
    pub fn check(&mut self) -> Result<(), IndexError> {
        let on_disk = read_meta(&mut self.store)?;
        if on_disk != self.meta {
            return Err(IndexError::Corrupt(
                "GiST metapage differs from in-memory metadata".into(),
            ));
        }
        if self.meta.root == INVALID_BLOCK || self.meta.root >= self.store.nblocks() {
            return Err(IndexError::Corrupt(format!(
                "GiST root {} is outside the relation",
                self.meta.root
            )));
        }
        if self.meta.level > u32::from(u16::MAX) {
            return Err(IndexError::Corrupt(
                "GiST metadata level is too large".into(),
            ));
        }
        let mut visited = BTreeSet::new();
        let mut leaves = Vec::new();
        let mut total = 0u64;
        self.check_node(
            self.meta.root,
            self.meta.level as u16,
            &mut visited,
            &mut leaves,
            &mut total,
        )?;
        if leaves.is_empty() {
            return Err(IndexError::Corrupt("GiST tree has no leaves".into()));
        }
        let mut previous = INVALID_BLOCK;
        let mut current = leaves[0];
        let mut steps = 0u32;
        let mut chain = Vec::new();
        while current != INVALID_BLOCK {
            let page = self.store.read(current)?;
            let header = read_header(&page)?;
            if header.kind != GistPageKind::Leaf {
                return Err(IndexError::Corrupt(format!(
                    "GiST block {current} on the leaf chain is not a leaf"
                )));
            }
            if header.left != previous {
                return Err(IndexError::Corrupt(format!(
                    "GiST block {current} has left link {} but its predecessor is {previous}",
                    header.left
                )));
            }
            chain.push(current);
            previous = current;
            current = header.right;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "GiST leaf sibling chain contains a cycle".into(),
                ));
            }
        }
        if chain != leaves {
            return Err(IndexError::Corrupt(
                "GiST leaf sibling chain does not match the tree traversal".into(),
            ));
        }
        if total != self.meta.nentries {
            return Err(IndexError::Corrupt(format!(
                "GiST tree holds {total} entries but the metapage claims {}",
                self.meta.nentries
            )));
        }
        for block in 1..self.store.nblocks() {
            if visited.contains(&block) {
                continue;
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != GistPageKind::Free {
                return Err(IndexError::Corrupt(format!(
                    "GiST block {block} is not reachable from the root"
                )));
            }
        }
        Ok(())
    }

    fn check_node(
        &mut self,
        block: u32,
        expected_level: u16,
        visited: &mut BTreeSet<u32>,
        leaves: &mut Vec<u32>,
        total: &mut u64,
    ) -> Result<O::Key, IndexError> {
        if block >= self.store.nblocks() {
            return Err(IndexError::Corrupt(format!(
                "GiST child block {block} is outside the relation"
            )));
        }
        if !visited.insert(block) {
            return Err(IndexError::Corrupt(format!(
                "GiST block {block} is reachable more than once"
            )));
        }
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        if header.level != expected_level {
            return Err(IndexError::Corrupt(format!(
                "GiST block {block} has level {} but {expected_level} was expected",
                header.level
            )));
        }
        if header.kind == GistPageKind::Leaf && expected_level != 0 {
            return Err(IndexError::Corrupt(format!(
                "GiST leaf block {block} is at level {expected_level}"
            )));
        }
        if header.kind == GistPageKind::Internal && expected_level == 0 {
            return Err(IndexError::Corrupt(format!(
                "GiST internal block {block} is at level 0"
            )));
        }
        match header.kind {
            GistPageKind::Leaf => {
                leaves.push(block);
                let entries = self.read_leaf_entries(&page)?;
                let mut keys = Vec::with_capacity(entries.len());
                for (position, (key, tid)) in entries.iter().enumerate() {
                    if entries[..position]
                        .iter()
                        .any(|(other_key, other_tid)| O::equal(other_key, key) && other_tid == tid)
                    {
                        return Err(IndexError::Corrupt(format!(
                            "GiST leaf {block} repeats a key/tuple pair"
                        )));
                    }
                    keys.push(key.clone());
                }
                *total += entries.len() as u64;
                Ok(O::union(&keys))
            }
            GistPageKind::Internal => {
                let entries = self.read_internal_entries(&page)?;
                if entries.is_empty() {
                    return Err(IndexError::Corrupt(format!(
                        "GiST internal page {block} has no downlinks"
                    )));
                }
                let child_level = expected_level.checked_sub(1).ok_or_else(|| {
                    IndexError::Corrupt(format!("GiST internal page {block} is at level 0"))
                })?;
                let mut keys = Vec::with_capacity(entries.len());
                for (child, key) in entries {
                    let child_key = self.check_node(child, child_level, visited, leaves, total)?;
                    if !O::same(&child_key, &key) {
                        return Err(IndexError::Corrupt(format!(
                            "GiST downlink in {block} does not match child {child} union"
                        )));
                    }
                    keys.push(key);
                }
                Ok(O::union(&keys))
            }
            GistPageKind::Free => Err(IndexError::Corrupt(format!(
                "GiST block {block} is marked free but reachable from the root"
            ))),
        }
    }
}

impl<O: OpClass> GistIndex<O> {
    /// Runs the GiST verification and returns a structured report.
    #[must_use]
    pub fn gist_check(&mut self) -> CheckReport {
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

impl<O: OpClass> PageInspect for GistIndex<O> {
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
            GistPageKind::Leaf => "leaf",
            GistPageKind::Internal => "internal",
            GistPageKind::Free => "free",
        };
        let mut info = PageHeaderInfo::new(block, kind, page.item_count() as u32, &page);
        info.level = Some(header.level);
        info.left = Some(header.left);
        info.right = Some(header.right);
        Ok(info)
    }

    fn index_items(&mut self, block: u32) -> Result<Vec<IndexItem>, IndexError> {
        let page = self.store.read(block)?;
        if block == 0 {
            let payload = page
                .get_item(0)
                .map_err(|err| IndexError::Corrupt(format!("GiST metapage item: {err}")))?;
            return Ok(vec![(0, payload.to_vec(), None, FLAG_DIRECTORY)]);
        }
        let header = read_header(&page)?;
        let mut items = Vec::new();
        match header.kind {
            GistPageKind::Leaf => {
                for item in 0..page.item_count() {
                    let payload = page.get_item(item).map_err(|err| {
                        IndexError::Corrupt(format!("GiST leaf item {item}: {err}"))
                    })?;
                    let entry = layout::decode_leaf(payload)?;
                    items.push((item as u32, entry.key, Some(entry.tid), FLAG_LEAF));
                }
            }
            GistPageKind::Internal => {
                for item in 0..page.item_count() {
                    let payload = page.get_item(item).map_err(|err| {
                        IndexError::Corrupt(format!("GiST internal item {item}: {err}"))
                    })?;
                    let entry = layout::decode_internal(payload)?;
                    items.push((
                        item as u32,
                        entry.high.key,
                        Some(entry.high.tid),
                        FLAG_INTERNAL,
                    ));
                }
            }
            GistPageKind::Free => {}
        }
        Ok(items)
    }

    fn stat(&mut self) -> Result<IndexStat, IndexError> {
        let root = self.meta.root;
        let level = self.meta.level;
        scan_stat(&mut self.store, IndexKind::Gist, root, level, |page| {
            let header = read_header(page)?;
            Ok(match header.kind {
                GistPageKind::Leaf => PageClass::Leaf,
                GistPageKind::Internal => PageClass::Internal,
                GistPageKind::Free => PageClass::Free,
            })
        })
    }
}

impl<O: OpClass> IndexAm for GistIndex<O> {
    fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        let key = O::decompress(key)?;
        GistIndex::insert_key(self, &key, tid)
    }

    fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        Ok(self
            .search_matches(key)?
            .into_iter()
            .map(|matched| matched.tid)
            .collect())
    }

    fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        let key = O::decompress(key)?;
        GistIndex::delete_key(self, &key, tid)
    }

    fn check(&mut self) -> Result<(), IndexError> {
        GistIndex::check(self)
    }

    fn kind(&self) -> IndexKind {
        IndexKind::Gist
    }
}

fn keys_of<K: Clone>(entries: &[(K, Tid)]) -> Vec<K> {
    entries.iter().map(|(key, _)| key.clone()).collect()
}

fn split_by_picksplit<O: OpClass, T: Clone>(
    entries: &[T],
    key_of: impl Fn(&T) -> O::Key,
) -> Result<(Vec<T>, Vec<T>), IndexError> {
    if entries.len() < 2 {
        return Err(IndexError::Corrupt(
            "GiST cannot split fewer than two entries".into(),
        ));
    }
    let keys: Vec<O::Key> = entries.iter().map(&key_of).collect();
    let (mut left_keys, right_keys) = O::picksplit(&keys);
    if !left_keys.is_empty() && !right_keys.is_empty() {
        let mut left = Vec::new();
        let mut right = Vec::new();
        for entry in entries {
            let key = key_of(entry);
            if let Some(position) = left_keys
                .iter()
                .position(|left_key| O::same(left_key, &key))
            {
                left_keys.remove(position);
                left.push(entry.clone());
            } else {
                right.push(entry.clone());
            }
        }
        if !left.is_empty() && !right.is_empty() {
            return Ok((left, right));
        }
    }
    let middle = entries.len() / 2;
    Ok((entries[..middle].to_vec(), entries[middle..].to_vec()))
}
