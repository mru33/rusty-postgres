//! The on-disk WAL record format.
//!
//! Every record starts with a fixed 22-byte header:
//!
//! | offset | size | field |
//! |--------|------|-------|
//! | 0      | 4    | total stored length, little endian; bit 31 is the compression flag |
//! | 4      | 8    | previous record's LSN |
//! | 12     | 4    | transaction id |
//! | 16     | 1    | resource-manager id |
//! | 17     | 1    | info tag |
//! | 18     | 4    | CRC32C of the whole stored record with this field zeroed |
//! | 22     | 4    | uncompressed payload length (compressed records only) |
//! | 22/26  | ...  | stored payload |
//!
//! Uncompressed records keep the original 22-byte header.  Compressed records
//! set bit 31 of the length field and insert the uncompressed payload length
//! before the compressed payload.  The CRC always covers the stored bytes, so
//! it is verified before decompression.

use rusty_storage::crc32c;

use crate::compression::{NoCompression, WalCodec};
use crate::error::WalError;
use crate::lsn::Lsn;

/// Size of the fixed record header in bytes.
pub const HEADER_SIZE: usize = 22;

/// Largest record (header plus payload) accepted by this implementation.
///
/// Records larger than this are rejected while decoding, which bounds the
/// allocation a corrupt length field can request.
pub const MAX_RECORD_SIZE: usize = 16 * 1024 * 1024;

/// Largest uncompressed payload a record may declare.
///
/// This is the decompression-bomb cap: the declared length is checked before
/// any payload buffer is allocated.
pub const MAX_UNCOMPRESSED_PAYLOAD: usize = MAX_RECORD_SIZE - HEADER_SIZE;

/// Minimum saving in bytes required before a payload is stored compressed.
///
/// The compressed form also carries a 4-byte uncompressed-length field, so a
/// payload is compressed only when
/// `compressed_len + 4 + MIN_COMPRESSION_SAVING <= payload_len`.
pub const MIN_COMPRESSION_SAVING: usize = 32;

const COMPRESSED_FLAG: u32 = 0x8000_0000;
const LENGTH_MASK: u32 = !COMPRESSED_FLAG;
const UNCOMPRESSED_LEN_SIZE: usize = 4;

const LENGTH_OFFSET: usize = 0;
const PREV_OFFSET: usize = 4;
const XID_OFFSET: usize = 12;
const RMID_OFFSET: usize = 16;
const INFO_OFFSET: usize = 17;
const CRC_OFFSET: usize = 18;

/// The fixed, checksummed header of one on-disk record.
///
/// This is the parsed view of the serialized bytes; [`WalRecord`] is the
/// in-memory record the rest of the system uses.  The payload between the
/// header and `total_len` is opaque to the header parser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordHeader {
    /// Total stored length, including the header and payload.
    pub total_len: usize,
    /// Whether the payload is stored compressed.
    pub compressed: bool,
    /// LSN of the previous record in the log.
    pub prev: Lsn,
    /// Transaction id that produced the record.
    pub xid: u32,
    /// Resource-manager id.
    pub rmid: u8,
    /// Resource-manager specific info tag.
    pub info: u8,
    /// Stored CRC32C.
    pub checksum: u32,
}

impl RecordHeader {
    /// Parses and validates the header at the start of `buf`.
    ///
    /// Only the fixed fields are read; the caller must still check that
    /// `total_len` bytes are present and verify the checksum.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] for a truncated or invalid length field.
    pub fn parse(buf: &[u8]) -> Result<Self, WalError> {
        let total_len = WalRecord::peek_len(buf)?;
        Ok(Self {
            total_len,
            compressed: WalRecord::is_compressed(buf),
            prev: Lsn::new(u64::from_le_bytes(
                buf[PREV_OFFSET..PREV_OFFSET + 8]
                    .try_into()
                    .expect("header slice has exactly eight bytes"),
            )),
            xid: u32::from_le_bytes(
                buf[XID_OFFSET..XID_OFFSET + 4]
                    .try_into()
                    .expect("header slice has exactly four bytes"),
            ),
            rmid: buf[RMID_OFFSET],
            info: buf[INFO_OFFSET],
            checksum: u32::from_le_bytes(
                buf[CRC_OFFSET..CRC_OFFSET + 4]
                    .try_into()
                    .expect("header slice has exactly four bytes"),
            ),
        })
    }

    /// Verifies the stored checksum against the first `total_len` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`WalError::Corrupt`] when the buffer is short or the checksum
    /// does not match.
    pub fn verify_checksum(&self, buf: &[u8]) -> Result<(), WalError> {
        if buf.len() < self.total_len {
            return Err(WalError::corrupt(format!(
                "truncated record: have {} of {} bytes",
                buf.len(),
                self.total_len
            )));
        }
        let mut checked = buf[..self.total_len].to_vec();
        checked[CRC_OFFSET..CRC_OFFSET + 4].fill(0);
        let actual = crc32c(&checked);
        if actual != self.checksum {
            return Err(WalError::corrupt(format!(
                "record checksum mismatch: stored {:#010X}, computed {actual:#010X}",
                self.checksum
            )));
        }
        Ok(())
    }
}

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

/// Result of encoding one record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedRecord {
    /// Stored bytes, ready to append to WAL.
    pub bytes: Vec<u8>,
    /// Whether the payload was stored compressed.
    pub compressed: bool,
    /// Payload length before compression.
    pub raw_payload_len: usize,
    /// Payload length actually stored.
    pub stored_payload_len: usize,
}

impl EncodedRecord {
    /// Bytes saved in the payload (zero for an uncompressed record).
    pub fn bytes_saved(&self) -> usize {
        self.raw_payload_len.saturating_sub(self.stored_payload_len)
    }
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

    /// Uncompressed encoded size in bytes (header plus payload).
    ///
    /// The stored size of a compressed record is
    /// [`EncodedRecord::bytes`].len().
    pub fn encoded_len(&self) -> usize {
        self.total_len()
    }

    /// Encodes the record without compression, computing its CRC32C.
    pub fn encode(&self) -> Result<Vec<u8>, WalError> {
        Ok(self.encode_with(&NoCompression)?.bytes)
    }

    /// Encodes the record with `codec`, deciding whether compression pays off.
    ///
    /// The compressed form is used only when it saves at least
    /// [`MIN_COMPRESSION_SAVING`] bytes after accounting for the 4-byte
    /// uncompressed-length field.
    pub fn encode_with(&self, codec: &dyn WalCodec) -> Result<EncodedRecord, WalError> {
        encode_fields(
            self.prev,
            self.xid,
            self.rmid,
            self.info,
            &self.payload,
            codec,
        )
    }

    /// Encodes this record's fields but chains it after `prev`, without
    /// cloning the record or its payload.
    ///
    /// The writer owns the authoritative previous-LSN chain, so appending a
    /// borrowed [`WalRecord`] only needs its xid/rmid/info/payload.  The
    /// resulting bytes are identical to cloning the record, setting `prev`
    /// and calling [`WalRecord::encode_with`].
    pub(crate) fn encode_chained(
        &self,
        prev: Lsn,
        codec: &dyn WalCodec,
    ) -> Result<EncodedRecord, WalError> {
        encode_fields(prev, self.xid, self.rmid, self.info, &self.payload, codec)
    }

    /// Encodes raw record fields supplied by the writer's fast path.
    pub(crate) fn encode_parts(
        prev: Lsn,
        xid: u32,
        rmid: u8,
        info: u8,
        payload: &[u8],
        codec: &dyn WalCodec,
    ) -> Result<EncodedRecord, WalError> {
        encode_fields(prev, xid, rmid, info, payload, codec)
    }

    /// Reads the stored total length from the start of a record.
    ///
    /// The compression flag is masked off.  The length is validated against
    /// [`HEADER_SIZE`] and [`MAX_RECORD_SIZE`].
    pub fn peek_len(buf: &[u8]) -> Result<usize, WalError> {
        if buf.len() < 4 {
            return Err(WalError::corrupt("truncated record length field"));
        }
        let raw = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let total = (raw & LENGTH_MASK) as usize;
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

    /// Whether a record header marks its payload as compressed.
    pub fn is_compressed(buf: &[u8]) -> bool {
        buf.len() >= 4
            && u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) & COMPRESSED_FLAG != 0
    }

    /// Decodes the first record in `buf` without decompression.
    pub fn decode(buf: &[u8], lsn: Lsn) -> Result<Self, WalError> {
        Self::decode_with(buf, lsn, &NoCompression)
    }

    /// Decodes the first record in `buf` using `codec` when it is compressed.
    ///
    /// `buf` may contain bytes after the record (for example the next record);
    /// only the first record is consumed.  Truncated input, an invalid length,
    /// a checksum mismatch, a declared length above
    /// [`MAX_UNCOMPRESSED_PAYLOAD`] and codec failures all return
    /// [`WalError::Corrupt`].
    pub fn decode_with(buf: &[u8], lsn: Lsn, codec: &dyn WalCodec) -> Result<Self, WalError> {
        let header = RecordHeader::parse(buf)?;
        header.verify_checksum(buf)?;
        let total = header.total_len;
        let compressed = header.compressed;
        let payload = if compressed {
            if total < HEADER_SIZE + UNCOMPRESSED_LEN_SIZE {
                return Err(WalError::corrupt(
                    "compressed record is missing its uncompressed length",
                ));
            }
            let declared = u32::from_le_bytes(
                buf[HEADER_SIZE..HEADER_SIZE + UNCOMPRESSED_LEN_SIZE]
                    .try_into()
                    .expect("four-byte slice"),
            ) as usize;
            if declared > MAX_UNCOMPRESSED_PAYLOAD {
                return Err(WalError::corrupt(format!(
                    "declared uncompressed payload {declared} exceeds the {MAX_UNCOMPRESSED_PAYLOAD}-byte cap"
                )));
            }
            let stored = &buf[HEADER_SIZE + UNCOMPRESSED_LEN_SIZE..total];
            let payload = codec.decompress(stored, declared)?;
            if payload.len() != declared {
                return Err(WalError::corrupt(format!(
                    "codec produced {} bytes, header declared {declared}",
                    payload.len()
                )));
            }
            payload
        } else {
            buf[HEADER_SIZE..total].to_vec()
        };
        Ok(Self {
            lsn,
            prev: header.prev,
            xid: header.xid,
            rmid: header.rmid,
            info: header.info,
            payload,
        })
    }
}

/// Encodes one record from its raw fields.
///
/// This is the single implementation behind both [`WalRecord::encode_with`]
/// and the writer's zero-clone append path: it borrows the payload directly,
/// so an uncompressed record is copied exactly once (into the final byte
/// buffer) instead of being cloned into an intermediate payload vector.
fn encode_fields(
    prev: Lsn,
    xid: u32,
    rmid: u8,
    info: u8,
    payload: &[u8],
    codec: &dyn WalCodec,
) -> Result<EncodedRecord, WalError> {
    if payload.len() > MAX_UNCOMPRESSED_PAYLOAD {
        return Err(WalError::corrupt(format!(
            "payload of {} bytes exceeds the {MAX_UNCOMPRESSED_PAYLOAD}-byte maximum",
            payload.len()
        )));
    }
    let candidate = if payload.is_empty() {
        None
    } else {
        codec.compress(payload)
    };
    let compressed = match &candidate {
        Some(stored) => {
            stored.len() + UNCOMPRESSED_LEN_SIZE + MIN_COMPRESSION_SAVING <= payload.len()
        }
        None => false,
    };
    let extra = if compressed { UNCOMPRESSED_LEN_SIZE } else { 0 };
    // The stored payload is either the compressed candidate or the borrowed
    // raw payload; its length is all the header construction needs.
    let stored_len = if compressed {
        candidate
            .as_ref()
            .expect("compressed implies a candidate")
            .len()
    } else {
        payload.len()
    };
    let total = HEADER_SIZE + extra + stored_len;
    if total > MAX_RECORD_SIZE {
        return Err(WalError::corrupt(format!(
            "record of {total} stored bytes exceeds the {MAX_RECORD_SIZE}-byte maximum"
        )));
    }
    let total_u32 =
        u32::try_from(total).map_err(|_| WalError::corrupt("record length does not fit in u32"))?;
    let length_field = total_u32 | if compressed { COMPRESSED_FLAG } else { 0 };
    let mut bytes = vec![0u8; total];
    bytes[LENGTH_OFFSET..LENGTH_OFFSET + 4].copy_from_slice(&length_field.to_le_bytes());
    bytes[PREV_OFFSET..PREV_OFFSET + 8].copy_from_slice(&prev.as_u64().to_le_bytes());
    bytes[XID_OFFSET..XID_OFFSET + 4].copy_from_slice(&xid.to_le_bytes());
    bytes[RMID_OFFSET] = rmid;
    bytes[INFO_OFFSET] = info;
    if compressed {
        let raw_len = u32::try_from(payload.len())
            .map_err(|_| WalError::corrupt("payload length does not fit in u32"))?;
        bytes[HEADER_SIZE..HEADER_SIZE + UNCOMPRESSED_LEN_SIZE]
            .copy_from_slice(&raw_len.to_le_bytes());
        let stored = candidate.as_ref().expect("compressed implies a candidate");
        bytes[HEADER_SIZE + extra..].copy_from_slice(stored);
    } else {
        bytes[HEADER_SIZE..].copy_from_slice(payload);
    }
    // The CRC field is still zero from the allocation, which is exactly the
    // byte sequence the checksum must cover.
    let crc = crc32c(&bytes);
    bytes[CRC_OFFSET..CRC_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
    Ok(EncodedRecord {
        bytes,
        compressed,
        raw_payload_len: payload.len(),
        stored_payload_len: stored_len,
    })
}

#[cfg(test)]
mod tests {
    use super::{HEADER_SIZE, MAX_RECORD_SIZE, RecordHeader, WalRecord};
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
    fn record_header_exposes_the_on_disk_fields() {
        let record = sample();
        let encoded = record.encode().unwrap();
        let header = RecordHeader::parse(&encoded).unwrap();
        assert_eq!(header.total_len, encoded.len());
        assert!(!header.compressed);
        assert_eq!(header.prev, record.prev);
        assert_eq!(header.xid, record.xid);
        assert_eq!(header.rmid, record.rmid);
        assert_eq!(header.info, record.info);
        header.verify_checksum(&encoded).unwrap();

        let mut corrupt = encoded;
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xFF;
        assert!(header.verify_checksum(&corrupt).unwrap_err().is_corrupt());
        assert!(RecordHeader::parse(&corrupt[..2]).unwrap_err().is_corrupt());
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

    #[test]
    fn rle_compressed_record_roundtrips() {
        use crate::compression::RleCodec;

        let payload = vec![0xABu8; 200];
        let record = WalRecord::new(Lsn::new(3), 9, 4, 1, payload.clone());
        let encoded = record.encode_with(&RleCodec).unwrap();
        assert!(encoded.compressed);
        assert!(encoded.stored_payload_len < encoded.raw_payload_len);
        assert!(encoded.bytes_saved() > 0);
        assert!(WalRecord::is_compressed(&encoded.bytes));
        assert_eq!(
            WalRecord::peek_len(&encoded.bytes).unwrap(),
            encoded.bytes.len()
        );
        let decoded = WalRecord::decode_with(&encoded.bytes, Lsn::new(50), &RleCodec).unwrap();
        assert_eq!(decoded.lsn, Lsn::new(50));
        assert_eq!(decoded.payload, payload);
        assert_eq!(decoded.prev, record.prev);
        assert_eq!(decoded.rmid, record.rmid);
    }

    #[test]
    fn lz4_compressed_record_roundtrips() {
        use crate::compression::Lz4Codec;

        let payload = b"rusty postgresql wal record ".repeat(50);
        let record = WalRecord::new(Lsn::new(1), 5, 9, 2, payload.clone());
        let encoded = record.encode_with(&Lz4Codec).unwrap();
        assert!(encoded.compressed);
        assert!(encoded.stored_payload_len < encoded.raw_payload_len);
        let decoded = WalRecord::decode_with(&encoded.bytes, Lsn::new(77), &Lz4Codec).unwrap();
        assert_eq!(decoded.payload, payload);
        assert_eq!(decoded.lsn, Lsn::new(77));
        assert_eq!(decoded.xid, 5);
        assert_eq!(decoded.rmid, 9);
        assert_eq!(decoded.info, 2);
    }

    #[test]
    fn incompressible_payload_stays_raw() {
        use crate::compression::RleCodec;

        let payload: Vec<u8> = (0u8..=255).cycle().take(1000).collect();
        let record = WalRecord::new(Lsn::ZERO, 1, 1, 0, payload.clone());
        let encoded = record.encode_with(&RleCodec).unwrap();
        assert!(!encoded.compressed);
        assert!(!WalRecord::is_compressed(&encoded.bytes));
        assert_eq!(encoded.stored_payload_len, payload.len());
        let decoded = WalRecord::decode_with(&encoded.bytes, Lsn::ZERO, &RleCodec).unwrap();
        assert_eq!(decoded.payload, payload);
    }

    #[test]
    fn crc_covers_the_stored_compressed_bytes() {
        use crate::compression::RleCodec;

        let record = WalRecord::new(Lsn::ZERO, 1, 1, 0, vec![7u8; 128]);
        let mut encoded = record.encode_with(&RleCodec).unwrap().bytes;
        let last = encoded.len() - 1;
        encoded[last] ^= 0xFF;
        assert!(
            WalRecord::decode_with(&encoded, Lsn::ZERO, &RleCodec)
                .unwrap_err()
                .is_corrupt()
        );
    }

    #[test]
    fn decompression_bomb_is_rejected_before_allocating() {
        use super::{COMPRESSED_FLAG, MAX_UNCOMPRESSED_PAYLOAD, UNCOMPRESSED_LEN_SIZE};
        use crate::compression::RleCodec;

        let total = HEADER_SIZE + UNCOMPRESSED_LEN_SIZE;
        let mut bytes = vec![0u8; total];
        let length = total as u32 | COMPRESSED_FLAG;
        bytes[0..4].copy_from_slice(&length.to_le_bytes());
        bytes[HEADER_SIZE..HEADER_SIZE + UNCOMPRESSED_LEN_SIZE]
            .copy_from_slice(&((MAX_UNCOMPRESSED_PAYLOAD + 1) as u32).to_le_bytes());
        let crc = rusty_storage::crc32c(&bytes);
        bytes[18..22].copy_from_slice(&crc.to_le_bytes());

        let err = WalRecord::decode_with(&bytes, Lsn::ZERO, &RleCodec).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
        assert!(err.to_string().contains("cap"), "{err}");
    }

    #[test]
    fn wrong_codec_fails_closed() {
        use crate::compression::{NoCompression, RleCodec};

        let record = WalRecord::new(Lsn::ZERO, 1, 1, 0, vec![1u8; 128]);
        let encoded = record.encode_with(&RleCodec).unwrap();
        let err = WalRecord::decode_with(&encoded.bytes, Lsn::ZERO, &NoCompression).unwrap_err();
        assert!(err.is_corrupt(), "{err}");
        assert!(err.to_string().contains("NoCompression"), "{err}");
    }

    #[test]
    fn compression_margin_keeps_borderline_payloads_raw() {
        use super::MIN_COMPRESSION_SAVING;
        use crate::compression::WalCodec;

        struct Shrink(usize);
        impl WalCodec for Shrink {
            fn compress(&self, input: &[u8]) -> Option<Vec<u8>> {
                Some(vec![0u8; input.len() - self.0])
            }
            fn decompress(&self, _input: &[u8], _expected_len: usize) -> Result<Vec<u8>, WalError> {
                Err(WalError::corrupt("not decodable"))
            }
        }

        let record = WalRecord::new(Lsn::ZERO, 1, 1, 0, vec![0xAAu8; 100]);
        assert!(!record.encode_with(&Shrink(4)).unwrap().compressed);
        let saving = 100 - (MIN_COMPRESSION_SAVING + 4) + 1;
        assert!(record.encode_with(&Shrink(saving)).unwrap().compressed);
    }
}
