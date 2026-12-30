//! Our own heap tuple encoding.
//!
//! A tuple is a self-describing byte string:
//!
//! | field | size |
//! |-------|------|
//! | magic (`RT`) and version | 3 bytes |
//! | flags | 1 byte |
//! | total length | 4 bytes |
//! | `xmin`, `xmax`, `cid` | 4 bytes each |
//! | info mask | 1 byte |
//! | attribute count | 2 bytes |
//! | null bitmap | `(count + 7) / 8` bytes |
//! | per attribute: type OID and length | 8 bytes each |
//! | values, each padded to 8-byte alignment | variable |
//!
//! The MVCC header is the one from [`rusty_mvcc::HeapTupleHeader`]; the flags
//! byte of the info mask distinguishes a live tuple from one that was updated,
//! deleted or frozen. Attribute type OIDs are PostgreSQL's, so a decoded value
//! maps directly onto a [`Datum`].
//!
//! Values larger than a caller-supplied threshold can be stored out of line by
//! a [`ToastWriter`]. Their descriptor keeps the original type OID but sets
//! [`EXTERNAL_LENGTH_FLAG`] in the length field; the payload is then a 12-byte
//! pointer (toast id and total length) that a [`ToastReader`] resolves during
//! decoding.

use rusty_mvcc::{CommandId, HeapTupleHeader, InfoMask, TransactionId};
use rusty_storage::crc32c;
use rusty_types::Datum;
use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_BYTEA, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_INVALID, OID_JSON, OID_JSONB, OID_NUMERIC, OID_OID, OID_TEXT,
    OID_TEXT_ARRAY, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSVECTOR,
};
use rusty_types::tsvector::TsVector;

use crate::error::HeapError;
use crate::toast::Compression;

/// Magic number at the start of every encoded tuple (`b"RT"`).
pub const TUPLE_MAGIC: u16 = 0x5254;
/// Current tuple encoding version.
pub const TUPLE_VERSION: u8 = 1;
/// Size of the fixed tuple header, before the null bitmap.
pub const TUPLE_HEADER_SIZE: usize = 29;
/// Maximum number of attributes in one tuple.
pub const MAX_ATTRIBUTES: usize = 1600;
/// Maximum encoded tuple size in bytes (1 MiB).
pub const MAX_TUPLE_SIZE: usize = 1024 * 1024;
/// Alignment applied to every encoded value.
pub const VALUE_ALIGN: usize = 8;
/// Bit of the descriptor length field marking an out-of-line value.
pub const EXTERNAL_LENGTH_FLAG: u32 = 1 << 31;
/// Bit of the descriptor length field marking an inline compressed value.
pub const COMPRESSED_LENGTH_FLAG: u32 = 1 << 30;
/// Mask selecting the payload length bits of a descriptor.
pub const LENGTH_MASK: u32 = !(EXTERNAL_LENGTH_FLAG | COMPRESSED_LENGTH_FLAG);
/// Size of the pointer stored for an out-of-line value.
pub const EXTERNAL_POINTER_SIZE: usize = 16;
/// Mask of hint bits stored in the tuple flags byte.
pub const TUPLE_HINT_MASK: u8 = 0x0F;
/// Flag bit marking a tuple whose attributes carry CRC32C checksums.
pub const TUPLE_FLAG_ATTRIBUTE_CHECKSUMS: u8 = 0x10;
/// Hint: `xmin` was known committed when scanned.
pub const HINT_XMIN_COMMITTED: u8 = 0x01;
/// Hint: `xmin` was known aborted when scanned.
pub const HINT_XMIN_ABORTED: u8 = 0x02;
/// Hint: `xmax` was known committed when scanned.
pub const HINT_XMAX_COMMITTED: u8 = 0x04;
/// Hint: `xmax` was known aborted when scanned.
pub const HINT_XMAX_ABORTED: u8 = 0x08;

const MAGIC_OFFSET: usize = 0;
const VERSION_OFFSET: usize = 2;
const FLAGS_OFFSET: usize = 3;
const TOTAL_LEN_OFFSET: usize = 4;
const XMIN_OFFSET: usize = 8;
const XMAX_OFFSET: usize = 12;
const CID_OFFSET: usize = 16;
const INFOMASK_OFFSET: usize = 20;
const ATTR_COUNT_OFFSET: usize = 21;
const CTID_BLOCK_OFFSET: usize = 23;
const CTID_OFFSET_OFFSET: usize = 27;
const DESCRIPTOR_SIZE: usize = 8;
/// Block number marking the end of an update chain.
pub const INVALID_CTID_BLOCK: u32 = u32::MAX;

/// Stores a value out of line.
pub trait ToastWriter {
    /// Stores `bytes` and returns an opaque toast id that a [`ToastReader`] can
    /// resolve. `type_oid` is informational: the tuple descriptor keeps the
    /// original type.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the value cannot be stored.
    fn store(&mut self, type_oid: u32, bytes: &[u8]) -> Result<u64, HeapError>;

    /// Offers a compressed representation of a value for `column`.
    ///
    /// The default keeps values uncompressed. A writer that knows the column's
    /// compression setting returns the compressed bytes and their codec when
    /// compression is worthwhile.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when compression fails.
    fn maybe_compress(
        &mut self,
        column: usize,
        type_oid: u32,
        bytes: &[u8],
    ) -> Result<Option<(Vec<u8>, Compression)>, HeapError> {
        let _ = (column, type_oid, bytes);
        Ok(None)
    }

    /// Stores `bytes` for `column`, recording which codec was applied.
    ///
    /// The default ignores the column and codec and calls [`store`](Self::store).
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the value cannot be stored.
    fn store_column(
        &mut self,
        column: usize,
        type_oid: u32,
        bytes: &[u8],
        compression: Compression,
    ) -> Result<u64, HeapError> {
        let _ = (column, compression);
        self.store(type_oid, bytes)
    }
}

/// Resolves an out-of-line value.
pub trait ToastReader {
    /// Reads the value identified by `toast_id`, which must be exactly
    /// `total_len` bytes long.
    ///
    /// # Errors
    ///
    /// Returns [`HeapError`] when the value is missing, corrupt or longer than
    /// `total_len`.
    fn fetch(&self, toast_id: u64, total_len: u32) -> Result<Vec<u8>, HeapError>;
}

/// A [`ToastWriter`] that rejects every store.
struct NoToastWriter;

impl ToastWriter for NoToastWriter {
    fn store(&mut self, _type_oid: u32, _bytes: &[u8]) -> Result<u64, HeapError> {
        Err(HeapError::Corrupt(
            "tuple needs external storage but no toast relation was given".into(),
        ))
    }
}

/// A [`ToastReader`] that rejects every fetch.
struct NoToastReader;

impl ToastReader for NoToastReader {
    fn fetch(&self, _toast_id: u64, _total_len: u32) -> Result<Vec<u8>, HeapError> {
        Err(HeapError::Corrupt(
            "tuple has an external value but no toast relation was given".into(),
        ))
    }
}

fn corrupt(message: impl Into<String>) -> HeapError {
    HeapError::Corrupt(message.into())
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, HeapError> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| corrupt("tuple is truncated while reading a 16-bit field"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, HeapError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| corrupt("tuple is truncated while reading a 32-bit field"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32(bytes: &[u8], offset: usize) -> Result<i32, HeapError> {
    Ok(read_u32(bytes, offset)? as i32)
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, HeapError> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| corrupt("tuple is truncated while reading a 64-bit field"))?;
    let mut raw = [0u8; 8];
    raw.copy_from_slice(slice);
    Ok(u64::from_le_bytes(raw))
}

fn read_i64(bytes: &[u8], offset: usize) -> Result<i64, HeapError> {
    Ok(read_u64(bytes, offset)? as i64)
}

fn align_up(value: usize) -> Option<usize> {
    value
        .checked_add(VALUE_ALIGN - 1)
        .map(|sum| sum & !(VALUE_ALIGN - 1))
}

/// Encodes one datum as `(type OID, payload)`.
fn encode_datum(datum: &Datum) -> Result<(u32, Vec<u8>), HeapError> {
    match datum {
        Datum::Null => Ok((OID_INVALID, Vec::new())),
        Datum::Bool(value) => Ok((OID_BOOL, vec![u8::from(*value)])),
        Datum::Int2(value) => Ok((OID_INT2, value.to_le_bytes().to_vec())),
        Datum::Int4(value) => Ok((OID_INT4, value.to_le_bytes().to_vec())),
        Datum::Int8(value) => Ok((OID_INT8, value.to_le_bytes().to_vec())),
        Datum::Oid(value) => Ok((OID_OID, value.to_le_bytes().to_vec())),
        Datum::Float4(value) => Ok((OID_FLOAT4, value.to_bits().to_le_bytes().to_vec())),
        Datum::Float8(value) => Ok((OID_FLOAT8, value.to_bits().to_le_bytes().to_vec())),
        Datum::Numeric(value) => {
            let mut payload = Vec::with_capacity(18);
            payload.extend_from_slice(&value.coefficient().to_le_bytes());
            payload.extend_from_slice(&value.scale().to_le_bytes());
            Ok((OID_NUMERIC, payload))
        }
        Datum::Text(value) => Ok((OID_TEXT, value.as_bytes().to_vec())),
        Datum::Bytea(value) => Ok((OID_BYTEA, value.clone())),
        Datum::Date(value) => Ok((OID_DATE, value.days().to_le_bytes().to_vec())),
        Datum::Time(value) => Ok((OID_TIME, value.micros().to_le_bytes().to_vec())),
        Datum::TimeTz(value) => {
            let mut payload = Vec::with_capacity(12);
            payload.extend_from_slice(&value.micros().to_le_bytes());
            payload.extend_from_slice(&value.offset_seconds().to_le_bytes());
            Ok((OID_TIMETZ, payload))
        }
        Datum::Timestamp(value) => Ok((OID_TIMESTAMP, value.micros().to_le_bytes().to_vec())),
        Datum::TimestampTz(value) => Ok((OID_TIMESTAMPTZ, value.micros().to_le_bytes().to_vec())),
        Datum::Interval(value) => {
            let mut payload = Vec::with_capacity(16);
            payload.extend_from_slice(&value.months.to_le_bytes());
            payload.extend_from_slice(&value.days.to_le_bytes());
            payload.extend_from_slice(&value.micros.to_le_bytes());
            Ok((OID_INTERVAL, payload))
        }
        Datum::Json(value) => Ok((OID_JSON, value.as_bytes().to_vec())),
        Datum::Jsonb(value) => Ok((OID_JSONB, value.as_bytes().to_vec())),
        Datum::TsVector(value) => Ok((OID_TSVECTOR, value.to_string().into_bytes())),
        Datum::Array(items) => {
            // Arrays have no element type field of their own when empty or
            // all-NULL; use a representative array OID because every array
            // OID decodes through the same element-tagged payload.
            let type_oid = match datum.type_oid() {
                OID_INVALID => OID_TEXT_ARRAY,
                oid => oid,
            };
            let mut payload = Vec::new();
            let count = u32::try_from(items.len()).map_err(|_| HeapError::TooLarge)?;
            payload.extend_from_slice(&count.to_le_bytes());
            for item in items {
                let (item_oid, item_bytes) = encode_datum(item)?;
                payload.extend_from_slice(&item_oid.to_le_bytes());
                let len = u32::try_from(item_bytes.len()).map_err(|_| HeapError::TooLarge)?;
                payload.extend_from_slice(&len.to_le_bytes());
                payload.extend_from_slice(&item_bytes);
            }
            Ok((type_oid, payload))
        }
        other => Err(HeapError::UnsupportedType(other.type_oid())),
    }
}

/// Decodes one attribute payload given its type OID.
fn decode_datum(type_oid: u32, payload: &[u8]) -> Result<Datum, HeapError> {
    if rusty_types::typeio::array_element_oid(type_oid).is_some() {
        let count = usize::try_from(read_u32(payload, 0)?)
            .map_err(|_| HeapError::Corrupt("array length does not fit".into()))?;
        let mut offset = 4usize;
        let mut items = Vec::with_capacity(count.min(payload.len() / 8));
        for _ in 0..count {
            let item_oid = read_u32(payload, offset)?;
            offset = offset.saturating_add(4);
            let len = usize::try_from(read_u32(payload, offset)?)
                .map_err(|_| HeapError::Corrupt("array element length does not fit".into()))?;
            offset = offset.saturating_add(4);
            let end = offset
                .checked_add(len)
                .ok_or_else(|| corrupt("array element length overflow"))?;
            let bytes = payload
                .get(offset..end)
                .ok_or_else(|| corrupt("array element runs past the end of the payload"))?;
            offset = end;
            if item_oid == OID_INVALID {
                items.push(Datum::Null);
            } else {
                items.push(decode_datum(item_oid, bytes)?);
            }
        }
        if offset != payload.len() {
            return Err(corrupt("trailing bytes after array elements"));
        }
        return Ok(Datum::Array(items));
    }
    let expect = |len: usize| -> Result<(), HeapError> {
        if payload.len() == len {
            Ok(())
        } else {
            Err(corrupt(format!(
                "attribute of type OID {type_oid} has {} bytes, expected {len}",
                payload.len()
            )))
        }
    };
    match type_oid {
        OID_BOOL => {
            expect(1)?;
            match payload[0] {
                0 => Ok(Datum::Bool(false)),
                1 => Ok(Datum::Bool(true)),
                other => Err(corrupt(format!("invalid boolean byte {other}"))),
            }
        }
        OID_INT2 => {
            expect(2)?;
            Ok(Datum::Int2(i16::from_le_bytes([payload[0], payload[1]])))
        }
        OID_INT4 => {
            expect(4)?;
            Ok(Datum::Int4(read_i32(payload, 0)?))
        }
        OID_INT8 => {
            expect(8)?;
            Ok(Datum::Int8(read_i64(payload, 0)?))
        }
        OID_OID => {
            expect(4)?;
            Ok(Datum::Oid(read_u32(payload, 0)?))
        }
        OID_FLOAT4 => {
            expect(4)?;
            Ok(Datum::Float4(f32::from_bits(read_u32(payload, 0)?)))
        }
        OID_FLOAT8 => {
            expect(8)?;
            Ok(Datum::Float8(f64::from_bits(read_u64(payload, 0)?)))
        }
        OID_NUMERIC => {
            expect(18)?;
            let coefficient = i128::from_le_bytes(
                payload[..16]
                    .try_into()
                    .map_err(|_| corrupt("numeric coefficient has the wrong size"))?,
            );
            let scale = i16::from_le_bytes([payload[16], payload[17]]);
            Numeric::new(coefficient, scale)
                .map(Datum::Numeric)
                .map_err(|err| corrupt(format!("invalid numeric: {err}")))
        }
        OID_TEXT | OID_JSON | OID_JSONB => {
            let text = std::str::from_utf8(payload)
                .map_err(|err| corrupt(format!("attribute text is not UTF-8: {err}")))?
                .to_owned();
            Ok(match type_oid {
                OID_TEXT => Datum::Text(text),
                OID_JSON => Datum::Json(text),
                _ => Datum::Jsonb(text),
            })
        }
        OID_TSVECTOR => {
            let text = std::str::from_utf8(payload)
                .map_err(|err| corrupt(format!("attribute text is not UTF-8: {err}")))?;
            TsVector::parse(text)
                .map(Datum::TsVector)
                .map_err(|err| corrupt(format!("invalid tsvector: {err}")))
        }
        OID_BYTEA => Ok(Datum::Bytea(payload.to_vec())),
        OID_DATE => {
            expect(4)?;
            Ok(Datum::Date(Date::from_days(read_i32(payload, 0)?)))
        }
        OID_TIME => {
            expect(8)?;
            Time::from_micros(read_i64(payload, 0)?)
                .map(Datum::Time)
                .map_err(|err| corrupt(format!("invalid time: {err}")))
        }
        OID_TIMETZ => {
            expect(12)?;
            TimeTz::from_micros(read_i64(payload, 0)?, read_i32(payload, 8)?)
                .map(Datum::TimeTz)
                .map_err(|err| corrupt(format!("invalid timetz: {err}")))
        }
        OID_TIMESTAMP => {
            expect(8)?;
            Ok(Datum::Timestamp(Timestamp::from_micros(read_i64(
                payload, 0,
            )?)))
        }
        OID_TIMESTAMPTZ => {
            expect(8)?;
            Ok(Datum::TimestampTz(TimestampTz::from_micros(read_i64(
                payload, 0,
            )?)))
        }
        OID_INTERVAL => {
            expect(16)?;
            Ok(Datum::Interval(Interval::new(
                read_i32(payload, 0)?,
                read_i32(payload, 4)?,
                read_i64(payload, 8)?,
            )))
        }
        OID_INVALID => Err(corrupt(
            "attribute is not null but has no type OID".to_owned(),
        )),
        other => Err(HeapError::UnsupportedType(other)),
    }
}

/// Reads the header fields of a tuple without decoding its attributes.
fn decode_header_fields(bytes: &[u8]) -> Result<HeapTupleHeader, HeapError> {
    let xmin = TransactionId::from_u32(read_u32(bytes, XMIN_OFFSET)?);
    let xmax = TransactionId::from_u32(read_u32(bytes, XMAX_OFFSET)?);
    let cid = CommandId::from_u32(read_u32(bytes, CID_OFFSET)?);
    let bits = u16::from(
        *bytes
            .get(INFOMASK_OFFSET)
            .ok_or_else(|| corrupt("tuple is truncated while reading the info mask"))?,
    );
    let known = InfoMask::HAS_XMAX
        .union(InfoMask::UPDATED)
        .union(InfoMask::DELETED)
        .union(InfoMask::FROZEN)
        .bits();
    if bits & !known != 0 {
        return Err(corrupt(format!("unknown info mask bits {bits:#04x}")));
    }

    let mut header = HeapTupleHeader::new(xmin, cid);
    let has_xmax = bits & InfoMask::HAS_XMAX.bits() != 0;
    if has_xmax {
        if !xmax.is_valid() {
            return Err(corrupt("tuple has the HAS_XMAX flag but an invalid xmax"));
        }
        if bits & InfoMask::UPDATED.bits() != 0 {
            header.mark_updated(xmax, cid);
        } else if bits & InfoMask::DELETED.bits() != 0 {
            header.mark_deleted(xmax, cid);
        } else {
            return Err(corrupt("tuple has HAS_XMAX without UPDATED or DELETED"));
        }
    } else if xmax.is_valid() {
        return Err(corrupt("tuple stores an xmax without the HAS_XMAX flag"));
    }
    if bits & InfoMask::FROZEN.bits() != 0 {
        header.mark_frozen();
    }
    if header.infomask().bits() != bits {
        return Err(corrupt("tuple info mask does not round-trip"));
    }
    Ok(header)
}

/// Validates the fixed part of a tuple and returns its attribute count.
fn validate_fixed(bytes: &[u8]) -> Result<u16, HeapError> {
    if bytes.len() < TUPLE_HEADER_SIZE {
        return Err(corrupt("tuple is shorter than its header"));
    }
    if read_u16(bytes, MAGIC_OFFSET)? != TUPLE_MAGIC {
        return Err(corrupt("tuple magic number does not match"));
    }
    if bytes[VERSION_OFFSET] != TUPLE_VERSION {
        return Err(corrupt(format!(
            "unsupported tuple version {}",
            bytes[VERSION_OFFSET]
        )));
    }
    let flags = bytes[FLAGS_OFFSET];
    if flags & !(TUPLE_HINT_MASK | TUPLE_FLAG_ATTRIBUTE_CHECKSUMS) != 0 {
        return Err(corrupt(format!("unknown tuple flags {flags:#04x}")));
    }
    let total = read_u32(bytes, TOTAL_LEN_OFFSET)? as usize;
    if total > MAX_TUPLE_SIZE {
        return Err(HeapError::TooLarge);
    }
    if total != bytes.len() {
        return Err(corrupt(format!(
            "tuple length field says {total} but {} bytes were given",
            bytes.len()
        )));
    }
    let attr_count = read_u16(bytes, ATTR_COUNT_OFFSET)?;
    if usize::from(attr_count) > MAX_ATTRIBUTES {
        return Err(corrupt(format!(
            "tuple has {attr_count} attributes, at most {MAX_ATTRIBUTES} are allowed"
        )));
    }
    Ok(attr_count)
}

/// Encodes a tuple without externalising any value.
///
/// # Errors
///
/// Returns [`HeapError::TooLarge`] when the tuple or an attribute length does
/// not fit the encoding, and [`HeapError::UnsupportedType`] for a datum the
/// codec cannot represent.
pub fn encode_tuple(header: &HeapTupleHeader, values: &[Datum]) -> Result<Vec<u8>, HeapError> {
    encode_tuple_external(header, values, usize::MAX, &mut NoToastWriter)
}

/// Encodes a tuple, storing any value whose payload is longer than `threshold`
/// through `toast`.
///
/// # Errors
///
/// Returns [`HeapError::TooLarge`] when the tuple or an attribute length does
/// not fit the encoding, [`HeapError::UnsupportedType`] for an unrepresentable
/// datum, and whatever `toast` reports when storing a value fails.
pub fn encode_tuple_external(
    header: &HeapTupleHeader,
    values: &[Datum],
    threshold: usize,
    toast: &mut dyn ToastWriter,
) -> Result<Vec<u8>, HeapError> {
    encode_tuple_with_checksums(header, values, threshold, toast, false)
}

/// Encodes a tuple like [`encode_tuple_external`], optionally appending a
/// CRC32C checksum to every non-null attribute.
///
/// A checksummed tuple is marked in its flags byte; decoders verify the
/// checksums automatically, so the format stays transparent.
///
/// # Errors
///
/// Returns the same errors as [`encode_tuple_external`].
pub fn encode_tuple_with_checksums(
    header: &HeapTupleHeader,
    values: &[Datum],
    threshold: usize,
    toast: &mut dyn ToastWriter,
    attribute_checksums: bool,
) -> Result<Vec<u8>, HeapError> {
    if values.len() > MAX_ATTRIBUTES {
        return Err(HeapError::TooLarge);
    }
    let attr_count = u16::try_from(values.len()).map_err(|_| HeapError::TooLarge)?;
    let bitmap_len = values.len().div_ceil(8);
    let descriptors_len = values
        .len()
        .checked_mul(DESCRIPTOR_SIZE)
        .ok_or(HeapError::TooLarge)?;
    let values_start = align_up(
        TUPLE_HEADER_SIZE
            .checked_add(bitmap_len)
            .and_then(|size| size.checked_add(descriptors_len))
            .ok_or(HeapError::TooLarge)?,
    )
    .ok_or(HeapError::TooLarge)?;

    let mut bitmap = vec![0u8; bitmap_len];
    let mut descriptors: Vec<(u32, u32)> = Vec::with_capacity(values.len());
    let mut value_bytes: Vec<u8> = Vec::new();

    for (index, datum) in values.iter().enumerate() {
        if datum.is_null() {
            bitmap[index / 8] |= 1 << (index % 8);
            descriptors.push((OID_INVALID, 0));
            continue;
        }
        let (type_oid, payload) = encode_datum(datum)?;
        if payload.len() > MAX_TUPLE_SIZE {
            return Err(HeapError::TooLarge);
        }
        let attribute_checksum = if attribute_checksums {
            Some(crc32c(&payload))
        } else {
            None
        };
        let compressed = toast.maybe_compress(index, type_oid, &payload)?;
        let (chosen, compression) = match compressed {
            Some((compressed, compression)) if compressed.len() < payload.len() => {
                (compressed, compression)
            }
            _ => (payload, Compression::None),
        };
        if chosen.len() > threshold {
            let toast_id = toast.store_column(index, type_oid, &chosen, compression)?;
            let total_len = u32::try_from(chosen.len()).map_err(|_| HeapError::TooLarge)?;
            let mut pointer = Vec::with_capacity(EXTERNAL_POINTER_SIZE);
            pointer.extend_from_slice(&toast_id.to_le_bytes());
            pointer.extend_from_slice(&total_len.to_le_bytes());
            pointer.push(compression.tag());
            pointer.resize(EXTERNAL_POINTER_SIZE, 0);
            descriptors.push((
                type_oid,
                EXTERNAL_LENGTH_FLAG
                    | u32::try_from(EXTERNAL_POINTER_SIZE).map_err(|_| HeapError::TooLarge)?,
            ));
            value_bytes.extend_from_slice(&pointer);
        } else {
            let len = u32::try_from(chosen.len()).map_err(|_| HeapError::TooLarge)?;
            let flag = if compression == Compression::None {
                0
            } else {
                COMPRESSED_LENGTH_FLAG
            };
            descriptors.push((type_oid, flag | len));
            value_bytes.extend_from_slice(&chosen);
        }
        if let Some(checksum) = attribute_checksum {
            value_bytes.extend_from_slice(&checksum.to_le_bytes());
        }
        let aligned = align_up(value_bytes.len()).ok_or(HeapError::TooLarge)?;
        value_bytes.resize(aligned, 0);
    }

    let total = values_start
        .checked_add(value_bytes.len())
        .ok_or(HeapError::TooLarge)?;
    if total > MAX_TUPLE_SIZE {
        return Err(HeapError::TooLarge);
    }
    let mut bytes = vec![0u8; values_start];
    bytes[MAGIC_OFFSET..MAGIC_OFFSET + 2].copy_from_slice(&TUPLE_MAGIC.to_le_bytes());
    bytes[VERSION_OFFSET] = TUPLE_VERSION;
    bytes[FLAGS_OFFSET] = if attribute_checksums {
        TUPLE_FLAG_ATTRIBUTE_CHECKSUMS
    } else {
        0
    };
    bytes[TOTAL_LEN_OFFSET..TOTAL_LEN_OFFSET + 4].copy_from_slice(
        &u32::try_from(total)
            .map_err(|_| HeapError::TooLarge)?
            .to_le_bytes(),
    );
    overwrite_header(&mut bytes, header)?;
    bytes[CTID_BLOCK_OFFSET..CTID_BLOCK_OFFSET + 4]
        .copy_from_slice(&INVALID_CTID_BLOCK.to_le_bytes());
    bytes[ATTR_COUNT_OFFSET..ATTR_COUNT_OFFSET + 2].copy_from_slice(&attr_count.to_le_bytes());
    bytes[TUPLE_HEADER_SIZE..TUPLE_HEADER_SIZE + bitmap_len].copy_from_slice(&bitmap);
    for (index, (type_oid, length)) in descriptors.iter().enumerate() {
        let offset = TUPLE_HEADER_SIZE + bitmap_len + index * DESCRIPTOR_SIZE;
        bytes[offset..offset + 4].copy_from_slice(&type_oid.to_le_bytes());
        bytes[offset + 4..offset + 8].copy_from_slice(&length.to_le_bytes());
    }
    bytes.extend_from_slice(&value_bytes);
    Ok(bytes)
}

/// Overwrites the MVCC header fields of an encoded tuple in place.
///
/// The magic number, version, total length, attribute count, null bitmap and
/// attribute descriptors are left untouched, so this is the cheap way to mark,
/// freeze or redirect a tuple on a page.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when `bytes` is too short to hold a header.
pub fn overwrite_header(bytes: &mut [u8], header: &HeapTupleHeader) -> Result<(), HeapError> {
    if bytes.len() < TUPLE_HEADER_SIZE {
        return Err(corrupt("cannot overwrite the header of a truncated tuple"));
    }
    bytes[XMIN_OFFSET..XMIN_OFFSET + 4].copy_from_slice(&header.xmin().as_u32().to_le_bytes());
    bytes[XMAX_OFFSET..XMAX_OFFSET + 4].copy_from_slice(&header.xmax().as_u32().to_le_bytes());
    bytes[CID_OFFSET..CID_OFFSET + 4].copy_from_slice(&header.cid().as_u32().to_le_bytes());
    // Hint bits are in-memory only: the on-disk info mask is one byte.
    bytes[INFOMASK_OFFSET] = (header.infomask().bits() & !header.hints().bits()) as u8;
    Ok(())
}

/// Returns the hint bits stored in a tuple's flags byte.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when `bytes` is too short.
pub fn hint_bits(bytes: &[u8]) -> Result<u8, HeapError> {
    let flags = *bytes
        .get(FLAGS_OFFSET)
        .ok_or_else(|| corrupt("cannot read hints from a truncated tuple"))?;
    Ok(flags & TUPLE_HINT_MASK)
}

/// Sets hint bits in a tuple's flags byte, keeping other flags intact.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when `bytes` is too short or `bits` contains
/// a bit outside [`TUPLE_HINT_MASK`].
pub fn set_hint_bits(bytes: &mut [u8], bits: u8) -> Result<(), HeapError> {
    if bits & !TUPLE_HINT_MASK != 0 {
        return Err(corrupt(format!("invalid hint bits {bits:#04x}")));
    }
    let flags = bytes
        .get_mut(FLAGS_OFFSET)
        .ok_or_else(|| corrupt("cannot set hints on a truncated tuple"))?;
    *flags = (*flags & !TUPLE_HINT_MASK) | bits;
    Ok(())
}

/// Returns the raw flags byte of an encoded tuple.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when `bytes` is too short.
pub fn tuple_flags(bytes: &[u8]) -> Result<u8, HeapError> {
    bytes
        .get(FLAGS_OFFSET)
        .copied()
        .ok_or_else(|| corrupt("cannot read flags from a truncated tuple"))
}

/// Returns the forward link of an update chain.
///
/// The link is `None` for the newest version of a chain.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when `bytes` is too short to hold a header.
pub fn tuple_ctid(bytes: &[u8]) -> Result<Option<(u32, u16)>, HeapError> {
    if bytes.len() < TUPLE_HEADER_SIZE {
        return Err(corrupt("cannot read the ctid of a truncated tuple"));
    }
    let block = read_u32(bytes, CTID_BLOCK_OFFSET)?;
    let offset = read_u16(bytes, CTID_OFFSET_OFFSET)?;
    if block == INVALID_CTID_BLOCK {
        Ok(None)
    } else {
        Ok(Some((block, offset)))
    }
}

/// Overwrites the forward link of an update chain.
///
/// A block of [`INVALID_CTID_BLOCK`] marks the newest version.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when `bytes` is too short to hold a header.
pub fn overwrite_ctid(bytes: &mut [u8], block: u32, offset: u16) -> Result<(), HeapError> {
    if bytes.len() < TUPLE_HEADER_SIZE {
        return Err(corrupt("cannot overwrite the ctid of a truncated tuple"));
    }
    bytes[CTID_BLOCK_OFFSET..CTID_BLOCK_OFFSET + 4].copy_from_slice(&block.to_le_bytes());
    bytes[CTID_OFFSET_OFFSET..CTID_OFFSET_OFFSET + 2].copy_from_slice(&offset.to_le_bytes());
    Ok(())
}

/// Decodes only the MVCC header of an encoded tuple.
///
/// This validates the fixed header, the magic number, the version and the total
/// length, but does not touch the attributes, so it never needs a toast
/// relation.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed headers and
/// [`HeapError::TooLarge`] when the stored length exceeds [`MAX_TUPLE_SIZE`].
pub fn decode_header(bytes: &[u8]) -> Result<HeapTupleHeader, HeapError> {
    validate_fixed(bytes)?;
    decode_header_fields(bytes)
}

/// Decodes the MVCC header and validated attribute count of an encoded tuple.
///
/// This validates the fixed header once and is useful when the caller will
/// also decode values, avoiding a second validation pass.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed headers and
/// [`HeapError::TooLarge`] when the stored length exceeds [`MAX_TUPLE_SIZE`].
pub fn decode_header_and_count(bytes: &[u8]) -> Result<(HeapTupleHeader, u16), HeapError> {
    let attr_count = validate_fixed(bytes)?;
    let header = decode_header_fields(bytes)?;
    Ok((header, attr_count))
}

/// Decodes attribute values from a tuple whose fixed header has already been
/// validated, resolving out-of-line values through `toast`.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed data, [`HeapError::TooLarge`]
/// for an oversized tuple or value, [`HeapError::UnsupportedType`] for an
/// unknown type OID, and whatever `toast` reports when fetching a value fails.
pub fn decode_values_with_count(
    bytes: &[u8],
    attr_count: u16,
    toast: &dyn ToastReader,
) -> Result<Vec<Datum>, HeapError> {
    decode_values_body(bytes, usize::from(attr_count), toast)
}

/// Returns `true` when any non-null attribute is stored out of line.
///
/// This only validates the tuple header and descriptors, not the attribute
/// payloads. It is a cheap check for the common case where a tuple has no
/// external values and decoding does not need a toast relation.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed headers or descriptors.
pub fn has_external_values(bytes: &[u8]) -> Result<bool, HeapError> {
    let attr_count = usize::from(validate_fixed(bytes)?);
    let bitmap_len = attr_count.div_ceil(8);
    let descriptors_start = TUPLE_HEADER_SIZE
        .checked_add(bitmap_len)
        .ok_or(HeapError::TooLarge)?;
    let mut position = align_up(
        descriptors_start
            .checked_add(
                attr_count
                    .checked_mul(DESCRIPTOR_SIZE)
                    .ok_or(HeapError::TooLarge)?,
            )
            .ok_or(HeapError::TooLarge)?,
    )
    .ok_or(HeapError::TooLarge)?;
    if position > bytes.len() {
        return Err(corrupt(
            "tuple attribute area starts past the end of the tuple",
        ));
    }
    let has_checksums = bytes[FLAGS_OFFSET] & TUPLE_FLAG_ATTRIBUTE_CHECKSUMS != 0;
    for index in 0..attr_count {
        let descriptor = descriptors_start + index * DESCRIPTOR_SIZE;
        let type_oid = read_u32(bytes, descriptor)?;
        let length_field = read_u32(bytes, descriptor + 4)?;
        let is_null = bytes[TUPLE_HEADER_SIZE + index / 8] & (1 << (index % 8)) != 0;
        if is_null {
            if length_field != 0 || type_oid != OID_INVALID {
                return Err(corrupt("null attribute carries a type OID or length"));
            }
            continue;
        }
        let external = length_field & EXTERNAL_LENGTH_FLAG != 0;
        let compressed = length_field & COMPRESSED_LENGTH_FLAG != 0;
        if external && compressed {
            return Err(corrupt(
                "external attribute also carries the inline compression flag",
            ));
        }
        let length =
            usize::try_from(length_field & LENGTH_MASK).map_err(|_| HeapError::TooLarge)?;
        position = align_up(position).ok_or(HeapError::TooLarge)?;
        let end = position.checked_add(length).ok_or(HeapError::TooLarge)?;
        if end > bytes.len() {
            return Err(corrupt("attribute payload runs past the end of the tuple"));
        }
        position = end;
        if has_checksums {
            position = position.checked_add(4).ok_or(HeapError::TooLarge)?;
            if position > bytes.len() {
                return Err(corrupt("attribute checksum runs past the end of the tuple"));
            }
        }
        if external {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Decodes a tuple that contains no out-of-line values.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed data (including an out-of-line
/// value, which needs [`decode_tuple_with`]), [`HeapError::TooLarge`] for an
/// oversized tuple and [`HeapError::UnsupportedType`] for an unknown type OID.
pub fn decode_tuple(bytes: &[u8]) -> Result<(HeapTupleHeader, Vec<Datum>), HeapError> {
    decode_tuple_with(bytes, &NoToastReader)
}

/// Decodes only the attribute values of a tuple that contains no out-of-line
/// values.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed data (including an out-of-line
/// value, which needs [`decode_values_with`]), [`HeapError::TooLarge`] for an
/// oversized tuple and [`HeapError::UnsupportedType`] for an unknown type OID.
pub fn decode_values(bytes: &[u8]) -> Result<Vec<Datum>, HeapError> {
    decode_values_with(bytes, &NoToastReader)
}

/// Decodes a tuple, resolving out-of-line values through `toast`.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed data, [`HeapError::TooLarge`]
/// for an oversized tuple or value, [`HeapError::UnsupportedType`] for an
/// unknown type OID, and whatever `toast` reports when fetching a value fails.
pub fn decode_tuple_with(
    bytes: &[u8],
    toast: &dyn ToastReader,
) -> Result<(HeapTupleHeader, Vec<Datum>), HeapError> {
    let attr_count = usize::from(validate_fixed(bytes)?);
    let header = decode_header_fields(bytes)?;
    let values = decode_values_body(bytes, attr_count, toast)?;
    Ok((header, values))
}

/// Decodes only the attribute values of a tuple, resolving out-of-line values
/// through `toast`.
///
/// The fixed header is validated to locate the attribute area, but the MVCC
/// header fields are not re-parsed. Use this when the header was already
/// decoded separately and the caller only needs the values.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed data, [`HeapError::TooLarge`]
/// for an oversized tuple or value, [`HeapError::UnsupportedType`] for an
/// unknown type OID, and whatever `toast` reports when fetching a value fails.
pub fn decode_values_with(
    bytes: &[u8],
    toast: &dyn ToastReader,
) -> Result<Vec<Datum>, HeapError> {
    let attr_count = usize::from(validate_fixed(bytes)?);
    decode_values_body(bytes, attr_count, toast)
}

/// Decodes only the attribute values of a tuple whose fixed header was already
/// validated and that contains no out-of-line values.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed data (including an out-of-line
/// value, which needs [`decode_values_with_count`]), [`HeapError::TooLarge`]
/// for an oversized tuple and [`HeapError::UnsupportedType`] for an unknown
/// type OID.
pub fn decode_values_count(bytes: &[u8], attr_count: u16) -> Result<Vec<Datum>, HeapError> {
    decode_values_with_count(bytes, attr_count, &NoToastReader)
}

/// Decodes selected attribute values of a tuple whose fixed header was already
/// validated and that contains no out-of-line values.
///
/// `projection` lists attribute indexes to return, in output order. The tuple
/// is still walked in physical order so offsets remain correct, but only the
/// projected attributes are decoded.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed data (including an out-of-line
/// value, which needs [`decode_values_projected_with_count`]), for an
/// out-of-range projection index, or for bad payloads, and
/// [`HeapError::UnsupportedType`] for an unknown type OID.
pub fn decode_values_projected_count(
    bytes: &[u8],
    attr_count: u16,
    projection: &[usize],
) -> Result<Vec<Datum>, HeapError> {
    decode_values_projected_with_count(bytes, attr_count, projection, &NoToastReader)
}

/// Decodes selected attribute values of a tuple whose fixed header was already
/// validated, resolving out-of-line values through `toast`.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed data or an out-of-range
/// projection index, [`HeapError::TooLarge`] for an oversized value,
/// [`HeapError::UnsupportedType`] for an unknown type OID, and whatever `toast`
/// reports when fetching a value fails.
pub fn decode_values_projected_with_count(
    bytes: &[u8],
    attr_count: u16,
    projection: &[usize],
    toast: &dyn ToastReader,
) -> Result<Vec<Datum>, HeapError> {
    let mut out = vec![None; projection.len()];
    decode_values_body_into(bytes, usize::from(attr_count), projection, toast, &mut out)?;
    projected_slots_to_values(projection, out)
}

/// Decodes selected attributes into a caller-provided slot buffer.
///
/// `out` must have exactly `projection.len()` slots. On success every slot is
/// filled, with `None` representing a SQL `NULL`. Reusing one buffer across
/// rows lets scan loops avoid allocating a result vector per tuple.
///
/// # Errors
///
/// Returns the same errors as [`decode_values_projected_with_count`].
pub fn decode_values_into_with_count(
    bytes: &[u8],
    attr_count: u16,
    projection: &[usize],
    toast: &dyn ToastReader,
    out: &mut [Option<Datum>],
) -> Result<(), HeapError> {
    decode_values_body_into(bytes, usize::from(attr_count), projection, toast, out)
}

/// Decodes selected attributes without a toast reader into reusable slots.
///
/// This is the no-toast counterpart of [`decode_values_into_with_count`].
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] when a selected value is stored out of line
/// (callers should retry with a toast reader) or the tuple is malformed.
pub fn decode_values_into_count(
    bytes: &[u8],
    attr_count: u16,
    projection: &[usize],
    out: &mut [Option<Datum>],
) -> Result<(), HeapError> {
    decode_values_body_into(
        bytes,
        usize::from(attr_count),
        projection,
        &NoToastReader,
        out,
    )
}

/// Converts filled projection slots into the public value vector.
fn projected_slots_to_values(
    projection: &[usize],
    out: Vec<Option<Datum>>,
) -> Result<Vec<Datum>, HeapError> {
    let mut result = Vec::with_capacity(projection.len());
    for (slot, &p) in out.into_iter().zip(projection.iter()) {
        match slot {
            Some(value) => result.push(value),
            None => {
                // This can happen only if the tuple has fewer attrs than
                // attr_count claimed? Should not happen due to validation.
                return Err(corrupt(format!("projection index {p} was not decoded")));
            }
        }
    }
    Ok(result)
}

fn decode_values_body_into(
    bytes: &[u8],
    attr_count: usize,
    projection: &[usize],
    toast: &dyn ToastReader,
    out: &mut [Option<Datum>],
) -> Result<(), HeapError> {
    if out.len() != projection.len() {
        return Err(corrupt(format!(
            "projection output buffer has {} slots for {} attributes",
            out.len(),
            projection.len()
        )));
    }
    for &index in projection {
        if index >= attr_count {
            return Err(corrupt(format!(
                "projection index {index} is out of range ({attr_count} attributes)"
            )));
        }
    }
    // Fast path: nothing requested.
    if projection.is_empty() {
        // Still validate the tuple structure by walking it.
        // Fall through with no outputs needed.
    }

    let bitmap_len = attr_count.div_ceil(8);
    let descriptors_start = TUPLE_HEADER_SIZE
        .checked_add(bitmap_len)
        .ok_or(HeapError::TooLarge)?;
    let values_start = align_up(
        descriptors_start
            .checked_add(
                attr_count
                    .checked_mul(DESCRIPTOR_SIZE)
                    .ok_or(HeapError::TooLarge)?,
            )
            .ok_or(HeapError::TooLarge)?,
    )
    .ok_or(HeapError::TooLarge)?;
    if values_start > bytes.len() {
        return Err(corrupt(
            "tuple attribute area starts past the end of the tuple",
        ));
    }

    let has_checksums = bytes[FLAGS_OFFSET] & TUPLE_FLAG_ATTRIBUTE_CHECKSUMS != 0;
    out.fill(None);
    let mut remaining = projection.len();
    let mut position = values_start;
    for index in 0..attr_count {
        let needed = remaining != 0 && projection.contains(&index);
        let descriptor = descriptors_start + index * DESCRIPTOR_SIZE;
        let type_oid = read_u32(bytes, descriptor)?;
        let length_field = read_u32(bytes, descriptor + 4)?;
        let is_null = bytes[TUPLE_HEADER_SIZE + index / 8] & (1 << (index % 8)) != 0;
        if is_null {
            if length_field != 0 || type_oid != OID_INVALID {
                return Err(corrupt("null attribute carries a type OID or length"));
            }
            if needed {
                for (slot, &p) in out.iter_mut().zip(projection.iter()) {
                    if p == index {
                        *slot = Some(Datum::Null);
                        remaining -= 1;
                    }
                }
            }
            continue;
        }
        let external = length_field & EXTERNAL_LENGTH_FLAG != 0;
        let compressed = length_field & COMPRESSED_LENGTH_FLAG != 0;
        if external && compressed {
            return Err(corrupt(
                "external attribute also carries the inline compression flag",
            ));
        }
        let length =
            usize::try_from(length_field & LENGTH_MASK).map_err(|_| HeapError::TooLarge)?;
        position = align_up(position).ok_or(HeapError::TooLarge)?;
        let end = position.checked_add(length).ok_or(HeapError::TooLarge)?;
        let payload = bytes
            .get(position..end)
            .ok_or_else(|| corrupt("attribute payload runs past the end of the tuple"))?;
        position = end;
        let stored_checksum = if has_checksums {
            let checksum = read_u32(bytes, position)?;
            position = position.checked_add(4).ok_or(HeapError::TooLarge)?;
            Some(checksum)
        } else {
            None
        };

        // For unneeded columns, keep structural validation cheap.
        if !needed {
            if let Some(expected) = stored_checksum {
                // Inline uncompressed: verify directly over payload.
                // Compressed/external: must materialize to verify checksum.
                if external {
                    if length != EXTERNAL_POINTER_SIZE {
                        return Err(corrupt(format!(
                            "external attribute pointer has {length} bytes, expected {EXTERNAL_POINTER_SIZE}"
                        )));
                    }
                    let toast_id = read_u64(payload, 0)?;
                    let total_len = read_u32(payload, 8)?;
                    let compression = Compression::from_tag(payload[12])?;
                    if total_len as usize > MAX_TUPLE_SIZE {
                        return Err(HeapError::TooLarge);
                    }
                    let fetched = toast.fetch(toast_id, total_len)?;
                    if fetched.len() != total_len as usize {
                        return Err(corrupt("toast reader returned the wrong number of bytes"));
                    }
                    let value = compression.decompress(&fetched)?;
                    if crc32c(&value) != expected {
                        return Err(corrupt(format!(
                            "attribute {index} checksum mismatch: stored {expected:#010X}"
                        )));
                    }
                } else if compressed {
                    let value = Compression::Lz4.decompress(payload)?;
                    if crc32c(&value) != expected {
                        return Err(corrupt(format!(
                            "attribute {index} checksum mismatch: stored {expected:#010X}"
                        )));
                    }
                } else if crc32c(payload) != expected {
                    return Err(corrupt(format!(
                        "attribute {index} checksum mismatch: stored {expected:#010X}"
                    )));
                }
            } else if external {
                // Validate pointer shape even if not projected.
                if length != EXTERNAL_POINTER_SIZE {
                    return Err(corrupt(format!(
                        "external attribute pointer has {length} bytes, expected {EXTERNAL_POINTER_SIZE}"
                    )));
                }
                let _toast_id = read_u64(payload, 0)?;
                let total_len = read_u32(payload, 8)?;
                let _compression = Compression::from_tag(payload[12])?;
                if total_len as usize > MAX_TUPLE_SIZE {
                    return Err(HeapError::TooLarge);
                }
            } else if compressed {
                // Structural validation only; don't decompress.
            }
            continue;
        }

        let owned: Option<Vec<u8>>;
        let value: &[u8] = if external {
            if length != EXTERNAL_POINTER_SIZE {
                return Err(corrupt(format!(
                    "external attribute pointer has {length} bytes, expected {EXTERNAL_POINTER_SIZE}"
                )));
            }
            let toast_id = read_u64(payload, 0)?;
            let total_len = read_u32(payload, 8)?;
            let compression = Compression::from_tag(payload[12])?;
            if total_len as usize > MAX_TUPLE_SIZE {
                return Err(HeapError::TooLarge);
            }
            let fetched = toast.fetch(toast_id, total_len)?;
            if fetched.len() != total_len as usize {
                return Err(corrupt("toast reader returned the wrong number of bytes"));
            }
            owned = Some(compression.decompress(&fetched)?);
            owned.as_deref().unwrap_or(&[])
        } else if compressed {
            owned = Some(Compression::Lz4.decompress(payload)?);
            owned.as_deref().unwrap_or(&[])
        } else {
            payload
        };
        if let Some(expected) = stored_checksum
            && crc32c(value) != expected
        {
            return Err(corrupt(format!(
                "attribute {index} checksum mismatch: stored {expected:#010X}"
            )));
        }
        let decoded = decode_datum(type_oid, value)?;
        for (slot, &p) in out.iter_mut().zip(projection.iter()) {
            if p == index {
                *slot = Some(decoded.clone());
                remaining -= 1;
            }
        }
    }

    // Every requested slot was filled (a SQL NULL is `Some(Datum::Null)`); an
    // out-of-range projection index was rejected up front.
    Ok(())
}

fn decode_values_body(
    bytes: &[u8],
    attr_count: usize,
    toast: &dyn ToastReader,
) -> Result<Vec<Datum>, HeapError> {
    let bitmap_len = attr_count.div_ceil(8);
    let descriptors_start = TUPLE_HEADER_SIZE
        .checked_add(bitmap_len)
        .ok_or(HeapError::TooLarge)?;
    let values_start = align_up(
        descriptors_start
            .checked_add(
                attr_count
                    .checked_mul(DESCRIPTOR_SIZE)
                    .ok_or(HeapError::TooLarge)?,
            )
            .ok_or(HeapError::TooLarge)?,
    )
    .ok_or(HeapError::TooLarge)?;
    if values_start > bytes.len() {
        return Err(corrupt(
            "tuple attribute area starts past the end of the tuple",
        ));
    }

    let has_checksums = bytes[FLAGS_OFFSET] & TUPLE_FLAG_ATTRIBUTE_CHECKSUMS != 0;
    let mut values = Vec::with_capacity(attr_count);
    let mut position = values_start;
    for index in 0..attr_count {
        let descriptor = descriptors_start + index * DESCRIPTOR_SIZE;
        let type_oid = read_u32(bytes, descriptor)?;
        let length_field = read_u32(bytes, descriptor + 4)?;
        let is_null = bytes[TUPLE_HEADER_SIZE + index / 8] & (1 << (index % 8)) != 0;
        if is_null {
            if length_field != 0 || type_oid != OID_INVALID {
                return Err(corrupt("null attribute carries a type OID or length"));
            }
            values.push(Datum::Null);
            continue;
        }
        let external = length_field & EXTERNAL_LENGTH_FLAG != 0;
        let compressed = length_field & COMPRESSED_LENGTH_FLAG != 0;
        if external && compressed {
            return Err(corrupt(
                "external attribute also carries the inline compression flag",
            ));
        }
        let length =
            usize::try_from(length_field & LENGTH_MASK).map_err(|_| HeapError::TooLarge)?;
        position = align_up(position).ok_or(HeapError::TooLarge)?;
        let end = position.checked_add(length).ok_or(HeapError::TooLarge)?;
        let payload = bytes
            .get(position..end)
            .ok_or_else(|| corrupt("attribute payload runs past the end of the tuple"))?;
        position = end;
        let stored_checksum = if has_checksums {
            let checksum = read_u32(bytes, position)?;
            position = position.checked_add(4).ok_or(HeapError::TooLarge)?;
            Some(checksum)
        } else {
            None
        };

        let owned: Option<Vec<u8>>;
        let value: &[u8] = if external {
            if length != EXTERNAL_POINTER_SIZE {
                return Err(corrupt(format!(
                    "external attribute pointer has {length} bytes, expected {EXTERNAL_POINTER_SIZE}"
                )));
            }
            let toast_id = read_u64(payload, 0)?;
            let total_len = read_u32(payload, 8)?;
            let compression = Compression::from_tag(payload[12])?;
            if total_len as usize > MAX_TUPLE_SIZE {
                return Err(HeapError::TooLarge);
            }
            let fetched = toast.fetch(toast_id, total_len)?;
            if fetched.len() != total_len as usize {
                return Err(corrupt("toast reader returned the wrong number of bytes"));
            }
            owned = Some(compression.decompress(&fetched)?);
            owned.as_deref().unwrap_or(&[])
        } else if compressed {
            owned = Some(Compression::Lz4.decompress(payload)?);
            owned.as_deref().unwrap_or(&[])
        } else {
            payload
        };
        if let Some(expected) = stored_checksum
            && crc32c(value) != expected
        {
            return Err(corrupt(format!(
                "attribute {index} checksum mismatch: stored {expected:#010X}"
            )));
        }
        values.push(decode_datum(type_oid, value)?);
    }
    Ok(values)
}

/// Byte sizes of one encoded tuple.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TupleSizes {
    /// Bytes stored inline in the heap tuple (including the header, null
    /// bitmap, descriptors, inline values and external pointers).
    pub inline: usize,
    /// Total bytes stored out of line, summed over external attributes.
    pub external: usize,
    /// Inline plus external bytes.
    pub total: usize,
}

/// Returns the inline, external and total sizes of an encoded tuple.
///
/// External attributes are not fetched: their recorded stored length is used.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed descriptors and
/// [`HeapError::TooLarge`] for an overflowing size.
pub fn tuple_sizes(bytes: &[u8]) -> Result<TupleSizes, HeapError> {
    let attr_count = usize::from(validate_fixed(bytes)?);
    let bitmap_len = attr_count.div_ceil(8);
    let descriptors_start = TUPLE_HEADER_SIZE
        .checked_add(bitmap_len)
        .ok_or(HeapError::TooLarge)?;
    let values_start = align_up(
        descriptors_start
            .checked_add(
                attr_count
                    .checked_mul(DESCRIPTOR_SIZE)
                    .ok_or(HeapError::TooLarge)?,
            )
            .ok_or(HeapError::TooLarge)?,
    )
    .ok_or(HeapError::TooLarge)?;
    if values_start > bytes.len() {
        return Err(corrupt(
            "tuple attribute area starts past the end of the tuple",
        ));
    }
    let mut external = 0usize;
    let mut position = values_start;
    for index in 0..attr_count {
        let descriptor = descriptors_start + index * DESCRIPTOR_SIZE;
        let type_oid = read_u32(bytes, descriptor)?;
        let length_field = read_u32(bytes, descriptor + 4)?;
        let is_null = bytes[TUPLE_HEADER_SIZE + index / 8] & (1 << (index % 8)) != 0;
        if is_null {
            if length_field != 0 || type_oid != OID_INVALID {
                return Err(corrupt("null attribute carries a type OID or length"));
            }
            continue;
        }
        let is_external = length_field & EXTERNAL_LENGTH_FLAG != 0;
        let length =
            usize::try_from(length_field & LENGTH_MASK).map_err(|_| HeapError::TooLarge)?;
        position = align_up(position).ok_or(HeapError::TooLarge)?;
        let end = position.checked_add(length).ok_or(HeapError::TooLarge)?;
        if bytes.get(position..end).is_none() {
            return Err(corrupt("attribute payload runs past the end of the tuple"));
        }
        position = end;
        if bytes[FLAGS_OFFSET] & TUPLE_FLAG_ATTRIBUTE_CHECKSUMS != 0 {
            position = position.checked_add(4).ok_or(HeapError::TooLarge)?;
        }
        if is_external {
            if length != EXTERNAL_POINTER_SIZE {
                return Err(corrupt("external attribute pointer has the wrong size"));
            }
            let total_len = read_u32(bytes, end - EXTERNAL_POINTER_SIZE + 8)?;
            external = external
                .checked_add(total_len as usize)
                .ok_or(HeapError::TooLarge)?;
        }
    }
    let total = bytes
        .len()
        .checked_add(external)
        .ok_or(HeapError::TooLarge)?;
    Ok(TupleSizes {
        inline: bytes.len(),
        external,
        total,
    })
}

/// Returns the toast ids referenced by a tuple's external attributes.
///
/// # Errors
///
/// Returns [`HeapError::Corrupt`] for malformed descriptors.
pub fn external_ids(bytes: &[u8]) -> Result<Vec<u64>, HeapError> {
    let attr_count = usize::from(validate_fixed(bytes)?);
    let bitmap_len = attr_count.div_ceil(8);
    let descriptors_start = TUPLE_HEADER_SIZE
        .checked_add(bitmap_len)
        .ok_or(HeapError::TooLarge)?;
    let values_start = align_up(
        descriptors_start
            .checked_add(
                attr_count
                    .checked_mul(DESCRIPTOR_SIZE)
                    .ok_or(HeapError::TooLarge)?,
            )
            .ok_or(HeapError::TooLarge)?,
    )
    .ok_or(HeapError::TooLarge)?;
    if values_start > bytes.len() {
        return Err(corrupt(
            "tuple attribute area starts past the end of the tuple",
        ));
    }
    let mut ids = Vec::new();
    let mut position = values_start;
    for index in 0..attr_count {
        let descriptor = descriptors_start + index * DESCRIPTOR_SIZE;
        let type_oid = read_u32(bytes, descriptor)?;
        let length_field = read_u32(bytes, descriptor + 4)?;
        let is_null = bytes[TUPLE_HEADER_SIZE + index / 8] & (1 << (index % 8)) != 0;
        if is_null {
            if length_field != 0 || type_oid != OID_INVALID {
                return Err(corrupt("null attribute carries a type OID or length"));
            }
            continue;
        }
        let is_external = length_field & EXTERNAL_LENGTH_FLAG != 0;
        let length =
            usize::try_from(length_field & LENGTH_MASK).map_err(|_| HeapError::TooLarge)?;
        position = align_up(position).ok_or(HeapError::TooLarge)?;
        let end = position.checked_add(length).ok_or(HeapError::TooLarge)?;
        if bytes.get(position..end).is_none() {
            return Err(corrupt("attribute payload runs past the end of the tuple"));
        }
        position = end;
        if bytes[FLAGS_OFFSET] & TUPLE_FLAG_ATTRIBUTE_CHECKSUMS != 0 {
            position = position.checked_add(4).ok_or(HeapError::TooLarge)?;
        }
        if is_external {
            if length != EXTERNAL_POINTER_SIZE {
                return Err(corrupt("external attribute pointer has the wrong size"));
            }
            ids.push(read_u64(bytes, end - EXTERNAL_POINTER_SIZE)?);
        }
    }
    Ok(ids)
}

/// Returns the encoded payload size of a datum, or zero for null.
///
/// # Errors
///
/// Returns [`HeapError::UnsupportedType`] for an unrepresentable datum.
pub fn attribute_size(datum: &Datum) -> Result<usize, HeapError> {
    if datum.is_null() {
        return Ok(0);
    }
    Ok(encode_datum(datum)?.1.len())
}

#[cfg(test)]
mod tests {
    use super::{
        COMPRESSED_LENGTH_FLAG, EXTERNAL_LENGTH_FLAG, EXTERNAL_POINTER_SIZE, MAX_ATTRIBUTES,
        MAX_TUPLE_SIZE, TUPLE_HEADER_SIZE, TUPLE_MAGIC, ToastReader, ToastWriter, attribute_size,
        decode_header, decode_tuple, decode_tuple_with, encode_tuple, encode_tuple_external,
        external_ids, overwrite_ctid, overwrite_header, tuple_ctid, tuple_sizes,
    };
    use crate::error::HeapError;
    use crate::toast::Compression;
    use rusty_mvcc::{CommandId, HeapTupleHeader, TransactionId};
    use rusty_types::Datum;
    use rusty_types::datetime::{Date, Interval, Time, Timestamp};
    use rusty_types::numeric::Numeric;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    fn header() -> HeapTupleHeader {
        HeapTupleHeader::new(TransactionId::from_u32(10), CommandId::from_u32(1))
    }

    fn sample_values() -> Vec<Datum> {
        vec![
            Datum::Null,
            Datum::Bool(true),
            Datum::Int2(-7),
            Datum::Int4(123_456),
            Datum::Int8(-9_000_000_000),
            Datum::Float4(1.5),
            Datum::Float8(-2.25),
            Datum::Text("héllo, wörld".into()),
            Datum::Bytea(vec![0, 1, 2, 255]),
            Datum::Numeric(Numeric::new(12345, 2).unwrap()),
            Datum::Date(Date::from_days(42)),
            Datum::Time(Time::from_micros(3_600_000_000).unwrap()),
            Datum::Timestamp(Timestamp::from_micros(-1_000)),
            Datum::Interval(Interval::new(1, 2, 3)),
        ]
    }

    #[test]
    fn roundtrip_all_supported_types() {
        let values = sample_values();
        let bytes = encode_tuple(&header(), &values).unwrap();
        let (decoded_header, decoded) = decode_tuple(&bytes).unwrap();
        assert_eq!(decoded_header, header());
        assert_eq!(decoded, values);
    }

    #[test]
    fn roundtrip_empty_attribute_list() {
        let bytes = encode_tuple(&header(), &[]).unwrap();
        let (_, values) = decode_tuple(&bytes).unwrap();
        assert!(values.is_empty());
        assert_eq!(
            bytes.len(),
            super::align_up(TUPLE_HEADER_SIZE).unwrap(),
            "the value area starts on an alignment boundary"
        );
    }

    #[test]
    fn null_bitmap_distinguishes_nulls_from_values() {
        let values = vec![
            Datum::Null,
            Datum::Int4(1),
            Datum::Null,
            Datum::Text("x".into()),
        ];
        let bytes = encode_tuple(&header(), &values).unwrap();
        assert_eq!(bytes[TUPLE_HEADER_SIZE], 0b0101);
        let (_, decoded) = decode_tuple(&bytes).unwrap();
        assert_eq!(decoded, values);
    }

    #[test]
    fn header_roundtrips_updated_deleted_and_frozen_flags() {
        let mut updated = header();
        updated.mark_updated(TransactionId::from_u32(20), CommandId::from_u32(2));
        let mut deleted = header();
        deleted.mark_deleted(TransactionId::from_u32(21), CommandId::from_u32(3));
        let mut frozen = header();
        frozen.mark_frozen();
        for original in [updated, deleted, frozen] {
            let bytes = encode_tuple(&original, &[Datum::Int4(5)]).unwrap();
            assert_eq!(decode_header(&bytes).unwrap(), original);
            let (decoded, _) = decode_tuple(&bytes).unwrap();
            assert_eq!(decoded, original);
        }
    }

    #[test]
    fn overwrite_header_preserves_values() {
        let values = vec![Datum::Text("keep me".into()), Datum::Int8(77)];
        let mut bytes = encode_tuple(&header(), &values).unwrap();
        let mut changed = header();
        changed.mark_deleted(TransactionId::from_u32(99), CommandId::from_u32(4));
        overwrite_header(&mut bytes, &changed).unwrap();
        let (decoded, decoded_values) = decode_tuple(&bytes).unwrap();
        assert_eq!(decoded, changed);
        assert_eq!(decoded_values, values);
    }

    #[test]
    fn unicode_text_roundtrips() {
        let text = "日本語 🦀 \u{0} mixed";
        let bytes = encode_tuple(&header(), &[Datum::Text(text.into())]).unwrap();
        let (_, values) = decode_tuple(&bytes).unwrap();
        assert_eq!(values, vec![Datum::Text(text.into())]);
    }

    #[test]
    fn arrays_roundtrip() {
        let values = vec![
            Datum::Array(vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)]),
            Datum::Array(Vec::new()),
            Datum::Array(vec![Datum::Text("x".into())]),
        ];
        let bytes = encode_tuple(&header(), &values).unwrap();
        let (_, decoded) = decode_tuple(&bytes).unwrap();
        assert_eq!(decoded, values);
    }

    #[test]
    fn unsupported_type_oid_is_reported_on_decode() {
        let mut bytes = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        let descriptor = TUPLE_HEADER_SIZE + 1; // one bitmap byte, first descriptor
        bytes[descriptor..descriptor + 4].copy_from_slice(&9999u32.to_le_bytes());
        let err = decode_tuple(&bytes).unwrap_err();
        assert!(matches!(err, HeapError::UnsupportedType(9999)), "{err}");
    }

    #[test]
    fn wrong_magic_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        bytes[0..2].copy_from_slice(&(TUPLE_MAGIC ^ 0xFFFF).to_le_bytes());
        assert!(matches!(decode_tuple(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn wrong_version_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        bytes[2] = 99;
        assert!(matches!(decode_tuple(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn truncated_tuple_is_rejected() {
        let bytes = encode_tuple(&header(), &[Datum::Text("truncate me".into())]).unwrap();
        for cut in [0, 3, TUPLE_HEADER_SIZE, bytes.len() - 1] {
            assert!(matches!(
                decode_tuple(&bytes[..cut]),
                Err(HeapError::Corrupt(_))
            ));
        }
    }

    #[test]
    fn length_field_mismatch_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        bytes[4..8].copy_from_slice(&7u32.to_le_bytes());
        assert!(matches!(decode_tuple(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn oversized_tuple_length_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        let too_big = u32::try_from(MAX_TUPLE_SIZE + 1).unwrap();
        bytes[4..8].copy_from_slice(&too_big.to_le_bytes());
        assert!(matches!(decode_tuple(&bytes), Err(HeapError::TooLarge)));
    }

    #[test]
    fn attribute_count_over_the_limit_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        let count = u16::try_from(MAX_ATTRIBUTES + 1).unwrap();
        bytes[21..23].copy_from_slice(&count.to_le_bytes());
        assert!(matches!(decode_tuple(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn descriptor_length_past_the_tuple_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        let descriptor = TUPLE_HEADER_SIZE + 1; // one attribute: one bitmap byte
        bytes[descriptor + 4..descriptor + 8].copy_from_slice(&500u32.to_le_bytes());
        assert!(matches!(decode_tuple(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn invalid_utf8_text_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Text("ab".into())]).unwrap();
        let start = super::align_up(TUPLE_HEADER_SIZE + 1 + 8).unwrap();
        bytes[start] = 0xFF;
        assert!(matches!(decode_tuple(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn null_attribute_with_payload_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Null]).unwrap();
        let descriptor = TUPLE_HEADER_SIZE + 1;
        bytes[descriptor + 4..descriptor + 8].copy_from_slice(&4u32.to_le_bytes());
        assert!(matches!(decode_tuple(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn encoding_a_huge_value_is_too_large() {
        let huge = Datum::Text("x".repeat(MAX_TUPLE_SIZE + 1));
        let err = encode_tuple(&header(), &[huge]).unwrap_err();
        assert!(matches!(err, HeapError::TooLarge), "{err}");
    }

    struct FakeToast {
        values: RefCell<BTreeMap<u64, Vec<u8>>>,
        next: RefCell<u64>,
    }

    impl FakeToast {
        fn new() -> Self {
            Self {
                values: RefCell::new(BTreeMap::new()),
                next: RefCell::new(1),
            }
        }
    }

    impl ToastWriter for FakeToast {
        fn store(&mut self, _type_oid: u32, bytes: &[u8]) -> Result<u64, HeapError> {
            let mut next = self.next.borrow_mut();
            let id = *next;
            *next += 1;
            self.values.borrow_mut().insert(id, bytes.to_vec());
            Ok(id)
        }
    }

    impl ToastReader for FakeToast {
        fn fetch(&self, toast_id: u64, total_len: u32) -> Result<Vec<u8>, HeapError> {
            let value = self
                .values
                .borrow()
                .get(&toast_id)
                .cloned()
                .ok_or_else(|| HeapError::Corrupt("missing toast value".into()))?;
            if value.len() != total_len as usize {
                return Err(HeapError::Corrupt("toast length mismatch".into()));
            }
            Ok(value)
        }
    }

    struct CompressingToast {
        values: RefCell<BTreeMap<u64, Vec<u8>>>,
        next: RefCell<u64>,
        inline_columns: Vec<usize>,
    }

    impl CompressingToast {
        fn new(inline_columns: Vec<usize>) -> Self {
            Self {
                values: RefCell::new(BTreeMap::new()),
                next: RefCell::new(1),
                inline_columns,
            }
        }
    }

    impl ToastWriter for CompressingToast {
        fn store(&mut self, _type_oid: u32, bytes: &[u8]) -> Result<u64, HeapError> {
            let mut next = self.next.borrow_mut();
            let id = *next;
            *next += 1;
            self.values.borrow_mut().insert(id, bytes.to_vec());
            Ok(id)
        }

        fn maybe_compress(
            &mut self,
            column: usize,
            _type_oid: u32,
            bytes: &[u8],
        ) -> Result<Option<(Vec<u8>, Compression)>, HeapError> {
            if !self.inline_columns.contains(&column) {
                return Ok(None);
            }
            let compressed = Compression::Lz4.compress(bytes)?;
            if compressed.len() < bytes.len() {
                Ok(Some((compressed, Compression::Lz4)))
            } else {
                Ok(None)
            }
        }
    }

    impl ToastReader for CompressingToast {
        fn fetch(&self, toast_id: u64, total_len: u32) -> Result<Vec<u8>, HeapError> {
            let value = self
                .values
                .borrow()
                .get(&toast_id)
                .cloned()
                .ok_or_else(|| HeapError::Corrupt("missing toast value".into()))?;
            if value.len() != total_len as usize {
                return Err(HeapError::Corrupt("toast length mismatch".into()));
            }
            Ok(value)
        }
    }

    #[test]
    fn external_values_roundtrip_through_toast() {
        let mut toast = FakeToast::new();
        let values = vec![
            Datum::Text("small".into()),
            Datum::Text("a much larger value".into()),
            Datum::Int4(7),
        ];
        let bytes = encode_tuple_external(&header(), &values, 4, &mut toast).unwrap();
        let (_, decoded) = decode_tuple_with(&bytes, &toast).unwrap();
        assert_eq!(decoded, values);
        assert_eq!(
            toast.values.borrow().len(),
            2,
            "two values were externalised"
        );
        // The external descriptor keeps the original type OID and flags its length.
        let first_descriptor = TUPLE_HEADER_SIZE + 1; // one attribute is not null
        let second_descriptor = first_descriptor + 8;
        let length = u32::from_le_bytes(
            bytes[second_descriptor + 4..second_descriptor + 8]
                .try_into()
                .unwrap(),
        );
        assert_ne!(length & EXTERNAL_LENGTH_FLAG, 0);
        assert_eq!(
            length & !EXTERNAL_LENGTH_FLAG,
            u32::try_from(EXTERNAL_POINTER_SIZE).unwrap()
        );
    }

    #[test]
    fn external_value_without_reader_is_an_error() {
        let mut toast = FakeToast::new();
        let bytes = encode_tuple_external(
            &header(),
            &[Datum::Text("long enough".into())],
            1,
            &mut toast,
        )
        .unwrap();
        assert!(matches!(decode_tuple(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn external_value_with_bad_pointer_is_rejected() {
        let mut toast = FakeToast::new();
        let mut bytes = encode_tuple_external(
            &header(),
            &[Datum::Text("long enough".into())],
            1,
            &mut toast,
        )
        .unwrap();
        let pointer = super::align_up(TUPLE_HEADER_SIZE + 1 + super::DESCRIPTOR_SIZE).unwrap();
        bytes[pointer + 8..pointer + 12].copy_from_slice(&999u32.to_le_bytes());
        assert!(matches!(
            decode_tuple_with(&bytes, &toast),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn invalid_info_mask_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        bytes[20] = 0xF0;
        assert!(matches!(decode_header(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn has_xmax_without_kind_is_rejected() {
        let mut bytes = encode_tuple(&header(), &[Datum::Int4(1)]).unwrap();
        bytes[20] = 0b0000_0001;
        bytes[12..16].copy_from_slice(&9u32.to_le_bytes());
        assert!(matches!(decode_header(&bytes), Err(HeapError::Corrupt(_))));
    }

    #[test]
    fn ctid_roundtrips_without_touching_values() {
        let values = vec![Datum::Int4(7), Datum::Text("chain".into())];
        let mut bytes = encode_tuple(&header(), &values).unwrap();
        assert_eq!(tuple_ctid(&bytes).unwrap(), None);
        overwrite_ctid(&mut bytes, 3, 9).unwrap();
        assert_eq!(tuple_ctid(&bytes).unwrap(), Some((3, 9)));
        overwrite_ctid(&mut bytes, super::INVALID_CTID_BLOCK, 0).unwrap();
        assert_eq!(tuple_ctid(&bytes).unwrap(), None);
        let (_, decoded) = decode_tuple(&bytes).unwrap();
        assert_eq!(decoded, values);
        assert!(matches!(
            tuple_ctid(&bytes[..4]),
            Err(HeapError::Corrupt(_))
        ));
    }

    #[test]
    fn inline_compressed_value_roundtrips() {
        let mut toast = CompressingToast::new(vec![0]);
        let text = "compress me ".repeat(200);
        let bytes = encode_tuple_external(
            &header(),
            &[Datum::Text(text.clone())],
            usize::MAX,
            &mut toast,
        )
        .unwrap();
        let descriptor = TUPLE_HEADER_SIZE + 1;
        let length = u32::from_le_bytes(bytes[descriptor + 4..descriptor + 8].try_into().unwrap());
        assert_ne!(length & COMPRESSED_LENGTH_FLAG, 0);
        assert_eq!(length & EXTERNAL_LENGTH_FLAG, 0);
        let (_, values) = decode_tuple_with(&bytes, &toast).unwrap();
        assert_eq!(values, vec![Datum::Text(text)]);
    }

    #[test]
    fn external_compressed_value_roundtrips() {
        let mut toast = CompressingToast::new(vec![0]);
        let text = "external and compressed ".repeat(200);
        let bytes =
            encode_tuple_external(&header(), &[Datum::Text(text.clone())], 1, &mut toast).unwrap();
        let descriptor = TUPLE_HEADER_SIZE + 1;
        let length = u32::from_le_bytes(bytes[descriptor + 4..descriptor + 8].try_into().unwrap());
        assert_ne!(length & EXTERNAL_LENGTH_FLAG, 0);
        let pointer = super::align_up(TUPLE_HEADER_SIZE + 1 + super::DESCRIPTOR_SIZE).unwrap();
        assert_eq!(bytes[pointer + 12], Compression::Lz4.tag());
        let (_, values) = decode_tuple_with(&bytes, &toast).unwrap();
        assert_eq!(values, vec![Datum::Text(text)]);
    }

    #[test]
    fn tuple_sizes_count_inline_and_external_bytes() {
        let mut toast = FakeToast::new();
        let values = vec![Datum::Text("x".repeat(200)), Datum::Int4(5)];
        let bytes = encode_tuple_external(&header(), &values, 10, &mut toast).unwrap();
        let sizes = tuple_sizes(&bytes).unwrap();
        assert_eq!(sizes.inline, bytes.len());
        assert!(sizes.external > 0);
        assert_eq!(sizes.total, sizes.inline + sizes.external);
        let ids = external_ids(&bytes).unwrap();
        assert_eq!(ids.len(), 1);
    }

    #[test]
    fn attribute_size_matches_the_encoding() {
        assert_eq!(attribute_size(&Datum::Null).unwrap(), 0);
        assert_eq!(attribute_size(&Datum::Int4(7)).unwrap(), 4);
        assert_eq!(attribute_size(&Datum::Int8(7)).unwrap(), 8);
        assert_eq!(attribute_size(&Datum::Text("abc".into())).unwrap(), 3);
        assert!(attribute_size(&Datum::Array(vec![Datum::Int4(1)])).unwrap() > 0);
    }

    #[test]
    fn corrupt_inline_compressed_payload_is_rejected() {
        let mut toast = CompressingToast::new(vec![0]);
        let text = "corrupt me ".repeat(100);
        let mut bytes =
            encode_tuple_external(&header(), &[Datum::Text(text)], usize::MAX, &mut toast).unwrap();
        let start = super::align_up(TUPLE_HEADER_SIZE + 1 + super::DESCRIPTOR_SIZE).unwrap();
        bytes[start] ^= 0xFF;
        assert!(matches!(
            decode_tuple_with(&bytes, &toast),
            Err(HeapError::Corrupt(_))
        ));
    }
}
