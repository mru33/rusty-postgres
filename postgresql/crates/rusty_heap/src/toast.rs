//! Out-of-line storage for large attribute values (TOAST).
//!
//! A large value is split into fixed-size chunks. Each chunk is one item on a
//! page of a companion `*.toast` relation and stores:
//!
//! | field | size |
//! |-------|------|
//! | magic | 4 bytes |
//! | value id | 8 bytes |
//! | sequence number | 4 bytes |
//! | next chunk block | 4 bytes |
//! | next chunk line pointer | 2 bytes |
//! | flags | 2 bytes |
//! | data length | 4 bytes |
//! | data | variable |
//!
//! Chunks are also registered in a `*.toast.idx` index relation mapping
//! `(value id, sequence number)` to `(block, line pointer)`, so a value is read
//! by index lookups instead of walking the chain. The chain pointers are kept
//! for validation and for reading legacy location-addressed values.
//!
//! Values may be LZ4-compressed per column. Compression happens before
//! chunking; the tuple descriptor records the codec so reads decompress
//! transparently.
//!
//! # Lock order
//!
//! A heap operation takes the table's toast mutex first, then the toast index
//! mutex, then the chunk page latches owned by [`PageStore`]. No lock is held
//! across a heap callback.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use rusty_index::BTreeIndex;
use rusty_storage::{PAGE_SIZE, StorageError};

use crate::error::HeapError;
use crate::page::{compact_page_preserving_indexes, init_page};
use crate::store::{PageStore, fork_path};
use crate::tuple::{MAX_TUPLE_SIZE, ToastReader, ToastWriter};

/// Magic number at the start of every toast chunk (`b"RTOA"`).
pub const TOAST_MAGIC: u32 = 0x414F_5452;
/// Size of a toast chunk header in bytes.
pub const TOAST_CHUNK_HEADER_SIZE: usize = 28;
/// Default payload bytes per toast chunk.
pub const DEFAULT_CHUNK_SIZE: usize = 4096;
/// Block number marking the end of a toast chain.
pub const TOAST_NO_NEXT_BLOCK: u32 = u32::MAX;
/// Upper bound on chunks visited for one value.
const MAX_CHUNKS: usize = 1_000_000;
/// Suffix of the toast index fork.
pub const TOAST_INDEX_SUFFIX: &str = ".idx";

/// A codec applied to a toasted value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Compression {
    /// No compression.
    #[default]
    None,
    /// LZ4 block compression.
    Lz4,
}

impl Compression {
    /// Returns the one-byte tag stored in a tuple descriptor.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Lz4 => 1,
        }
    }

    /// Decodes a tag written by [`Compression::tag`].
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] for an unknown tag.
    pub fn from_tag(tag: u8) -> Result<Self, HeapError> {
        match tag {
            0 => Ok(Self::None),
            1 => Ok(Self::Lz4),
            other => Err(HeapError::Corrupt(format!(
                "unknown compression tag {other}"
            ))),
        }
    }

    /// Compresses `bytes` with this codec.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] when the codec rejects the input.
    pub fn compress(self, bytes: &[u8]) -> Result<Vec<u8>, HeapError> {
        match self {
            Self::None => Ok(bytes.to_vec()),
            Self::Lz4 => rusty_columnar::lz4::compress(bytes)
                .map_err(|err| HeapError::Corrupt(format!("LZ4 compression failed: {err}"))),
        }
    }

    /// Decompresses bytes produced by [`Compression::compress`].
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] when the input is malformed.
    pub fn decompress(self, bytes: &[u8]) -> Result<Vec<u8>, HeapError> {
        match self {
            Self::None => Ok(bytes.to_vec()),
            Self::Lz4 => rusty_columnar::lz4::decompress(bytes)
                .map_err(|err| HeapError::Corrupt(format!("LZ4 decompression failed: {err}"))),
        }
    }
}

/// Counters collected by [`ToastRelation::vacuum`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToastVacuumStats {
    /// Toast values whose chunks were removed.
    pub values_removed: u64,
    /// Chunk line pointers removed.
    pub chunks_removed: u64,
    /// Toast pages compacted.
    pub pages_compacted: u64,
}

/// Size statistics of a toast relation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ToastStats {
    /// Number of toasted values.
    pub values: u64,
    /// Number of stored chunks.
    pub chunks: u64,
    /// Total payload bytes across chunks.
    pub bytes: u64,
    /// Mean payload bytes per chunk.
    pub average_chunk_size: f64,
}

/// One decoded index entry: value id, chunk sequence and chunk location.
type ToastIndexEntries = Vec<(u64, u32, (u32, u16))>;

/// The `(value id, sequence)` to chunk-location index, backed by a B-tree.
struct ToastIndex {
    path: std::path::PathBuf,
    index: Mutex<Option<BTreeIndex>>,
}

impl std::fmt::Debug for ToastIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToastIndex").finish_non_exhaustive()
    }
}

impl ToastIndex {
    fn create(path: &std::path::Path) -> Result<Self, HeapError> {
        Ok(Self {
            path: path.to_path_buf(),
            index: Mutex::new(None),
        })
    }

    fn open_or_create(path: &std::path::Path) -> Result<Self, HeapError> {
        let index = if path.exists() {
            Some(BTreeIndex::open(path).map_err(index_error)?)
        } else {
            None
        };
        Ok(Self {
            path: path.to_path_buf(),
            index: Mutex::new(index),
        })
    }

    fn with_index<R>(
        &self,
        write: bool,
        f: impl FnOnce(&mut BTreeIndex) -> Result<R, HeapError>,
    ) -> Result<Option<R>, HeapError> {
        let mut guard = self
            .index
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            if !write {
                return Ok(None);
            }
            *guard = Some(BTreeIndex::create(&self.path, true).map_err(index_error)?);
        }
        let index = guard
            .as_mut()
            .ok_or_else(|| HeapError::Corrupt("toast index disappeared".into()))?;
        f(index).map(Some)
    }

    fn insert(
        &self,
        value_id: u64,
        sequence: u32,
        block: u32,
        offset: u16,
    ) -> Result<(), HeapError> {
        let key = toast_key(value_id, sequence);
        let tid = rusty_index::Tid::new(chunk_location(block, offset));
        self.with_index(true, |index| {
            let inserted = index.insert(&key, tid).map_err(index_error)?;
            if !inserted {
                let existing = index.search(&key).map_err(index_error)?;
                if existing != vec![tid] {
                    return Err(HeapError::Corrupt(format!(
                        "duplicate toast index entry for value {value_id} chunk {sequence}"
                    )));
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    fn get(&self, value_id: u64, sequence: u32) -> Result<Option<(u32, u16)>, HeapError> {
        let key = toast_key(value_id, sequence);
        let tids = self
            .with_index(false, |index| index.search(&key).map_err(index_error))?
            .unwrap_or_default();
        match tids.as_slice() {
            [] => Ok(None),
            [tid] => Ok(Some(decode_chunk_location(tid.raw()))),
            _ => Err(HeapError::Corrupt(format!(
                "toast index has {} entries for value {value_id} chunk {sequence}",
                tids.len()
            ))),
        }
    }

    fn remove_value(&self, value_id: u64) -> Result<Vec<(u32, u16)>, HeapError> {
        let entries = self.range(value_id)?;
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let locations = self
            .with_index(true, |index| {
                let mut locations = Vec::with_capacity(entries.len());
                for (sequence, block, offset) in &entries {
                    let key = toast_key(value_id, *sequence);
                    let tid = rusty_index::Tid::new(chunk_location(*block, *offset));
                    index.delete(&key, tid).map_err(index_error)?;
                    locations.push((*block, *offset));
                }
                Ok(locations)
            })?
            .unwrap_or_default();
        Ok(locations)
    }

    fn range(&self, value_id: u64) -> Result<Vec<(u32, u32, u16)>, HeapError> {
        let start = toast_key(value_id, 0);
        let end = toast_key_end(value_id);
        Ok(self
            .with_index(false, |index| {
                let mut iter = index.range(&start, &end).map_err(index_error)?;
                let mut entries = Vec::new();
                for entry in &mut iter {
                    let (key, tid) = entry.map_err(index_error)?;
                    let (id, sequence) = decode_toast_key(&key)?;
                    if id != value_id {
                        continue;
                    }
                    let (block, offset) = decode_chunk_location(tid.raw());
                    entries.push((sequence, block, offset));
                }
                Ok(entries)
            })?
            .unwrap_or_default())
    }

    fn value_ids(&self) -> Result<BTreeSet<u64>, HeapError> {
        Ok(self
            .all_entries()?
            .into_iter()
            .map(|(value_id, _, _)| value_id)
            .collect())
    }

    fn max_value_id(&self) -> Result<u64, HeapError> {
        Ok(self.value_ids()?.into_iter().max().unwrap_or(0))
    }

    fn len(&self) -> Result<usize, HeapError> {
        Ok(self
            .with_index(false, |index| {
                Ok(usize::try_from(index.len().map_err(index_error)?).unwrap_or(usize::MAX))
            })?
            .unwrap_or(0))
    }

    fn all_entries(&self) -> Result<ToastIndexEntries, HeapError> {
        let start = [0u8; 12];
        let end = [0xFFu8; 12];
        Ok(self
            .with_index(false, |index| {
                let mut iter = index.range(&start, &end).map_err(index_error)?;
                let mut entries = Vec::new();
                for entry in &mut iter {
                    let (key, tid) = entry.map_err(index_error)?;
                    let (value_id, sequence) = decode_toast_key(&key)?;
                    entries.push((value_id, sequence, decode_chunk_location(tid.raw())));
                }
                Ok(entries)
            })?
            .unwrap_or_default())
    }

    fn check(&self) -> Result<rusty_index::CheckReport, HeapError> {
        Ok(self
            .with_index(false, |index| Ok(index.bt_index_check()))?
            .unwrap_or_default())
    }

    fn flush(&mut self) -> Result<(), HeapError> {
        Ok(())
    }
}

fn toast_key(value_id: u64, sequence: u32) -> [u8; 12] {
    let mut key = [0u8; 12];
    key[0..8].copy_from_slice(&value_id.to_be_bytes());
    key[8..12].copy_from_slice(&sequence.to_be_bytes());
    key
}

fn toast_key_end(value_id: u64) -> [u8; 12] {
    match value_id.checked_add(1) {
        Some(next) => toast_key(next, 0),
        None => [0xFFu8; 12],
    }
}

fn decode_toast_key(key: &[u8]) -> Result<(u64, u32), HeapError> {
    if key.len() < 12 {
        return Err(HeapError::Corrupt("toast index key is truncated".into()));
    }
    let value_id = u64::from_be_bytes(
        key[0..8]
            .try_into()
            .map_err(|_| HeapError::Corrupt("toast index value id has the wrong size".into()))?,
    );
    let sequence = u32::from_be_bytes(
        key[8..12]
            .try_into()
            .map_err(|_| HeapError::Corrupt("toast index sequence has the wrong size".into()))?,
    );
    Ok((value_id, sequence))
}

fn chunk_location(block: u32, offset: u16) -> u64 {
    (u64::from(block) << 16) | u64::from(offset)
}

fn decode_chunk_location(raw: u64) -> (u32, u16) {
    ((raw >> 16) as u32, (raw & 0xFFFF) as u16)
}

fn index_error(err: rusty_index::IndexError) -> HeapError {
    match err {
        rusty_index::IndexError::Storage(err) => HeapError::Storage(err),
        rusty_index::IndexError::Corrupt(message) => HeapError::Corrupt(message),
        other => HeapError::Corrupt(other.to_string()),
    }
}

/// The toast relation of one heap table.
#[derive(Debug)]
pub struct ToastRelation {
    store: PageStore,
    index: ToastIndex,
    last_block: Option<u32>,
    chunk_size: usize,
    next_id: u64,
    column_compression: BTreeMap<usize, Compression>,
}

impl ToastRelation {
    /// Creates an empty toast relation at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the relation cannot be created.
    pub fn create(path: impl AsRef<std::path::Path>) -> Result<Self, HeapError> {
        let path = path.as_ref();
        Ok(Self {
            store: PageStore::create(path)?,
            index: ToastIndex::create(&fork_path(path, TOAST_INDEX_SUFFIX))?,
            last_block: None,
            chunk_size: DEFAULT_CHUNK_SIZE,
            next_id: 1,
            column_compression: BTreeMap::new(),
        })
    }

    /// Opens the toast relation at `path`, creating it when it is missing.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the relation cannot be opened.
    pub fn open_or_create(path: impl AsRef<std::path::Path>) -> Result<Self, HeapError> {
        let path = path.as_ref();
        let store = match PageStore::open(path) {
            Ok(store) => store,
            Err(HeapError::Storage(StorageError::Io(err)))
                if err.kind() == std::io::ErrorKind::NotFound =>
            {
                PageStore::create(path)?
            }
            Err(err) => return Err(err),
        };
        let blocks = store.nblocks()?;
        let last_block = if blocks == 0 {
            None
        } else {
            Some(u32::try_from(blocks - 1).map_err(|_| HeapError::TooLarge)?)
        };
        let index = ToastIndex::open_or_create(&fork_path(path, TOAST_INDEX_SUFFIX))?;
        let next_id = index.max_value_id()?.saturating_add(1).max(1);
        Ok(Self {
            store,
            index,
            last_block,
            chunk_size: DEFAULT_CHUNK_SIZE,
            next_id,
            column_compression: BTreeMap::new(),
        })
    }

    /// Returns the configured chunk payload size.
    #[must_use]
    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// Changes the chunk payload size used by subsequent stores.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the size cannot fit on a page.
    pub fn set_chunk_size(&mut self, chunk_size: usize) -> Result<(), HeapError> {
        if chunk_size == 0 || chunk_size + TOAST_CHUNK_HEADER_SIZE > PAGE_SIZE {
            return Err(HeapError::TooLarge);
        }
        self.chunk_size = chunk_size;
        Ok(())
    }

    /// Sets the compression codec used for `column`.
    pub fn set_column_compression(&mut self, column: usize, compression: Compression) {
        self.column_compression.insert(column, compression);
    }

    /// Returns the compression codec used for `column`.
    #[must_use]
    pub fn column_compression(&self, column: usize) -> Compression {
        self.column_compression
            .get(&column)
            .copied()
            .unwrap_or(Compression::None)
    }

    /// Returns the number of toast pages.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the relation cannot be inspected.
    pub fn nblocks(&self) -> Result<u64, HeapError> {
        self.store.nblocks()
    }

    /// Returns the toast relation's base path.
    #[must_use]
    pub fn path(&self) -> std::path::PathBuf {
        self.store.path()
    }

    /// Returns the toast index path.
    #[must_use]
    pub fn index_path(&self) -> std::path::PathBuf {
        fork_path(&self.store.path(), TOAST_INDEX_SUFFIX)
    }

    /// Returns payload and chunk statistics for the toast relation.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a chunk page cannot be read or a chunk
    /// disagrees with its index entry.
    pub fn stats(&self) -> Result<ToastStats, HeapError> {
        let mut bytes = 0u64;
        for (value_id, sequence, (block, offset)) in self.index.all_entries()? {
            let page = self.store.read(block)?;
            let record = page.get_item(usize::from(offset))?;
            let (chunk_id, chunk_sequence, _, _, data) = decode_chunk(record)?;
            if chunk_id != value_id || chunk_sequence != sequence {
                return Err(HeapError::Corrupt(format!(
                    "toast chunk at {block}/{offset} does not match index entry {value_id}/{sequence}"
                )));
            }
            bytes = bytes
                .checked_add(u64::try_from(data.len()).unwrap_or(u64::MAX))
                .ok_or(HeapError::TooLarge)?;
        }
        let chunks = u64::try_from(self.index.len()?).unwrap_or(u64::MAX);
        let values = u64::try_from(self.index.value_ids()?.len()).unwrap_or(u64::MAX);
        Ok(ToastStats {
            values,
            chunks,
            bytes,
            average_chunk_size: if chunks == 0 {
                0.0
            } else {
                bytes as f64 / chunks as f64
            },
        })
    }

    /// Returns the number of index entries.
    #[must_use]
    pub fn index_len(&self) -> usize {
        self.try_index_len().unwrap_or(0)
    }

    /// Returns the number of index entries, reporting index errors.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the B-tree cannot be read.
    pub fn try_index_len(&self) -> Result<usize, HeapError> {
        self.index.len()
    }

    /// Runs the B-tree access-method check over the toast index.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the index cannot be read.
    pub fn check_index(&self) -> Result<rusty_index::CheckReport, HeapError> {
        self.index.check()
    }

    /// Returns whether `value_id` has any chunks.
    #[must_use]
    pub fn contains(&self, value_id: u64) -> bool {
        self.try_contains(value_id).unwrap_or(false)
    }

    /// Returns whether `value_id` has any chunks, reporting index errors.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the B-tree cannot be read.
    pub fn try_contains(&self, value_id: u64) -> Result<bool, HeapError> {
        Ok(self.index.get(value_id, 0)?.is_some())
    }

    /// Flushes cached toast pages and the index.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when a page cannot be written.
    pub fn flush(&mut self) -> Result<usize, HeapError> {
        let written = self.store.flush()?;
        self.index.flush()?;
        Ok(written)
    }

    fn store_value(&mut self, bytes: &[u8]) -> Result<u64, HeapError> {
        let value_id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or(HeapError::TooLarge)?;
        let chunk_size = self.chunk_size;
        let chunks = if bytes.is_empty() {
            1
        } else {
            bytes.len().div_ceil(chunk_size)
        };
        let mut next = (TOAST_NO_NEXT_BLOCK, 0u16);
        for sequence in (0..chunks).rev() {
            let sequence = u32::try_from(sequence).map_err(|_| HeapError::TooLarge)?;
            let start = sequence as usize * chunk_size;
            let end = (start + chunk_size).min(bytes.len());
            let data = bytes.get(start..end).unwrap_or(&[]);
            let record = encode_chunk_for(value_id, sequence, next.0, next.1, data);
            next = self.insert_chunk(&record)?;
        }
        self.index.flush()?;
        Ok(value_id)
    }

    /// Inserts one encoded chunk and returns its location.
    ///
    /// The chunk page is written before the index entry. A crash between the
    /// two leaves an orphan chunk, which vacuum reclaims; an index entry
    /// without its chunk is corruption.
    fn insert_chunk(&mut self, record: &[u8]) -> Result<(u32, u16), HeapError> {
        let chunk = decode_chunk(record)?;
        let location = match self.last_block {
            Some(block) => {
                let mut page = self.store.read(block)?;
                match page.insert_item(record) {
                    Ok(index) => {
                        self.store.write(block, &page)?;
                        (
                            block,
                            u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
                        )
                    }
                    Err(StorageError::NoSpace) => self.append_chunk(record)?,
                    Err(err) => return Err(err.into()),
                }
            }
            None => self.append_chunk(record)?,
        };
        self.index
            .insert(chunk.0, chunk.1, location.0, location.1)?;
        Ok(location)
    }

    fn append_chunk(&mut self, record: &[u8]) -> Result<(u32, u16), HeapError> {
        let mut page = init_page();
        let index = page.insert_item(record)?;
        let block = self.store.append(&page)?;
        self.last_block = Some(block);
        Ok((
            block,
            u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
        ))
    }

    fn fetch_value(&self, toast_id: u64, total_len: u32) -> Result<Vec<u8>, HeapError> {
        let total_len = total_len as usize;
        if total_len > MAX_TUPLE_SIZE {
            return Err(HeapError::TooLarge);
        }
        let Some(first_chunk) = self.index.get(toast_id, 0)? else {
            return Err(HeapError::Storage(StorageError::Corrupt(format!(
                "toast value {toast_id} has no index entry"
            ))));
        };
        self.fetch_indexed(toast_id, total_len, first_chunk)
    }

    fn fetch_indexed(
        &self,
        toast_id: u64,
        total_len: usize,
        first_chunk: (u32, u16),
    ) -> Result<Vec<u8>, HeapError> {
        let mut out = Vec::with_capacity(total_len);
        let mut indexed_chunk = Some(first_chunk);
        for sequence in 0..u32::try_from(MAX_CHUNKS).unwrap_or(u32::MAX) {
            let Some((block, offset)) = indexed_chunk.take() else {
                break;
            };
            let page = self.store.read(block)?;
            let record = page.get_item(usize::from(offset))?;
            let (value_id, chunk_sequence, next_block, next_offset, data) = decode_chunk(record)?;
            if value_id != toast_id {
                return Err(HeapError::Corrupt(format!(
                    "toast chunk belongs to value {value_id}, expected {toast_id}"
                )));
            }
            if chunk_sequence != sequence {
                return Err(HeapError::Corrupt(format!(
                    "toast chunk has sequence {chunk_sequence}, expected {sequence}"
                )));
            }
            if next_block != TOAST_NO_NEXT_BLOCK {
                let next_chunk = self.index.get(toast_id, sequence + 1)?;
                if next_chunk != Some((next_block, next_offset)) {
                    return Err(HeapError::Corrupt(
                        "toast chain does not match the index".into(),
                    ));
                }
                indexed_chunk = next_chunk;
            }
            out.extend_from_slice(data);
            if out.len() > total_len {
                return Err(HeapError::Corrupt(
                    "toast chunks hold more bytes than the pointer says".into(),
                ));
            }
            if next_block == TOAST_NO_NEXT_BLOCK {
                break;
            }
        }
        if out.len() != total_len {
            return Err(HeapError::Corrupt(format!(
                "toast value has {} bytes, expected {total_len}",
                out.len()
            )));
        }
        Ok(out)
    }

    /// Removes every chunk of `value_id` and returns how many chunks were
    /// removed.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page cannot be read or written.
    fn delete_value(&mut self, value_id: u64) -> Result<usize, HeapError> {
        let locations = self.index.remove_value(value_id)?;
        for (block, offset) in &locations {
            let mut page = self.store.read(*block)?;
            let index = usize::from(*offset);
            if index < page.item_count() && !page.item_id(index)?.is_unused() {
                page.delete_item(index)?;
                self.store.write(*block, &page)?;
            }
        }
        if !locations.is_empty() {
            self.index.flush()?;
        }
        Ok(locations.len())
    }

    /// Removes every chunk of `value_id`.
    ///
    /// Returns `true` when the value had chunks.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page cannot be read or written.
    pub fn delete(&mut self, value_id: u64) -> Result<bool, HeapError> {
        Ok(self.delete_value(value_id)? > 0)
    }

    /// Removes chunks of values not in `live`, compacts toast pages and
    /// flushes the index.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page cannot be read or written.
    pub fn vacuum(&mut self, live: &BTreeSet<u64>) -> Result<ToastVacuumStats, HeapError> {
        let mut stats = ToastVacuumStats::default();
        let orphans: Vec<u64> = self
            .index
            .value_ids()?
            .into_iter()
            .filter(|id| !live.contains(id))
            .collect();
        for value_id in orphans {
            let chunks = self.delete_value(value_id)?;
            if chunks > 0 {
                stats.values_removed += 1;
                stats.chunks_removed += u64::try_from(chunks).unwrap_or(u64::MAX);
            }
        }
        let blocks = u32::try_from(self.store.nblocks()?).map_err(|_| HeapError::TooLarge)?;
        for block in 0..blocks {
            let mut page = self.store.read(block)?;
            if page.item_count() == 0 {
                continue;
            }
            let chunk_count = (0..page.item_count())
                .filter(|&index| {
                    page.item_id(index)
                        .map(|id| !id.is_unused())
                        .unwrap_or(false)
                })
                .count();
            if chunk_count == 0 {
                page.init();
            } else {
                compact_page_preserving_indexes(&mut page)?;
            }
            stats.pages_compacted += 1;
            self.store.write(block, &page)?;
        }
        self.index.flush()?;
        Ok(stats)
    }
}

impl ToastWriter for ToastRelation {
    fn store(&mut self, _type_oid: u32, bytes: &[u8]) -> Result<u64, HeapError> {
        self.store_value(bytes)
    }

    fn maybe_compress(
        &mut self,
        column: usize,
        _type_oid: u32,
        bytes: &[u8],
    ) -> Result<Option<(Vec<u8>, Compression)>, HeapError> {
        let compression = self.column_compression(column);
        if compression == Compression::None {
            return Ok(None);
        }
        let compressed = compression.compress(bytes)?;
        if compressed.len() < bytes.len() {
            Ok(Some((compressed, compression)))
        } else {
            Ok(None)
        }
    }

    fn store_column(
        &mut self,
        _column: usize,
        type_oid: u32,
        bytes: &[u8],
        _compression: Compression,
    ) -> Result<u64, HeapError> {
        self.store(type_oid, bytes)
    }
}

impl ToastReader for ToastRelation {
    fn fetch(&self, toast_id: u64, total_len: u32) -> Result<Vec<u8>, HeapError> {
        self.fetch_value(toast_id, total_len)
    }
}

fn encode_chunk_for(
    value_id: u64,
    sequence: u32,
    next_block: u32,
    next_offset: u16,
    data: &[u8],
) -> Vec<u8> {
    let mut record = Vec::with_capacity(TOAST_CHUNK_HEADER_SIZE + data.len());
    record.extend_from_slice(&TOAST_MAGIC.to_le_bytes());
    record.extend_from_slice(&value_id.to_le_bytes());
    record.extend_from_slice(&sequence.to_le_bytes());
    record.extend_from_slice(&next_block.to_le_bytes());
    record.extend_from_slice(&next_offset.to_le_bytes());
    record.extend_from_slice(&0u16.to_le_bytes());
    record.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_le_bytes());
    record.extend_from_slice(data);
    record
}

#[cfg(test)]
fn encode_chunk(sequence: u32, next_block: u32, next_offset: u16, data: &[u8]) -> Vec<u8> {
    encode_chunk_for(0, sequence, next_block, next_offset, data)
}

fn decode_chunk(record: &[u8]) -> Result<(u64, u32, u32, u16, &[u8]), HeapError> {
    if record.len() < TOAST_CHUNK_HEADER_SIZE {
        return Err(HeapError::Corrupt("toast chunk header is truncated".into()));
    }
    let magic = u32::from_le_bytes([record[0], record[1], record[2], record[3]]);
    if magic != TOAST_MAGIC {
        return Err(HeapError::Corrupt(format!(
            "toast chunk has magic {magic:#010X}"
        )));
    }
    let value_id = u64::from_le_bytes(
        record[4..12]
            .try_into()
            .map_err(|_| HeapError::Corrupt("toast chunk value id is truncated".into()))?,
    );
    let sequence = u32::from_le_bytes([record[12], record[13], record[14], record[15]]);
    let next_block = u32::from_le_bytes([record[16], record[17], record[18], record[19]]);
    let next_offset = u16::from_le_bytes([record[20], record[21]]);
    let length = u32::from_le_bytes([record[24], record[25], record[26], record[27]]);
    let length = usize::try_from(length).map_err(|_| HeapError::TooLarge)?;
    let data = record
        .get(TOAST_CHUNK_HEADER_SIZE..TOAST_CHUNK_HEADER_SIZE + length)
        .ok_or_else(|| HeapError::Corrupt("toast chunk data is truncated".into()))?;
    Ok((value_id, sequence, next_block, next_offset, data))
}

#[cfg(test)]
mod tests {
    use super::{
        Compression, TOAST_CHUNK_HEADER_SIZE, TOAST_MAGIC, TOAST_NO_NEXT_BLOCK, ToastRelation,
        encode_chunk,
    };
    use crate::error::HeapError;
    use crate::test_support::TempDir;
    use crate::tuple::{ToastReader, ToastWriter};

    fn open(dir: &TempDir) -> ToastRelation {
        ToastRelation::create(dir.join("rel.toast")).unwrap()
    }

    #[test]
    fn small_value_roundtrips() {
        let dir = TempDir::new("toast_small");
        let mut toast = open(&dir);
        let id = toast.store(25, b"hello toast").unwrap();
        assert_eq!(toast.fetch(id, 11).unwrap(), b"hello toast");
    }

    #[test]
    fn empty_value_roundtrips() {
        let dir = TempDir::new("toast_empty");
        let mut toast = open(&dir);
        let id = toast.store(25, b"").unwrap();
        assert!(toast.fetch(id, 0).unwrap().is_empty());
    }

    #[test]
    fn multi_chunk_value_roundtrips() {
        let dir = TempDir::new("toast_chunks");
        let mut toast = open(&dir);
        let value: Vec<u8> = (0..10_000u32).map(|byte| (byte % 251) as u8).collect();
        let id = toast.store(17, &value).unwrap();
        assert!(toast.nblocks().unwrap() >= 2);
        assert_eq!(toast.fetch(id, value.len() as u32).unwrap(), value);
    }

    #[test]
    fn value_survives_reopen() {
        let dir = TempDir::new("toast_reopen");
        let path = dir.join("rel.toast");
        let id = {
            let mut toast = ToastRelation::create(&path).unwrap();
            toast.store(25, b"persisted").unwrap()
        };
        let toast = ToastRelation::open_or_create(&path).unwrap();
        assert_eq!(toast.fetch(id, 9).unwrap(), b"persisted");
    }

    #[test]
    fn wrong_total_length_is_rejected() {
        let dir = TempDir::new("toast_length");
        let mut toast = open(&dir);
        let id = toast.store(25, b"0123456789").unwrap();
        assert!(matches!(toast.fetch(id, 5), Err(HeapError::Corrupt(_))));
        assert!(matches!(toast.fetch(id, 50), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn missing_pointer_is_a_storage_error() {
        let dir = TempDir::new("toast_missing");
        let toast = open(&dir);
        assert!(matches!(
            toast.fetch(99u64 << 16, 4),
            Err(HeapError::Storage(_))
        ));
    }

    #[test]
    fn implausible_total_length_is_too_large() {
        let dir = TempDir::new("toast_too_large");
        let toast = open(&dir);
        assert!(matches!(toast.fetch(0, u32::MAX), Err(HeapError::TooLarge)));
    }

    #[test]
    fn corrupt_chunk_is_rejected() {
        let dir = TempDir::new("toast_corrupt");
        let mut toast = open(&dir);
        let (block, offset) = toast
            .insert_chunk(&encode_chunk(0, TOAST_NO_NEXT_BLOCK, 0, b"data"))
            .unwrap();
        let mut page = toast.store.read(block).unwrap();
        crate::page::with_item_mut(&mut page, usize::from(offset), |bytes| {
            bytes[0..4].copy_from_slice(&(TOAST_MAGIC ^ 0xFFFF).to_le_bytes());
            Ok(())
        })
        .unwrap();
        toast.store.write(block, &page).unwrap();
        assert!(matches!(toast.fetch(0, 4), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn cyclic_chain_is_rejected() {
        let dir = TempDir::new("toast_cycle");
        let mut toast = open(&dir);
        let first = toast
            .insert_chunk(&encode_chunk(0, TOAST_NO_NEXT_BLOCK, 0, b"aa"))
            .unwrap();
        let second = toast
            .insert_chunk(&encode_chunk(1, first.0, first.1, b"bb"))
            .unwrap();
        let loop_record = encode_chunk(0, second.0, second.1, b"aa");
        let mut page = toast.store.read(first.0).unwrap();
        crate::page::with_item_mut(&mut page, usize::from(first.1), |bytes| {
            bytes.copy_from_slice(&loop_record);
            Ok(())
        })
        .unwrap();
        toast.store.write(first.0, &page).unwrap();
        assert!(matches!(toast.fetch(0, 4), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn chunk_size_is_validated() {
        let dir = TempDir::new("toast_chunk_size");
        let mut toast = open(&dir);
        assert!(matches!(toast.set_chunk_size(0), Err(HeapError::TooLarge)));
        assert!(matches!(
            toast.set_chunk_size(rusty_storage::PAGE_SIZE),
            Err(HeapError::TooLarge)
        ));
        toast.set_chunk_size(64).unwrap();
        assert_eq!(toast.chunk_size(), 64);
        let value = vec![7u8; 200];
        let id = toast.store(17, &value).unwrap();
        assert_eq!(toast.fetch(id, 200).unwrap(), value);
    }

    #[test]
    fn chunk_header_size_is_consistent() {
        let record = encode_chunk(0, TOAST_NO_NEXT_BLOCK, 0, b"abc");
        assert_eq!(record.len(), TOAST_CHUNK_HEADER_SIZE + 3);
    }

    #[test]
    fn lz4_compression_roundtrips() {
        let value = "compress me ".repeat(500).into_bytes();
        let compressed = Compression::Lz4.compress(&value).unwrap();
        assert!(compressed.len() < value.len());
        assert_eq!(Compression::Lz4.decompress(&compressed).unwrap(), value);
        assert_eq!(Compression::None.decompress(&value).unwrap(), value);
    }

    #[test]
    fn compression_tags_roundtrip() {
        for compression in [Compression::None, Compression::Lz4] {
            assert_eq!(
                Compression::from_tag(compression.tag()).unwrap(),
                compression
            );
        }
        assert!(matches!(
            Compression::from_tag(9),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn per_column_compression_is_configurable() {
        let dir = TempDir::new("toast_columns");
        let mut toast = open(&dir);
        assert_eq!(toast.column_compression(0), Compression::None);
        toast.set_column_compression(1, Compression::Lz4);
        assert_eq!(toast.column_compression(1), Compression::Lz4);
        let value = "repeat repeat repeat ".repeat(50);
        let prepared = toast
            .maybe_compress(1, 25, value.as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(prepared.1, Compression::Lz4);
        assert!(
            toast
                .maybe_compress(0, 25, value.as_bytes())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn index_maps_value_and_sequence_to_chunks() {
        let dir = TempDir::new("toast_index");
        let mut toast = open(&dir);
        let value = vec![3u8; 9000];
        let id = toast.store(17, &value).unwrap();
        assert!(toast.contains(id));
        assert_eq!(toast.index_len(), 3);
        assert_eq!(toast.fetch(id, 9000).unwrap(), value);
        let path = dir.join("rel.toast.idx");
        assert!(path.exists());
    }

    #[test]
    fn delete_removes_index_entries_and_chunks() {
        let dir = TempDir::new("toast_delete");
        let mut toast = open(&dir);
        let id = toast.store(17, b"delete me").unwrap();
        assert!(toast.delete(id).unwrap());
        assert!(!toast.contains(id));
        assert_eq!(toast.index_len(), 0);
        assert!(!toast.delete(id).unwrap());
    }

    #[test]
    fn vacuum_removes_orphans_and_keeps_live_values() {
        let dir = TempDir::new("toast_vacuum");
        let mut toast = open(&dir);
        let live = toast.store(17, &vec![1u8; 5000]).unwrap();
        let orphan = toast.store(17, &vec![2u8; 5000]).unwrap();
        let mut referenced = std::collections::BTreeSet::new();
        referenced.insert(live);
        let stats = toast.vacuum(&referenced).unwrap();
        assert_eq!(stats.values_removed, 1);
        assert!(toast.contains(live));
        assert!(!toast.contains(orphan));
        assert_eq!(toast.fetch(live, 5000).unwrap(), vec![1u8; 5000]);
    }

    #[test]
    fn index_survives_reopen() {
        let dir = TempDir::new("toast_index_reopen");
        let path = dir.join("rel.toast");
        let id = {
            let mut toast = ToastRelation::create(&path).unwrap();
            toast.store(17, &vec![9u8; 5000]).unwrap()
        };
        let toast = ToastRelation::open_or_create(&path).unwrap();
        assert!(toast.contains(id));
        assert_eq!(toast.fetch(id, 5000).unwrap(), vec![9u8; 5000]);
    }

    #[test]
    fn btree_index_is_lazy_until_first_value() {
        let dir = TempDir::new("toast_btree_lazy");
        let path = dir.join("rel.toast");
        let mut toast = ToastRelation::create(&path).unwrap();
        assert_eq!(toast.index_len(), 0);
        assert!(toast.check_index().unwrap().is_ok());
        assert!(!dir.join("rel.toast.idx").exists());
        toast.store(17, b"first").unwrap();
        assert!(dir.join("rel.toast.idx").exists());
        assert!(toast.index_len() > 0);
    }

    #[test]
    fn btree_index_reports_entries_and_passes_bt_index_check() {
        let dir = TempDir::new("toast_btree_check");
        let mut toast = open(&dir);
        toast.store(17, &vec![1u8; 5000]).unwrap();
        assert!(toast.index_len() > 0);
        let report = toast.check_index().unwrap();
        assert!(report.is_ok(), "{report:?}");
        assert!(report.entries > 0);
        assert!(report.pages > 0);
    }

    #[test]
    fn btree_range_scan_orders_chunks_for_one_value() {
        let dir = TempDir::new("toast_btree_range");
        let mut toast = open(&dir);
        let id = toast.store(17, &vec![4u8; 9000]).unwrap();
        let entries = toast.index.range(id).unwrap();
        assert!(entries.len() >= 3);
        let sequences: Vec<u32> = entries.iter().map(|(sequence, _, _)| *sequence).collect();
        assert_eq!(sequences, (0..entries.len() as u32).collect::<Vec<_>>());
    }

    #[test]
    fn btree_range_scan_is_scoped_to_one_value() {
        let dir = TempDir::new("toast_btree_scope");
        let mut toast = open(&dir);
        let first = toast.store(17, &vec![1u8; 6000]).unwrap();
        let second = toast.store(17, &vec![2u8; 6000]).unwrap();
        let entries = toast.index.range(first).unwrap();
        assert!(!entries.is_empty());
        for (_, block, offset) in entries {
            let page = toast.store.read(block).unwrap();
            let record = page.get_item(usize::from(offset)).unwrap();
            let (value_id, _, _, _, _) = super::decode_chunk(record).unwrap();
            assert_eq!(value_id, first);
        }
        assert_ne!(first, second);
    }

    #[test]
    fn btree_lookup_finds_every_chunk_of_a_large_value() {
        let dir = TempDir::new("toast_btree_lookup");
        let mut toast = open(&dir);
        let value = vec![5u8; 12_000];
        let id = toast.store(17, &value).unwrap();
        let mut assembled = Vec::new();
        let mut sequence = 0;
        while let Some((block, offset)) = toast.index.get(id, sequence).unwrap() {
            let page = toast.store.read(block).unwrap();
            let record = page.get_item(usize::from(offset)).unwrap();
            let (_, _, _, _, data) = super::decode_chunk(record).unwrap();
            assembled.extend_from_slice(data);
            sequence += 1;
        }
        assert_eq!(assembled, value);
        assert_eq!(toast.fetch(id, 12_000).unwrap(), value);
    }

    #[test]
    fn btree_delete_clears_entries() {
        let dir = TempDir::new("toast_btree_delete");
        let mut toast = open(&dir);
        let id = toast.store(17, &vec![3u8; 5000]).unwrap();
        assert!(toast.index_len() > 0);
        assert!(toast.delete(id).unwrap());
        assert_eq!(toast.index_len(), 0);
        assert!(toast.check_index().unwrap().is_ok());
    }

    #[test]
    fn duplicate_btree_insert_is_idempotent() {
        let dir = TempDir::new("toast_btree_duplicate");
        let mut toast = open(&dir);
        let id = toast.store(17, &vec![6u8; 5000]).unwrap();
        let before = toast.index_len();
        let (block, offset) = toast.index.get(id, 0).unwrap().unwrap();
        toast.index.insert(id, 0, block, offset).unwrap();
        assert_eq!(toast.index_len(), before);
    }

    #[test]
    fn missing_chunk_with_a_live_index_entry_is_corrupt() {
        let dir = TempDir::new("toast_missing_chunk");
        let mut toast = open(&dir);
        let id = toast.store(17, b"chunk data").unwrap();
        let (block, offset) = toast.index.get(id, 0).unwrap().unwrap();
        let mut page = toast.store.read(block).unwrap();
        page.delete_item(usize::from(offset)).unwrap();
        toast.store.write(block, &page).unwrap();
        let err = toast.fetch(id, 10).unwrap_err();
        assert!(
            matches!(err, HeapError::Corrupt(_) | HeapError::Storage(_)),
            "{err}"
        );
    }

    #[test]
    fn corrupt_btree_index_is_detected() {
        let dir = TempDir::new("toast_btree_corrupt");
        let path = dir.join("rel.toast");
        {
            let mut toast = ToastRelation::create(&path).unwrap();
            toast.store(17, &vec![7u8; 5000]).unwrap();
        }
        let index_path = dir.join("rel.toast.idx");
        let mut relation = rusty_storage::RelationFile::open(&index_path).unwrap();
        let mut page = rusty_storage::Page::new();
        relation.read_block(1, &mut page).unwrap();
        let byte = page.as_bytes()[rusty_storage::PAGE_HEADER_SIZE];
        page.as_bytes_mut()[rusty_storage::PAGE_HEADER_SIZE] = byte ^ 0xFF;
        relation.write_block(1, &page).unwrap();
        match ToastRelation::open_or_create(&path) {
            Err(HeapError::Corrupt(_)) => {}
            Ok(toast) => {
                let report = toast.check_index();
                assert!(report.is_err() || !report.unwrap().is_ok());
            }
            Err(other) => panic!("unexpected {other}"),
        }
    }
}
