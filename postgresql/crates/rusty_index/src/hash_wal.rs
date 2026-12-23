//! WAL records and redo for the hash access method.
//!
//! Hash operations are logged as logical records: an insert, a delete or a
//! bucket split. Redo is idempotent because inserting an existing pair,
//! deleting a missing pair and splitting an already-created bucket are all
//! no-ops. Replaying the same record sequence therefore always reaches the
//! same index state.

use rusty_wal::{Lsn, ResourceManager, WalError, WalRecord};

use crate::hash::HashIndex;
use crate::tid::Tid;

/// Resource-manager id used by hash index WAL records.
pub const HASH_RMID: u8 = 0x48;

const INFO_INSERT: u8 = 1;
const INFO_DELETE: u8 = 2;
const INFO_SPLIT: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HashWalOp {
    Insert { key: Vec<u8>, tid: Tid },
    Delete { key: Vec<u8>, tid: Tid },
    Split { new_bucket: u32 },
}

impl HashWalOp {
    pub(crate) const fn info(&self) -> u8 {
        match self {
            Self::Insert { .. } => INFO_INSERT,
            Self::Delete { .. } => INFO_DELETE,
            Self::Split { .. } => INFO_SPLIT,
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        match self {
            Self::Insert { key, tid } | Self::Delete { key, tid } => {
                let mut payload = Vec::with_capacity(10 + key.len());
                payload.extend_from_slice(&(key.len() as u16).to_le_bytes());
                payload.extend_from_slice(key);
                payload.extend_from_slice(&tid.raw().to_le_bytes());
                payload
            }
            Self::Split { new_bucket } => new_bucket.to_le_bytes().to_vec(),
        }
    }

    fn decode(info: u8, payload: &[u8]) -> Result<Self, WalError> {
        match info {
            INFO_INSERT | INFO_DELETE => {
                if payload.len() < 10 {
                    return Err(WalError::corrupt("hash WAL payload is too short"));
                }
                let key_len = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
                if key_len + 10 != payload.len() {
                    return Err(WalError::corrupt(
                        "hash WAL key length does not match its payload",
                    ));
                }
                let key = payload[2..2 + key_len].to_vec();
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&payload[2 + key_len..]);
                let tid = Tid::new(u64::from_le_bytes(raw));
                if info == INFO_INSERT {
                    Ok(Self::Insert { key, tid })
                } else {
                    Ok(Self::Delete { key, tid })
                }
            }
            INFO_SPLIT => {
                if payload.len() != 4 {
                    return Err(WalError::corrupt(
                        "hash split WAL payload is not four bytes",
                    ));
                }
                Ok(Self::Split {
                    new_bucket: u32::from_le_bytes([
                        payload[0], payload[1], payload[2], payload[3],
                    ]),
                })
            }
            other => Err(WalError::corrupt(format!(
                "unknown hash WAL info tag {other}"
            ))),
        }
    }
}

/// An in-memory WAL stream for hash index operations.
///
/// Every successful mutating call appends one or more [`WalRecord`]s. A test
/// (or a caller with a real WAL writer) can replay the records into a fresh
/// index with [`replay`](Self::replay).
#[derive(Debug, Default)]
pub struct HashWal {
    records: Vec<WalRecord>,
    next_lsn: u64,
}

impl HashWal {
    /// Creates an empty WAL stream.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the logged records in order.
    #[must_use]
    pub fn records(&self) -> &[WalRecord] {
        &self.records
    }

    fn push(&mut self, op: HashWalOp) {
        let prev = self.records.last().map_or(Lsn::ZERO, |record| record.lsn);
        let record = WalRecord::new(prev, 0, HASH_RMID, op.info(), op.encode())
            .with_lsn(Lsn::new(self.next_lsn));
        self.next_lsn += record.total_len() as u64;
        self.records.push(record);
    }

    /// Inserts through the index and logs the change.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`HashIndex::insert`].
    pub fn insert(
        &mut self,
        index: &mut HashIndex,
        key: &[u8],
        tid: Tid,
    ) -> Result<bool, crate::IndexError> {
        let before = index.bucket_count();
        let inserted = index.insert(key, tid)?;
        if inserted {
            self.push(HashWalOp::Insert {
                key: key.to_vec(),
                tid,
            });
            if index.bucket_count() > before {
                self.push(HashWalOp::Split {
                    new_bucket: index.bucket_count() - 1,
                });
            }
        }
        Ok(inserted)
    }

    /// Deletes through the index and logs the change.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`HashIndex::delete`].
    pub fn delete(
        &mut self,
        index: &mut HashIndex,
        key: &[u8],
        tid: Tid,
    ) -> Result<bool, crate::IndexError> {
        let deleted = index.delete(key, tid)?;
        if deleted {
            self.push(HashWalOp::Delete {
                key: key.to_vec(),
                tid,
            });
        }
        Ok(deleted)
    }

    /// Replays every record into `index`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::IndexError::Corrupt`] when a record cannot be decoded or
    /// redo fails.
    pub fn replay(&self, index: &mut HashIndex) -> Result<(), crate::IndexError> {
        let mut redo = HashRedo { index };
        for record in &self.records {
            redo.redo(record)
                .map_err(|error| crate::IndexError::Corrupt(format!("hash WAL redo: {error}")))?;
        }
        Ok(())
    }
}

/// Redo for hash WAL records.
pub struct HashRedo<'a> {
    /// Index receiving the replayed changes.
    pub index: &'a mut HashIndex,
}

impl ResourceManager for HashRedo<'_> {
    fn rmid(&self) -> u8 {
        HASH_RMID
    }

    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError> {
        if record.rmid != HASH_RMID {
            return Err(WalError::UnknownResourceManager(record.rmid));
        }
        let op = HashWalOp::decode(record.info, &record.payload)?;
        let result = match op {
            HashWalOp::Insert { key, tid } => self.index.insert(&key, tid).map(|_| ()),
            HashWalOp::Delete { key, tid } => self.index.delete(&key, tid).map(|_| ()),
            HashWalOp::Split { new_bucket } => {
                if self.index.bucket_count() <= new_bucket {
                    self.index.split_once()
                } else {
                    Ok(())
                }
            }
        };
        result.map_err(|error| WalError::corrupt(format!("hash redo: {error}")))
    }
}
