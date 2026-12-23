//! Page inspection and index statistics.
//!
//! These helpers mirror what `pageinspect` and `pgstattuple` expose: a decoded
//! page header, the items on one page and a whole-index summary. Every access
//! method implements [`PageInspect`] with its own item decoding, while the
//! shared types keep the output uniform.

use std::collections::BTreeMap;

use rusty_storage::page::{PAGE_HEADER_SIZE, PAGE_SIZE};

use crate::am::IndexKind;
use crate::{IndexError, Tid};

/// One decoded item: `(item number, key bytes, tuple identifier, flags)`.
///
/// The flags use the `FLAG_*` constants in this module. Not every access method
/// fills every field: for example a posting item has no key and an internal
/// downlink has no heap tuple identifier.
pub type IndexItem = (u32, Vec<u8>, Option<Tid>, u16);

/// The item is a leaf entry.
pub const FLAG_LEAF: u16 = 1 << 0;
/// The item is an internal downlink.
pub const FLAG_INTERNAL: u16 = 1 << 1;
/// The item is a posting-list entry.
pub const FLAG_POSTING: u16 = 1 << 2;
/// The item is a pending-list entry.
pub const FLAG_PENDING: u16 = 1 << 3;
/// The item is a directory or revmap entry.
pub const FLAG_DIRECTORY: u16 = 1 << 4;
/// The item is a BRIN range summary.
pub const FLAG_SUMMARY: u16 = 1 << 5;
/// The item is a bucket entry.
pub const FLAG_BUCKET: u16 = 1 << 6;
/// The item is an overflow entry.
pub const FLAG_OVERFLOW: u16 = 1 << 7;
/// The item belongs to a free page.
pub const FLAG_FREE: u16 = 1 << 8;
/// The leaf posting carries an `INCLUDE` payload.
pub const FLAG_PAYLOAD: u16 = 1 << 9;

/// A decoded page header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageHeaderInfo {
    /// Block number of the page.
    pub block: u32,
    /// Access-method specific page kind.
    pub kind: &'static str,
    /// Number of line pointers.
    pub items: u32,
    /// Free bytes between the line-pointer area and the item payloads.
    pub free_space: u32,
    /// Offset of the special area.
    pub special: u16,
    /// Tree level when the access method has one.
    pub level: Option<u16>,
    /// Left sibling link when the access method has one.
    pub left: Option<u32>,
    /// Right sibling link when the access method has one.
    pub right: Option<u32>,
    /// Overflow or chain link when the access method has one.
    pub next: Option<u32>,
}

impl PageHeaderInfo {
    pub(crate) fn new(
        block: u32,
        kind: &'static str,
        items: u32,
        page: &rusty_storage::Page,
    ) -> Self {
        Self {
            block,
            kind,
            items,
            free_space: page.free_space() as u32,
            special: page.special(),
            level: None,
            left: None,
            right: None,
            next: None,
        }
    }
}

/// A whole-index summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStat {
    /// Access method.
    pub kind: IndexKind,
    /// Root block, or the metapage block for access methods without a root.
    pub root: u32,
    /// Tree level.
    pub level: u32,
    /// Total blocks in the main relation, including the metapage.
    pub pages: u64,
    /// Pages classified as leaves.
    pub leaf_pages: u64,
    /// Pages classified as internal nodes.
    pub internal_pages: u64,
    /// Pages marked free.
    pub free_pages: u64,
    /// Every other page, including the metapage.
    pub other_pages: u64,
    /// Fill-factor histogram: `(bucket start percent, page count)`.
    pub fill_factor: Vec<(u8, u64)>,
}

impl IndexStat {
    pub(crate) fn new(kind: IndexKind, root: u32, level: u32) -> Self {
        Self {
            kind,
            root,
            level,
            pages: 0,
            leaf_pages: 0,
            internal_pages: 0,
            free_pages: 0,
            other_pages: 0,
            fill_factor: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageClass {
    Leaf,
    Internal,
    Free,
}

pub(crate) fn scan_stat(
    store: &mut crate::store::Store,
    kind: IndexKind,
    root: u32,
    level: u32,
    classify: impl Fn(&rusty_storage::Page) -> Result<PageClass, IndexError>,
) -> Result<IndexStat, IndexError> {
    let mut stat = IndexStat::new(kind, root, level);
    stat.pages = u64::from(store.nblocks());
    let mut histogram: BTreeMap<u8, u64> = BTreeMap::new();
    for block in 0..store.nblocks() {
        let page = store.read(block)?;
        if block == 0 {
            stat.other_pages += 1;
            continue;
        }
        let class = classify(&page)?;
        match class {
            PageClass::Leaf => stat.leaf_pages += 1,
            PageClass::Internal => stat.internal_pages += 1,
            PageClass::Free => {
                stat.free_pages += 1;
                continue;
            }
        }
        let used = PAGE_SIZE - PAGE_HEADER_SIZE - page.free_space();
        let percent = (used * 100 / (PAGE_SIZE - PAGE_HEADER_SIZE)).min(100) as u8;
        let bucket = percent / 10 * 10;
        *histogram.entry(bucket).or_insert(0) += 1;
    }
    stat.fill_factor = histogram.into_iter().collect();
    Ok(stat)
}

/// Page-level inspection shared by every access method.
pub trait PageInspect {
    /// Returns the decoded header of `block`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when the page
    /// cannot be read.
    fn page_header(&mut self, block: u32) -> Result<PageHeaderInfo, IndexError>;

    /// Returns the decoded items of `block`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when the page
    /// cannot be read or decoded.
    fn index_items(&mut self, block: u32) -> Result<Vec<IndexItem>, IndexError>;

    /// Returns a whole-index summary.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when the
    /// relation cannot be scanned.
    fn stat(&mut self) -> Result<IndexStat, IndexError>;
}
