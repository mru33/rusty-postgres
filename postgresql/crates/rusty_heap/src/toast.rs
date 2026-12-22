//! Out-of-line storage for large attribute values (the TOAST stub).
//!
//! A large value is split into fixed-size chunks. Each chunk is one item on a
//! page of a companion `*.toast` relation and stores:
//!
//! | field | size |
//! |-------|------|
//! | magic | 4 bytes |
//! | sequence number | 4 bytes |
//! | next chunk block | 4 bytes |
//! | next chunk line pointer | 2 bytes |
//! | flags | 2 bytes |
//! | data length | 4 bytes |
//! | data | variable |
//!
//! Chunks are chained in sequence order. The toast id handed to the tuple
//! codec is the `(block << 16) | offset` location of the first chunk, so no
//! separate index is needed. There is no compression or secondary index yet.

use std::collections::BTreeSet;

use rusty_storage::{PAGE_SIZE, StorageError};

use crate::error::HeapError;
use crate::page::init_page;
use crate::store::PageStore;
use crate::tuple::{MAX_TUPLE_SIZE, ToastReader, ToastWriter};

/// Magic number at the start of every toast chunk (`b"RTOA"`).
pub const TOAST_MAGIC: u32 = 0x414F_5452;
/// Size of a toast chunk header in bytes.
pub const TOAST_CHUNK_HEADER_SIZE: usize = 20;
/// Default payload bytes per toast chunk.
pub const DEFAULT_CHUNK_SIZE: usize = 4096;
/// Block number marking the end of a toast chain.
pub const TOAST_NO_NEXT_BLOCK: u32 = u32::MAX;
/// Upper bound on chunks visited for one value.
const MAX_CHUNKS: usize = 1_000_000;

const SEQ_OFFSET: usize = 4;
const NEXT_BLOCK_OFFSET: usize = 8;
const NEXT_OFFSET_OFFSET: usize = 12;
const LENGTH_OFFSET: usize = 16;

/// The toast relation of one heap table.
#[derive(Debug)]
pub struct ToastRelation {
    store: PageStore,
    last_block: Option<u32>,
    chunk_size: usize,
}

impl ToastRelation {
    /// Creates an empty toast relation at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the relation cannot be created.
    pub fn create(path: impl AsRef<std::path::Path>) -> Result<Self, HeapError> {
        Ok(Self {
            store: PageStore::create(path)?,
            last_block: None,
            chunk_size: DEFAULT_CHUNK_SIZE,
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
        Ok(Self {
            store,
            last_block,
            chunk_size: DEFAULT_CHUNK_SIZE,
        })
    }

    /// Returns the configured chunk payload size.
    #[must_use]
    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// Changes the chunk payload size used for future stores.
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

    /// Returns the number of toast pages.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when the relation cannot be inspected.
    pub fn nblocks(&self) -> Result<u64, HeapError> {
        self.store.nblocks()
    }

    /// Flushes cached toast pages.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Storage`] when a page cannot be written.
    pub fn flush(&self) -> Result<usize, HeapError> {
        self.store.flush()
    }

    /// Stores `bytes` as a chunk chain and returns the first chunk's toast id.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the value needs more chunks than a
    /// `u32` sequence can address and [`HeapError`] for storage failures.
    fn store_value(&mut self, bytes: &[u8]) -> Result<u64, HeapError> {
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
            let record = encode_chunk(sequence, next.0, next.1, data);
            next = self.insert_chunk(&record)?;
        }
        Ok((u64::from(next.0) << 16) | u64::from(next.1))
    }

    /// Inserts one encoded chunk and returns its location.
    fn insert_chunk(&mut self, record: &[u8]) -> Result<(u32, u16), HeapError> {
        if let Some(block) = self.last_block {
            let mut page = self.store.read(block)?;
            match page.insert_item(record) {
                Ok(index) => {
                    self.store.write(block, &page)?;
                    return Ok((
                        block,
                        u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
                    ));
                }
                Err(StorageError::NoSpace) => {}
                Err(err) => return Err(err.into()),
            }
        }
        let mut page = init_page();
        let index = page.insert_item(record)?;
        let block = self.store.append(&page)?;
        self.last_block = Some(block);
        Ok((
            block,
            u16::try_from(index).map_err(|_| HeapError::TooLarge)?,
        ))
    }

    /// Reassembles the chunk chain starting at `toast_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] for an implausible total length,
    /// [`HeapError::Corrupt`] for a broken chain, a bad sequence number, a
    /// length mismatch or a cycle, and [`HeapError::Storage`] when a page
    /// cannot be read.
    fn fetch_value(&self, toast_id: u64, total_len: u32) -> Result<Vec<u8>, HeapError> {
        let total_len = total_len as usize;
        if total_len > MAX_TUPLE_SIZE {
            return Err(HeapError::TooLarge);
        }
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
            let (sequence, next_block, next_offset, data) = decode_chunk(record)?;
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
}

impl ToastWriter for ToastRelation {
    fn store(&mut self, _type_oid: u32, bytes: &[u8]) -> Result<u64, HeapError> {
        self.store_value(bytes)
    }
}

impl ToastReader for ToastRelation {
    fn fetch(&self, toast_id: u64, total_len: u32) -> Result<Vec<u8>, HeapError> {
        self.fetch_value(toast_id, total_len)
    }
}

fn encode_chunk(sequence: u32, next_block: u32, next_offset: u16, data: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(TOAST_CHUNK_HEADER_SIZE + data.len());
    record.extend_from_slice(&TOAST_MAGIC.to_le_bytes());
    record.extend_from_slice(&sequence.to_le_bytes());
    record.extend_from_slice(&next_block.to_le_bytes());
    record.extend_from_slice(&next_offset.to_le_bytes());
    record.extend_from_slice(&0u16.to_le_bytes());
    record.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_le_bytes());
    record.extend_from_slice(data);
    record
}

fn decode_chunk(record: &[u8]) -> Result<(u32, u32, u16, &[u8]), HeapError> {
    if record.len() < TOAST_CHUNK_HEADER_SIZE {
        return Err(HeapError::Corrupt("toast chunk header is truncated".into()));
    }
    let magic = u32::from_le_bytes([record[0], record[1], record[2], record[3]]);
    if magic != TOAST_MAGIC {
        return Err(HeapError::Corrupt(format!(
            "toast chunk has magic {magic:#010X}"
        )));
    }
    let sequence = u32::from_le_bytes([
        record[SEQ_OFFSET],
        record[SEQ_OFFSET + 1],
        record[SEQ_OFFSET + 2],
        record[SEQ_OFFSET + 3],
    ]);
    let next_block = u32::from_le_bytes([
        record[NEXT_BLOCK_OFFSET],
        record[NEXT_BLOCK_OFFSET + 1],
        record[NEXT_BLOCK_OFFSET + 2],
        record[NEXT_BLOCK_OFFSET + 3],
    ]);
    let next_offset =
        u16::from_le_bytes([record[NEXT_OFFSET_OFFSET], record[NEXT_OFFSET_OFFSET + 1]]);
    let length = u32::from_le_bytes([
        record[LENGTH_OFFSET],
        record[LENGTH_OFFSET + 1],
        record[LENGTH_OFFSET + 2],
        record[LENGTH_OFFSET + 3],
    ]);
    let length = usize::try_from(length).map_err(|_| HeapError::TooLarge)?;
    let data = record
        .get(TOAST_CHUNK_HEADER_SIZE..TOAST_CHUNK_HEADER_SIZE + length)
        .ok_or_else(|| HeapError::Corrupt("toast chunk data is truncated".into()))?;
    Ok((sequence, next_block, next_offset, data))
}

#[cfg(test)]
mod tests {
    use super::{
        TOAST_CHUNK_HEADER_SIZE, TOAST_MAGIC, TOAST_NO_NEXT_BLOCK, ToastRelation, encode_chunk,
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
        let mut record = encode_chunk(0, TOAST_NO_NEXT_BLOCK, 0, b"data");
        record[0..4].copy_from_slice(&(TOAST_MAGIC ^ 0xFFFF).to_le_bytes());
        let (block, offset) = toast.insert_chunk(&record).unwrap();
        let id = (u64::from(block) << 16) | u64::from(offset);
        assert!(matches!(toast.fetch(id, 4), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn cyclic_chain_is_rejected() {
        let dir = TempDir::new("toast_cycle");
        let mut toast = open(&dir);
        // Reserve the first chunk, then make two chunks point at each other.
        let first = toast
            .insert_chunk(&encode_chunk(0, TOAST_NO_NEXT_BLOCK, 0, b"aa"))
            .unwrap();
        let second = toast
            .insert_chunk(&encode_chunk(1, first.0, first.1, b"bb"))
            .unwrap();
        // Rewrite the first chunk so it points at the second one.
        let page = toast.store.read(first.0).unwrap();
        let _ = page;
        let loop_record = encode_chunk(0, second.0, second.1, b"aa");
        let mut page = toast.store.read(first.0).unwrap();
        crate::page::with_item_mut(&mut page, usize::from(first.1), |bytes| {
            bytes.copy_from_slice(&loop_record);
            Ok(())
        })
        .unwrap();
        toast.store.write(first.0, &page).unwrap();
        let id = (u64::from(first.0) << 16) | u64::from(first.1);
        assert!(matches!(toast.fetch(id, 4), Err(HeapError::Corrupt(_))));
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
}
