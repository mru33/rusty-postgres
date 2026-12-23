//! The SP-GiST access method.
//!
//! [`SpGistIndex`] is a space-partitioned search tree. Inner nodes carry a
//! prefix key and four child pointers (the quadrants of a quadtree); leaves are
//! chained pages holding key/tuple entries. A leaf chain turns into an inner
//! node when the opclass can distribute its keys over at least two quadrants,
//! so the root always stays at the same block.
//!
//! # Tuple format
//!
//! * A **leaf** item is `key_len:u16 | encoded key | tid:u64`.
//! * An **inner** page has one item: `key_len:u16 | encoded prefix |
//!   child0:u32 | child1:u32 | child2:u32 | child3:u32`.
//!
//! Children equal to [`INVALID_BLOCK`](crate::layout::INVALID_BLOCK) are empty.
//! Multi-byte fields are little-endian.
//!
//! # Page header
//!
//! Every page has a 24-byte special-area header with a magic number, a kind,
//! the depth from the root, the leaf-chain link and an item count.

use std::collections::BTreeSet;
use std::marker::PhantomData;
use std::path::Path;

use rusty_storage::page::{PAGE_HEADER_SIZE, PAGE_SIZE, Page};

use crate::am::{IndexAm, IndexKind};
use crate::amcheck::CheckReport;
use crate::error::IndexError;
use crate::index::MAX_KEY_SIZE;
use crate::layout::{self, INVALID_BLOCK, item_cost};
use crate::pageinspect::{
    FLAG_DIRECTORY, FLAG_INTERNAL, FLAG_LEAF, IndexItem, IndexStat, PageClass, PageHeaderInfo,
    PageInspect, scan_stat,
};
use crate::stats::SpGistStats;
use crate::store::Store;
use crate::tid::Tid;

const META_BLOCK: u32 = 0;
const META_MAGIC: u32 = 0x5258_534D;
const FORMAT_VERSION: u32 = 1;
const META_LEN: usize = 24;

const PAGE_MAGIC: u32 = 0x5258_5350;
const HEADER_SIZE: usize = 24;
const SPLIT_THRESHOLD: usize = 24;

/// Entries and page blocks read from one leaf chain.
type LeafContents<K> = (Vec<(K, Tid)>, Vec<u32>);

fn capacity() -> usize {
    PAGE_SIZE - PAGE_HEADER_SIZE - HEADER_SIZE
}

/// A key that SP-GiST can serialise into a page.
pub trait SpGistKey: Clone + PartialEq {
    /// Serialises the key.
    fn encode(&self) -> Vec<u8>;

    /// Deserialises a key.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when the bytes are not a valid key.
    fn decode(bytes: &[u8]) -> Result<Self, IndexError>
    where
        Self: Sized;
}

/// The result of a four-way split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpGistSplit<K> {
    /// Bounding prefix of every key in the split.
    pub prefix: K,
    /// Keys in each quadrant; a quadrant may be empty.
    pub groups: [Vec<K>; 4],
}

/// The operator class that gives an SP-GiST index its key semantics.
pub trait SpGistOpClass {
    /// The in-memory key type.
    type Key: SpGistKey;

    /// Returns the quadrant (0 to 3) `key` belongs to under `prefix`.
    fn choose(prefix: &Self::Key, key: &Self::Key) -> u8;

    /// Splits `keys` into a bounding prefix and four quadrant groups.
    fn picksplit(keys: &[Self::Key]) -> SpGistSplit<Self::Key>;

    /// Returns `true` when `quadrant` under `prefix` may contain a query match.
    fn inner_consistent(prefix: &Self::Key, quadrant: u8, query: &[u8]) -> bool;

    /// Returns `true` when a leaf `key` matches `query`.
    fn leaf_consistent(key: &Self::Key, query: &[u8]) -> bool;
}

/// A 2-D axis-aligned box; a point is a box with equal corners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointBoxKey {
    /// Minimum x coordinate.
    pub min_x: i32,
    /// Minimum y coordinate.
    pub min_y: i32,
    /// Maximum x coordinate.
    pub max_x: i32,
    /// Maximum y coordinate.
    pub max_y: i32,
}

impl PointBoxKey {
    /// Creates a point.
    #[must_use]
    pub const fn point(x: i32, y: i32) -> Self {
        Self {
            min_x: x,
            min_y: y,
            max_x: x,
            max_y: y,
        }
    }

    /// Creates a normalised box from two corners.
    #[must_use]
    pub fn from_corners(x1: i32, y1: i32, x2: i32, y2: i32) -> Self {
        Self {
            min_x: x1.min(x2),
            min_y: y1.min(y2),
            max_x: x1.max(x2),
            max_y: y1.max(y2),
        }
    }

    /// Returns the centre of the box.
    #[must_use]
    pub fn center(&self) -> (i32, i32) {
        (
            ((i64::from(self.min_x) + i64::from(self.max_x)) / 2) as i32,
            ((i64::from(self.min_y) + i64::from(self.max_y)) / 2) as i32,
        )
    }

    /// Returns `true` when the boxes overlap.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.min_x <= other.max_x
            && other.min_x <= self.max_x
            && self.min_y <= other.max_y
            && other.min_y <= self.max_y
    }

    /// Returns `true` when `self` contains every point of `other`.
    #[must_use]
    pub fn contains(&self, other: &Self) -> bool {
        self.min_x <= other.min_x
            && self.min_y <= other.min_y
            && self.max_x >= other.max_x
            && self.max_y >= other.max_y
    }

    /// Returns the smallest box covering both inputs.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        Self {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }
}

impl SpGistKey for PointBoxKey {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(16);
        bytes.extend_from_slice(&self.min_x.to_le_bytes());
        bytes.extend_from_slice(&self.min_y.to_le_bytes());
        bytes.extend_from_slice(&self.max_x.to_le_bytes());
        bytes.extend_from_slice(&self.max_y.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != 16 {
            return Err(IndexError::Corrupt(
                "point/box key is not sixteen bytes long".into(),
            ));
        }
        Ok(Self {
            min_x: i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            min_y: i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            max_x: i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            max_y: i32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        })
    }
}

/// The query operators understood by [`PointBoxOpClass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpGistOp {
    /// `&&`: the stored box overlaps the query box.
    Overlaps,
    /// `@>`: the stored box contains the query box.
    Contains,
}

impl SpGistOp {
    const fn code(self) -> u8 {
        match self {
            Self::Overlaps => b'&',
            Self::Contains => b'@',
        }
    }

    fn from_code(code: u8) -> Result<Self, IndexError> {
        match code {
            b'&' => Ok(Self::Overlaps),
            b'@' => Ok(Self::Contains),
            other => Err(IndexError::Corrupt(format!(
                "unknown SP-GiST operator code {other}"
            ))),
        }
    }
}

/// Encodes a point/box query as one operator byte followed by the key.
#[must_use]
pub fn spgist_query(op: SpGistOp, key: &PointBoxKey) -> Vec<u8> {
    let mut query = Vec::with_capacity(17);
    query.push(op.code());
    query.extend_from_slice(&key.encode());
    query
}

fn decode_query(query: &[u8]) -> Result<(SpGistOp, PointBoxKey), IndexError> {
    if query.len() != 17 {
        return Err(IndexError::Corrupt(
            "SP-GiST query is not seventeen bytes long".into(),
        ));
    }
    Ok((
        SpGistOp::from_code(query[0])?,
        PointBoxKey::decode(&query[1..])?,
    ))
}

/// The concrete SP-GiST opclass for 2-D points and boxes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PointBoxOpClass;

impl SpGistOpClass for PointBoxOpClass {
    type Key = PointBoxKey;

    fn choose(prefix: &Self::Key, key: &Self::Key) -> u8 {
        let (prefix_x, prefix_y) = prefix.center();
        let (key_x, key_y) = key.center();
        let x = u8::from(key_x >= prefix_x);
        let y = u8::from(key_y >= prefix_y);
        x | (y << 1)
    }

    fn picksplit(keys: &[Self::Key]) -> SpGistSplit<Self::Key> {
        let mut prefix = keys[0];
        for key in &keys[1..] {
            prefix = prefix.union(key);
        }
        let mut groups: [Vec<Self::Key>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for key in keys {
            groups[usize::from(Self::choose(&prefix, key))].push(*key);
        }
        SpGistSplit { prefix, groups }
    }

    fn inner_consistent(prefix: &Self::Key, _quadrant: u8, query: &[u8]) -> bool {
        let Ok((op, target)) = decode_query(query) else {
            return false;
        };
        match op {
            SpGistOp::Overlaps => prefix.overlaps(&target),
            SpGistOp::Contains => prefix.contains(&target),
        }
    }

    fn leaf_consistent(key: &Self::Key, query: &[u8]) -> bool {
        let Ok((op, target)) = decode_query(query) else {
            return false;
        };
        match op {
            SpGistOp::Overlaps => key.overlaps(&target),
            SpGistOp::Contains => key.contains(&target),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpGistPageKind {
    Inner,
    Leaf,
    Free,
}

impl SpGistPageKind {
    const fn as_u8(self) -> u8 {
        match self {
            Self::Inner => 1,
            Self::Leaf => 2,
            Self::Free => 3,
        }
    }

    fn from_u8(value: u8) -> Result<Self, IndexError> {
        match value {
            1 => Ok(Self::Inner),
            2 => Ok(Self::Leaf),
            3 => Ok(Self::Free),
            other => Err(IndexError::Corrupt(format!(
                "unknown SP-GiST page kind {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SpGistPageHeader {
    kind: SpGistPageKind,
    level: u16,
    next: u32,
    count: u32,
}

impl SpGistPageHeader {
    const fn new(kind: SpGistPageKind, level: u16) -> Self {
        Self {
            kind,
            level,
            next: INVALID_BLOCK,
            count: 0,
        }
    }
}

fn write_header(page: &mut Page, header: &SpGistPageHeader) -> Result<(), IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the SP-GiST header size"
        )));
    }
    let area = &mut page.as_bytes_mut()[special..];
    area[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
    area[4] = header.kind.as_u8();
    area[5] = 0;
    area[6..8].copy_from_slice(&header.level.to_le_bytes());
    area[8..12].copy_from_slice(&header.next.to_le_bytes());
    area[12..16].copy_from_slice(&INVALID_BLOCK.to_le_bytes());
    area[16..20].copy_from_slice(&header.count.to_le_bytes());
    area[20..24].copy_from_slice(&0u32.to_le_bytes());
    Ok(())
}

fn read_header(page: &Page) -> Result<SpGistPageHeader, IndexError> {
    let special = usize::from(page.special());
    if special != PAGE_SIZE - HEADER_SIZE {
        return Err(IndexError::Corrupt(format!(
            "page special offset {special} does not match the SP-GiST header size"
        )));
    }
    let area = &page.as_bytes()[special..];
    let magic = u32::from_le_bytes([area[0], area[1], area[2], area[3]]);
    if magic != PAGE_MAGIC {
        return Err(IndexError::Corrupt(format!(
            "page header magic {magic:#010x} is not an SP-GiST page"
        )));
    }
    Ok(SpGistPageHeader {
        kind: SpGistPageKind::from_u8(area[4])?,
        level: u16::from_le_bytes([area[6], area[7]]),
        next: u32::from_le_bytes([area[8], area[9], area[10], area[11]]),
        count: u32::from_le_bytes([area[16], area[17], area[18], area[19]]),
    })
}

fn write_page(
    page: &mut Page,
    header: &SpGistPageHeader,
    items: &[Vec<u8>],
) -> Result<(), IndexError> {
    let used: usize = items.iter().map(|item| item_cost(item.len())).sum();
    if used > capacity() {
        return Err(IndexError::Corrupt(
            "page overflow while rebuilding an SP-GiST page".into(),
        ));
    }
    page.init();
    page.set_special((PAGE_SIZE - HEADER_SIZE) as u16);
    page.set_upper((PAGE_SIZE - HEADER_SIZE) as u16);
    for item in items {
        page.insert_item(item)
            .map_err(|err| IndexError::Corrupt(format!("failed to insert SP-GiST item: {err}")))?;
    }
    let mut header = header.clone();
    header.count = items.len() as u32;
    write_header(page, &header)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpGistMeta {
    root: u32,
    level: u32,
    nentries: u64,
}

impl SpGistMeta {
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
                "SP-GiST metapage payload is {} bytes, expected {META_LEN}",
                bytes.len()
            )));
        }
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != META_MAGIC {
            return Err(IndexError::Corrupt(format!(
                "metapage magic {magic:#010x} is not an SP-GiST metapage"
            )));
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != FORMAT_VERSION {
            return Err(IndexError::Corrupt(format!(
                "unsupported SP-GiST format version {version}"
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

fn read_meta(store: &mut Store) -> Result<SpGistMeta, IndexError> {
    let page = store.read(META_BLOCK)?;
    if page.special() != PAGE_SIZE as u16 {
        return Err(IndexError::Corrupt(
            "SP-GiST metapage carries a page header".into(),
        ));
    }
    let payload = page
        .get_item(0)
        .map_err(|err| IndexError::Corrupt(format!("SP-GiST metapage item: {err}")))?;
    SpGistMeta::decode(payload)
}

fn write_meta(store: &mut Store, meta: &SpGistMeta) -> Result<(), IndexError> {
    let mut page = Page::new();
    page.init();
    page.insert_item(&meta.encode())
        .map_err(|err| IndexError::Corrupt(format!("SP-GiST metapage insert: {err}")))?;
    store.write(META_BLOCK, &mut page)
}

/// One SP-GiST search hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpGistMatch {
    /// Heap tuple identifier.
    pub tid: Tid,
    /// Whether the heap must recheck the match.
    pub recheck: bool,
}

struct DeleteOutcome {
    deleted: bool,
    empty: bool,
}

/// A disk-backed SP-GiST index parameterised by an [`SpGistOpClass`].
pub struct SpGistIndex<O: SpGistOpClass> {
    pub(crate) store: Store,
    pub(crate) meta: SpGistMeta,
    _opclass: PhantomData<O>,
}

impl<O: SpGistOpClass> SpGistIndex<O> {
    /// Creates a new, empty SP-GiST index at `path`.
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
        write_page(
            &mut page,
            &SpGistPageHeader::new(SpGistPageKind::Leaf, 0),
            &[],
        )?;
        store.write(root, &mut page)?;
        let meta = SpGistMeta {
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

    /// Opens an existing SP-GiST index at `path`.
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
                "SP-GiST root {} is outside the {}-block relation",
                meta.root,
                store.nblocks()
            )));
        }
        Ok(Self {
            store,
            meta,
            _opclass: PhantomData,
        })
    }

    /// Returns the maximum depth of the tree.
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
    pub fn stats(&mut self) -> Result<SpGistStats, IndexError> {
        let mut inner_pages = 0u64;
        let mut children = 0u64;
        for block in 1..self.store.nblocks() {
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind == SpGistPageKind::Inner {
                inner_pages += 1;
                children += header.count as u64;
            }
        }
        Ok(SpGistStats {
            pages: u64::from(self.store.nblocks()),
            entries: self.meta.nentries,
            average_fanout: if inner_pages == 0 {
                0.0
            } else {
                children as f64 / inner_pages as f64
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
        let inserted = self.insert_at(self.meta.root, key, tid, 0)?;
        if inserted {
            self.meta.nentries += 1;
            self.meta.level = self.compute_level()?;
        }
        write_meta(&mut self.store, &self.meta)?;
        Ok(inserted)
    }

    fn insert_at(
        &mut self,
        block: u32,
        key: &O::Key,
        tid: Tid,
        depth: u16,
    ) -> Result<bool, IndexError> {
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        if header.level != depth {
            return Err(IndexError::Corrupt(format!(
                "SP-GiST block {block} has level {} but {depth} was expected",
                header.level
            )));
        }
        match header.kind {
            SpGistPageKind::Leaf => self.insert_leaf(block, header, key, tid),
            SpGistPageKind::Inner => {
                let (prefix, mut children) = self.read_inner(&page)?;
                let quadrant = usize::from(O::choose(&prefix, key));
                if children[quadrant] == INVALID_BLOCK {
                    let new_block = self.store.alloc()?;
                    let mut leaf = Page::new();
                    let mut leaf_header = SpGistPageHeader::new(SpGistPageKind::Leaf, depth + 1);
                    leaf_header.count = 1;
                    write_page(&mut leaf, &leaf_header, &[self.encode_entry(key, tid)])?;
                    self.store.write(new_block, &mut leaf)?;
                    children[quadrant] = new_block;
                    let updated = O::picksplit(&[prefix.clone(), key.clone()]).prefix;
                    self.write_inner(block, &updated, &children, depth)?;
                    Ok(true)
                } else {
                    let inserted = self.insert_at(children[quadrant], key, tid, depth + 1)?;
                    if inserted {
                        let updated = O::picksplit(&[prefix.clone(), key.clone()]).prefix;
                        if updated != prefix {
                            self.write_inner(block, &updated, &children, depth)?;
                        }
                    }
                    Ok(inserted)
                }
            }
            SpGistPageKind::Free => Err(IndexError::Corrupt(format!(
                "SP-GiST insert reached free block {block}"
            ))),
        }
    }

    fn insert_leaf(
        &mut self,
        block: u32,
        header: SpGistPageHeader,
        key: &O::Key,
        tid: Tid,
    ) -> Result<bool, IndexError> {
        let (mut entries, blocks) = self.read_leaf_chain(block)?;
        if entries
            .iter()
            .any(|(entry_key, entry_tid)| entry_key == key && *entry_tid == tid)
        {
            return Ok(false);
        }
        entries.push((key.clone(), tid));
        let split = if entries.len() > SPLIT_THRESHOLD {
            let keys: Vec<O::Key> = entries.iter().map(|(key, _)| key.clone()).collect();
            let split = O::picksplit(&keys);
            let non_empty = split
                .groups
                .iter()
                .filter(|group| !group.is_empty())
                .count();
            if non_empty >= 2 { Some(split) } else { None }
        } else {
            None
        };
        if let Some(split) = split {
            self.split_leaf(block, &header, &entries, &blocks, split)?;
        } else {
            self.write_leaf_chain(block, &entries, &blocks, header.level)?;
        }
        Ok(true)
    }

    fn split_leaf(
        &mut self,
        block: u32,
        header: &SpGistPageHeader,
        entries: &[(O::Key, Tid)],
        blocks: &[u32],
        split: SpGistSplit<O::Key>,
    ) -> Result<(), IndexError> {
        let mut groups = split.groups;
        let mut assigned: [Vec<(O::Key, Tid)>; 4] =
            [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for entry in entries {
            let mut placed = false;
            for (quadrant, group) in groups.iter_mut().enumerate() {
                if let Some(position) = group.iter().position(|key| *key == entry.0) {
                    group.remove(position);
                    assigned[quadrant].push(entry.clone());
                    placed = true;
                    break;
                }
            }
            if !placed {
                assigned[usize::from(O::choose(&split.prefix, &entry.0))].push(entry.clone());
            }
        }
        let mut children = [INVALID_BLOCK; 4];
        for (quadrant, group) in assigned.iter().enumerate() {
            if group.is_empty() {
                continue;
            }
            let child = self.store.alloc()?;
            let mut page = Page::new();
            let mut child_header = SpGistPageHeader::new(SpGistPageKind::Leaf, header.level + 1);
            child_header.count = group.len() as u32;
            let items: Vec<Vec<u8>> = group
                .iter()
                .map(|(key, tid)| self.encode_entry(key, *tid))
                .collect();
            write_page(&mut page, &child_header, &items)?;
            self.store.write(child, &mut page)?;
            children[quadrant] = child;
        }
        let mut page = Page::new();
        let mut inner_header = SpGistPageHeader::new(SpGistPageKind::Inner, header.level);
        inner_header.count = children
            .iter()
            .filter(|child| **child != INVALID_BLOCK)
            .count() as u32;
        write_page(
            &mut page,
            &inner_header,
            &[encode_inner(&split.prefix, &children)?],
        )?;
        write_header(&mut page, &inner_header)?;
        self.store.write(block, &mut page)?;
        for extra in &blocks[1..] {
            let mut free = Page::new();
            write_page(
                &mut free,
                &SpGistPageHeader::new(SpGistPageKind::Free, 0),
                &[],
            )?;
            self.store.write(*extra, &mut free)?;
        }
        Ok(())
    }

    fn read_leaf_chain(&mut self, head: u32) -> Result<LeafContents<O::Key>, IndexError> {
        let mut block = head;
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        let mut blocks = Vec::new();
        let mut level = 0u16;
        loop {
            if !seen.insert(block) {
                return Err(IndexError::Corrupt(format!(
                    "SP-GiST leaf chain at block {block} contains a cycle"
                )));
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != SpGistPageKind::Leaf {
                return Err(IndexError::Corrupt(format!(
                    "SP-GiST leaf chain reached a {:?} page at block {block}",
                    header.kind
                )));
            }
            if blocks.is_empty() {
                level = header.level;
            } else if header.level != level {
                return Err(IndexError::Corrupt(format!(
                    "SP-GiST leaf chain mixes levels {level} and {}",
                    header.level
                )));
            }
            for item in 0..page.item_count() {
                let payload = page.get_item(item).map_err(|err| {
                    IndexError::Corrupt(format!("SP-GiST leaf item {item}: {err}"))
                })?;
                let entry = layout::decode_leaf(payload)?;
                entries.push((O::Key::decode(&entry.key)?, entry.tid));
            }
            blocks.push(block);
            if header.next == INVALID_BLOCK {
                return Ok((entries, blocks));
            }
            block = header.next;
        }
    }

    fn write_leaf_chain(
        &mut self,
        head: u32,
        entries: &[(O::Key, Tid)],
        blocks: &[u32],
        level: u16,
    ) -> Result<(), IndexError> {
        let payloads: Vec<Vec<u8>> = entries
            .iter()
            .map(|(key, tid)| self.encode_entry(key, *tid))
            .collect();
        let ranges = partition_payloads(&payloads, capacity());
        let count = ranges.len().max(1);
        let mut targets: Vec<u32> = blocks.iter().take(count).copied().collect();
        while targets.len() < count {
            targets.push(self.store.alloc()?);
        }
        for extra in blocks.iter().skip(count) {
            let mut page = Page::new();
            write_page(
                &mut page,
                &SpGistPageHeader::new(SpGistPageKind::Free, 0),
                &[],
            )?;
            self.store.write(*extra, &mut page)?;
        }
        if ranges.is_empty() {
            let mut page = Page::new();
            let mut header = SpGistPageHeader::new(SpGistPageKind::Leaf, level);
            header.next = INVALID_BLOCK;
            write_page(&mut page, &header, &[])?;
            self.store.write(head, &mut page)?;
            return Ok(());
        }
        for (position, (start, end)) in ranges.iter().enumerate() {
            let mut page = Page::new();
            let mut header = SpGistPageHeader::new(SpGistPageKind::Leaf, level);
            header.next = targets.get(position + 1).copied().unwrap_or(INVALID_BLOCK);
            write_page(&mut page, &header, &payloads[*start..*end])?;
            self.store.write(targets[position], &mut page)?;
        }
        Ok(())
    }

    fn encode_entry(&self, key: &O::Key, tid: Tid) -> Vec<u8> {
        layout::encode_leaf(&key.encode(), tid)
    }

    fn read_inner(&mut self, page: &Page) -> Result<(O::Key, [u32; 4]), IndexError> {
        let payload = page
            .get_item(0)
            .map_err(|err| IndexError::Corrupt(format!("SP-GiST inner item: {err}")))?;
        decode_inner(payload)
    }

    fn write_inner(
        &mut self,
        block: u32,
        prefix: &O::Key,
        children: &[u32; 4],
        level: u16,
    ) -> Result<(), IndexError> {
        let mut page = Page::new();
        let mut inner_header = SpGistPageHeader::new(SpGistPageKind::Inner, level);
        inner_header.count = children
            .iter()
            .filter(|child| **child != INVALID_BLOCK)
            .count() as u32;
        write_page(&mut page, &inner_header, &[encode_inner(prefix, children)?])?;
        write_header(&mut page, &inner_header)?;
        self.store.write(block, &mut page)
    }

    /// Searches for entries matching the raw query bytes.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    pub fn search_matches(&mut self, query: &[u8]) -> Result<Vec<SpGistMatch>, IndexError> {
        let mut matches = Vec::new();
        self.search_at(self.meta.root, query, &mut matches)?;
        Ok(matches)
    }

    fn search_at(
        &mut self,
        block: u32,
        query: &[u8],
        matches: &mut Vec<SpGistMatch>,
    ) -> Result<(), IndexError> {
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        match header.kind {
            SpGistPageKind::Inner => {
                let (prefix, children) = self.read_inner(&page)?;
                for (quadrant, child) in children.iter().enumerate() {
                    if *child != INVALID_BLOCK
                        && O::inner_consistent(&prefix, quadrant as u8, query)
                    {
                        self.search_at(*child, query, matches)?;
                    }
                }
                Ok(())
            }
            SpGistPageKind::Leaf => {
                let (entries, _) = self.read_leaf_chain(block)?;
                for (key, tid) in entries {
                    if O::leaf_consistent(&key, query) {
                        matches.push(SpGistMatch {
                            tid,
                            recheck: false,
                        });
                    }
                }
                Ok(())
            }
            SpGistPageKind::Free => Err(IndexError::Corrupt(format!(
                "SP-GiST search reached free block {block}"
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
        if outcome.deleted {
            self.meta.nentries = self.meta.nentries.saturating_sub(1);
        }
        if outcome.empty {
            let root = self.meta.root;
            let mut page = Page::new();
            write_page(
                &mut page,
                &SpGistPageHeader::new(SpGistPageKind::Leaf, 0),
                &[],
            )?;
            self.store.write(root, &mut page)?;
        }
        self.meta.level = self.compute_level()?;
        write_meta(&mut self.store, &self.meta)?;
        Ok(outcome.deleted)
    }

    fn delete_at(
        &mut self,
        block: u32,
        key: &O::Key,
        tid: Tid,
    ) -> Result<DeleteOutcome, IndexError> {
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        match header.kind {
            SpGistPageKind::Leaf => {
                let (mut entries, blocks) = self.read_leaf_chain(block)?;
                let before = entries.len();
                entries.retain(|(entry_key, entry_tid)| !(entry_key == key && *entry_tid == tid));
                let deleted = entries.len() != before;
                if entries.is_empty() {
                    let mut page = Page::new();
                    write_page(
                        &mut page,
                        &SpGistPageHeader::new(SpGistPageKind::Leaf, header.level),
                        &[],
                    )?;
                    self.store.write(block, &mut page)?;
                    for extra in &blocks[1..] {
                        let mut free = Page::new();
                        write_page(
                            &mut free,
                            &SpGistPageHeader::new(SpGistPageKind::Free, 0),
                            &[],
                        )?;
                        self.store.write(*extra, &mut free)?;
                    }
                    return Ok(DeleteOutcome {
                        deleted,
                        empty: true,
                    });
                }
                if deleted {
                    self.write_leaf_chain(block, &entries, &blocks, header.level)?;
                }
                Ok(DeleteOutcome {
                    deleted,
                    empty: false,
                })
            }
            SpGistPageKind::Inner => {
                let (prefix, mut children) = self.read_inner(&page)?;
                let mut deleted = false;
                for child in &mut children {
                    if *child == INVALID_BLOCK || deleted {
                        continue;
                    }
                    let outcome = self.delete_at(*child, key, tid)?;
                    if outcome.deleted {
                        deleted = true;
                    }
                    if outcome.empty {
                        let mut free = Page::new();
                        write_page(
                            &mut free,
                            &SpGistPageHeader::new(SpGistPageKind::Free, 0),
                            &[],
                        )?;
                        self.store.write(*child, &mut free)?;
                        *child = INVALID_BLOCK;
                    }
                }
                let empty = children.iter().all(|child| *child == INVALID_BLOCK);
                if empty {
                    return Ok(DeleteOutcome {
                        deleted,
                        empty: true,
                    });
                }
                let header = SpGistPageHeader::new(SpGistPageKind::Inner, header.level);
                self.write_inner(block, &prefix, &children, header.level)?;
                Ok(DeleteOutcome {
                    deleted,
                    empty: false,
                })
            }
            SpGistPageKind::Free => Err(IndexError::Corrupt(format!(
                "SP-GiST delete reached free block {block}"
            ))),
        }
    }

    fn compute_level(&mut self) -> Result<u32, IndexError> {
        let mut maximum = 0u32;
        self.level_at(self.meta.root, 0, &mut maximum)?;
        Ok(maximum)
    }

    fn level_at(&mut self, block: u32, depth: u32, maximum: &mut u32) -> Result<(), IndexError> {
        *maximum = (*maximum).max(depth);
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        match header.kind {
            SpGistPageKind::Inner => {
                let (_, children) = self.read_inner(&page)?;
                for child in children {
                    if child != INVALID_BLOCK {
                        self.level_at(child, depth + 1, maximum)?;
                    }
                }
            }
            SpGistPageKind::Leaf => {
                let (_, blocks) = self.read_leaf_chain(block)?;
                if blocks.len() > 1 {
                    *maximum = (*maximum).max(depth);
                }
            }
            SpGistPageKind::Free => {
                return Err(IndexError::Corrupt(format!(
                    "SP-GiST traversal reached free block {block}"
                )));
            }
        }
        Ok(())
    }

    /// Runs the SP-GiST verification and returns a structured report.
    #[must_use]
    pub fn spgist_check(&mut self) -> CheckReport {
        let pages = u64::from(self.store.nblocks());
        let entries = self.meta.nentries;
        let mut report = CheckReport::new(pages, entries);
        crate::amcheck::scan_page_errors(&mut self.store, &mut report);
        if let Err(error) = self.check() {
            report.push_error(error);
        }
        report
    }

    /// Validates the SP-GiST structure.
    ///
    /// Checks the metapage, depth labels, inner child arrays, leaf chains,
    /// duplicate entries, reachability, cycles and entry counts.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] describing the first violated invariant,
    /// or [`IndexError::Storage`] on I/O failure.
    pub fn check(&mut self) -> Result<(), IndexError> {
        let on_disk = read_meta(&mut self.store)?;
        if on_disk != self.meta {
            return Err(IndexError::Corrupt(
                "SP-GiST metapage differs from in-memory metadata".into(),
            ));
        }
        if self.meta.root == INVALID_BLOCK || self.meta.root >= self.store.nblocks() {
            return Err(IndexError::Corrupt(format!(
                "SP-GiST root {} is outside the relation",
                self.meta.root
            )));
        }
        let mut visited = BTreeSet::new();
        let mut total = 0u64;
        let mut maximum = 0u32;
        self.check_node(self.meta.root, 0, &mut visited, &mut total, &mut maximum)?;
        if total != self.meta.nentries {
            return Err(IndexError::Corrupt(format!(
                "SP-GiST tree holds {total} entries but the metapage claims {}",
                self.meta.nentries
            )));
        }
        if maximum != self.meta.level {
            return Err(IndexError::Corrupt(format!(
                "SP-GiST tree depth is {maximum} but the metapage claims {}",
                self.meta.level
            )));
        }
        for block in 1..self.store.nblocks() {
            if visited.contains(&block) {
                continue;
            }
            let page = self.store.read(block)?;
            let header = read_header(&page)?;
            if header.kind != SpGistPageKind::Free {
                return Err(IndexError::Corrupt(format!(
                    "SP-GiST block {block} is not reachable from the root"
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
        total: &mut u64,
        maximum: &mut u32,
    ) -> Result<(), IndexError> {
        *maximum = (*maximum).max(u32::from(expected_level));
        if block >= self.store.nblocks() {
            return Err(IndexError::Corrupt(format!(
                "SP-GiST child block {block} is outside the relation"
            )));
        }
        if !visited.insert(block) {
            return Err(IndexError::Corrupt(format!(
                "SP-GiST block {block} is reachable more than once"
            )));
        }
        let page = self.store.read(block)?;
        let header = read_header(&page)?;
        if header.level != expected_level {
            return Err(IndexError::Corrupt(format!(
                "SP-GiST block {block} has level {} but {expected_level} was expected",
                header.level
            )));
        }
        match header.kind {
            SpGistPageKind::Inner => {
                let (_, children) = self.read_inner(&page)?;
                let live = children
                    .iter()
                    .filter(|child| **child != INVALID_BLOCK)
                    .count();
                if live == 0 {
                    return Err(IndexError::Corrupt(format!(
                        "SP-GiST inner page {block} has no children"
                    )));
                }
                if header.count as usize != live {
                    return Err(IndexError::Corrupt(format!(
                        "SP-GiST inner page {block} has {live} children but its header claims {}",
                        header.count
                    )));
                }
                for child in children {
                    if child != INVALID_BLOCK {
                        self.check_node(child, expected_level + 1, visited, total, maximum)?;
                    }
                }
                Ok(())
            }
            SpGistPageKind::Leaf => {
                let mut chain = block;
                let mut seen = BTreeSet::new();
                let mut pairs = BTreeSet::new();
                loop {
                    if !seen.insert(chain) {
                        return Err(IndexError::Corrupt(format!(
                            "SP-GiST leaf chain at block {chain} contains a cycle"
                        )));
                    }
                    if chain != block && !visited.insert(chain) {
                        return Err(IndexError::Corrupt(format!(
                            "SP-GiST leaf block {chain} is reachable more than once"
                        )));
                    }
                    let page = self.store.read(chain)?;
                    let header = read_header(&page)?;
                    if header.kind != SpGistPageKind::Leaf {
                        return Err(IndexError::Corrupt(format!(
                            "SP-GiST leaf chain reached a {:?} page at block {chain}",
                            header.kind
                        )));
                    }
                    if header.level != expected_level {
                        return Err(IndexError::Corrupt(format!(
                            "SP-GiST leaf block {chain} has level {} but {expected_level} was expected",
                            header.level
                        )));
                    }
                    for item in 0..page.item_count() {
                        let payload = page.get_item(item).map_err(|err| {
                            IndexError::Corrupt(format!("SP-GiST leaf item {item}: {err}"))
                        })?;
                        let entry = layout::decode_leaf(payload)?;
                        if entry.key.len() > MAX_KEY_SIZE {
                            return Err(IndexError::Corrupt(format!(
                                "SP-GiST leaf {chain} holds a {}-byte key",
                                entry.key.len()
                            )));
                        }
                        let key = O::Key::decode(&entry.key)?;
                        if !pairs.insert((key.encode(), entry.tid.raw())) {
                            return Err(IndexError::Corrupt(format!(
                                "SP-GiST leaf {chain} repeats a key/tuple pair"
                            )));
                        }
                        *total += 1;
                    }
                    if header.next == INVALID_BLOCK {
                        break;
                    }
                    chain = header.next;
                }
                Ok(())
            }
            SpGistPageKind::Free => Err(IndexError::Corrupt(format!(
                "SP-GiST block {block} is marked free but reachable from the root"
            ))),
        }
    }
}

impl<O: SpGistOpClass> IndexAm for SpGistIndex<O> {
    fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        let key = O::Key::decode(key)?;
        SpGistIndex::insert_key(self, &key, tid)
    }

    fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        Ok(self
            .search_matches(key)?
            .into_iter()
            .map(|matched| matched.tid)
            .collect())
    }

    fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        let key = O::Key::decode(key)?;
        SpGistIndex::delete_key(self, &key, tid)
    }

    fn check(&mut self) -> Result<(), IndexError> {
        SpGistIndex::check(self)
    }

    fn kind(&self) -> IndexKind {
        IndexKind::SpGist
    }
}

impl<O: SpGistOpClass> PageInspect for SpGistIndex<O> {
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
            SpGistPageKind::Inner => "inner",
            SpGistPageKind::Leaf => "leaf",
            SpGistPageKind::Free => "free",
        };
        let mut info = PageHeaderInfo::new(block, kind, page.item_count() as u32, &page);
        info.level = Some(header.level);
        info.next = Some(header.next);
        Ok(info)
    }

    fn index_items(&mut self, block: u32) -> Result<Vec<IndexItem>, IndexError> {
        let page = self.store.read(block)?;
        if block == 0 {
            let payload = page
                .get_item(0)
                .map_err(|err| IndexError::Corrupt(format!("SP-GiST metapage item: {err}")))?;
            return Ok(vec![(0, payload.to_vec(), None, FLAG_DIRECTORY)]);
        }
        let header = read_header(&page)?;
        let mut items = Vec::new();
        match header.kind {
            SpGistPageKind::Inner => {
                let (prefix, children) = self.read_inner(&page)?;
                for (quadrant, child) in children.iter().enumerate() {
                    if *child != INVALID_BLOCK {
                        items.push((quadrant as u32, prefix.encode(), None, FLAG_INTERNAL));
                    }
                }
            }
            SpGistPageKind::Leaf => {
                let (entries, _) = self.read_leaf_chain(block)?;
                for (item, (key, tid)) in entries.into_iter().enumerate() {
                    items.push((item as u32, key.encode(), Some(tid), FLAG_LEAF));
                }
            }
            SpGistPageKind::Free => {}
        }
        Ok(items)
    }

    fn stat(&mut self) -> Result<IndexStat, IndexError> {
        let root = self.meta.root;
        let level = self.meta.level;
        scan_stat(&mut self.store, IndexKind::SpGist, root, level, |page| {
            let header = read_header(page)?;
            Ok(match header.kind {
                SpGistPageKind::Inner => PageClass::Internal,
                SpGistPageKind::Leaf => PageClass::Leaf,
                SpGistPageKind::Free => PageClass::Free,
            })
        })
    }
}

fn encode_inner<K: SpGistKey>(prefix: &K, children: &[u32; 4]) -> Result<Vec<u8>, IndexError> {
    let prefix = prefix.encode();
    if prefix.len() > MAX_KEY_SIZE {
        return Err(IndexError::KeyTooLarge {
            len: prefix.len(),
            max: MAX_KEY_SIZE,
        });
    }
    let mut payload = Vec::with_capacity(2 + prefix.len() + 16);
    payload.extend_from_slice(&(prefix.len() as u16).to_le_bytes());
    payload.extend_from_slice(&prefix);
    for child in children {
        payload.extend_from_slice(&child.to_le_bytes());
    }
    Ok(payload)
}

fn decode_inner<K: SpGistKey>(payload: &[u8]) -> Result<(K, [u32; 4]), IndexError> {
    if payload.len() < 18 {
        return Err(IndexError::Corrupt(
            "SP-GiST inner item is shorter than 18 bytes".into(),
        ));
    }
    let prefix_len = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
    if prefix_len + 18 != payload.len() {
        return Err(IndexError::Corrupt(
            "SP-GiST inner prefix length does not match its payload".into(),
        ));
    }
    let prefix = K::decode(&payload[2..2 + prefix_len])?;
    let mut children = [INVALID_BLOCK; 4];
    for (position, child) in children.iter_mut().enumerate() {
        let start = 2 + prefix_len + position * 4;
        *child = u32::from_le_bytes([
            payload[start],
            payload[start + 1],
            payload[start + 2],
            payload[start + 3],
        ]);
    }
    Ok((prefix, children))
}

fn partition_payloads(payloads: &[Vec<u8>], capacity: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut used = 0usize;
    for (index, payload) in payloads.iter().enumerate() {
        let cost = item_cost(payload.len());
        if index > start && used + cost > capacity {
            ranges.push((start, index));
            start = index;
            used = 0;
        }
        used += cost;
    }
    if start < payloads.len() {
        ranges.push((start, payloads.len()));
    }
    ranges
}
