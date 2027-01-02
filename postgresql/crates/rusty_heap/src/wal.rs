//! Tuple-level WAL records and heap redo.
//!
//! Heap operations log self-describing records before touching a page. Each
//! record names the page and line pointer it applies to, so redo can replay it
//! onto a page whose header LSN is older than the record. A page whose LSN is
//! at or past a record already contains its effect and the record is skipped,
//! which makes redo idempotent.
//!
//! The record kinds are:
//!
//! * [`HeapRecordKind::Insert`] - insert a tuple at a line pointer.
//! * [`HeapRecordKind::MarkUpdated`] - set `xmax` and the updated flag.
//! * [`HeapRecordKind::MarkDeleted`] - set `xmax` and the deleted flag.
//! * [`HeapRecordKind::UpdateHot`] - insert a preserved old version and a new
//!   version, then redirect the old line pointer to the new one.
//! * [`HeapRecordKind::MultiInsert`] - insert several tuples on one page.
//! * [`HeapRecordKind::MultiDelete`] - mark several tuples deleted on one page.
//!
//! [`HeapRedo`] implements [`rusty_wal::ResourceManager`] and applies these
//! records to a shared [`HeapTable`].

use std::sync::Arc;

use rusty_storage::StorageError;
use rusty_wal::{PAGE_IMAGE_RMID, PageImage, ResourceManager, WalError, WalRecord};

use crate::error::HeapError;
use crate::heap::HeapTable;
use crate::page::{set_redirect, with_item_mut};
use crate::tuple::{MAX_TUPLE_SIZE, decode_header, overwrite_ctid, overwrite_header};

/// Resource-manager id used by heap tuple records.
pub const HEAP_RMID: u8 = 2;

const MAGIC: u16 = 0x4857;
const VERSION: u8 = 1;
const HEADER_SIZE: usize = 34;
const NO_HISTORY: u16 = u16::MAX;

/// The kind of change a [`HeapRecord`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapRecordKind {
    /// Insert a tuple.
    Insert = 1,
    /// Mark an existing tuple updated.
    MarkUpdated = 2,
    /// Mark an existing tuple deleted.
    MarkDeleted = 3,
    /// Insert a new version and redirect the old line pointer to it.
    UpdateHot = 4,
    /// Insert multiple tuples on the same page in one record.
    MultiInsert = 5,
    /// Mark multiple tuples deleted on the same page in one record.
    MultiDelete = 6,
}

impl HeapRecordKind {
    fn from_byte(byte: u8) -> Result<Self, HeapError> {
        match byte {
            1 => Ok(Self::Insert),
            2 => Ok(Self::MarkUpdated),
            3 => Ok(Self::MarkDeleted),
            4 => Ok(Self::UpdateHot),
            5 => Ok(Self::MultiInsert),
            6 => Ok(Self::MultiDelete),
            other => Err(HeapError::Corrupt(format!(
                "unknown heap WAL record kind {other}"
            ))),
        }
    }
}

/// One heap change in WAL payload form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeapRecord {
    /// What the record does.
    pub kind: HeapRecordKind,
    /// Page the change applies to.
    pub block: u32,
    /// Line pointer the change applies to, or entry count for batch records.
    pub offset: u16,
    /// Page of the new version (`UpdateHot` only).
    pub new_block: u32,
    /// Line pointer of the new version (`UpdateHot` only).
    pub new_offset: u16,
    /// Preserved old version (`UpdateHot` only), or `None`.
    pub history_offset: Option<u16>,
    /// Transaction that produced the record.
    pub xid: u32,
    /// Deleting or updating transaction id.
    pub xmax: u32,
    /// Command id of the change.
    pub cid: u32,
    /// Encoded tuple or packed payload for multi-item records.
    pub tuple: Vec<u8>,
}

impl HeapRecord {
    /// Builds an insert record.
    #[must_use]
    pub fn insert(block: u32, offset: u16, xid: u32, tuple: Vec<u8>) -> Self {
        Self {
            kind: HeapRecordKind::Insert,
            block,
            offset,
            new_block: 0,
            new_offset: 0,
            history_offset: None,
            xid,
            xmax: 0,
            cid: 0,
            tuple,
        }
    }

    /// Builds a mark-updated record.
    #[must_use]
    pub fn mark_updated(block: u32, offset: u16, xid: u32, xmax: u32, cid: u32) -> Self {
        Self {
            kind: HeapRecordKind::MarkUpdated,
            block,
            offset,
            new_block: 0,
            new_offset: 0,
            history_offset: None,
            xid,
            xmax,
            cid,
            tuple: Vec::new(),
        }
    }

    /// Builds a mark-deleted record.
    #[must_use]
    pub fn mark_deleted(block: u32, offset: u16, xid: u32, xmax: u32, cid: u32) -> Self {
        Self {
            kind: HeapRecordKind::MarkDeleted,
            block,
            offset,
            new_block: 0,
            new_offset: 0,
            history_offset: None,
            xid,
            xmax,
            cid,
            tuple: Vec::new(),
        }
    }

    /// Builds a mark-deleted record for multiple tuples on the same page.
    ///
    /// The packed payload stores a `u16` count followed by the line-pointer
    /// offsets.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the offset count does not fit a
    /// `u16`, or [`HeapError::Corrupt`] when `offsets` is empty.
    pub fn multi_delete(
        block: u32,
        xid: u32,
        xmax: u32,
        cid: u32,
        offsets: &[u16],
    ) -> Result<Self, HeapError> {
        let count = u16::try_from(offsets.len()).map_err(|_| HeapError::TooLarge)?;
        if count == 0 {
            return Err(HeapError::Corrupt(
                "multi-delete record needs at least one offset".into(),
            ));
        }
        let mut payload = Vec::with_capacity(2 + offsets.len() * 2);
        payload.extend_from_slice(&count.to_le_bytes());
        for offset in offsets {
            payload.extend_from_slice(&offset.to_le_bytes());
        }
        Ok(Self {
            kind: HeapRecordKind::MultiDelete,
            block,
            offset: count,
            new_block: 0,
            new_offset: 0,
            history_offset: None,
            xid,
            xmax,
            cid,
            tuple: payload,
        })
    }

    /// Returns the line-pointer offsets from a multi-delete record.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] when the kind or packed payload is
    /// invalid.
    pub fn multi_delete_offsets(&self) -> Result<impl Iterator<Item = u16> + '_, HeapError> {
        if self.kind != HeapRecordKind::MultiDelete {
            return Err(HeapError::Corrupt(
                "multi-delete offsets requested for a different record kind".into(),
            ));
        }
        if self.tuple.len() < 2 {
            return Err(HeapError::Corrupt(
                "multi-delete payload is truncated".into(),
            ));
        }
        let count = usize::from(read_u16(&self.tuple, 0));
        if count == 0 || count != usize::from(self.offset) {
            return Err(HeapError::Corrupt(
                "multi-delete offset count is invalid".into(),
            ));
        }
        let expected = 2usize
            .checked_add(count.checked_mul(2).ok_or(HeapError::TooLarge)?)
            .ok_or(HeapError::TooLarge)?;
        if self.tuple.len() != expected {
            return Err(HeapError::Corrupt(
                "multi-delete payload length is invalid".into(),
            ));
        }
        Ok(self.tuple[2..]
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]])))
    }

    /// Builds a HOT update record.
    #[must_use]
    pub fn update_hot(
        block: u32,
        offset: u16,
        new_offset: u16,
        history_offset: u16,
        xmax: u32,
        cid: u32,
        tuple: Vec<u8>,
    ) -> Self {
        Self {
            kind: HeapRecordKind::UpdateHot,
            block,
            offset,
            new_block: block,
            new_offset,
            history_offset: Some(history_offset),
            xid: xmax,
            xmax,
            cid,
            tuple,
        }
    }

    /// Builds a multi-insert record for tuples placed on the same page.
    ///
    /// The payload stores `(offset, tuple_bytes)` entries in insertion order.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the packed payload does not fit a
    /// `u32` length.
    pub fn multi_insert(block: u32, xid: u32, items: &[(u16, &[u8])]) -> Result<Self, HeapError> {
        let mut payload = Vec::with_capacity(
            2 + items
                .iter()
                .map(|(_, t)| 6 + t.len())
                .sum::<usize>(),
        );
        let count = u16::try_from(items.len()).map_err(|_| HeapError::TooLarge)?;
        payload.extend_from_slice(&count.to_le_bytes());
        for (offset, tuple) in items {
            if tuple.len() > MAX_TUPLE_SIZE {
                return Err(HeapError::TooLarge);
            }
            payload.extend_from_slice(&offset.to_le_bytes());
            let len = u32::try_from(tuple.len()).map_err(|_| HeapError::TooLarge)?;
            payload.extend_from_slice(&len.to_le_bytes());
            payload.extend_from_slice(tuple);
        }
        Ok(Self {
            kind: HeapRecordKind::MultiInsert,
            block,
            offset: count,
            new_block: 0,
            new_offset: 0,
            history_offset: None,
            xid,
            xmax: 0,
            cid: 0,
            tuple: payload,
        })
    }

    pub(crate) fn encode_multi_insert<'a, I>(
        block: u32,
        xid: u32,
        items: I,
    ) -> Result<Vec<u8>, HeapError>
    where
        I: ExactSizeIterator<Item = (u16, &'a [u8])> + Clone,
    {
        let count = u16::try_from(items.len()).map_err(|_| HeapError::TooLarge)?;
        let mut payload_len = 2usize;
        for (_, tuple) in items.clone() {
            if tuple.len() > MAX_TUPLE_SIZE {
                return Err(HeapError::TooLarge);
            }
            payload_len = payload_len
                .checked_add(6)
                .and_then(|len| len.checked_add(tuple.len()))
                .ok_or(HeapError::TooLarge)?;
        }
        u32::try_from(payload_len).map_err(|_| HeapError::TooLarge)?;
        let capacity = HEADER_SIZE
            .checked_add(payload_len)
            .ok_or(HeapError::TooLarge)?;
        let record = Self {
            kind: HeapRecordKind::MultiInsert,
            block,
            offset: count,
            new_block: 0,
            new_offset: 0,
            history_offset: None,
            xid,
            xmax: 0,
            cid: 0,
            tuple: Vec::new(),
        };
        let mut bytes = Vec::with_capacity(capacity);
        record.encode_header_into(&mut bytes, payload_len)?;
        bytes.extend_from_slice(&count.to_le_bytes());
        for (offset, tuple) in items {
            bytes.extend_from_slice(&offset.to_le_bytes());
            let len = u32::try_from(tuple.len()).map_err(|_| HeapError::TooLarge)?;
            bytes.extend_from_slice(&len.to_le_bytes());
            bytes.extend_from_slice(tuple);
        }
        Ok(bytes)
    }

    /// Returns the `(offset, tuple_bytes)` entries of a multi-insert record.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] when the payload is malformed.
    pub fn multi_insert_items(&self) -> Result<Vec<(u16, &[u8])>, HeapError> {
        if self.kind != HeapRecordKind::MultiInsert {
            return Err(HeapError::Corrupt(
                "multi-insert items requested for a different record kind".into(),
            ));
        }
        let bytes = &self.tuple;
        if bytes.len() < 2 {
            return Err(HeapError::Corrupt("multi-insert payload is truncated".into()));
        }
        let count = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
        let mut pos = 2;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            if pos + 6 > bytes.len() {
                return Err(HeapError::Corrupt("multi-insert entry header is truncated".into()));
            }
            let offset = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            let len = u32::from_le_bytes([
                bytes[pos + 2],
                bytes[pos + 3],
                bytes[pos + 4],
                bytes[pos + 5],
            ]) as usize;
            pos += 6;
            let end = pos.checked_add(len).ok_or(HeapError::TooLarge)?;
            let tuple = bytes
                .get(pos..end)
                .ok_or_else(|| HeapError::Corrupt("multi-insert tuple is truncated".into()))?;
            items.push((offset, tuple));
            pos = end;
        }
        if pos != bytes.len() {
            return Err(HeapError::Corrupt(
                "multi-insert payload has trailing bytes".into(),
            ));
        }
        Ok(items)
    }

    /// Returns the info tag stored in the WAL record header.
    #[must_use]
    pub fn info(&self) -> u8 {
        self.kind as u8
    }

    /// Encodes the record as a WAL payload.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::TooLarge`] when the tuple does not fit a `u32`
    /// length.
    pub fn encode(&self) -> Result<Vec<u8>, HeapError> {
        self.encode_with_tuple(&self.tuple)
    }

    pub(crate) fn encode_insert(
        block: u32,
        offset: u16,
        xid: u32,
        tuple: &[u8],
    ) -> Result<Vec<u8>, HeapError> {
        let record = Self::insert(block, offset, xid, Vec::new());
        record.encode_with_tuple(tuple)
    }

    fn encode_with_tuple(&self, tuple: &[u8]) -> Result<Vec<u8>, HeapError> {
        let limit = match self.kind {
            HeapRecordKind::MultiInsert => u32::MAX as usize,
            _ => MAX_TUPLE_SIZE,
        };
        if tuple.len() > limit {
            return Err(HeapError::TooLarge);
        }
        let mut bytes = Vec::with_capacity(HEADER_SIZE + tuple.len());
        self.encode_header_into(&mut bytes, tuple.len())?;
        bytes.extend_from_slice(tuple);
        Ok(bytes)
    }

    fn encode_header_into(&self, bytes: &mut Vec<u8>, tuple_len: usize) -> Result<(), HeapError> {
        bytes.extend_from_slice(&MAGIC.to_le_bytes());
        bytes.push(VERSION);
        bytes.push(self.kind as u8);
        bytes.extend_from_slice(&self.block.to_le_bytes());
        bytes.extend_from_slice(&self.offset.to_le_bytes());
        bytes.extend_from_slice(&self.new_block.to_le_bytes());
        bytes.extend_from_slice(&self.new_offset.to_le_bytes());
        bytes.extend_from_slice(&self.history_offset.unwrap_or(NO_HISTORY).to_le_bytes());
        bytes.extend_from_slice(&self.xid.to_le_bytes());
        bytes.extend_from_slice(&self.xmax.to_le_bytes());
        bytes.extend_from_slice(&self.cid.to_le_bytes());
        bytes.extend_from_slice(
            &u32::try_from(tuple_len)
                .map_err(|_| HeapError::TooLarge)?
                .to_le_bytes(),
        );
        Ok(())
    }

    /// Decodes a WAL payload.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError::Corrupt`] for a bad magic number, version, kind or
    /// length, and [`HeapError::TooLarge`] for an oversized tuple.
    pub fn decode(bytes: &[u8]) -> Result<Self, HeapError> {
        if bytes.len() < HEADER_SIZE {
            return Err(HeapError::Corrupt(
                "heap WAL record is shorter than its header".into(),
            ));
        }
        let magic = u16::from_le_bytes([bytes[0], bytes[1]]);
        if magic != MAGIC {
            return Err(HeapError::Corrupt(format!(
                "heap WAL record has magic {magic:#06X}"
            )));
        }
        if bytes[2] != VERSION {
            return Err(HeapError::Corrupt(format!(
                "heap WAL record has version {}",
                bytes[2]
            )));
        }
        let kind = HeapRecordKind::from_byte(bytes[3])?;
        let block = read_u32(bytes, 4);
        let offset = read_u16(bytes, 8);
        let new_block = read_u32(bytes, 10);
        let new_offset = read_u16(bytes, 14);
        let history_raw = read_u16(bytes, 16);
        let xid = read_u32(bytes, 18);
        let xmax = read_u32(bytes, 22);
        let cid = read_u32(bytes, 26);
        let tuple_len = read_u32(bytes, 30) as usize;
        let limit = match kind {
            HeapRecordKind::MultiInsert => u32::MAX as usize,
            _ => MAX_TUPLE_SIZE,
        };
        if tuple_len > limit {
            return Err(HeapError::TooLarge);
        }
        let tuple = bytes
            .get(HEADER_SIZE..HEADER_SIZE + tuple_len)
            .ok_or_else(|| HeapError::Corrupt("heap WAL record tuple is truncated".into()))?
            .to_vec();
        if bytes.len() != HEADER_SIZE + tuple_len {
            return Err(HeapError::Corrupt(
                "heap WAL record has trailing bytes".into(),
            ));
        }
        let history_offset = if history_raw == NO_HISTORY {
            None
        } else {
            Some(history_raw)
        };
        match kind {
            HeapRecordKind::Insert
            | HeapRecordKind::UpdateHot
            | HeapRecordKind::MultiInsert
            | HeapRecordKind::MultiDelete
                if tuple.is_empty() =>
            {
                return Err(HeapError::Corrupt(
                    "heap WAL record of this kind needs a tuple".into(),
                ));
            }
            HeapRecordKind::MarkUpdated | HeapRecordKind::MarkDeleted if !tuple.is_empty() => {
                return Err(HeapError::Corrupt(
                    "mark records must not carry a tuple".into(),
                ));
            }
            _ => {}
        }
        let record = Self {
            kind,
            block,
            offset,
            new_block,
            new_offset,
            history_offset,
            xid,
            xmax,
            cid,
            tuple,
        };
        if record.kind == HeapRecordKind::MultiDelete {
            record
                .multi_delete_offsets()?
                .next()
                .ok_or_else(|| HeapError::Corrupt("multi-delete record has no offsets".into()))?;
        }
        Ok(record)
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Applies heap WAL records to a shared heap during recovery.
pub struct HeapRedo {
    table: Arc<HeapTable>,
}

impl HeapRedo {
    /// Creates a redo manager for `table`.
    #[must_use]
    pub fn new(table: Arc<HeapTable>) -> Self {
        Self { table }
    }

    /// Returns the heap the manager replays into.
    #[must_use]
    pub fn table(&self) -> &Arc<HeapTable> {
        &self.table
    }
}

impl ResourceManager for HeapRedo {
    fn rmid(&self) -> u8 {
        HEAP_RMID
    }

    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError> {
        let heap_record = HeapRecord::decode(&record.payload).map_err(to_wal_error)?;
        self.table
            .apply_redo(&heap_record, record.lsn)
            .map_err(to_wal_error)
    }
}

/// Applies full-page images to a heap through its compression-aware page
/// store during recovery.
pub struct HeapPageImageRedo {
    table: Arc<HeapTable>,
}

impl HeapPageImageRedo {
    /// Creates a page-image redo manager for `table`.
    #[must_use]
    pub fn new(table: Arc<HeapTable>) -> Self {
        Self { table }
    }

    /// Returns the heap the manager replays into.
    #[must_use]
    pub fn table(&self) -> &Arc<HeapTable> {
        &self.table
    }
}

impl ResourceManager for HeapPageImageRedo {
    fn rmid(&self) -> u8 {
        PAGE_IMAGE_RMID
    }

    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError> {
        let image = PageImage::decode(&record.payload)?;
        self.table
            .apply_page_image(image.block, &image.page)
            .map_err(to_wal_error)
    }
}

fn to_wal_error(err: HeapError) -> WalError {
    match err {
        HeapError::Io(err) => WalError::Io(err),
        HeapError::Storage(StorageError::Io(err)) => WalError::Io(err),
        other => WalError::Corrupt(other.to_string()),
    }
}

/// Re-applies a decoded record to `page`, used by the heap's redo entry point.
pub(crate) fn apply_record_to_page(
    page: &mut rusty_storage::Page,
    record: &HeapRecord,
) -> Result<(), HeapError> {
    match record.kind {
        HeapRecordKind::Insert => {
            let offset = usize::from(record.offset);
            let count = page.item_count();
            if offset < count {
                let existing = page.get_item(offset)?;
                if existing == record.tuple.as_slice() {
                    return Ok(());
                }
                return Err(HeapError::Corrupt(format!(
                    "redo insert at {offset} finds a different tuple"
                )));
            }
            if offset != count {
                return Err(HeapError::Corrupt(format!(
                    "redo insert at {offset} skips past the {count} existing items"
                )));
            }
            let inserted = page.insert_item(&record.tuple)?;
            if inserted != offset {
                return Err(HeapError::Corrupt(
                    "redo insert landed on a different line pointer".into(),
                ));
            }
            Ok(())
        }
        HeapRecordKind::MarkUpdated | HeapRecordKind::MarkDeleted => {
            with_item_mut(page, usize::from(record.offset), |bytes| {
                let mut header = decode_header(bytes)?;
                if record.kind == HeapRecordKind::MarkUpdated {
                    header.mark_updated(
                        rusty_mvcc::TransactionId::from_u32(record.xmax),
                        rusty_mvcc::CommandId::from_u32(record.cid),
                    );
                } else {
                    header.mark_deleted(
                        rusty_mvcc::TransactionId::from_u32(record.xmax),
                        rusty_mvcc::CommandId::from_u32(record.cid),
                    );
                }
                overwrite_header(bytes, &header)
            })
        }
        HeapRecordKind::UpdateHot => {
            let old = usize::from(record.offset);
            let new = usize::from(record.new_offset);
            let history = record
                .history_offset
                .ok_or_else(|| HeapError::Corrupt("HOT record without history".into()))?
                as usize;
            let old_bytes = page.get_item(old)?.to_vec();
            let mut old_header = decode_header(&old_bytes)?;
            old_header.mark_updated(
                rusty_mvcc::TransactionId::from_u32(record.xmax),
                rusty_mvcc::CommandId::from_u32(record.cid),
            );
            let mut history_bytes = old_bytes;
            overwrite_header(&mut history_bytes, &old_header)?;
            let inserted_history = page.insert_item(&history_bytes)?;
            if inserted_history != history {
                return Err(HeapError::Corrupt(format!(
                    "redo history landed at {inserted_history}, expected {history}"
                )));
            }
            let inserted_new = page.insert_item(&record.tuple)?;
            if inserted_new != new {
                return Err(HeapError::Corrupt(format!(
                    "redo new version landed at {inserted_new}, expected {new}"
                )));
            }
            with_item_mut(page, history, |bytes| {
                overwrite_ctid(
                    bytes,
                    record.block,
                    u16::try_from(new).map_err(|_| HeapError::TooLarge)?,
                )
            })?;
            for probe in 0..page.item_count() {
                if page.item_id(probe)?.flags() != rusty_storage::LP_REDIRECT {
                    continue;
                }
                let Some(existing) = crate::page::redirect_chain(page, probe)? else {
                    continue;
                };
                if existing.final_index != old {
                    continue;
                }
                for &saved in existing.history.iter().rev() {
                    let saved_id = page.item_id(saved)?;
                    if saved_id.is_unused() || saved_id.flags() == rusty_storage::LP_REDIRECT {
                        continue;
                    }
                    with_item_mut(page, saved, |bytes| {
                        overwrite_ctid(
                            bytes,
                            record.block,
                            u16::try_from(history).map_err(|_| HeapError::TooLarge)?,
                        )
                    })?;
                    break;
                }
            }
            set_redirect(page, old, new, Some(history))
        }
        HeapRecordKind::MultiInsert => {
            for (offset, tuple) in record.multi_insert_items()? {
                let offset = usize::from(offset);
                let count = page.item_count();
                if offset < count {
                    let existing = page.get_item(offset)?;
                    if existing == tuple {
                        continue;
                    }
                    return Err(HeapError::Corrupt(format!(
                        "redo multi-insert at {offset} finds a different tuple"
                    )));
                }
                if offset != count {
                    return Err(HeapError::Corrupt(format!(
                        "redo multi-insert at {offset} skips past the {count} existing items"
                    )));
                }
                let inserted = page.insert_item(tuple)?;
                if inserted != offset {
                    return Err(HeapError::Corrupt(
                        "redo multi-insert landed on a different line pointer".into(),
                    ));
                }
            }
            Ok(())
        }
        HeapRecordKind::MultiDelete => {
            let xmax = rusty_mvcc::TransactionId::from_u32(record.xmax);
            let cid = rusty_mvcc::CommandId::from_u32(record.cid);
            for offset in record.multi_delete_offsets()? {
                with_item_mut(page, usize::from(offset), |bytes| {
                    let mut header = decode_header(bytes)?;
                    header.mark_deleted(xmax, cid);
                    overwrite_header(bytes, &header)
                })?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HEAP_RMID, HeapRecord, HeapRecordKind, HeapRedo, apply_record_to_page};
    use crate::error::HeapError;
    use crate::test_support::TempDir;
    use crate::tuple::encode_tuple;
    use rusty_mvcc::{CommandId, HeapTupleHeader, TransactionId};
    use rusty_types::Datum;
    use rusty_wal::{ResourceManager, WalRecord};
    use std::sync::Arc;

    fn header() -> HeapTupleHeader {
        HeapTupleHeader::new(TransactionId::from_u32(10), CommandId::from_u32(0))
    }

    #[test]
    fn record_roundtrips() {
        let tuple = encode_tuple(&header(), &[Datum::Int4(7)]).unwrap();
        for record in [
            HeapRecord::insert(1, 2, 10, tuple.clone()),
            HeapRecord::mark_updated(1, 2, 20, 20, 3),
            HeapRecord::mark_deleted(1, 2, 20, 20, 3),
            HeapRecord::update_hot(1, 2, 4, 3, 20, 3, tuple.clone()),
            HeapRecord::multi_delete(1, 20, 20, 3, &[1, 3]).unwrap(),
        ] {
            let encoded = record.encode().unwrap();
            assert_eq!(HeapRecord::decode(&encoded).unwrap(), record);
            assert_eq!(record.info(), record.kind as u8);
        }
    }

    #[test]
    fn borrowed_insert_encoding_matches_regular_record_encoding() {
        let tuple = encode_tuple(&header(), &[Datum::Int4(7)]).unwrap();
        let expected = HeapRecord::insert(12, 34, 56, tuple.clone())
            .encode()
            .unwrap();
        let encoded = HeapRecord::encode_insert(12, 34, 56, &tuple).unwrap();
        assert_eq!(encoded, expected);
        assert_eq!(
            HeapRecord::decode(&encoded).unwrap(),
            HeapRecord::insert(12, 34, 56, tuple)
        );
    }

    #[test]
    fn borrowed_multi_insert_encoding_matches_regular_record_encoding() {
        let t1 = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        let t2 = encode_tuple(&header(), &[Datum::Int4(2)]).unwrap();
        let items = [(0, t1.as_slice()), (3, t2.as_slice())];
        let expected = HeapRecord::multi_insert(12, 56, &items)
            .unwrap()
            .encode()
            .unwrap();
        let encoded = HeapRecord::encode_multi_insert(12, 56, items.into_iter()).unwrap();
        assert_eq!(encoded, expected);
        let decoded = HeapRecord::decode(&encoded).unwrap();
        assert_eq!(
            decoded.multi_insert_items().unwrap(),
            vec![(0, t1.as_slice()), (3, t2.as_slice())]
        );
    }

    #[test]
    fn corrupt_records_are_rejected() {
        let tuple = encode_tuple(&header(), &[Datum::Int4(7)]).unwrap();
        let encoded = HeapRecord::insert(0, 0, 10, tuple).encode().unwrap();
        for cut in [0, 4, encoded.len() - 1] {
            assert!(matches!(
                HeapRecord::decode(&encoded[..cut]),
                Err(HeapError::Corrupt(_))
            ));
        }
        let mut bad = encoded.clone();
        bad[0] ^= 0xFF;
        assert!(matches!(
            HeapRecord::decode(&bad),
            Err(HeapError::Corrupt(_))
        ));
        let mut bad = encoded.clone();
        bad[3] = 99;
        assert!(matches!(
            HeapRecord::decode(&bad),
            Err(HeapError::Corrupt(_))
        ));
        let mut bad = encoded;
        bad.push(0);
        assert!(matches!(
            HeapRecord::decode(&bad),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn redo_insert_is_idempotent() {
        let mut page = crate::page::init_page();
        let tuple = encode_tuple(&header(), &[Datum::Int4(7)]).unwrap();
        let record = HeapRecord::insert(0, 0, 10, tuple);
        apply_record_to_page(&mut page, &record).unwrap();
        apply_record_to_page(&mut page, &record).unwrap();
        assert_eq!(page.item_count(), 1);
    }

    #[test]
    fn multi_insert_roundtrip_and_redo_is_idempotent() {
        let mut page = crate::page::init_page();
        let t1 = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        let t2 = encode_tuple(&header(), &[Datum::Int4(2)]).unwrap();
        let t3 = encode_tuple(&header(), &[Datum::Int4(3)]).unwrap();
        let record = HeapRecord::multi_insert(0, 10, &[(0, &t1), (1, &t2), (2, &t3)]).unwrap();
        let encoded = record.encode().unwrap();
        let decoded = HeapRecord::decode(&encoded).unwrap();
        assert_eq!(decoded.kind, HeapRecordKind::MultiInsert);
        let items = decoded.multi_insert_items().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].0, 0);
        assert_eq!(items[1].0, 1);
        assert_eq!(items[2].0, 2);
        apply_record_to_page(&mut page, &decoded).unwrap();
        apply_record_to_page(&mut page, &decoded).unwrap();
        assert_eq!(page.item_count(), 3);
        assert_eq!(page.get_item(0).unwrap(), t1.as_slice());
        assert_eq!(page.get_item(1).unwrap(), t2.as_slice());
        assert_eq!(page.get_item(2).unwrap(), t3.as_slice());
    }

    #[test]
    fn multi_delete_roundtrip_and_redo_are_idempotent() {
        let mut page = crate::page::init_page();
        for value in 1..=3 {
            page.insert_item(&encode_tuple(&header(), &[Datum::Int4(value)]).unwrap())
                .unwrap();
        }
        let record = HeapRecord::multi_delete(0, 20, 20, 3, &[0, 2]).unwrap();
        let encoded = record.encode().unwrap();
        let decoded = HeapRecord::decode(&encoded).unwrap();
        assert_eq!(decoded, record);
        assert_eq!(
            decoded.multi_delete_offsets().unwrap().collect::<Vec<_>>(),
            vec![0, 2]
        );

        apply_record_to_page(&mut page, &decoded).unwrap();
        apply_record_to_page(&mut page, &decoded).unwrap();
        assert!(crate::tuple::decode_header(page.get_item(0).unwrap())
            .unwrap()
            .has_xmax());
        assert!(
            !crate::tuple::decode_header(page.get_item(1).unwrap())
                .unwrap()
                .has_xmax()
        );
        assert!(crate::tuple::decode_header(page.get_item(2).unwrap())
            .unwrap()
            .has_xmax());
    }

    #[test]
    fn malformed_multi_delete_payload_is_rejected() {
        let record = HeapRecord::multi_delete(0, 20, 20, 3, &[0, 2]).unwrap();
        let mut bad_length = record.clone();
        bad_length.tuple.push(0);
        assert!(matches!(
            HeapRecord::decode(&bad_length.encode().unwrap()),
            Err(HeapError::Corrupt(_))
        ));
        let mut bad_count = record;
        bad_count.offset = 1;
        assert!(matches!(
            HeapRecord::decode(&bad_count.encode().unwrap()),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn redo_insert_conflict_is_corrupt() {
        let mut page = crate::page::init_page();
        let tuple = encode_tuple(&header(), &[Datum::Int4(7)]).unwrap();
        let other = encode_tuple(&header(), &[Datum::Int4(8)]).unwrap();
        apply_record_to_page(&mut page, &HeapRecord::insert(0, 0, 10, tuple)).unwrap();
        assert!(matches!(
            apply_record_to_page(&mut page, &HeapRecord::insert(0, 0, 10, other)),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn heap_redo_has_the_heap_rmid() {
        let dir = TempDir::new("wal_redo_rmid");
        let table = Arc::new(crate::heap::HeapTable::create(dir.join("heap")).unwrap());
        let redo = HeapRedo::new(Arc::clone(&table));
        assert_eq!(redo.rmid(), HEAP_RMID);
        assert!(Arc::ptr_eq(redo.table(), &table));
    }

    #[test]
    fn heap_redo_replays_an_insert_record() {
        let dir = TempDir::new("wal_redo_insert");
        let table = Arc::new(crate::heap::HeapTable::create(dir.join("heap")).unwrap());
        let mut redo = HeapRedo::new(Arc::clone(&table));
        let tuple = encode_tuple(&header(), &[Datum::Int4(7)]).unwrap();
        let record = HeapRecord::insert(0, 0, 10, tuple);
        let payload = record.encode().unwrap();
        let wal_record = WalRecord::new(rusty_wal::Lsn::ZERO, 10, HEAP_RMID, 1, payload)
            .with_lsn(rusty_wal::Lsn::new(42));
        redo.redo(&wal_record).unwrap();
        assert_eq!(table.nblocks(), 1);
        let page = table.main.read(0).unwrap();
        assert_eq!(page.item_count(), 1);
        assert_eq!(page.lsn(), 42);
    }

    #[test]
    fn kind_byte_matches_info_tag() {
        assert_eq!(HeapRecordKind::Insert as u8, 1);
        assert_eq!(HeapRecordKind::MarkUpdated as u8, 2);
        assert_eq!(HeapRecordKind::MarkDeleted as u8, 3);
        assert_eq!(HeapRecordKind::UpdateHot as u8, 4);
        assert_eq!(HeapRecordKind::MultiInsert as u8, 5);
        assert_eq!(HeapRecordKind::MultiDelete as u8, 6);
    }
}
