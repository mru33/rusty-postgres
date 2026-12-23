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

use std::collections::{BTreeMap, BTreeSet};

use rusty_storage::{PAGE_SIZE, Page, RelationFile, StorageError};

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
/// Magic number of an index entry.
const INDEX_ENTRY_MAGIC: u16 = 0x5849;
/// Encoded size of one index entry.
const INDEX_ENTRY_SIZE: usize = 22;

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

/// The `(value id, sequence)` to chunk-location index.
#[derive(Debug)]
struct ToastIndex {
    entries: BTreeMap<(u64, u32), (u32, u16)>,
    fork: RelationFile,
}

impl ToastIndex {
    fn create(path: &std::path::Path) -> Result<Self, HeapError> {
        Ok(Self {
            entries: BTreeMap::new(),
            fork: RelationFile::create(path)?,
        })
    }

    fn open_or_create(path: &std::path::Path) -> Result<Self, HeapError> {
        let fork = match RelationFile::open(path) {
            Ok(fork) => fork,
            Err(StorageError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                RelationFile::create(path)?
            }
            Err(err) => return Err(err.into()),
        };
        let mut index = Self {
            entries: BTreeMap::new(),
            fork,
        };
        let blocks = index.fork.nblocks()?;
        let mut done = false;
        for block in 0..u32::try_from(blocks).map_err(|_| HeapError::TooLarge)? {
            if done {
                break;
            }
            let mut page = Page::new();
            index.fork.read_block(block, &mut page)?;
            let count = page.item_count();
            if count == 0 {
                break;
            }
            for item in 0..count {
                let bytes = page.get_item(item)?;
                let Some(entry) = decode_index_entry(bytes)? else {
                    done = true;
                    break;
                };
                index.entries.insert((entry.0, entry.1), (entry.2, entry.3));
            }
        }
        Ok(index)
    }

    fn insert(&mut self, value_id: u64, sequence: u32, block: u32, offset: u16) {
        self.entries.insert((value_id, sequence), (block, offset));
    }

    fn get(&self, value_id: u64, sequence: u32) -> Option<(u32, u16)> {
        self.entries.get(&(value_id, sequence)).copied()
    }

    fn remove_value(&mut self, value_id: u64) -> Vec<(u32, u16)> {
        let keys: Vec<(u64, u32)> = self
            .entries
            .keys()
            .filter(|(id, _)| *id == value_id)
            .copied()
            .collect();
        keys.into_iter()
            .filter_map(|key| self.entries.remove(&key))
            .collect()
    }

    fn value_ids(&self) -> BTreeSet<u64> {
        self.entries.keys().map(|(id, _)| *id).collect()
    }

    fn max_value_id(&self) -> u64 {
        self.entries.keys().map(|(id, _)| *id).max().unwrap_or(0)
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn flush(&mut self) -> Result<(), HeapError> {
        if self.entries.is_empty() && self.fork.nblocks()? == 0 {
            return Ok(());
        }
        let entries: Vec<((u64, u32), (u32, u16))> = self
            .entries
            .iter()
            .map(|(key, value)| (*key, *value))
            .collect();
        let mut pages = Vec::new();
        let mut page = init_page();
        for ((value_id, sequence), (block, offset)) in entries {
            let encoded = encode_index_entry(value_id, sequence, block, offset);
            if page.insert_item(&encoded).is_err() {
                pages.push(page);
                page = init_page();
                page.insert_item(&encoded)?;
            }
        }
        pages.push(page);
        for (number, page) in pages.iter().enumerate() {
            let number = u32::try_from(number).map_err(|_| HeapError::TooLarge)?;
            self.fork.extend_to(u64::from(number) + 1)?;
            self.fork.write_block(number, page)?;
        }
        let used = u32::try_from(pages.len()).map_err(|_| HeapError::TooLarge)?;
        self.fork.extend_to(u64::from(used))?;
        Ok(())
    }
}

fn encode_index_entry(value_id: u64, sequence: u32, block: u32, offset: u16) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(INDEX_ENTRY_SIZE);
    bytes.extend_from_slice(&INDEX_ENTRY_MAGIC.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes.extend_from_slice(&value_id.to_le_bytes());
    bytes.extend_from_slice(&sequence.to_le_bytes());
    bytes.extend_from_slice(&block.to_le_bytes());
    bytes.extend_from_slice(&offset.to_le_bytes());
    bytes
}

fn decode_index_entry(bytes: &[u8]) -> Result<Option<(u64, u32, u32, u16)>, HeapError> {
    if bytes.len() < INDEX_ENTRY_SIZE {
        return Err(HeapError::Corrupt("toast index entry is truncated".into()));
    }
    let magic = u16::from_le_bytes([bytes[0], bytes[1]]);
    if magic != INDEX_ENTRY_MAGIC {
        return Ok(None);
    }
    let value_id = u64::from_le_bytes(
        bytes[4..12]
            .try_into()
            .map_err(|_| HeapError::Corrupt("toast index value id has the wrong size".into()))?,
    );
    let sequence = u32::from_le_bytes(
        bytes[12..16]
            .try_into()
            .map_err(|_| HeapError::Corrupt("toast index sequence has the wrong size".into()))?,
    );
    let block = u32::from_le_bytes(
        bytes[16..20]
            .try_into()
            .map_err(|_| HeapError::Corrupt("toast index block has the wrong size".into()))?,
    );
    let offset = u16::from_le_bytes([bytes[20], bytes[21]]);
    Ok(Some((value_id, sequence, block, offset)))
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
        let next_id = index.max_value_id().saturating_add(1).max(1);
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
        for (&(value_id, sequence), &(block, offset)) in &self.index.entries {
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
        let chunks = u64::try_from(self.index.len()).unwrap_or(u64::MAX);
        let values = u64::try_from(self.index.value_ids().len()).unwrap_or(u64::MAX);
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
        self.index.len()
    }

    /// Returns whether `value_id` has any chunks.
    #[must_use]
    pub fn contains(&self, value_id: u64) -> bool {
        self.index.get(value_id, 0).is_some()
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
        self.index.insert(chunk.0, chunk.1, location.0, location.1);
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
        if self.index.get(toast_id, 0).is_some() {
            return self.fetch_indexed(toast_id, total_len);
        }
        self.fetch_chain(toast_id, total_len)
    }

    fn fetch_indexed(&self, toast_id: u64, total_len: usize) -> Result<Vec<u8>, HeapError> {
        let mut out = Vec::with_capacity(total_len);
        for sequence in 0..u32::try_from(MAX_CHUNKS).unwrap_or(u32::MAX) {
            let Some((block, offset)) = self.index.get(toast_id, sequence) else {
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
            if next_block != TOAST_NO_NEXT_BLOCK
                && self.index.get(toast_id, sequence + 1) != Some((next_block, next_offset))
            {
                return Err(HeapError::Corrupt(
                    "toast chain does not match the index".into(),
                ));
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

    fn fetch_chain(&self, toast_id: u64, total_len: usize) -> Result<Vec<u8>, HeapError> {
        let mut next = ((toast_id >> 16) as u32, (toast_id & 0xFFFF) as u16);
        let mut seen = BTreeSet::new();
        let mut out = Vec::with_capacity(total_len);
        for expected_sequence in 0..MAX_CHUNKS {
            let expected_sequence =
                u32::try_from(expected_sequence).map_err(|_| HeapError::TooLarge)?;
            if !seen.insert(next) {
                return Err(HeapError::Corrupt("toast chunk chain loops".into()));
            }
            let page = self.store.read(next.0)?;
            let record = page.get_item(usize::from(next.1))?;
            let (_, sequence, next_block, next_offset, data) = decode_chunk(record)?;
            if sequence != expected_sequence {
                return Err(HeapError::Corrupt(format!(
                    "toast chunk has sequence {sequence}, expected {expected_sequence}"
                )));
            }
            out.extend_from_slice(data);
            if out.len() > total_len {
                return Err(HeapError::Corrupt(
                    "toast chunks hold more bytes than the pointer says".into(),
                ));
            }
            if next_block == TOAST_NO_NEXT_BLOCK {
                return if out.len() == total_len {
                    Ok(out)
                } else {
                    Err(HeapError::Corrupt(format!(
                        "toast value has {} bytes, expected {total_len}",
                        out.len()
                    )))
                };
            }
            next = (next_block, next_offset);
        }
        Err(HeapError::Corrupt("toast chunk chain is too long".into()))
    }

    /// Removes every chunk of `value_id` and returns how many chunks were
    /// removed.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when a page cannot be read or written.
    fn delete_value(&mut self, value_id: u64) -> Result<usize, HeapError> {
        let locations = self.index.remove_value(value_id);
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
            .value_ids()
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
}
