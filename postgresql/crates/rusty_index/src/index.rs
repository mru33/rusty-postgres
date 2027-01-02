//! The B-tree access method.
//!
//! [`BTreeIndex`] is a single-writer B-tree over byte-encoded keys. See the
//! crate documentation for the page format.

use std::collections::BTreeSet;
use std::marker::PhantomData;
use std::path::Path;

use rusty_storage::page::{PAGE_SIZE, Page};
use rusty_types::oid::{OID_BYTEA, OID_INVALID};
use rusty_wal::WalWriter;

use crate::am::IndexKind;
use crate::amcheck::{CheckError, CheckReport};
use crate::btree_wal::{BTREE_RMID, BTreeWalOp};
use crate::error::IndexError;
use crate::key::{KeyComparator, OrdComparator};
use crate::layout::{
    self, INVALID_BLOCK, InternalEntry, LeafEntry, LeafPosting, PageHeader, PageKind, Separator,
};
use crate::pageinspect::{
    FLAG_INTERNAL, FLAG_LEAF, IndexItem, IndexStat, PageClass, PageHeaderInfo, PageInspect,
    scan_stat,
};
use crate::stats::BTreeStats;
use crate::store::Store;
use crate::tid::Tid;

/// Largest key accepted by the index, in bytes.
///
/// PostgreSQL keeps an index tuple below roughly a third of a page so a page
/// always holds enough entries for a balanced tree. This constant applies the
/// same idea to our leaf payload (`key + tid`) and internal downlinks.
pub const MAX_KEY_SIZE: usize = 2700;

/// Maximum number of independent errors one amcheck pass records.
const AMCHECK_BUDGET: usize = 64;

/// One entry produced by an index-only scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexOnlyEntry {
    /// Heap tuple identifier.
    pub tid: Tid,
    /// Stored `INCLUDE` payload, when the entry has one.
    pub payload: Option<Vec<u8>>,
    /// Whether the heap must still be visited for visibility or missing data.
    pub heap_fetch: bool,
}

/// A tuple identifier paired with its optional `INCLUDE` payload.
pub type PayloadEntry = (Tid, Option<Vec<u8>>);

const META_BLOCK: u32 = 0;
const META_MAGIC: u32 = 0x5258_4D50;
const FORMAT_VERSION: u32 = 3;
const META_LEN: usize = 36;
const FLAG_UNIQUE: u32 = 1;

/// The persisted state of an index build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildState {
    /// The index is complete and usable.
    Valid,
    /// Every entry has been inserted but the index has not been validated.
    Ready,
    /// A build is in progress and the index must not be used for queries.
    Building,
}

impl BuildState {
    const fn as_u32(self) -> u32 {
        match self {
            Self::Valid => 0,
            Self::Ready => 1,
            Self::Building => 2,
        }
    }

    fn from_u32(value: u32) -> Result<Self, IndexError> {
        match value {
            0 => Ok(Self::Valid),
            1 => Ok(Self::Ready),
            2 => Ok(Self::Building),
            other => Err(IndexError::Corrupt(format!("unknown build state {other}"))),
        }
    }

    /// Returns a short lowercase name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Ready => "ready",
            Self::Building => "building",
        }
    }
}

/// The contents of the metapage.
#[derive(Debug, Clone)]
pub(crate) struct Meta {
    pub(crate) root: u32,
    pub(crate) level: u32,
    pub(crate) key_type: u32,
    pub(crate) item_type: u32,
    pub(crate) flags: u32,
    pub(crate) free_head: u32,
    pub(crate) build_state: BuildState,
}

impl Meta {
    fn unique(&self) -> bool {
        self.flags & FLAG_UNIQUE != 0
    }

    fn encode(&self) -> [u8; META_LEN] {
        let mut bytes = [0u8; META_LEN];
        bytes[0..4].copy_from_slice(&META_MAGIC.to_le_bytes());
        bytes[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.root.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.level.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.key_type.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.item_type.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.flags.to_le_bytes());
        bytes[28..32].copy_from_slice(&self.free_head.to_le_bytes());
        bytes[32..36].copy_from_slice(&self.build_state.as_u32().to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != META_LEN {
            return Err(IndexError::Corrupt(format!(
                "metapage payload is {} bytes, expected {META_LEN}",
                bytes.len()
            )));
        }
        let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if magic != META_MAGIC {
            return Err(IndexError::Corrupt(format!(
                "metapage magic {magic:#010x} is not a B-tree metapage"
            )));
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != FORMAT_VERSION {
            return Err(IndexError::Corrupt(format!(
                "unsupported B-tree format version {version}"
            )));
        }
        Ok(Self {
            root: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            level: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            key_type: u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
            item_type: u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
            flags: u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]),
            free_head: u32::from_le_bytes([bytes[28], bytes[29], bytes[30], bytes[31]]),
            build_state: BuildState::from_u32(u32::from_le_bytes([
                bytes[32], bytes[33], bytes[34], bytes[35],
            ]))?,
        })
    }
}

pub(crate) fn read_meta(store: &mut Store) -> Result<Meta, IndexError> {
    let page = store.read(META_BLOCK)?;
    if page.special() != PAGE_SIZE as u16 {
        return Err(IndexError::Corrupt(
            "metapage carries a B-tree page header".into(),
        ));
    }
    let payload = page
        .get_item(0)
        .map_err(|err| IndexError::Corrupt(format!("metapage item: {err}")))?;
    Meta::decode(payload)
}

fn write_meta(store: &mut Store, meta: &Meta) -> Result<(), IndexError> {
    let mut page = Page::new();
    page.init();
    page.insert_item(&meta.encode())
        .map_err(|err| IndexError::Corrupt(format!("metapage insert: {err}")))?;
    store.write(META_BLOCK, &mut page)
}

/// Result of inserting into one subtree.
enum InsertOutcome {
    /// The subtree did not split; `high_key` is its current upper boundary.
    Done { inserted: bool, high_key: Separator },
    /// The subtree split into the original page plus a new right page.
    Split {
        inserted: bool,
        left_high: Separator,
        right: u32,
        right_high: Separator,
    },
}

#[derive(Clone, Copy)]
struct BatchInsertEntry<'a> {
    key: &'a [u8],
    tid: Tid,
    input_index: usize,
}

struct PlannedInsertPage {
    block: u32,
    page: Page,
}

impl InsertOutcome {
    fn inserted(&self) -> bool {
        match self {
            Self::Done { inserted, .. } | Self::Split { inserted, .. } => *inserted,
        }
    }
}

/// Result of deleting from one subtree.
struct DeleteOutcome {
    deleted: bool,
    high_key: Separator,
    underflow: bool,
}

fn leaf_separator(entry: &LeafEntry) -> Separator {
    Separator {
        key: entry.key.clone(),
        tid: entry.tid,
    }
}

fn last_leaf_separator(entries: &[LeafEntry]) -> Separator {
    entries
        .last()
        .map(leaf_separator)
        .unwrap_or_else(Separator::empty)
}

fn posting_separator(posting: &LeafPosting) -> Separator {
    Separator {
        key: posting.key.clone(),
        tid: posting.tids.last().copied().unwrap_or(Tid::new(0)),
    }
}

fn last_posting_separator(postings: &[LeafPosting]) -> Separator {
    postings
        .last()
        .map(posting_separator)
        .unwrap_or_else(Separator::empty)
}

#[allow(dead_code)]
fn postings_to_entries(postings: &[LeafPosting]) -> Vec<LeafEntry> {
    let mut entries = Vec::new();
    for posting in postings {
        for tid in &posting.tids {
            entries.push(LeafEntry {
                key: posting.key.clone(),
                tid: *tid,
            });
        }
    }
    entries
}

fn encode_postings(postings: &[LeafPosting]) -> Vec<Vec<u8>> {
    postings
        .iter()
        .map(|posting| {
            layout::encode_leaf_posting_with(&posting.key, &posting.tids, &posting.payloads)
        })
        .collect()
}

fn merge_postings<C: KeyComparator>(mut postings: Vec<LeafPosting>) -> Vec<LeafPosting> {
    postings.sort_by(|left, right| C::compare(&left.key, &right.key));
    let mut merged: Vec<LeafPosting> = Vec::new();
    for posting in postings {
        if let Some(last) = merged.last_mut()
            && C::compare(&last.key, &posting.key) == std::cmp::Ordering::Equal
        {
            last.tids.extend(posting.tids);
            last.payloads.extend(posting.payloads);
            let mut entries: Vec<(Tid, Option<Vec<u8>>)> =
                last.tids.drain(..).zip(last.payloads.drain(..)).collect();
            entries.sort_by_key(|(tid, _)| *tid);
            entries.dedup_by_key(|(tid, _)| *tid);
            for (tid, payload) in entries {
                last.tids.push(tid);
                last.payloads.push(payload);
            }
        } else {
            merged.push(posting);
        }
    }
    merged
}

fn last_internal_separator(entries: &[InternalEntry]) -> Separator {
    entries
        .last()
        .map(|entry| entry.high.clone())
        .unwrap_or_else(Separator::empty)
}

fn compare_separators<C: KeyComparator>(a: &Separator, b: &Separator) -> std::cmp::Ordering {
    C::compare(&a.key, &b.key).then_with(|| a.tid.cmp(&b.tid))
}

/// A disk-backed B-tree index.
///
/// `C` supplies the key order. The default [`OrdComparator`] compares keys as
/// unsigned lexicographic byte strings. All mutating operations take
/// `&mut self`, making the type a single-writer index.
pub struct BTreeIndex<C: KeyComparator = OrdComparator> {
    pub(crate) store: Store,
    pub(crate) meta: Meta,
    pub(crate) wal: Option<WalWriter>,
    _comparator: PhantomData<C>,
}

impl<C: KeyComparator> BTreeIndex<C> {
    /// Creates a new, empty index at `path`.
    ///
    /// `unique` makes the index reject a second entry with the same key. The
    /// path should not already contain segments of another relation.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] when the relation cannot be created or
    /// initialised.
    pub fn create(path: impl AsRef<Path>, unique: bool) -> Result<Self, IndexError> {
        let mut store = Store::create(path)?;
        let meta_block = store.alloc()?;
        if meta_block != META_BLOCK {
            return Err(IndexError::Corrupt("metapage is not block 0".into()));
        }
        let root = store.alloc()?;
        let mut page = Page::new();
        layout::init_empty(&mut page, &PageHeader::new(PageKind::Leaf, 0))?;
        store.write(root, &mut page)?;
        let meta = Meta {
            root,
            level: 0,
            key_type: OID_BYTEA,
            item_type: OID_INVALID,
            flags: if unique { FLAG_UNIQUE } else { 0 },
            free_head: INVALID_BLOCK,
            build_state: BuildState::Valid,
        };
        write_meta(&mut store, &meta)?;
        Ok(Self {
            store,
            meta,
            wal: None,
            _comparator: PhantomData,
        })
    }

    /// Opens an existing index at `path`.
    ///
    /// The comparator is a compile-time property and is not stored on disk.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] when the relation cannot be opened and
    /// [`IndexError::Corrupt`] when the metapage is invalid.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let mut store = Store::open(path)?;
        let meta = read_meta(&mut store)?;
        if meta.root == INVALID_BLOCK || meta.root >= store.nblocks() {
            return Err(IndexError::Corrupt(format!(
                "metapage root {} is outside the {}-block relation",
                meta.root,
                store.nblocks()
            )));
        }
        if meta.level > u32::from(u16::MAX) {
            return Err(IndexError::Corrupt(format!(
                "metapage level {} exceeds the page-header limit",
                meta.level
            )));
        }
        Ok(Self {
            store,
            meta,
            wal: None,
            _comparator: PhantomData,
        })
    }

    /// Returns `true` when the index enforces key uniqueness.
    #[must_use]
    pub fn is_unique(&self) -> bool {
        self.meta.unique()
    }

    /// Returns the number of levels below the root (a leaf root is level 0).
    #[must_use]
    pub fn level(&self) -> u32 {
        self.meta.level
    }

    /// Returns the root block number.
    #[must_use]
    pub fn root_block(&self) -> u32 {
        self.meta.root
    }

    /// Returns the persisted build state.
    #[must_use]
    pub fn build_state(&self) -> BuildState {
        self.meta.build_state
    }

    /// Starts (or restarts) a resumable build.
    ///
    /// The state is persisted as [`BuildState::Building`]. Entries inserted
    /// while building remain searchable, but [`validate`](Self::validate)
    /// rejects the index until the build is finished and validated.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Storage`] / [`IndexError::Corrupt`] on I/O errors.
    pub fn begin_build(&mut self) -> Result<(), IndexError> {
        self.meta.build_state = BuildState::Building;
        write_meta(&mut self.store, &self.meta)
    }

    /// Inserts every missing entry from `sorted` and reports how many were new.
    ///
    /// The input must be sorted by `(key, tid)` like [`bulk_build`](Self::bulk_build).
    /// Re-running the call after a crash is idempotent: entries already present
    /// are skipped. The build state stays [`BuildState::Building`]; call
    /// [`finish_build`](Self::finish_build) afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when the input is unsorted, the index is
    /// not building, or a page cannot be read.
    pub fn resume_build(&mut self, sorted: &[(Vec<u8>, Tid)]) -> Result<u64, IndexError> {
        if self.meta.build_state != BuildState::Building {
            return Err(IndexError::Corrupt(format!(
                "cannot resume a build in state {}",
                self.meta.build_state.as_str()
            )));
        }
        for pair in sorted.windows(2) {
            if C::compare(&pair[0].0, &pair[1].0) == std::cmp::Ordering::Greater {
                return Err(IndexError::Corrupt(
                    "resume input is not sorted by key".into(),
                ));
            }
        }
        let mut inserted = 0u64;
        for (key, tid) in sorted {
            let present = self.search(key)?.iter().any(|existing| existing == tid)
                || (self.meta.unique() && !self.search(key)?.is_empty());
            if !present && self.insert(key, *tid)? {
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    /// Marks a build as ready for validation.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when no build is in progress.
    pub fn finish_build(&mut self) -> Result<(), IndexError> {
        if self.meta.build_state != BuildState::Building {
            return Err(IndexError::Corrupt(
                "cannot finish a build that is not in progress".into(),
            ));
        }
        self.meta.build_state = BuildState::Ready;
        write_meta(&mut self.store, &self.meta)
    }

    /// Validates a completed build and promotes it to [`BuildState::Valid`].
    ///
    /// A [`BuildState::Building`] index is rejected immediately. A
    /// [`BuildState::Ready`] index is checked and then marked valid.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] when the build is incomplete or the
    /// structure is invalid.
    pub fn validate(&mut self) -> Result<(), IndexError> {
        match self.meta.build_state {
            BuildState::Building => Err(IndexError::Corrupt(
                "index build is still in progress".into(),
            )),
            BuildState::Ready => {
                self.check()?;
                self.meta.build_state = BuildState::Valid;
                write_meta(&mut self.store, &self.meta)
            }
            BuildState::Valid => self.check(),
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

    /// Attaches a WAL writer so later mutations emit page-image records.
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
                .map_err(|error| IndexError::Corrupt(format!("B-tree WAL flush: {error}")))?;
        }
        Ok(())
    }

    fn log_snapshot(&mut self, op: BTreeWalOp) -> Result<(), IndexError> {
        let blocks = self.store.nblocks();
        let Some(wal) = self.wal.as_mut() else {
            return Ok(());
        };
        for block in 0..blocks {
            let page = self.store.read(block)?;
            let payload = crate::btree_wal::encode_page_image(op, block, &page);
            wal.append(0, BTREE_RMID, op.as_u8(), &payload)
                .map_err(|error| IndexError::Corrupt(format!("B-tree WAL append: {error}")))?;
        }
        Ok(())
    }

    fn alloc_block(&mut self) -> Result<u32, IndexError> {
        if self.meta.free_head == INVALID_BLOCK {
            return self.store.alloc();
        }
        let block = self.meta.free_head;
        let page = self.store.read(block)?;
        let header = layout::read_header(&page)?;
        if header.kind != PageKind::Free {
            return Err(IndexError::Corrupt(format!(
                "free-list block {block} is not marked free"
            )));
        }
        self.meta.free_head = header.right;
        Ok(block)
    }

    fn free_block(&mut self, block: u32) -> Result<(), IndexError> {
        let header = PageHeader {
            kind: PageKind::Free,
            level: 0,
            right: self.meta.free_head,
            left: INVALID_BLOCK,
            nentries: 0,
        };
        let mut page = Page::new();
        layout::init_empty(&mut page, &header)?;
        self.store.write(block, &mut page)?;
        self.meta.free_head = block;
        Ok(())
    }

    /// Inserts `(key, tid)` and reports whether a new entry was stored.
    ///
    /// For a unique index a second entry with the same key is rejected and
    /// `Ok(false)` is returned. For a non-unique index the same key may appear
    /// with different tuple identifiers; an exact `(key, tid)` duplicate also
    /// returns `Ok(false)`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on I/O or page
    /// corruption.
    pub fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        self.insert_entry(key, tid, None)
    }

    /// Inserts a batch of `(key, tid)` entries and returns one inserted flag per
    /// input entry.
    ///
    /// Entries that fit in the existing leaf and internal pages are grouped by
    /// their target subtree, merged into each page once, and written once per
    /// changed page. If the batch would split any page, the operation falls
    /// back to the ordinary insertion path for the entire batch.
    ///
    /// For unique indexes, repeated keys follow repeated [`insert`](Self::insert)
    /// semantics: the first new key is stored and later copies return `false`.
    /// For non-unique indexes, an exact `(key, tid)` duplicate returns `false`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O errors.
    pub fn insert_batch(&mut self, entries: &[(Vec<u8>, Tid)]) -> Result<Vec<bool>, IndexError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        for (key, _) in entries {
            Self::check_key(key)?;
        }

        let unique = self.meta.unique();
        let mut batch: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(input_index, (key, tid))| BatchInsertEntry {
                key,
                tid: *tid,
                input_index,
            })
            .collect();
        batch.sort_by(|left, right| {
            C::compare(left.key, right.key).then_with(|| {
                if unique {
                    std::cmp::Ordering::Equal
                } else {
                    left.tid.cmp(&right.tid)
                }
            })
        });

        let mut inserted = vec![false; entries.len()];
        let mut pages = Vec::new();
        let plan = self.plan_insert_batch_node(
            self.meta.root,
            &batch,
            &mut inserted,
            &mut pages,
        )?;
        let Some((_, changed)) = plan else {
            return entries
                .iter()
                .map(|(key, tid)| self.insert(key, *tid))
                .collect();
        };
        if !changed {
            return Ok(inserted);
        }

        for mut planned in pages {
            self.store.write(planned.block, &mut planned.page)?;
        }
        self.log_snapshot(BTreeWalOp::Insert)?;
        Ok(inserted)
    }

    fn plan_insert_batch_node(
        &mut self,
        block: u32,
        incoming: &[BatchInsertEntry<'_>],
        inserted: &mut [bool],
        pages: &mut Vec<PlannedInsertPage>,
    ) -> Result<Option<(Separator, bool)>, IndexError> {
        let mut page = self.store.read(block)?;
        let header = layout::read_header(&page)?;
        match header.kind {
            PageKind::Leaf => {
                let mut postings = layout::read_leaf_postings(&page)?;
                let mut changed = false;
                for item in incoming {
                    let position = postings.partition_point(|posting| {
                        C::compare(&posting.key, item.key) == std::cmp::Ordering::Less
                    });
                    let existing = postings.get(position).is_some_and(|posting| {
                        C::compare(&posting.key, item.key) == std::cmp::Ordering::Equal
                    });
                    if existing {
                        let posting = &mut postings[position];
                        if self.meta.unique() || posting.tids.binary_search(&item.tid).is_ok() {
                            continue;
                        }
                        let tid_position = posting.tids.partition_point(|tid| *tid < item.tid);
                        posting.tids.insert(tid_position, item.tid);
                        posting.payloads.insert(tid_position, None);
                    } else {
                        postings.insert(
                            position,
                            LeafPosting::new(item.key.to_vec(), vec![item.tid]),
                        );
                    }
                    inserted[item.input_index] = true;
                    changed = true;
                }
                let high = last_posting_separator(&postings);
                if !changed {
                    return Ok(Some((high, false)));
                }
                let items = encode_postings(&postings);
                if !layout::fits(&items) {
                    return Ok(None);
                }
                layout::rebuild(&mut page, &header, &items)?;
                pages.push(PlannedInsertPage { block, page });
                Ok(Some((high, true)))
            }
            PageKind::Internal => {
                let mut entries = layout::read_internal_entries(&page)?;
                if entries.is_empty() {
                    return Err(IndexError::Corrupt(format!(
                        "internal page {block} has no downlinks"
                    )));
                }
                let mut groups: Vec<Vec<BatchInsertEntry<'_>>> =
                    (0..entries.len()).map(|_| Vec::new()).collect();
                for item in incoming {
                    let position = if self.meta.unique() {
                        find_child_key::<C>(&entries, item.key)
                    } else {
                        find_child_full::<C>(&entries, item.key, item.tid)
                    };
                    groups[position].push(*item);
                }

                let mut changed = false;
                let mut high_changed = false;
                for (position, group) in groups.iter().enumerate() {
                    if group.is_empty() {
                        continue;
                    }
                    let child = entries[position].child;
                    let Some((child_high, child_changed)) =
                        self.plan_insert_batch_node(child, group, inserted, pages)?
                    else {
                        return Ok(None);
                    };
                    if child_changed {
                        changed = true;
                        if entries[position].high != child_high {
                            entries[position].high = child_high;
                            high_changed = true;
                        }
                    }
                }
                let high = last_internal_separator(&entries);
                if !changed || !high_changed {
                    return Ok(Some((high, changed)));
                }
                let items: Vec<Vec<u8>> = entries
                    .iter()
                    .map(|entry| layout::encode_internal(entry.child, &entry.high))
                    .collect();
                if !layout::fits(&items) {
                    return Ok(None);
                }
                layout::rebuild(&mut page, &header, &items)?;
                pages.push(PlannedInsertPage { block, page });
                Ok(Some((last_internal_separator(&entries), true)))
            }
            PageKind::Free => Err(IndexError::Corrupt(format!(
                "tree reached free page {block}"
            ))),
        }
    }

    /// Inserts `(key, tid)` together with an `INCLUDE` payload.
    ///
    /// The payload is stored in the leaf posting next to the tuple identifier,
    /// so an index-only scan can return it without visiting the heap. The
    /// payload must not exceed [`MAX_KEY_SIZE`].
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key or payload and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on I/O or page
    /// corruption.
    pub fn insert_with_payload(
        &mut self,
        key: &[u8],
        tid: Tid,
        payload: &[u8],
    ) -> Result<bool, IndexError> {
        Self::check_key(payload)?;
        self.insert_entry(key, tid, Some(payload))
    }

    fn insert_entry(
        &mut self,
        key: &[u8],
        tid: Tid,
        payload: Option<&[u8]>,
    ) -> Result<bool, IndexError> {
        Self::check_key(key)?;
        let before_level = self.meta.level;
        let outcome = self.insert_at(self.meta.root, key, tid, payload)?;
        let inserted = outcome.inserted();
        let split = matches!(&outcome, InsertOutcome::Split { .. });
        if let InsertOutcome::Split {
            left_high,
            right,
            right_high,
            ..
        } = outcome
        {
            let new_level = self
                .meta
                .level
                .checked_add(1)
                .filter(|level| *level <= u32::from(u16::MAX))
                .ok_or_else(|| IndexError::Corrupt("B-tree is too deep".into()))?;
            let new_root = self.alloc_block()?;
            let items = vec![
                layout::encode_internal(self.meta.root, &left_high),
                layout::encode_internal(right, &right_high),
            ];
            let header = PageHeader::new(PageKind::Internal, new_level as u16);
            let mut page = Page::new();
            layout::rebuild(&mut page, &header, &items)?;
            self.store.write(new_root, &mut page)?;
            self.meta.root = new_root;
            self.meta.level = new_level;
        }
        if split {
            write_meta(&mut self.store, &self.meta)?;
        }
        if inserted {
            if split {
                self.log_snapshot(BTreeWalOp::Split)?;
                if self.meta.level > before_level {
                    self.log_snapshot(BTreeWalOp::NewRoot)?;
                }
            } else {
                self.log_snapshot(BTreeWalOp::Insert)?;
            }
        }
        Ok(inserted)
    }

    fn insert_at(
        &mut self,
        block: u32,
        key: &[u8],
        tid: Tid,
        payload: Option<&[u8]>,
    ) -> Result<InsertOutcome, IndexError> {
        let page = self.store.read(block)?;
        let header = layout::read_header(&page)?;
        match header.kind {
            PageKind::Leaf => self.insert_into_leaf(block, page, header, key, tid, payload),
            PageKind::Internal => self.insert_into_internal(block, page, header, key, tid, payload),
            PageKind::Free => Err(IndexError::Corrupt(format!(
                "insert reached free page {block}"
            ))),
        }
    }

    fn insert_into_leaf(
        &mut self,
        block: u32,
        mut page: Page,
        header: PageHeader,
        key: &[u8],
        tid: Tid,
        payload: Option<&[u8]>,
    ) -> Result<InsertOutcome, IndexError> {
        let count = page.item_count();
        if count == 0
            || C::compare(layout::leaf_key(&page, count - 1)?, key) == std::cmp::Ordering::Less
        {
            let new_posting = LeafPosting {
                key: key.to_vec(),
                tids: vec![tid],
                payloads: vec![payload.map(<[u8]>::to_vec)],
            };
            let encoded = layout::encode_leaf_posting_with(
                &new_posting.key,
                &new_posting.tids,
                &new_posting.payloads,
            );
            if layout::item_cost(encoded.len()) <= page.free_space() {
                page.insert_item(&encoded).map_err(|err| {
                    IndexError::Corrupt(format!("failed to insert item: {err}"))
                })?;
                let mut header = header;
                header.nentries = page.item_count() as u32;
                layout::write_header(&mut page, &header)?;
                self.store.write(block, &mut page)?;
                return Ok(InsertOutcome::Done {
                    inserted: true,
                    high_key: posting_separator(&new_posting),
                });
            }
            let mut postings = layout::read_leaf_postings(&page)?;
            postings.push(new_posting);
            let items = encode_postings(&postings);
            if layout::fits(&items) {
                layout::rebuild(&mut page, &header, &items)?;
                self.store.write(block, &mut page)?;
                return Ok(InsertOutcome::Done {
                    inserted: true,
                    high_key: last_posting_separator(&postings),
                });
            }
            return self.split_leaf(block, &header, postings, items);
        }

        let mut postings = layout::read_leaf_postings(&page)?;
        let position = postings
            .partition_point(|posting| C::compare(&posting.key, key) == std::cmp::Ordering::Less);
        let existing = position < postings.len()
            && C::compare(&postings[position].key, key) == std::cmp::Ordering::Equal;
        let duplicate = if existing {
            if self.meta.unique() {
                true
            } else {
                postings[position].tids.contains(&tid)
            }
        } else {
            false
        };
        if duplicate {
            return Ok(InsertOutcome::Done {
                inserted: false,
                high_key: last_posting_separator(&postings),
            });
        }
        if existing {
            let tid_position = postings[position]
                .tids
                .partition_point(|entry| *entry < tid);
            postings[position].tids.insert(tid_position, tid);
            postings[position]
                .payloads
                .insert(tid_position, payload.map(<[u8]>::to_vec));
        } else {
            postings.insert(
                position,
                LeafPosting {
                    key: key.to_vec(),
                    tids: vec![tid],
                    payloads: vec![payload.map(<[u8]>::to_vec)],
                },
            );
        }
        let items = encode_postings(&postings);
        if layout::fits(&items) {
            layout::rebuild(&mut page, &header, &items)?;
            self.store.write(block, &mut page)?;
            Ok(InsertOutcome::Done {
                inserted: true,
                high_key: last_posting_separator(&postings),
            })
        } else {
            self.split_leaf(block, &header, postings, items)
        }
    }

    fn split_leaf(
        &mut self,
        block: u32,
        header: &PageHeader,
        postings: Vec<LeafPosting>,
        items: Vec<Vec<u8>>,
    ) -> Result<InsertOutcome, IndexError> {
        // Costs come from the already-encoded page items instead of
        // re-encoding every posting a second time for the split decision.
        let costs: Vec<usize> = items.iter().map(|item| layout::item_cost(item.len())).collect();
        let split = choose_split(&costs)?;
        let (left, right) = postings.split_at(split);
        let left_high = last_posting_separator(left);
        let mut right_high = last_posting_separator(right);
        let next_min = if header.right == INVALID_BLOCK {
            None
        } else {
            let next_page = self.store.read(header.right)?;
            layout::read_leaf_postings(&next_page)?
                .first()
                .map(|posting| posting.key.clone())
        };
        if let Some(prefix) =
            C::separator_prefix(&left_high.key, &right_high.key, next_min.as_deref())
        {
            right_high.key = prefix;
        }
        let right_block = self.alloc_block()?;

        let (left_items, right_items) = items.split_at(split);

        let left_header = PageHeader {
            kind: PageKind::Leaf,
            level: header.level,
            right: right_block,
            left: header.left,
            nentries: 0,
        };
        let right_header = PageHeader {
            kind: PageKind::Leaf,
            level: header.level,
            right: header.right,
            left: block,
            nentries: 0,
        };

        let mut left_page = Page::new();
        layout::rebuild(&mut left_page, &left_header, &left_items)?;
        self.store.write(block, &mut left_page)?;

        let mut right_page = Page::new();
        layout::rebuild(&mut right_page, &right_header, &right_items)?;
        self.store.write(right_block, &mut right_page)?;

        if header.right != INVALID_BLOCK {
            self.set_left_link(header.right, right_block)?;
        }

        Ok(InsertOutcome::Split {
            inserted: true,
            left_high,
            right: right_block,
            right_high,
        })
    }

    fn insert_into_internal(
        &mut self,
        block: u32,
        mut page: Page,
        header: PageHeader,
        key: &[u8],
        tid: Tid,
        payload: Option<&[u8]>,
    ) -> Result<InsertOutcome, IndexError> {
        let mut entries = layout::read_internal_entries(&page)?;
        if entries.is_empty() {
            return Err(IndexError::Corrupt(format!(
                "internal page {block} has no downlinks"
            )));
        }
        let position = if self.meta.unique() {
            find_child_key::<C>(&entries, key)
        } else {
            find_child_full::<C>(&entries, key, tid)
        };
        let child = entries[position].child;
        let outcome = self.insert_at(child, key, tid, payload)?;
        let inserted = outcome.inserted();
        let split = matches!(&outcome, InsertOutcome::Split { .. });
        if !inserted && !split {
            return Ok(InsertOutcome::Done {
                inserted: false,
                high_key: last_internal_separator(&entries),
            });
        }
        match outcome {
            InsertOutcome::Done { high_key, .. } => entries[position].high = high_key,
            InsertOutcome::Split {
                left_high,
                right,
                right_high,
                ..
            } => {
                entries[position].high = left_high;
                entries.insert(
                    position + 1,
                    InternalEntry {
                        child: right,
                        high: right_high,
                    },
                );
            }
        }
        let items: Vec<Vec<u8>> = entries
            .iter()
            .map(|entry| layout::encode_internal(entry.child, &entry.high))
            .collect();
        if layout::fits(&items) {
            layout::rebuild(&mut page, &header, &items)?;
            self.store.write(block, &mut page)?;
            Ok(InsertOutcome::Done {
                inserted,
                high_key: last_internal_separator(&entries),
            })
        } else {
            self.split_internal(block, &header, entries, items, inserted)
        }
    }

    fn split_internal(
        &mut self,
        block: u32,
        header: &PageHeader,
        entries: Vec<InternalEntry>,
        items: Vec<Vec<u8>>,
        inserted: bool,
    ) -> Result<InsertOutcome, IndexError> {
        // Costs come from the already-encoded page items instead of
        // re-encoding every entry a second time for the split decision.
        let costs: Vec<usize> = items.iter().map(|item| layout::item_cost(item.len())).collect();
        let split = choose_split(&costs)?;
        let (left, right) = entries.split_at(split);
        let left_high = last_internal_separator(left);
        let right_high = last_internal_separator(right);
        let right_block = self.alloc_block()?;

        let (left_items, right_items) = items.split_at(split);

        let left_header = PageHeader {
            kind: PageKind::Internal,
            level: header.level,
            right: right_block,
            left: header.left,
            nentries: 0,
        };
        let right_header = PageHeader {
            kind: PageKind::Internal,
            level: header.level,
            right: header.right,
            left: block,
            nentries: 0,
        };

        let mut left_page = Page::new();
        layout::rebuild(&mut left_page, &left_header, &left_items)?;
        self.store.write(block, &mut left_page)?;

        let mut right_page = Page::new();
        layout::rebuild(&mut right_page, &right_header, &right_items)?;
        self.store.write(right_block, &mut right_page)?;

        if header.right != INVALID_BLOCK {
            self.set_left_link(header.right, right_block)?;
        }

        Ok(InsertOutcome::Split {
            inserted,
            left_high,
            right: right_block,
            right_high,
        })
    }

    fn set_left_link(&mut self, block: u32, left: u32) -> Result<(), IndexError> {
        let mut page = self.store.read(block)?;
        let mut header = layout::read_header(&page)?;
        header.left = left;
        layout::write_header(&mut page, &header)?;
        self.store.write(block, &mut page)
    }

    /// Returns every tuple identifier stored for `key`, in index order.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on I/O or page
    /// corruption.
    pub fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        Self::check_key(key)?;
        let mut result = Vec::new();
        for posting in self.matching_postings(key)? {
            result.extend(posting.tids);
        }
        Ok(result)
    }

    fn matching_postings(&mut self, key: &[u8]) -> Result<Vec<LeafPosting>, IndexError> {
        let mut block = self.find_leaf(key)?;
        let mut result = Vec::new();
        let mut steps = 0u32;
        loop {
            let page = self.store.read(block)?;
            let header = layout::read_header(&page)?;
            if header.kind != PageKind::Leaf {
                return Err(IndexError::Corrupt(format!("block {block} is not a leaf")));
            }
            let postings = layout::read_leaf_postings(&page)?;
            let mut saw_greater = false;
            for posting in postings {
                match C::compare(&posting.key, key) {
                    std::cmp::Ordering::Less => {}
                    std::cmp::Ordering::Equal => result.push(posting),
                    std::cmp::Ordering::Greater => {
                        saw_greater = true;
                        break;
                    }
                }
            }
            if saw_greater || header.right == INVALID_BLOCK {
                return Ok(result);
            }
            block = header.right;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt(
                    "leaf sibling chain contains a cycle".into(),
                ));
            }
        }
    }

    /// Returns every stored `INCLUDE` payload for `key`.
    ///
    /// Each tuple is `(tid, payload)`; `None` means the entry was inserted
    /// without a payload. Tuple identifiers are in index order.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on I/O or page
    /// corruption.
    pub fn search_payloads(&mut self, key: &[u8]) -> Result<Vec<PayloadEntry>, IndexError> {
        Self::check_key(key)?;
        let mut result = Vec::new();
        for posting in self.matching_postings(key)? {
            for (position, tid) in posting.tids.iter().enumerate() {
                result.push((*tid, posting.payload(position).map(<[u8]>::to_vec)));
            }
        }
        Ok(result)
    }

    /// Returns index-only scan entries, using the caller's visibility hook.
    ///
    /// `all_visible(tid)` should report whether the heap visibility map marks
    /// the tuple's page all-visible. When it returns `true` the heap fetch can
    /// be skipped; otherwise [`IndexOnlyEntry::heap_fetch`] is `true` even if a
    /// payload is present, because the payload alone cannot prove visibility.
    ///
    /// # Errors
    ///
    /// Same as [`search_payloads`](Self::search_payloads).
    pub fn search_index_only(
        &mut self,
        key: &[u8],
        mut all_visible: impl FnMut(Tid) -> bool,
    ) -> Result<Vec<IndexOnlyEntry>, IndexError> {
        let payloads = self.search_payloads(key)?;
        Ok(payloads
            .into_iter()
            .map(|(tid, payload)| IndexOnlyEntry {
                tid,
                payload,
                heap_fetch: !all_visible(tid),
            })
            .collect())
    }

    /// Returns an iterator over all entries with `start <= key <= end`.
    ///
    /// The scan starts at the leaf that would hold `start` and follows right
    /// sibling links, so it touches only the leaves in range.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] when either bound is oversized and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] when the tree cannot
    /// be navigated.
    pub fn range(&mut self, start: &[u8], end: &[u8]) -> Result<RangeIter<'_, C>, IndexError> {
        Self::check_key(start)?;
        Self::check_key(end)?;
        let block = self.find_leaf(start)?;
        Ok(RangeIter::new(self, block, start.to_vec(), end.to_vec()))
    }

    fn find_leaf(&mut self, key: &[u8]) -> Result<u32, IndexError> {
        let mut block = self.meta.root;
        for _ in 0..=self.meta.level {
            let page = self.store.read(block)?;
            let header = layout::read_header(&page)?;
            match header.kind {
                PageKind::Leaf => return Ok(block),
                PageKind::Internal => {
                    let entries = layout::read_internal_entries(&page)?;
                    if entries.is_empty() {
                        return Err(IndexError::Corrupt(format!(
                            "internal page {block} has no downlinks"
                        )));
                    }
                    block = entries[find_child_key::<C>(&entries, key)].child;
                }
                PageKind::Free => {
                    return Err(IndexError::Corrupt(format!(
                        "search reached free page {block}"
                    )));
                }
            }
        }
        Err(IndexError::Corrupt(
            "tree is deeper than its metadata claims".into(),
        ))
    }

    /// Deletes one entry and reports whether anything was removed.
    ///
    /// A unique index matches on the key alone and ignores `tid`; a non-unique
    /// index removes only the exact `(key, tid)` pair. Pages are merged with a
    /// sibling when the combined entries fit; otherwise a half-empty page is
    /// left in place, as PostgreSQL also does. Freed blocks are marked
    /// [`PageKind::Free`] and are reclaimed by the next
    /// [`bulk_build`](Self::bulk_build).
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on I/O or page
    /// corruption.
    pub fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        Self::check_key(key)?;
        let outcome = self.delete_at(self.meta.root, key, tid)?;
        if !outcome.deleted {
            return Ok(false);
        }
        self.collapse_root_links()?;
        write_meta(&mut self.store, &self.meta)?;
        self.log_snapshot(BTreeWalOp::Delete)?;
        Ok(true)
    }

    /// Removes each `(key, tid)` entry and returns the number removed.
    ///
    /// The final index state is identical to calling [`delete`](Self::delete)
    /// once per entry, but the meta page is written and the full-index WAL
    /// snapshot is logged only once for the whole batch instead of once per
    /// entry, which is the dominant cost of per-row index removal.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    /// Removes each `(key, tid)` entry and returns the number removed.
    ///
    /// The final index state is identical to calling [`delete`](Self::delete)
    /// once per entry, but the meta page is written and the full-index WAL
    /// snapshot is logged only once for the whole batch instead of once per
    /// entry, which is the dominant cost of per-row index removal. All page
    /// traffic of the batch runs through a write-back cache so each touched
    /// page reaches the file once.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key and
    /// [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    pub fn delete_batch(&mut self, entries: &[(Vec<u8>, Tid)]) -> Result<u64, IndexError> {
        if entries.is_empty() {
            return Ok(0);
        }
        for (key, _) in entries {
            Self::check_key(key)?;
        }
        self.store.begin_batch();
        let inner = self.delete_batch_entries(entries);
        // Always flush first: pages rewritten before an error must reach the
        // file, matching the per-entry path where each write was immediate.
        let flush = self.store.end_batch();
        let removed = inner?;
        flush?;
        if removed > 0 {
            self.collapse_root_links()?;
            write_meta(&mut self.store, &self.meta)?;
            self.log_snapshot(BTreeWalOp::Delete)?;
        }
        Ok(removed)
    }

    fn delete_batch_entries(&mut self, entries: &[(Vec<u8>, Tid)]) -> Result<u64, IndexError> {
        let mut removed = 0u64;
        for (key, tid) in entries {
            let outcome = self.delete_at(self.meta.root, key, *tid)?;
            if outcome.deleted {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Removes every entry whose tuple identifier is in `dead_tids`.
    ///
    /// Dead entries are deleted from leaf posting lists, empty postings and
    /// line pointers disappear, fully empty pages are returned to the free
    /// list, empty parents are pruned and the root collapses when it has one
    /// child. Returns the number of removed entries.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] on page or I/O
    /// errors.
    pub fn vacuum(&mut self, dead_tids: &BTreeSet<u64>) -> Result<u64, IndexError> {
        if dead_tids.is_empty() {
            return Ok(0);
        }
        let end = vec![0xFFu8; MAX_KEY_SIZE];
        let entries: Vec<(Vec<u8>, Tid)> = self.range(&[], &end)?.collect::<Result<Vec<_>, _>>()?;
        let mut removed = 0u64;
        for (key, tid) in entries {
            if dead_tids.contains(&tid.raw()) && self.delete(&key, tid)? {
                removed += 1;
            }
        }
        let empty = self.prune_empty_at(self.meta.root, self.meta.level as u16)?;
        if empty {
            let root = self.meta.root;
            let mut page = Page::new();
            layout::init_empty(&mut page, &PageHeader::new(PageKind::Leaf, 0))?;
            self.store.write(root, &mut page)?;
            self.meta.level = 0;
        } else {
            self.collapse_root_links()?;
        }
        write_meta(&mut self.store, &self.meta)?;
        self.log_snapshot(BTreeWalOp::Delete)?;
        Ok(removed)
    }

    fn prune_empty_at(&mut self, block: u32, level: u16) -> Result<bool, IndexError> {
        let mut page = self.store.read(block)?;
        let header = layout::read_header(&page)?;
        match header.kind {
            PageKind::Leaf => {
                if layout::read_leaf_postings(&page)?.is_empty() {
                    let mut marked = page;
                    let mut marked_header = header.clone();
                    marked_header.left = block;
                    layout::write_header(&mut marked, &marked_header)?;
                    self.store.write(block, &mut marked)?;
                    self.unlink_page(block, &header)?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            PageKind::Internal => {
                let mut entries = layout::read_internal_entries(&page)?;
                let child_level = level.checked_sub(1).ok_or_else(|| {
                    IndexError::Corrupt(format!("internal page {block} is at level 0"))
                })?;
                let mut position = 0usize;
                while position < entries.len() {
                    let child = entries[position].child;
                    if self.prune_empty_at(child, child_level)? {
                        self.free_block(child)?;
                        entries.remove(position);
                    } else {
                        position += 1;
                    }
                }
                if entries.is_empty() {
                    self.unlink_page(block, &header)?;
                    return Ok(true);
                }
                let items: Vec<Vec<u8>> = entries
                    .iter()
                    .map(|entry| layout::encode_internal(entry.child, &entry.high))
                    .collect();
                layout::rebuild(&mut page, &header, &items)?;
                self.store.write(block, &mut page)?;
                Ok(false)
            }
            PageKind::Free => Err(IndexError::Corrupt(format!(
                "prune reached free page {block}"
            ))),
        }
    }

    fn unlink_page(&mut self, block: u32, header: &PageHeader) -> Result<(), IndexError> {
        if header.left != INVALID_BLOCK {
            let mut page = self.store.read(header.left)?;
            let mut left = layout::read_header(&page)?;
            left.right = header.right;
            layout::write_header(&mut page, &left)?;
            self.store.write(header.left, &mut page)?;
        }
        if header.right != INVALID_BLOCK {
            let mut page = self.store.read(header.right)?;
            let mut right = layout::read_header(&page)?;
            right.left = header.left;
            layout::write_header(&mut page, &right)?;
            self.store.write(header.right, &mut page)?;
        }
        let _ = block;
        Ok(())
    }

    fn collapse_root_links(&mut self) -> Result<(), IndexError> {
        while self.meta.level > 0 {
            let page = self.store.read(self.meta.root)?;
            let header = layout::read_header(&page)?;
            if header.kind != PageKind::Internal {
                break;
            }
            let entries = layout::read_internal_entries(&page)?;
            if entries.len() != 1 {
                break;
            }
            let child = entries[0].child;
            let root = self.meta.root;
            self.free_block(root)?;
            self.meta.root = child;
            self.meta.level -= 1;
        }
        Ok(())
    }

    fn delete_at(&mut self, block: u32, key: &[u8], tid: Tid) -> Result<DeleteOutcome, IndexError> {
        let page = self.store.read(block)?;
        let header = layout::read_header(&page)?;
        match header.kind {
            PageKind::Leaf => self.delete_from_leaf(block, page, header, key, tid),
            PageKind::Internal => self.delete_from_internal(block, page, header, key, tid),
            PageKind::Free => Err(IndexError::Corrupt(format!(
                "delete reached free page {block}"
            ))),
        }
    }

    fn delete_from_leaf(
        &mut self,
        block: u32,
        mut page: Page,
        header: PageHeader,
        key: &[u8],
        tid: Tid,
    ) -> Result<DeleteOutcome, IndexError> {
        let count = page.item_count();
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match C::compare(layout::leaf_key(&page, mid)?, key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                _ => hi = mid,
            }
        }
        let position = lo;
        let found = position < count
            && C::compare(layout::leaf_key(&page, position)?, key) == std::cmp::Ordering::Equal;
        if !found {
            let high_key = if count == 0 {
                Separator::empty()
            } else {
                posting_separator(&layout::read_leaf_posting(&page, count - 1)?)
            };
            return Ok(DeleteOutcome {
                deleted: false,
                high_key,
                underflow: false,
            });
        }

        if self.meta.unique() {
            let mut items = Vec::with_capacity(count.saturating_sub(1));
            for index in 0..count {
                if index == position {
                    continue;
                }
                let payload = page
                    .get_item(index)
                    .map_err(|err| IndexError::Corrupt(format!("posting item {index}: {err}")))?;
                items.push(payload.to_vec());
            }
            let high_key = if items.is_empty() {
                Separator::empty()
            } else if position == count - 1 {
                posting_separator(&layout::read_leaf_posting(&page, count - 2)?)
            } else {
                posting_separator(&layout::read_leaf_posting(&page, count - 1)?)
            };
            let underflow = underflows(&items);
            layout::rebuild(&mut page, &header, &items)?;
            self.store.write(block, &mut page)?;
            return Ok(DeleteOutcome {
                deleted: true,
                high_key,
                underflow,
            });
        }

        let mut posting = layout::read_leaf_posting(&page, position)?;
        let Some(tid_position) = posting.tids.iter().position(|entry| *entry == tid) else {
            let high_key = posting_separator(&layout::read_leaf_posting(&page, count - 1)?);
            return Ok(DeleteOutcome {
                deleted: false,
                high_key,
                underflow: false,
            });
        };
        posting.tids.remove(tid_position);
        posting.payloads.remove(tid_position);

        let mut items = Vec::with_capacity(count);
        for index in 0..count {
            if index == position {
                if posting.tids.is_empty() {
                    continue;
                }
                items.push(layout::encode_leaf_posting_with(
                    &posting.key,
                    &posting.tids,
                    &posting.payloads,
                ));
            } else {
                let payload = page
                    .get_item(index)
                    .map_err(|err| IndexError::Corrupt(format!("posting item {index}: {err}")))?;
                items.push(payload.to_vec());
            }
        }
        let high_key = if items.is_empty() {
            Separator::empty()
        } else if position == count - 1 {
            if posting.tids.is_empty() {
                posting_separator(&layout::read_leaf_posting(&page, count - 2)?)
            } else {
                posting_separator(&posting)
            }
        } else {
            posting_separator(&layout::read_leaf_posting(&page, count - 1)?)
        };
        let underflow = underflows(&items);
        layout::rebuild(&mut page, &header, &items)?;
        self.store.write(block, &mut page)?;
        Ok(DeleteOutcome {
            deleted: true,
            high_key,
            underflow,
        })
    }

    fn delete_from_internal(
        &mut self,
        block: u32,
        mut page: Page,
        header: PageHeader,
        key: &[u8],
        tid: Tid,
    ) -> Result<DeleteOutcome, IndexError> {
        let mut entries = layout::read_internal_entries(&page)?;
        if entries.is_empty() {
            return Err(IndexError::Corrupt(format!(
                "internal page {block} has no downlinks"
            )));
        }
        let position = if self.meta.unique() {
            find_child_key::<C>(&entries, key)
        } else {
            find_child_full::<C>(&entries, key, tid)
        };
        let outcome = self.delete_at(entries[position].child, key, tid)?;
        if !outcome.deleted && !outcome.underflow {
            return Ok(DeleteOutcome {
                deleted: false,
                high_key: last_internal_separator(&entries),
                underflow: false,
            });
        }
        entries[position].high = outcome.high_key.clone();
        if outcome.underflow {
            self.try_merge(&mut entries, position)?;
        }
        let items: Vec<Vec<u8>> = entries
            .iter()
            .map(|entry| layout::encode_internal(entry.child, &entry.high))
            .collect();
        layout::rebuild(&mut page, &header, &items)?;
        self.store.write(block, &mut page)?;
        Ok(DeleteOutcome {
            deleted: outcome.deleted,
            high_key: last_internal_separator(&entries),
            underflow: underflows(&items),
        })
    }

    /// Merges the child at `position` with an adjacent sibling when the
    /// combined entries fit on one page.
    fn try_merge(
        &mut self,
        entries: &mut Vec<InternalEntry>,
        position: usize,
    ) -> Result<bool, IndexError> {
        let (left_position, right_position) = if position + 1 < entries.len() {
            (position, position + 1)
        } else if position > 0 {
            (position - 1, position)
        } else {
            return Ok(false);
        };
        let left_block = entries[left_position].child;
        let right_block = entries[right_position].child;
        let left_page = self.store.read(left_block)?;
        let right_page = self.store.read(right_block)?;
        let left_header = layout::read_header(&left_page)?;
        let right_header = layout::read_header(&right_page)?;
        if left_header.kind != right_header.kind || left_header.level != right_header.level {
            return Err(IndexError::Corrupt(format!(
                "siblings {left_block} and {right_block} have different kinds or levels"
            )));
        }

        let (items, high_key) = match left_header.kind {
            PageKind::Leaf => {
                let mut merged = layout::read_leaf_postings(&left_page)?;
                merged.extend(layout::read_leaf_postings(&right_page)?);
                let merged = merge_postings::<C>(merged);
                let high = last_posting_separator(&merged);
                (encode_postings(&merged), high)
            }
            PageKind::Internal => {
                let mut merged = layout::read_internal_entries(&left_page)?;
                merged.extend(layout::read_internal_entries(&right_page)?);
                let high = last_internal_separator(&merged);
                let items: Vec<Vec<u8>> = merged
                    .iter()
                    .map(|entry| layout::encode_internal(entry.child, &entry.high))
                    .collect();
                (items, high)
            }
            PageKind::Free => {
                return Err(IndexError::Corrupt(format!(
                    "sibling {left_block} or {right_block} is a free page"
                )));
            }
        };
        if !layout::fits(&items) {
            return Ok(false);
        }

        let merged_header = PageHeader {
            kind: left_header.kind,
            level: left_header.level,
            right: right_header.right,
            left: left_header.left,
            nentries: 0,
        };
        let mut merged_page = Page::new();
        layout::rebuild(&mut merged_page, &merged_header, &items)?;
        self.store.write(left_block, &mut merged_page)?;

        if right_header.right != INVALID_BLOCK {
            self.set_left_link(right_header.right, left_block)?;
        }
        self.free_block(right_block)?;

        entries.remove(right_position);
        entries[left_position].high = high_key;
        Ok(true)
    }

    /// Rebuilds the index from entries sorted by `(key, tid)`.
    ///
    /// The relation is truncated after the metapage and rebuilt bottom-up, so
    /// any free pages from deletes are reclaimed. Input must be strictly
    /// ordered by `(key, tid)`; a unique index additionally rejects repeated
    /// keys. Validation happens before anything is written.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::KeyTooLarge`] for an oversized key,
    /// [`IndexError::Duplicate`] for repeated entries, and
    /// [`IndexError::Corrupt`] when the input is not sorted. Storage failures
    /// are reported as [`IndexError::Storage`].
    pub fn bulk_build(&mut self, sorted: &[(Vec<u8>, Tid)]) -> Result<(), IndexError> {
        for (key, _) in sorted {
            Self::check_key(key)?;
        }
        for pair in sorted.windows(2) {
            let (left_key, left_tid) = &pair[0];
            let (right_key, right_tid) = &pair[1];
            match C::compare(left_key, right_key) {
                std::cmp::Ordering::Greater => {
                    return Err(IndexError::Corrupt(
                        "bulk build input is not sorted by key".into(),
                    ));
                }
                std::cmp::Ordering::Equal => {
                    if self.meta.unique() || left_tid >= right_tid {
                        return Err(IndexError::Duplicate);
                    }
                }
                std::cmp::Ordering::Less => {}
            }
        }

        self.store.truncate(1)?;
        self.meta.free_head = INVALID_BLOCK;
        self.meta.build_state = BuildState::Valid;

        if sorted.is_empty() {
            let block = self.store.alloc()?;
            let mut page = Page::new();
            layout::init_empty(&mut page, &PageHeader::new(PageKind::Leaf, 0))?;
            self.store.write(block, &mut page)?;
            self.meta.root = block;
            self.meta.level = 0;
            return write_meta(&mut self.store, &self.meta);
        }

        let mut postings: Vec<LeafPosting> = Vec::new();
        for (key, tid) in sorted {
            if let Some(last) = postings.last_mut()
                && C::compare(&last.key, key) == std::cmp::Ordering::Equal
            {
                last.tids.push(*tid);
                last.payloads.push(None);
            } else {
                postings.push(LeafPosting::new(key.clone(), vec![*tid]));
            }
        }
        let leaf_costs: Vec<usize> = postings
            .iter()
            .map(|posting| {
                layout::item_cost(
                    layout::encode_leaf_posting_with(
                        &posting.key,
                        &posting.tids,
                        &posting.payloads,
                    )
                    .len(),
                )
            })
            .collect();
        let leaf_ranges = partition_costs(&leaf_costs, layout::capacity());
        let mut leaf_blocks = Vec::with_capacity(leaf_ranges.len());
        for _ in &leaf_ranges {
            leaf_blocks.push(self.store.alloc()?);
        }
        let mut nodes: Vec<(u32, Separator)> = Vec::with_capacity(leaf_ranges.len());
        for (page_number, (start, end)) in leaf_ranges.iter().enumerate() {
            let items = encode_postings(&postings[*start..*end]);
            let header = PageHeader {
                kind: PageKind::Leaf,
                level: 0,
                right: leaf_blocks
                    .get(page_number + 1)
                    .copied()
                    .unwrap_or(INVALID_BLOCK),
                left: if page_number > 0 {
                    leaf_blocks[page_number - 1]
                } else {
                    INVALID_BLOCK
                },
                nentries: 0,
            };
            let mut page = Page::new();
            layout::rebuild(&mut page, &header, &items)?;
            self.store.write(leaf_blocks[page_number], &mut page)?;
            nodes.push((
                leaf_blocks[page_number],
                last_posting_separator(&postings[*start..*end]),
            ));
        }

        let mut level = 0u16;
        while nodes.len() > 1 {
            level = level
                .checked_add(1)
                .ok_or_else(|| IndexError::Corrupt("B-tree is too deep".into()))?;
            let costs: Vec<usize> = nodes
                .iter()
                .map(|(_, high)| layout::item_cost(layout::encode_internal(0, high).len()))
                .collect();
            let ranges = partition_costs(&costs, layout::capacity());
            let mut blocks = Vec::with_capacity(ranges.len());
            for _ in &ranges {
                blocks.push(self.store.alloc()?);
            }
            let mut parents = Vec::with_capacity(ranges.len());
            for (page_number, (start, end)) in ranges.iter().enumerate() {
                let chunk = &nodes[*start..*end];
                let items: Vec<Vec<u8>> = chunk
                    .iter()
                    .map(|(block, high)| layout::encode_internal(*block, high))
                    .collect();
                let header = PageHeader {
                    kind: PageKind::Internal,
                    level,
                    right: blocks
                        .get(page_number + 1)
                        .copied()
                        .unwrap_or(INVALID_BLOCK),
                    left: if page_number > 0 {
                        blocks[page_number - 1]
                    } else {
                        INVALID_BLOCK
                    },
                    nentries: 0,
                };
                let mut page = Page::new();
                layout::rebuild(&mut page, &header, &items)?;
                self.store.write(blocks[page_number], &mut page)?;
                parents.push((blocks[page_number], chunk.last().unwrap().1.clone()));
            }
            nodes = parents;
        }

        self.meta.root = nodes[0].0;
        self.meta.level = u32::from(level);
        write_meta(&mut self.store, &self.meta)
    }

    /// Returns the number of stored entries.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when the leaf
    /// chain cannot be read.
    pub fn len(&mut self) -> Result<u64, IndexError> {
        let mut block = self.leftmost_leaf()?;
        let mut count = 0u64;
        let mut steps = 0u32;
        loop {
            let page = self.store.read(block)?;
            let header = layout::read_header(&page)?;
            if header.kind != PageKind::Leaf {
                return Err(IndexError::Corrupt(format!(
                    "block {block} on the leaf chain is not a leaf"
                )));
            }
            count += layout::read_leaf_postings(&page)?
                .iter()
                .map(|posting| posting.tids.len() as u64)
                .sum::<u64>();
            if header.right == INVALID_BLOCK {
                return Ok(count);
            }
            block = header.right;
            steps += 1;
            if steps > self.store.nblocks() {
                return Err(IndexError::Corrupt("leaf sibling chain has a cycle".into()));
            }
        }
    }

    /// Returns `true` when the index holds no entries.
    ///
    /// # Errors
    ///
    /// Same as [`len`](Self::len).
    pub fn is_empty(&mut self) -> Result<bool, IndexError> {
        Ok(self.len()? == 0)
    }

    /// Returns structural and space statistics for the B-tree.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] / [`IndexError::Storage`] when a page
    /// cannot be read.
    pub fn stats(&mut self) -> Result<BTreeStats, IndexError> {
        let mut stats = BTreeStats {
            level: self.meta.level,
            pages: u64::from(self.store.nblocks()),
            leaf_pages: 0,
            internal_pages: 0,
            free_pages: 0,
            entries: 0,
            average_item_size: 0,
            average_leaf_density: 0.0,
            fill_factor_percent: 0,
            deduplicated_keys: 0,
            posting_entries: 0,
        };
        let mut item_bytes = 0u64;
        let mut leaf_used = 0u64;
        let mut leaf_capacity = 0u64;
        for block in 1..self.store.nblocks() {
            let page = self.store.read(block)?;
            let header = layout::read_header(&page)?;
            match header.kind {
                PageKind::Leaf => {
                    stats.leaf_pages += 1;
                    leaf_capacity += layout::capacity() as u64;
                    for posting in layout::read_leaf_postings(&page)? {
                        let encoded = layout::encode_leaf_posting_with(
                            &posting.key,
                            &posting.tids,
                            &posting.payloads,
                        );
                        stats.deduplicated_keys += 1;
                        stats.posting_entries += posting.tids.len() as u64;
                        stats.entries += posting.tids.len() as u64;
                        item_bytes += encoded.len() as u64;
                        leaf_used += layout::item_cost(encoded.len()) as u64;
                    }
                }
                PageKind::Internal => stats.internal_pages += 1,
                PageKind::Free => stats.free_pages += 1,
            }
        }
        stats.average_item_size = item_bytes.checked_div(stats.deduplicated_keys).unwrap_or(0);
        if leaf_capacity > 0 {
            stats.average_leaf_density = leaf_used as f64 / leaf_capacity as f64;
            stats.fill_factor_percent = (stats.average_leaf_density * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8;
        }
        Ok(stats)
    }

    fn leftmost_leaf(&mut self) -> Result<u32, IndexError> {
        let mut block = self.meta.root;
        for _ in 0..=self.meta.level {
            let page = self.store.read(block)?;
            let header = layout::read_header(&page)?;
            match header.kind {
                PageKind::Leaf => return Ok(block),
                PageKind::Internal => {
                    let entries = layout::read_internal_entries(&page)?;
                    if entries.is_empty() {
                        return Err(IndexError::Corrupt(format!(
                            "internal page {block} has no downlinks"
                        )));
                    }
                    block = entries[0].child;
                }
                PageKind::Free => {
                    return Err(IndexError::Corrupt(format!(
                        "tree reached free page {block}"
                    )));
                }
            }
        }
        Err(IndexError::Corrupt(
            "tree is deeper than its metadata claims".into(),
        ))
    }

    /// Validates the whole index structure.
    ///
    /// Checks that every page checksum is valid, levels decrease by one per
    /// level, internal keys are strictly increasing and equal to their child's
    /// high key, leaf entries are ordered, sibling links form the same chain as
    /// a depth-first traversal, every block is either reachable or marked free,
    /// and there are no cycles.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::Corrupt`] describing the first violated invariant,
    /// or [`IndexError::Storage`] on I/O failure.
    pub fn check(&mut self) -> Result<(), IndexError> {
        let on_disk = read_meta(&mut self.store)?;
        if on_disk.root != self.meta.root
            || on_disk.level != self.meta.level
            || on_disk.flags != self.meta.flags
        {
            return Err(IndexError::Corrupt(
                "metapage differs from in-memory metadata".into(),
            ));
        }
        let blocks = self.store.nblocks();
        if self.meta.root == INVALID_BLOCK || self.meta.root >= blocks {
            return Err(IndexError::Corrupt(format!(
                "root {} is outside the {blocks}-block relation",
                self.meta.root
            )));
        }
        if self.meta.level > u32::from(u16::MAX) {
            return Err(IndexError::Corrupt("metadata level is too large".into()));
        }

        let mut visited = BTreeSet::new();
        let mut leaves = Vec::new();
        self.check_node(
            self.meta.root,
            self.meta.level as u16,
            &mut visited,
            &mut leaves,
        )?;
        if leaves.is_empty() {
            return Err(IndexError::Corrupt("tree has no leaves".into()));
        }

        let mut prev = INVALID_BLOCK;
        let mut current = leaves[0];
        let mut chain = Vec::new();
        let mut previous_max: Option<Separator> = None;
        let mut steps = 0u32;
        while current != INVALID_BLOCK {
            if steps > blocks {
                return Err(IndexError::Corrupt(
                    "leaf sibling chain contains a cycle".into(),
                ));
            }
            let page = self.store.read(current)?;
            let header = layout::read_header(&page)?;
            if header.kind != PageKind::Leaf {
                return Err(IndexError::Corrupt(format!(
                    "block {current} on the leaf chain is not a leaf"
                )));
            }
            if header.left != prev {
                return Err(IndexError::Corrupt(format!(
                    "block {current} has left link {} but its predecessor is {prev}",
                    header.left
                )));
            }
            let entries = layout::read_leaf_entries(&page)?;
            if let Some(first) = entries.first() {
                if let Some(last) = &previous_max
                    && compare_separators::<C>(last, &leaf_separator(first))
                        != std::cmp::Ordering::Less
                {
                    return Err(IndexError::Corrupt(format!(
                        "leaf {current} starts before the previous leaf ends"
                    )));
                }
                previous_max = Some(last_leaf_separator(&entries));
            }
            chain.push(current);
            prev = current;
            current = header.right;
            steps += 1;
        }
        if chain != leaves {
            return Err(IndexError::Corrupt(
                "leaf sibling chain does not match the tree traversal".into(),
            ));
        }

        for block in 1..blocks {
            if visited.contains(&block) {
                continue;
            }
            let page = self.store.read(block)?;
            let header = layout::read_header(&page)?;
            if header.kind != PageKind::Free {
                return Err(IndexError::Corrupt(format!(
                    "block {block} is not reachable from the root"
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
    ) -> Result<Separator, IndexError> {
        if block >= self.store.nblocks() {
            return Err(IndexError::Corrupt(format!(
                "child block {block} is outside the relation"
            )));
        }
        if !visited.insert(block) {
            return Err(IndexError::Corrupt(format!(
                "block {block} is reachable more than once (cycle or shared child)"
            )));
        }
        let page = self.store.read(block)?;
        let header = layout::read_header(&page)?;
        if header.level != expected_level {
            return Err(IndexError::Corrupt(format!(
                "block {block} has level {} but {expected_level} was expected",
                header.level
            )));
        }
        let count = page.item_count();
        if count as u32 != header.nentries {
            return Err(IndexError::Corrupt(format!(
                "block {block} has {count} items but its header claims {}",
                header.nentries
            )));
        }
        match header.kind {
            PageKind::Leaf => {
                leaves.push(block);
                let postings = match layout::read_leaf_postings(&page) {
                    Ok(postings) => postings,
                    Err(IndexError::Corrupt(message)) => {
                        return Err(IndexError::Corrupt(format!("block {block}: {message}")));
                    }
                    Err(other) => return Err(other),
                };
                let mut previous: Option<Vec<u8>> = None;
                for posting in &postings {
                    if posting.key.len() > MAX_KEY_SIZE {
                        return Err(IndexError::Corrupt(format!(
                            "block {block} holds a {}-byte key",
                            posting.key.len()
                        )));
                    }
                    if posting.tids.is_empty() {
                        return Err(IndexError::Corrupt(format!(
                            "leaf {block} has an empty posting list"
                        )));
                    }
                    if self.meta.unique() && posting.tids.len() > 1 {
                        return Err(IndexError::Corrupt(format!(
                            "leaf {block} has several tuple identifiers for one key in a unique index"
                        )));
                    }
                    if posting.payloads.len() != posting.tids.len() {
                        return Err(IndexError::Corrupt(format!(
                            "leaf {block} has mismatched posting payloads"
                        )));
                    }
                    for payload in posting.payloads.iter().flatten() {
                        if payload.len() > MAX_KEY_SIZE {
                            return Err(IndexError::Corrupt(format!(
                                "leaf {block} holds a {}-byte payload",
                                payload.len()
                            )));
                        }
                    }
                    if let Some(previous_key) = &previous {
                        match C::compare(previous_key, &posting.key) {
                            std::cmp::Ordering::Greater => {
                                return Err(IndexError::Corrupt(format!(
                                    "leaf {block} keys are out of order"
                                )));
                            }
                            std::cmp::Ordering::Equal => {
                                return Err(IndexError::Corrupt(format!(
                                    "leaf {block} stores one key more than once"
                                )));
                            }
                            std::cmp::Ordering::Less => {}
                        }
                    }
                    previous = Some(posting.key.clone());
                }
                Ok(last_posting_separator(&postings))
            }
            PageKind::Internal => {
                let entries = layout::read_internal_entries(&page)?;
                if entries.is_empty() {
                    return Err(IndexError::Corrupt(format!(
                        "internal page {block} has no downlinks"
                    )));
                }
                let child_level = expected_level.checked_sub(1).ok_or_else(|| {
                    IndexError::Corrupt(format!("internal page {block} is at level 0"))
                })?;
                let mut previous: Option<Separator> = None;
                for entry in &entries {
                    if entry.high.key.len() > MAX_KEY_SIZE {
                        return Err(IndexError::Corrupt(format!(
                            "block {block} holds a {}-byte downlink key",
                            entry.high.key.len()
                        )));
                    }
                    if let Some(previous_key) = &previous
                        && compare_separators::<C>(previous_key, &entry.high)
                            != std::cmp::Ordering::Less
                    {
                        return Err(IndexError::Corrupt(format!(
                            "internal page {block} keys are not strictly increasing"
                        )));
                    }
                    previous = Some(entry.high.clone());
                    let child_high = self.check_node(entry.child, child_level, visited, leaves)?;
                    if compare_separators::<C>(&child_high, &entry.high)
                        == std::cmp::Ordering::Greater
                    {
                        return Err(IndexError::Corrupt(format!(
                            "downlink in {block} is below child {} high key",
                            entry.child
                        )));
                    }
                }
                Ok(last_internal_separator(&entries))
            }
            PageKind::Free => Err(IndexError::Corrupt(format!(
                "block {block} is marked free but reachable from the root"
            ))),
        }
    }
}

impl<C: KeyComparator> BTreeIndex<C> {
    /// Runs the standard B-tree verification and returns a structured report.
    #[must_use]
    pub fn bt_index_check(&mut self) -> CheckReport {
        self.bt_check(false)
    }

    /// Runs the parent-aware B-tree verification and returns a structured report.
    ///
    /// The parent-aware pass performs the same full traversal as
    /// [`bt_index_check`](Self::bt_index_check), including the downlink/high-key
    /// comparison at every internal page.
    #[must_use]
    pub fn bt_index_parent_check(&mut self) -> CheckReport {
        self.bt_check(true)
    }

    fn bt_check(&mut self, parent: bool) -> CheckReport {
        let pages = u64::from(self.store.nblocks());
        let entries = self.len().unwrap_or(0);
        let mut report = CheckReport::new(pages, entries);
        if self.meta.build_state != BuildState::Valid {
            Self::amcheck_push(
                &mut report,
                None,
                None,
                format!(
                    "index build state is {} instead of valid",
                    self.meta.build_state.as_str()
                ),
            );
        }
        match read_meta(&mut self.store) {
            Ok(on_disk) => {
                if on_disk.root != self.meta.root {
                    Self::amcheck_push(
                        &mut report,
                        Some(self.meta.root),
                        None,
                        "metapage root differs from in-memory metadata",
                    );
                }
                if on_disk.level != self.meta.level {
                    Self::amcheck_push(
                        &mut report,
                        Some(self.meta.root),
                        None,
                        "metapage level differs from in-memory metadata",
                    );
                }
                if on_disk.flags != self.meta.flags {
                    Self::amcheck_push(
                        &mut report,
                        None,
                        None,
                        "metapage flags differ from in-memory metadata",
                    );
                }
                if on_disk.free_head != self.meta.free_head {
                    Self::amcheck_push(
                        &mut report,
                        Some(on_disk.free_head),
                        None,
                        "metapage free-list head differs from in-memory metadata",
                    );
                }
                if on_disk.build_state != self.meta.build_state {
                    Self::amcheck_push(
                        &mut report,
                        None,
                        None,
                        format!(
                            "metapage build state is {} but memory has {}",
                            on_disk.build_state.as_str(),
                            self.meta.build_state.as_str()
                        ),
                    );
                }
            }
            Err(error) => Self::amcheck_push(&mut report, None, None, format!("{error}")),
        }

        let root = self.meta.root;
        if root == INVALID_BLOCK || root >= self.store.nblocks() {
            Self::amcheck_push(
                &mut report,
                Some(root),
                None,
                format!(
                    "root {root} is outside the {}-block relation",
                    self.store.nblocks()
                ),
            );
            return report;
        }
        let mut visited = BTreeSet::new();
        let mut leaves = Vec::new();
        self.bt_check_node(
            root,
            self.meta.level as u16,
            parent,
            &mut visited,
            &mut leaves,
            &mut report,
        );
        self.bt_check_leaf_chain(&leaves, &mut report);
        let free = self.bt_check_free_list(&mut report);
        for block in 1..self.store.nblocks() {
            if visited.contains(&block) || free.contains(&block) {
                continue;
            }
            let message = match self.store.read(block) {
                Ok(page) => match layout::read_header(&page) {
                    Ok(header) if header.kind == PageKind::Free => {
                        "free block is not on the free list".to_string()
                    }
                    Ok(_) => "block is not reachable from the root".to_string(),
                    Err(error) => format!("{error}"),
                },
                Err(error) => format!("{error}"),
            };
            Self::amcheck_push(&mut report, Some(block), None, message);
            if report.errors.len() >= AMCHECK_BUDGET {
                break;
            }
        }
        report
    }

    fn amcheck_push(
        report: &mut CheckReport,
        block: Option<u32>,
        item: Option<u32>,
        message: impl Into<String>,
    ) {
        if report.errors.len() < AMCHECK_BUDGET {
            report.push(CheckError::new(block, item, message));
        }
    }

    fn bt_check_node(
        &mut self,
        block: u32,
        expected_level: u16,
        parent: bool,
        visited: &mut BTreeSet<u32>,
        leaves: &mut Vec<u32>,
        report: &mut CheckReport,
    ) -> Option<Separator> {
        if report.errors.len() >= AMCHECK_BUDGET {
            return None;
        }
        if block >= self.store.nblocks() {
            Self::amcheck_push(
                report,
                Some(block),
                None,
                "child block is outside the relation",
            );
            return None;
        }
        if !visited.insert(block) {
            Self::amcheck_push(
                report,
                Some(block),
                None,
                "block is reachable more than once (cycle or shared child)",
            );
            return None;
        }
        let page = match self.store.read(block) {
            Ok(page) => page,
            Err(error) => {
                Self::amcheck_push(report, Some(block), None, format!("{error}"));
                return None;
            }
        };
        let header = match layout::read_header(&page) {
            Ok(header) => header,
            Err(error) => {
                Self::amcheck_push(report, Some(block), None, format!("{error}"));
                return None;
            }
        };
        if header.level != expected_level {
            Self::amcheck_push(
                report,
                Some(block),
                None,
                format!(
                    "block has level {} but {expected_level} was expected",
                    header.level
                ),
            );
        }
        if page.item_count() as u32 != header.nentries {
            Self::amcheck_push(
                report,
                Some(block),
                None,
                format!(
                    "block has {} items but its header claims {}",
                    page.item_count(),
                    header.nentries
                ),
            );
        }
        match header.kind {
            PageKind::Leaf => {
                leaves.push(block);
                let postings = match layout::read_leaf_postings(&page) {
                    Ok(postings) => postings,
                    Err(IndexError::Corrupt(message)) => {
                        Self::amcheck_push(report, Some(block), None, message);
                        return None;
                    }
                    Err(other) => {
                        Self::amcheck_push(report, Some(block), None, format!("{other}"));
                        return None;
                    }
                };
                let mut previous: Option<Vec<u8>> = None;
                for posting in &postings {
                    if posting.key.len() > MAX_KEY_SIZE {
                        Self::amcheck_push(
                            report,
                            Some(block),
                            None,
                            format!("holds a {}-byte key", posting.key.len()),
                        );
                    }
                    if posting.tids.is_empty() {
                        Self::amcheck_push(report, Some(block), None, "has an empty posting list");
                    }
                    if posting.tids.windows(2).any(|pair| pair[0] >= pair[1]) {
                        Self::amcheck_push(
                            report,
                            Some(block),
                            None,
                            "posting tuple identifiers are not strictly increasing",
                        );
                    }
                    if self.meta.unique() && posting.tids.len() > 1 {
                        Self::amcheck_push(
                            report,
                            Some(block),
                            None,
                            "unique index has several tuple identifiers for one key",
                        );
                    }
                    if posting.payloads.len() != posting.tids.len() {
                        Self::amcheck_push(
                            report,
                            Some(block),
                            None,
                            "posting payload count does not match its tuple identifiers",
                        );
                    }
                    for payload in posting.payloads.iter().flatten() {
                        if payload.len() > MAX_KEY_SIZE {
                            Self::amcheck_push(
                                report,
                                Some(block),
                                None,
                                format!("holds a {}-byte payload", payload.len()),
                            );
                        }
                    }
                    if let Some(previous_key) = &previous {
                        match C::compare(previous_key, &posting.key) {
                            std::cmp::Ordering::Greater => {
                                Self::amcheck_push(
                                    report,
                                    Some(block),
                                    None,
                                    "keys are out of order",
                                );
                            }
                            std::cmp::Ordering::Equal => {
                                Self::amcheck_push(
                                    report,
                                    Some(block),
                                    None,
                                    "stores one key more than once",
                                );
                            }
                            std::cmp::Ordering::Less => {}
                        }
                    }
                    previous = Some(posting.key.clone());
                }
                Some(last_posting_separator(&postings))
            }
            PageKind::Internal => {
                let entries = match layout::read_internal_entries(&page) {
                    Ok(entries) => entries,
                    Err(error) => {
                        Self::amcheck_push(report, Some(block), None, format!("{error}"));
                        return None;
                    }
                };
                if entries.is_empty() {
                    Self::amcheck_push(report, Some(block), None, "internal page has no downlinks");
                    return None;
                }
                let child_level = match expected_level.checked_sub(1) {
                    Some(level) => level,
                    None => {
                        Self::amcheck_push(
                            report,
                            Some(block),
                            None,
                            "internal page is at level 0",
                        );
                        return None;
                    }
                };
                let mut previous: Option<Separator> = None;
                for entry in &entries {
                    if entry.high.key.len() > MAX_KEY_SIZE {
                        Self::amcheck_push(
                            report,
                            Some(block),
                            None,
                            format!("holds a {}-byte downlink key", entry.high.key.len()),
                        );
                    }
                    if let Some(previous_key) = &previous
                        && compare_separators::<C>(previous_key, &entry.high)
                            != std::cmp::Ordering::Less
                    {
                        Self::amcheck_push(
                            report,
                            Some(block),
                            None,
                            "downlink keys are not strictly increasing",
                        );
                    }
                    previous = Some(entry.high.clone());
                    let child_high = self.bt_check_node(
                        entry.child,
                        child_level,
                        parent,
                        visited,
                        leaves,
                        report,
                    );
                    if parent
                        && let Some(child_high) = child_high
                        && compare_separators::<C>(&child_high, &entry.high)
                            == std::cmp::Ordering::Greater
                    {
                        Self::amcheck_push(
                            report,
                            Some(block),
                            None,
                            format!(
                                "downlink for child {} is below the child high key",
                                entry.child
                            ),
                        );
                    }
                }
                Some(last_internal_separator(&entries))
            }
            PageKind::Free => {
                Self::amcheck_push(
                    report,
                    Some(block),
                    None,
                    "block is marked free but reachable from the root",
                );
                None
            }
        }
    }

    fn bt_check_leaf_chain(&mut self, leaves: &[u32], report: &mut CheckReport) {
        if leaves.is_empty() {
            Self::amcheck_push(report, None, None, "tree has no leaves");
            return;
        }
        let mut chain = Vec::new();
        let mut previous = INVALID_BLOCK;
        let mut current = leaves[0];
        let mut previous_max: Option<Separator> = None;
        let mut steps = 0u32;
        while current != INVALID_BLOCK {
            if steps > self.store.nblocks() {
                Self::amcheck_push(
                    report,
                    Some(current),
                    None,
                    "leaf sibling chain contains a cycle",
                );
                break;
            }
            let page = match self.store.read(current) {
                Ok(page) => page,
                Err(error) => {
                    Self::amcheck_push(report, Some(current), None, format!("{error}"));
                    break;
                }
            };
            let header = match layout::read_header(&page) {
                Ok(header) => header,
                Err(error) => {
                    Self::amcheck_push(report, Some(current), None, format!("{error}"));
                    break;
                }
            };
            if header.kind != PageKind::Leaf {
                Self::amcheck_push(
                    report,
                    Some(current),
                    None,
                    "block on the leaf chain is not a leaf",
                );
                break;
            }
            if header.left != previous {
                Self::amcheck_push(
                    report,
                    Some(current),
                    None,
                    format!(
                        "block {current} has left link {} but its predecessor is {previous}",
                        header.left
                    ),
                );
            }
            match layout::read_leaf_postings(&page) {
                Ok(postings) => {
                    if let Some(first) = postings.first() {
                        let first = Separator {
                            key: first.key.clone(),
                            tid: first.tids[0],
                        };
                        if let Some(previous_max) = &previous_max
                            && compare_separators::<C>(previous_max, &first)
                                != std::cmp::Ordering::Less
                        {
                            Self::amcheck_push(
                                report,
                                Some(current),
                                None,
                                "leaf starts before the previous leaf ends",
                            );
                        }
                    }
                    if !postings.is_empty() {
                        previous_max = Some(last_posting_separator(&postings));
                    }
                }
                Err(error) => {
                    Self::amcheck_push(report, Some(current), None, format!("{error}"));
                }
            }
            chain.push(current);
            previous = current;
            current = header.right;
            steps += 1;
        }
        if chain != leaves {
            Self::amcheck_push(
                report,
                None,
                None,
                "leaf sibling chain does not match the tree traversal",
            );
        }
    }

    fn bt_check_free_list(&mut self, report: &mut CheckReport) -> BTreeSet<u32> {
        let mut free = BTreeSet::new();
        let mut block = self.meta.free_head;
        let mut steps = 0u32;
        while block != INVALID_BLOCK {
            if !free.insert(block) {
                Self::amcheck_push(report, Some(block), None, "free list contains a cycle");
                break;
            }
            if block >= self.store.nblocks() {
                Self::amcheck_push(
                    report,
                    Some(block),
                    None,
                    "free-list block is outside the relation",
                );
                break;
            }
            match self.store.read(block) {
                Ok(page) => match layout::read_header(&page) {
                    Ok(header) => {
                        if header.kind != PageKind::Free {
                            Self::amcheck_push(
                                report,
                                Some(block),
                                None,
                                "free-list block is not marked free",
                            );
                            break;
                        }
                        block = header.right;
                    }
                    Err(error) => {
                        Self::amcheck_push(report, Some(block), None, format!("{error}"));
                        break;
                    }
                },
                Err(error) => {
                    Self::amcheck_push(report, Some(block), None, format!("{error}"));
                    break;
                }
            }
            steps += 1;
            if steps > self.store.nblocks() {
                Self::amcheck_push(report, Some(block), None, "free list contains a cycle");
                break;
            }
        }
        free
    }
}

impl<C: KeyComparator> PageInspect for BTreeIndex<C> {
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
        let header = layout::read_header(&page)?;
        let kind = match header.kind {
            PageKind::Leaf => "leaf",
            PageKind::Internal => "internal",
            PageKind::Free => "free",
        };
        let mut info = PageHeaderInfo::new(block, kind, page.item_count() as u32, &page);
        info.level = Some(header.level);
        info.left = Some(header.left);
        info.right = Some(header.right);
        Ok(info)
    }

    fn index_items(&mut self, block: u32) -> Result<Vec<IndexItem>, IndexError> {
        if block == 0 {
            return Ok(Vec::new());
        }
        let page = self.store.read(block)?;
        let header = layout::read_header(&page)?;
        let mut items = Vec::new();
        match header.kind {
            PageKind::Leaf => {
                for (item, posting) in layout::read_leaf_postings(&page)?.into_iter().enumerate() {
                    for (position, tid) in posting.tids.iter().enumerate() {
                        let mut flags = FLAG_LEAF;
                        if posting.payloads[position].is_some() {
                            flags |= crate::pageinspect::FLAG_PAYLOAD;
                        }
                        items.push((item as u32, posting.key.clone(), Some(*tid), flags));
                    }
                }
            }
            PageKind::Internal => {
                for (item, entry) in layout::read_internal_entries(&page)?
                    .into_iter()
                    .enumerate()
                {
                    items.push((
                        item as u32,
                        entry.high.key,
                        Some(entry.high.tid),
                        FLAG_INTERNAL,
                    ));
                }
            }
            PageKind::Free => {}
        }
        Ok(items)
    }

    fn stat(&mut self) -> Result<IndexStat, IndexError> {
        let root = self.meta.root;
        let level = self.meta.level;
        scan_stat(&mut self.store, IndexKind::BTree, root, level, |page| {
            let header = layout::read_header(page)?;
            Ok(match header.kind {
                PageKind::Leaf => PageClass::Leaf,
                PageKind::Internal => PageClass::Internal,
                PageKind::Free => PageClass::Free,
            })
        })
    }
}

/// A lazy range scan over leaf pages.
///
/// Yields `(key, tid)` pairs in index order. Iteration stops at the first key
/// greater than the upper bound. I/O errors are yielded once and end the scan.
pub struct RangeIter<'a, C: KeyComparator> {
    index: &'a mut BTreeIndex<C>,
    start: Vec<u8>,
    end: Vec<u8>,
    block: u32,
    next_block: u32,
    entries: Vec<LeafEntry>,
    position: usize,
    loaded: bool,
    done: bool,
    pages_visited: u32,
}

impl<'a, C: KeyComparator> RangeIter<'a, C> {
    fn new(index: &'a mut BTreeIndex<C>, block: u32, start: Vec<u8>, end: Vec<u8>) -> Self {
        Self {
            index,
            start,
            end,
            block,
            next_block: INVALID_BLOCK,
            entries: Vec::new(),
            position: 0,
            loaded: false,
            done: false,
            pages_visited: 0,
        }
    }

    fn load(&mut self) -> Result<(), IndexError> {
        if self.pages_visited > self.index.store.nblocks() {
            return Err(IndexError::Corrupt(
                "range scan followed a sibling cycle".into(),
            ));
        }
        let page = self.index.store.read(self.block)?;
        let header = layout::read_header(&page)?;
        if header.kind != PageKind::Leaf {
            return Err(IndexError::Corrupt(format!(
                "range scan reached non-leaf block {}",
                self.block
            )));
        }
        self.entries = layout::read_leaf_entries(&page)?;
        self.position = 0;
        self.next_block = header.right;
        self.loaded = true;
        self.pages_visited += 1;
        Ok(())
    }
}

impl<C: KeyComparator> Iterator for RangeIter<'_, C> {
    type Item = Result<(Vec<u8>, Tid), IndexError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            if !self.loaded {
                if self.block == INVALID_BLOCK {
                    self.done = true;
                    return None;
                }
                if let Err(err) = self.load() {
                    self.done = true;
                    return Some(Err(err));
                }
            }
            if self.position < self.entries.len() {
                let entry = &self.entries[self.position];
                self.position += 1;
                if C::compare(&entry.key, &self.start) == std::cmp::Ordering::Less {
                    continue;
                }
                if C::compare(&entry.key, &self.end) == std::cmp::Ordering::Greater {
                    self.done = true;
                    return None;
                }
                return Some(Ok((entry.key.clone(), entry.tid)));
            }
            if self.next_block == INVALID_BLOCK {
                self.done = true;
                return None;
            }
            self.block = self.next_block;
            self.loaded = false;
        }
    }
}

/// Returns the leftmost child whose subtree may contain `key`.
fn find_child_key<C: KeyComparator>(entries: &[InternalEntry], key: &[u8]) -> usize {
    let position = entries
        .partition_point(|entry| C::compare(&entry.high.key, key) == std::cmp::Ordering::Less);
    if position >= entries.len() {
        entries.len() - 1
    } else {
        position
    }
}

/// Returns the child whose subtree may contain the exact `(key, tid)` entry.
fn find_child_full<C: KeyComparator>(entries: &[InternalEntry], key: &[u8], tid: Tid) -> usize {
    let position = entries.partition_point(|entry| match C::compare(&entry.high.key, key) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Equal => entry.high.tid < tid,
        std::cmp::Ordering::Greater => false,
    });
    if position >= entries.len() {
        entries.len() - 1
    } else {
        position
    }
}

fn underflows(items: &[Vec<u8>]) -> bool {
    layout::used(items) * 4 < layout::capacity()
}

/// Picks the split point that balances the two halves while keeping both
/// within one page.
fn choose_split(costs: &[usize]) -> Result<usize, IndexError> {
    let capacity = layout::capacity();
    let total: usize = costs.iter().sum();
    let mut prefix = 0usize;
    let mut best: Option<(usize, usize)> = None;
    for split in 1..costs.len() {
        prefix += costs[split - 1];
        let right = total - prefix;
        if prefix <= capacity && right <= capacity {
            let score = prefix.abs_diff(total / 2);
            if best.is_none_or(|(best_score, _)| score < best_score) {
                best = Some((score, split));
            }
        }
    }
    best.map(|(_, split)| split)
        .ok_or_else(|| IndexError::Corrupt("unable to split a page into two fitting halves".into()))
}

/// Splits `costs` into consecutive groups that each fit in `capacity`.
fn partition_costs(costs: &[usize], capacity: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut used = 0usize;
    for (index, cost) in costs.iter().enumerate() {
        if index > start && used + cost > capacity {
            ranges.push((start, index));
            start = index;
            used = 0;
        }
        used += cost;
    }
    if start < costs.len() {
        ranges.push((start, costs.len()));
    }
    ranges
}

impl<C: KeyComparator> crate::am::IndexAm for BTreeIndex<C> {
    fn insert(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        BTreeIndex::insert(self, key, tid)
    }

    fn search(&mut self, key: &[u8]) -> Result<Vec<Tid>, IndexError> {
        BTreeIndex::search(self, key)
    }

    fn delete(&mut self, key: &[u8], tid: Tid) -> Result<bool, IndexError> {
        BTreeIndex::delete(self, key, tid)
    }

    fn check(&mut self) -> Result<(), IndexError> {
        BTreeIndex::check(self)
    }

    fn kind(&self) -> crate::am::IndexKind {
        crate::am::IndexKind::BTree
    }
}

#[cfg(test)]
mod tests {
    use super::{choose_split, find_child_full, find_child_key, partition_costs};
    use crate::layout::{InternalEntry, Separator, capacity};
    use crate::{OrdComparator, Tid};

    #[test]
    fn split_point_balances_without_overflowing() {
        let costs = vec![10, 10, 10, 10];
        assert_eq!(choose_split(&costs).unwrap(), 2);
        let costs = vec![capacity() / 2 + 1, capacity() / 2 + 1];
        assert_eq!(choose_split(&costs).unwrap(), 1);
    }

    #[test]
    fn split_point_fails_when_an_entry_cannot_fit() {
        let costs = vec![capacity() + 1];
        assert!(choose_split(&costs).is_err());
    }

    #[test]
    fn partition_respects_capacity() {
        let costs = vec![10, 10, 10, 10, 10];
        let ranges = partition_costs(&costs, 25);
        assert_eq!(ranges, vec![(0, 2), (2, 4), (4, 5)]);
        let ranges = partition_costs(&costs, 1000);
        assert_eq!(ranges, vec![(0, 5)]);
        assert!(partition_costs(&[], 10).is_empty());
    }

    #[test]
    fn child_lookup_uses_high_keys() {
        let entries = vec![
            InternalEntry {
                child: 1,
                high: Separator {
                    key: b"b".to_vec(),
                    tid: Tid::new(5),
                },
            },
            InternalEntry {
                child: 2,
                high: Separator {
                    key: b"d".to_vec(),
                    tid: Tid::new(9),
                },
            },
        ];
        assert_eq!(find_child_key::<OrdComparator>(&entries, b"a"), 0);
        assert_eq!(find_child_key::<OrdComparator>(&entries, b"b"), 0);
        assert_eq!(find_child_key::<OrdComparator>(&entries, b"c"), 1);
        assert_eq!(find_child_key::<OrdComparator>(&entries, b"z"), 1);
        assert_eq!(
            find_child_full::<OrdComparator>(&entries, b"b", Tid::new(1)),
            0
        );
        assert_eq!(
            find_child_full::<OrdComparator>(&entries, b"b", Tid::new(6)),
            1
        );
    }
}
