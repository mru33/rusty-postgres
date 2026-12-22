//! The on-disk WAL record format.
//!
//! Every record starts with a fixed 22-byte header:
//!
//! | offset | size | field |
//! |--------|------|-------|
//! | 0      | 4    | total length (header + payload), little endian |
//! | 4      | 8    | previous record's LSN |
//! | 12     | 4    | transaction id |
//! | 16     | 1    | resource-manager id |
//! | 17     | 1    | info tag |
//! | 18     | 4    | CRC32C of the whole record with this field zeroed |
//! | 22     | ...  | payload |
//!
//! The length is self-describing so a reader can skip or reject a record
//! before trusting any other field.

use rusty_storage::crc32c;

use crate::error::WalError;
use crate::lsn::Lsn;

/// Size of the fixed record header in bytes.
pub const HEADER_SIZE: usize = 22;

/// Largest record (header plus payload) accepted by this implementation.
///
/// Records larger than this are rejected while decoding, which bounds the
/// allocation a corrupt length field can request.
pub const MAX_RECORD_SIZE: usize = 16 * 1024 * 1024;

const LENGTH_OFFSET: usize = 0;
const PREV_OFFSET: usize = 4;
const XID_OFFSET: usize = 12;
const RMID_OFFSET: usize = 16;
const INFO_OFFSET: usize = 17;
const CRC_OFFSET: usize = 18;

/// A decoded WAL record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalRecord {
    /// LSN of the record's first byte, when known.
    ///
    /// This is not stored in the record itself; the reader fills it in from
    /// the position at which the record was found.
    pub lsn: Lsn,
    /// LSN of the previous record in the log (zero for the first record).
    pub prev: Lsn,
    /// Transaction id that produced the record.
    pub xid: u32,
    /// Resource-manager id.
    pub rmid: u8,
    /// Resource-manager specific info tag.
    pub info: u8,
    /// Record payload.
    pub payload: Vec<u8>,
}

impl WalRecord {
    /// Builds a record with an unknown LSN (zero).
    pub fn new(prev: Lsn, xid: u32, rmid: u8, info: u8, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            lsn: Lsn::ZERO,
            prev,
            xid,
            rmid,
            info,
            payload: payload.into(),
        }
    }

    /// Returns a copy of the record tagged with `lsn`.
    pub fn with_lsn(mut self, lsn: Lsn) -> Self {
        self.lsn = lsn;
        self
    }

    /// Total encoded size in bytes (header plus payload).
    pub fn total_len(&self) -> usize {
        HEADER_SIZE + self.payload.len()
    }

    /// Total encoded size in bytes (header plus payload).
    pub fn encoded_len(&self) -> usize {
        self.total_len()
    }

    /// Encodes the record, computing its CRC32C.
    ///
    /// Returns [`WalError::Corrupt`] when the payload would exceed
    /// [`MAX_RECORD_SIZE`].
    pub fn encode(&self) -> Result<Vec<u8>, WalError> {
        let total = self.total_len();
        if total > MAX_RECORD_SIZE {
            return Err(WalError::corrupt(format!(
                "record of {total} bytes exceeds the {MAX_RECORD_SIZE}-byte maximum"
            )));
        }
        let total_u32 = u32::try_from(total)
            .map_err(|_| WalError::corrupt("record length does not fit in u32"))?;
        let mut bytes = vec![0u8; total];
        bytes[LENGTH_OFFSET..LENGTH_OFFSET + 4].copy_from_slice(&total_u32.to_le_bytes());
        bytes[PREV_OFFSET..PREV_OFFSET + 8].copy_from_slice(&self.prev.as_u64().to_le_bytes());
        bytes[XID_OFFSET..XID_OFFSET + 4].copy_from_slice(&self.xid.to_le_bytes());
        bytes[RMID_OFFSET] = self.rmid;
        bytes[INFO_OFFSET] = self.info;
        bytes[HEADER_SIZE..].copy_from_slice(&self.payload);
        let crc = crc32c(&bytes);
        bytes[CRC_OFFSET..CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        Ok(bytes)
    }

    /// Reads the total length from the start of a record without decoding it.
    ///
    /// The length is validated against [`HEADER_SIZE`] and [`MAX_RECORD_SIZE`].
    pub fn peek_len(buf: &[u8]) -> Result<usize, WalError> {
        if buf.len() < 4 {
            return Err(WalError::corrupt("truncated record length field"));
        }
        let raw = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let total = raw as usize;
        if total == 0 {
            return Err(WalError::corrupt("zero record length"));
        }
        if total < HEADER_SIZE {
            return Err(WalError::corrupt(format!(
                "record length {total} is smaller than the {HEADER_SIZE}-byte header"
            )));
        }
        if total > MAX_RECORD_SIZE {
            return Err(WalError::corrupt(format!(
                "record length {total} exceeds the {MAX_RECORD_SIZE}-byte maximum"
            )));
        }
        Ok(total)
    }

    /// Decodes the first record in `buf`, tagging it with `lsn`.
    ///
    /// `buf` may contain bytes after the record (for example the next record);
    /// only the first record is consumed.  Truncated input, an invalid length
    /// and a checksum mismatch all return [`WalError::Corrupt`].
    pub fn decode(buf: &[u8], lsn: Lsn) -> Result<Self, WalError> {
        let total = Self::peek_len(buf)?;
        if buf.len() < total {
            return Err(WalError::corrupt(format!(
                "truncated record: have {} of {total} bytes",
                buf.len()
            )));
        }
        let stored_crc = u32::from_le_bytes([
            buf[CRC_OFFSET],
            buf[CRC_OFFSET + 1],
            buf[CRC_OFFSET + 2],
            buf[CRC_OFFSET + 3],
        ]);
        let mut checked = buf[..total].to_vec();
        checked[CRC_OFFSET..CRC_OFFSET + 4].fill(0);
        let actual_crc = crc32c(&checked);
        if actual_crc != stored_crc {
            return Err(WalError::corrupt(format!(
                "record checksum mismatch: stored {stored_crc:#010X}, computed {actual_crc:#010X}"
            )));
        }
        let prev = Lsn::new(u64::from_le_bytes(
            buf[PREV_OFFSET..PREV_OFFSET + 8]
                .try_into()
                .expect("header slice has exactly eight bytes"),
        ));
        let xid = u32::from_le_bytes(
            buf[XID_OFFSET..XID_OFFSET + 4]
                .try_into()
                .expect("header slice has exactly four bytes"),
        );
        Ok(Self {
            lsn,
            prev,
            xid,
            rmid: buf[RMID_OFFSET],
            info: buf[INFO_OFFSET],
            payload: buf[HEADER_SIZE..total].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{HEADER_SIZE, MAX_RECORD_SIZE, WalRecord};
    use crate::error::WalError;
    use crate::lsn::Lsn;

    fn sample() -> WalRecord {
        WalRecord::new(Lsn::new(0x1000), 42, 7, 3, b"hello wal".to_vec())
    }

    #[test]
    fn record_roundtrip_preserves_fields() {
        let record = sample();
        let encoded = record.encode().unwrap();
        assert_eq!(encoded.len(), record.total_len());
        assert_eq!(WalRecord::peek_len(&encoded).unwrap(), encoded.len());
        let decoded = WalRecord::decode(&encoded, Lsn::new(0x2000)).unwrap();
        assert_eq!(decoded.lsn, Lsn::new(0x2000));
        assert_eq!(decoded.prev, record.prev);
        assert_eq!(decoded.xid, record.xid);
        assert_eq!(decoded.rmid, record.rmid);
        assert_eq!(decoded.info, record.info);
        assert_eq!(decoded.payload, record.payload);
    }

    #[test]
    fn empty_payload_roundtrip() {
        let record = WalRecord::new(Lsn::ZERO, 1, 1, 0, Vec::new());
        let encoded = record.encode().unwrap();
        assert_eq!(encoded.len(), HEADER_SIZE);
        let decoded = WalRecord::decode(&encoded, Lsn::ZERO).unwrap();
        assert!(decoded.payload.is_empty());
        assert_eq!(decoded, record);
    }

    #[test]
    fn corrupt_crc_is_rejected() {
        let mut encoded = sample().encode().unwrap();
        let last = encoded.len() - 1;
        encoded[last] ^= 0xFF;
        let err = WalRecord::decode(&encoded, Lsn::ZERO).unwrap_err();
        assert!(matches!(err, WalError::Corrupt(_)), "{err}");
    }

    #[test]
    fn truncated_record_is_rejected() {
        let encoded = sample().encode().unwrap();
        let err = WalRecord::decode(&encoded[..encoded.len() - 1], Lsn::ZERO).unwrap_err();
        assert!(err.is_corrupt(), "{err}");

        let err = WalRecord::decode(&encoded[..2], Lsn::ZERO).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
    }

    #[test]
    fn oversized_record_is_rejected() {
        let record = WalRecord::new(Lsn::ZERO, 1, 1, 0, vec![0u8; MAX_RECORD_SIZE]);
        let err = record.encode().unwrap_err();
        assert!(err.is_corrupt(), "{err}");
    }

    #[test]
    fn invalid_length_headers_are_rejected() {
        let mut encoded = sample().encode().unwrap();

        encoded[..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(
            WalRecord::decode(&encoded, Lsn::ZERO)
                .unwrap_err()
                .is_corrupt()
        );

        encoded[..4].copy_from_slice(&((HEADER_SIZE - 1) as u32).to_le_bytes());
        assert!(
            WalRecord::decode(&encoded, Lsn::ZERO)
                .unwrap_err()
                .is_corrupt()
        );

        encoded[..4].copy_from_slice(&((MAX_RECORD_SIZE + 1) as u32).to_le_bytes());
        assert!(
            WalRecord::decode(&encoded, Lsn::ZERO)
                .unwrap_err()
                .is_corrupt()
        );
    }

    #[test]
    fn decode_ignores_trailing_bytes() {
        let record = sample();
        let mut encoded = record.encode().unwrap();
        let record_len = encoded.len();
        encoded.extend_from_slice(b"next record bytes");
        let decoded = WalRecord::decode(&encoded, Lsn::new(9)).unwrap();
        assert_eq!(decoded.lsn, Lsn::new(9));
        assert_eq!(decoded.payload, record.payload);
        assert_eq!(record_len, decoded.total_len());
    }
}
