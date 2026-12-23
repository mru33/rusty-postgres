//! Small record payload types used by heap, logical decoding and tooling.
//!
//! These are deliberately simple, self-describing payloads.  The heap record
//! carries a relation, a block number and an opaque tuple delta; the logical
//! record carries a UTF-8 message.

use crate::error::WalError;
use crate::lsn::Lsn;
use crate::record::WalRecord;

/// Resource-manager id for heap records.
pub const HEAP_RMID: u8 = 2;

/// Info tag for a heap insert.
pub const HEAP_INSERT: u8 = 1;

/// Info tag for a heap update.
pub const HEAP_UPDATE: u8 = 2;

/// Info tag for a heap delete.
pub const HEAP_DELETE: u8 = 3;

/// A heap change: relation, block and an opaque tuple delta.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeapRecord {
    /// Relation identifier.
    pub rel: u32,
    /// Block number within the relation.
    pub block: u32,
    /// Opaque tuple delta.
    pub tuple: Vec<u8>,
}

impl HeapRecord {
    /// Encodes `rel || block || tuple`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.tuple.len());
        out.extend_from_slice(&self.rel.to_le_bytes());
        out.extend_from_slice(&self.block.to_le_bytes());
        out.extend_from_slice(&self.tuple);
        out
    }

    /// Decodes a heap payload.
    pub fn decode(payload: &[u8]) -> Result<Self, WalError> {
        if payload.len() < 8 {
            return Err(WalError::corrupt("heap record is shorter than 8 bytes"));
        }
        Ok(Self {
            rel: u32::from_le_bytes(payload[0..4].try_into().expect("four-byte slice")),
            block: u32::from_le_bytes(payload[4..8].try_into().expect("four-byte slice")),
            tuple: payload[8..].to_vec(),
        })
    }

    /// Converts this payload into a WAL record.
    pub fn to_record(&self, prev: Lsn, xid: u32, info: u8) -> WalRecord {
        WalRecord::new(prev, xid, HEAP_RMID, info, self.encode())
    }

    /// Decodes a heap WAL record.
    pub fn from_record(record: &WalRecord) -> Result<Self, WalError> {
        if record.rmid != HEAP_RMID {
            return Err(WalError::corrupt(format!(
                "record rmid {} is not a heap record",
                record.rmid
            )));
        }
        if !matches!(record.info, HEAP_INSERT | HEAP_UPDATE | HEAP_DELETE) {
            return Err(WalError::corrupt(format!(
                "unknown heap info tag {}",
                record.info
            )));
        }
        Self::decode(&record.payload)
    }
}

/// A human-readable heap operation name.
pub fn heap_op_name(info: u8) -> &'static str {
    match info {
        HEAP_INSERT => "insert",
        HEAP_UPDATE => "update",
        HEAP_DELETE => "delete",
        _ => "unknown",
    }
}

/// Resource-manager id for logical decoding messages.
pub const LOGICAL_RMID: u8 = 5;

/// Info tag for a logical message.
pub const LOGICAL_MESSAGE: u8 = 1;

/// A logical decoding message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalRecord {
    /// UTF-8 message text.
    pub message: String,
}

impl LogicalRecord {
    /// Encodes `len (u16) || message`.
    pub fn encode(&self) -> Result<Vec<u8>, WalError> {
        let bytes = self.message.as_bytes();
        let len = u16::try_from(bytes.len())
            .map_err(|_| WalError::InvalidConfig("logical message is too long".to_string()))?;
        let mut out = Vec::with_capacity(2 + bytes.len());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(bytes);
        Ok(out)
    }

    /// Decodes a logical payload.
    pub fn decode(payload: &[u8]) -> Result<Self, WalError> {
        if payload.len() < 2 {
            return Err(WalError::corrupt("logical record is shorter than 2 bytes"));
        }
        let len = u16::from_le_bytes([payload[0], payload[1]]) as usize;
        if payload.len() != 2 + len {
            return Err(WalError::corrupt("logical record length mismatch"));
        }
        let message = String::from_utf8(payload[2..].to_vec())
            .map_err(|_| WalError::corrupt("logical message is not valid UTF-8"))?;
        Ok(Self { message })
    }

    /// Converts this payload into a WAL record.
    pub fn to_record(&self, prev: Lsn, xid: u32) -> Result<WalRecord, WalError> {
        Ok(WalRecord::new(
            prev,
            xid,
            LOGICAL_RMID,
            LOGICAL_MESSAGE,
            self.encode()?,
        ))
    }

    /// Decodes a logical WAL record.
    pub fn from_record(record: &WalRecord) -> Result<Self, WalError> {
        if record.rmid != LOGICAL_RMID {
            return Err(WalError::corrupt(format!(
                "record rmid {} is not a logical record",
                record.rmid
            )));
        }
        Self::decode(&record.payload)
    }
}

#[cfg(test)]
mod tests {
    use super::{HEAP_INSERT, HeapRecord, LOGICAL_MESSAGE, LogicalRecord, heap_op_name};
    use crate::compression::{Lz4Codec, WalCodec};
    use crate::lsn::Lsn;

    #[test]
    fn heap_record_roundtrip() {
        let record = HeapRecord {
            rel: 7,
            block: 42,
            tuple: b"tuple".to_vec(),
        };
        assert_eq!(HeapRecord::decode(&record.encode()).unwrap(), record);
        let wal = record.to_record(Lsn::new(9), 5, HEAP_INSERT);
        assert_eq!(HeapRecord::from_record(&wal).unwrap(), record);
        assert_eq!(heap_op_name(HEAP_INSERT), "insert");
        assert_eq!(heap_op_name(99), "unknown");
        assert!(HeapRecord::decode(&[1, 2, 3]).unwrap_err().is_corrupt());
    }

    #[test]
    fn logical_record_roundtrip_and_bounds() {
        let record = LogicalRecord {
            message: "hello logical".to_string(),
        };
        assert_eq!(
            LogicalRecord::decode(&record.encode().unwrap()).unwrap(),
            record
        );
        let wal = record.to_record(Lsn::ZERO, 1).unwrap();
        assert_eq!(wal.info, LOGICAL_MESSAGE);
        assert_eq!(LogicalRecord::from_record(&wal).unwrap(), record);
        assert!(LogicalRecord::decode(&[0]).unwrap_err().is_corrupt());
        assert!(
            LogicalRecord::decode(&[5, 0, b'a'])
                .unwrap_err()
                .is_corrupt()
        );
        assert!(
            LogicalRecord::decode(&[1, 0, 0xFF])
                .unwrap_err()
                .is_corrupt()
        );
    }

    #[test]
    fn repeated_heap_tuple_compresses_with_lz4() {
        let record = HeapRecord {
            rel: 1,
            block: 2,
            tuple: b"rusty tuple payload ".repeat(50),
        };
        let payload = record.encode();
        let compressed = Lz4Codec.compress(&payload).unwrap();
        let ratio = compressed.len() as f64 / payload.len() as f64;
        println!(
            "LZ4 heap tuple: raw={} compressed={} ratio={ratio:.4}",
            payload.len(),
            compressed.len()
        );
        assert!(compressed.len() < payload.len());
        assert_eq!(
            Lz4Codec.decompress(&compressed, payload.len()).unwrap(),
            payload
        );
    }
}
