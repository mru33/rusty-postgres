//! Temporary-file support for external operations.
//!
//! [`SpillDir`] owns a unique temporary directory and removes it (with every
//! run file inside) when dropped, including while unwinding an error.
//! Records are length-prefixed and self-describing: a sequence number, a slice
//! of key datums and a slice of row datums. [`write_record`] and
//! [`read_record`] implement that framing on top of the [`Datum`] codec.

use std::cell::Cell;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::{Money, Xml};

/// A process-unique temporary directory removed on drop.
#[derive(Debug)]
pub(crate) struct SpillDir {
    path: PathBuf,
    next_run: Cell<usize>,
}

impl SpillDir {
    /// Creates a fresh directory under the system temporary directory.
    pub fn create(prefix: &str) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self {
            path,
            next_run: Cell::new(0),
        })
    }

    /// Reserves a unique run-file path inside the directory.
    pub fn next_run_path(&self) -> PathBuf {
        let index = self.next_run.get();
        self.next_run.set(index + 1);
        self.path.join(format!("run-{index}.bin"))
    }
}

impl Drop for SpillDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Writes one framed record: a sequence number, key datums and row datums.
pub(crate) fn write_record(
    writer: &mut impl Write,
    sequence: u64,
    keys: &[Datum],
    row: &[Datum],
) -> io::Result<()> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&sequence.to_le_bytes());
    for value in keys.iter().chain(row) {
        encode_datum(value, &mut payload);
    }
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "spill record too large"))?;
    writer.write_all(&length.to_le_bytes())?;
    writer.write_all(&payload)
}

/// One decoded spill record: sequence number, key datums and row datums.
pub(crate) type SpillRecord = (u64, Vec<Datum>, Vec<Datum>);

/// Reads one framed record, or `None` at end of file.
pub(crate) fn read_record(
    reader: &mut impl Read,
    key_count: usize,
    row_width: usize,
) -> io::Result<Option<SpillRecord>> {
    let mut length = [0u8; 4];
    if !read_exact_or_eof(reader, &mut length)? {
        return Ok(None);
    }
    let length = u32::from_le_bytes(length) as usize;
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload)?;
    let mut cursor = Cursor::new(payload.as_slice());
    let mut sequence = [0u8; 8];
    cursor.read_exact(&mut sequence)?;
    let sequence = u64::from_le_bytes(sequence);
    let mut keys = Vec::with_capacity(key_count);
    for _ in 0..key_count {
        keys.push(decode_datum(&mut cursor)?);
    }
    let mut row = Vec::with_capacity(row_width);
    for _ in 0..row_width {
        row.push(decode_datum(&mut cursor)?);
    }
    Ok(Some((sequence, keys, row)))
}

/// Reads exactly `buffer.len()` bytes, reporting a clean EOF only when nothing
/// was read.
fn read_exact_or_eof(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated spill record",
                ));
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

/// Encodes one datum into `out`.
fn encode_datum(value: &Datum, out: &mut Vec<u8>) {
    match value {
        Datum::Null => out.push(0),
        Datum::Bool(value) => {
            out.push(1);
            out.push(u8::from(*value));
        }
        Datum::Int2(value) => {
            out.push(2);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Datum::Int4(value) => {
            out.push(3);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Datum::Int8(value) => {
            out.push(4);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Datum::Float4(value) => {
            out.push(5);
            out.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        Datum::Float8(value) => {
            out.push(6);
            out.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        Datum::Numeric(value) => {
            out.push(7);
            encode_text(&value.to_string(), out);
        }
        Datum::Text(value) => {
            out.push(8);
            encode_text(value, out);
        }
        Datum::Bytea(value) => {
            out.push(9);
            encode_bytes(value, out);
        }
        Datum::Date(value) => {
            out.push(10);
            encode_text(&value.to_string(), out);
        }
        Datum::Time(value) => {
            out.push(11);
            encode_text(&value.to_string(), out);
        }
        Datum::Timestamp(value) => {
            out.push(12);
            encode_text(&value.to_string(), out);
        }
        Datum::TimestampTz(value) => {
            out.push(13);
            encode_text(&value.to_string(), out);
        }
        Datum::Interval(value) => {
            out.push(14);
            encode_text(&value.to_string(), out);
        }
        Datum::Json(value) => {
            out.push(15);
            encode_text(value, out);
        }
        Datum::Jsonb(value) => {
            out.push(16);
            encode_text(value, out);
        }
        Datum::Array(values) => {
            out.push(17);
            out.extend_from_slice(&(values.len() as u64).to_le_bytes());
            for value in values {
                encode_datum(value, out);
            }
        }
        Datum::Uuid(value) => {
            out.push(18);
            encode_text(&value.to_string(), out);
        }
        Datum::Inet(value) => {
            out.push(19);
            encode_text(&value.to_string(), out);
        }
        Datum::Cidr(value) => {
            out.push(20);
            encode_text(&value.to_string(), out);
        }
        Datum::MacAddr(value) => {
            out.push(21);
            encode_text(&value.to_string(), out);
        }
        Datum::Oid(value) => {
            out.push(23);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Datum::TsVector(value) => {
            out.push(24);
            encode_text(&value.to_string(), out);
        }
        Datum::TsQuery(value) => {
            out.push(25);
            encode_text(&value.to_string(), out);
        }
        Datum::Money(value) => {
            out.push(26);
            out.extend_from_slice(&value.cents().to_le_bytes());
        }
        Datum::Xml(value) => {
            out.push(27);
            encode_text(value.as_str(), out);
        }
        Datum::JsonPath(value) => {
            out.push(28);
            encode_text(&value.to_string(), out);
        }
        Datum::Range(_) | Datum::Multirange(_) => out.push(22),
        other => {
            out.push(255);
            out.extend_from_slice(&other.type_oid().to_le_bytes());
            let bytes = rusty_types::typeio::TypeIo::to_binary(other)
                .unwrap_or_else(|_| other.to_string().into_bytes());
            encode_bytes(&bytes, out);
        }
    }
}

/// Encodes a length-prefixed string.
fn encode_text(text: &str, out: &mut Vec<u8>) {
    encode_bytes(text.as_bytes(), out);
}

/// Encodes length-prefixed bytes.
fn encode_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Decodes one datum.
fn decode_datum(cursor: &mut Cursor<&[u8]>) -> io::Result<Datum> {
    let tag = read_u8(cursor)?;
    Ok(match tag {
        0 => Datum::Null,
        1 => Datum::Bool(read_u8(cursor)? != 0),
        2 => Datum::Int2(i16::from_le_bytes(read_array(cursor)?)),
        3 => Datum::Int4(i32::from_le_bytes(read_array(cursor)?)),
        4 => Datum::Int8(i64::from_le_bytes(read_array(cursor)?)),
        5 => Datum::Float4(f32::from_bits(u32::from_le_bytes(read_array(cursor)?))),
        6 => Datum::Float8(f64::from_bits(u64::from_le_bytes(read_array(cursor)?))),
        7 => Datum::Numeric(read_text(cursor)?.parse::<Numeric>().map_err(invalid)?),
        8 => Datum::Text(read_text(cursor)?),
        9 => Datum::Bytea(read_bytes(cursor)?),
        10 => Datum::Date(read_text(cursor)?.parse().map_err(invalid)?),
        11 => Datum::Time(read_text(cursor)?.parse().map_err(invalid)?),
        12 => Datum::Timestamp(read_text(cursor)?.parse().map_err(invalid)?),
        13 => Datum::TimestampTz(read_text(cursor)?.parse().map_err(invalid)?),
        14 => Datum::Interval(read_text(cursor)?.parse().map_err(invalid)?),
        15 => Datum::Json(read_text(cursor)?),
        16 => Datum::Jsonb(read_text(cursor)?),
        17 => {
            let count = u64::from_le_bytes(read_array(cursor)?);
            let mut values = Vec::new();
            for _ in 0..count {
                values.push(decode_datum(cursor)?);
            }
            Datum::Array(values)
        }
        18 => Datum::Uuid(read_text(cursor)?.parse().map_err(invalid)?),
        19 => Datum::Inet(read_text(cursor)?.parse().map_err(invalid)?),
        20 => Datum::Cidr(read_text(cursor)?.parse().map_err(invalid)?),
        21 => Datum::MacAddr(read_text(cursor)?.parse().map_err(invalid)?),
        23 => Datum::Oid(u32::from_le_bytes(read_array(cursor)?)),
        24 => Datum::TsVector(read_text(cursor)?.parse().map_err(invalid)?),
        25 => Datum::TsQuery(read_text(cursor)?.parse().map_err(invalid)?),
        26 => Datum::Money(Money::from_cents(i64::from_le_bytes(read_array(cursor)?))),
        27 => Datum::Xml(Xml::parse(&read_text(cursor)?).map_err(invalid)?),
        255 => {
            let oid = u32::from_le_bytes(read_array(cursor)?);
            let bytes = read_bytes(cursor)?;
            rusty_types::typeio::TypeIo::from_binary(oid, &bytes)
                .unwrap_or_else(|_| Datum::Text(String::from_utf8_lossy(&bytes).into_owned()))
        }
        28 => Datum::JsonPath(read_text(cursor)?.parse().map_err(invalid)?),
        22 => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "range and multirange values cannot be spilled",
            ));
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown spill datum tag {other}"),
            ));
        }
    })
}

/// Reads one byte.
fn read_u8(cursor: &mut Cursor<&[u8]>) -> io::Result<u8> {
    let mut byte = [0u8; 1];
    cursor.read_exact(&mut byte)?;
    Ok(byte[0])
}

/// Reads a fixed-size array.
fn read_array<const N: usize>(cursor: &mut Cursor<&[u8]>) -> io::Result<[u8; N]> {
    let mut bytes = [0u8; N];
    cursor.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Reads length-prefixed bytes.
fn read_bytes(cursor: &mut Cursor<&[u8]>) -> io::Result<Vec<u8>> {
    let length = u64::from_le_bytes(read_array(cursor)?);
    let length = usize::try_from(length)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "spill length overflow"))?;
    let mut bytes = vec![0u8; length];
    cursor.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Reads a length-prefixed UTF-8 string.
fn read_text(cursor: &mut Cursor<&[u8]>) -> io::Result<String> {
    String::from_utf8(read_bytes(cursor)?).map_err(invalid)
}

/// Wraps any displayable error as invalid spill data.
fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{SpillDir, read_record, write_record};
    use rusty_types::datum::Datum;
    use rusty_types::numeric::Numeric;

    #[test]
    fn datum_records_round_trip() {
        let keys = vec![Datum::Text("k".into()), Datum::Int4(7)];
        let row = vec![
            Datum::Null,
            Datum::Bool(true),
            Datum::Int2(-3),
            Datum::Int8(9),
            Datum::Float4(1.5),
            Datum::Float8(-2.25),
            Datum::Numeric(Numeric::parse("12.500").unwrap()),
            Datum::Text("hello".into()),
            Datum::Bytea(vec![1, 2, 3]),
            Datum::Json("{}".into()),
            Datum::Array(vec![Datum::Int4(1), Datum::Text("x".into())]),
        ];
        let mut buffer = Vec::new();
        write_record(&mut buffer, 42, &keys, &row).unwrap();
        let mut cursor = buffer.as_slice();
        let (sequence, read_keys, read_row) =
            read_record(&mut cursor, 2, row.len()).unwrap().unwrap();
        assert_eq!(sequence, 42);
        assert_eq!(read_keys, keys);
        assert_eq!(read_row, row);
        assert!(read_record(&mut cursor, 2, row.len()).unwrap().is_none());
    }

    #[test]
    fn spill_dir_is_removed_on_drop() {
        let dir = SpillDir::create("rusty_exec_test").unwrap();
        let path = dir.path.clone();
        let run = dir.next_run_path();
        std::fs::write(&run, b"data").unwrap();
        assert!(path.exists());
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn run_paths_are_unique() {
        let dir = SpillDir::create("rusty_exec_test").unwrap();
        assert_ne!(dir.next_run_path(), dir.next_run_path());
    }
}
