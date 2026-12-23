//! WAL records and redo for the B-tree access method.
//!
//! Each record carries a full page image tagged with the operation that
//! produced it. Redo compares the target page's LSN with the record LSN and
//! applies the image only when it is newer, which makes replay idempotent even
//! when a record was already applied before a crash.

use rusty_storage::page::{PAGE_SIZE, Page};
use rusty_wal::{ResourceManager, WalError, WalRecord};

use crate::index::{BTreeIndex, read_meta};
use crate::key::KeyComparator;

/// Resource-manager id used by B-tree WAL records.
pub const BTREE_RMID: u8 = 0x42;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BTreeWalOp {
    Insert,
    Split,
    Delete,
    NewRoot,
}

impl BTreeWalOp {
    pub(crate) const fn as_u8(self) -> u8 {
        match self {
            Self::Insert => 1,
            Self::Split => 2,
            Self::Delete => 3,
            Self::NewRoot => 4,
        }
    }

    fn from_u8(value: u8) -> Result<Self, WalError> {
        match value {
            1 => Ok(Self::Insert),
            2 => Ok(Self::Split),
            3 => Ok(Self::Delete),
            4 => Ok(Self::NewRoot),
            other => Err(WalError::corrupt(format!(
                "unknown B-tree WAL operation {other}"
            ))),
        }
    }
}

/// Encodes one page image: `op (u8) | block (u32 LE) | page bytes`.
pub(crate) fn encode_page_image(op: BTreeWalOp, block: u32, page: &Page) -> Vec<u8> {
    let mut payload = Vec::with_capacity(5 + PAGE_SIZE);
    payload.push(op.as_u8());
    payload.extend_from_slice(&block.to_le_bytes());
    payload.extend_from_slice(page.as_bytes());
    payload
}

struct PageImage {
    block: u32,
    page: Vec<u8>,
}

fn decode_page_image(payload: &[u8]) -> Result<PageImage, WalError> {
    if payload.len() != 5 + PAGE_SIZE {
        return Err(WalError::corrupt(format!(
            "B-tree WAL page image is {} bytes, expected {}",
            payload.len(),
            5 + PAGE_SIZE
        )));
    }
    BTreeWalOp::from_u8(payload[0])?;
    let block = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
    Ok(PageImage {
        block,
        page: payload[5..].to_vec(),
    })
}

/// Redo for B-tree WAL records.
pub struct BTreeRedo<'a, C: KeyComparator> {
    /// Index receiving the replayed page images.
    pub index: &'a mut BTreeIndex<C>,
}

impl<C: KeyComparator> ResourceManager for BTreeRedo<'_, C> {
    fn rmid(&self) -> u8 {
        BTREE_RMID
    }

    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError> {
        if record.rmid != BTREE_RMID {
            return Err(WalError::UnknownResourceManager(record.rmid));
        }
        let image = decode_page_image(&record.payload)?;
        let current_lsn = if image.block < self.index.store.nblocks() {
            self.index
                .store
                .read(image.block)
                .map_err(|error| WalError::corrupt(format!("B-tree redo read: {error}")))?
                .lsn()
        } else {
            0
        };
        if current_lsn >= record.lsn.as_u64() {
            return Ok(());
        }
        self.index
            .store
            .ensure_block(image.block)
            .map_err(|error| WalError::corrupt(format!("B-tree redo extend: {error}")))?;
        let mut page = Page::from_bytes(&image.page)
            .map_err(|error| WalError::corrupt(format!("B-tree redo page: {error}")))?;
        page.set_lsn(record.lsn.as_u64());
        self.index
            .store
            .write(image.block, &mut page)
            .map_err(|error| WalError::corrupt(format!("B-tree redo write: {error}")))?;
        if image.block == 0 {
            self.index.meta = read_meta(&mut self.index.store)
                .map_err(|error| WalError::corrupt(format!("B-tree redo metapage: {error}")))?;
        }
        Ok(())
    }
}
