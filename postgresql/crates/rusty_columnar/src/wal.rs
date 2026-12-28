//! Write-ahead logging for columnar tables.
//!
//! The columnar table AM logs a complete state snapshot after every logical
//! mutation while WAL is enabled. A snapshot carries every stored row version
//! (values plus `xmin`/`xmax`/`cid`) together with its stable row identifier,
//! so replay can rebuild the table from the last snapshot regardless of how
//! parts, flush boundaries or the row-store front happened to be laid out.
//!
//! Snapshot logging trades write amplification for correctness: each change
//! writes the table's logical contents rather than a tiny delta. Columnar
//! tables are flushed and compacted into opaque parts with delete vectors and
//! physical row ids that change across flushes, so replaying full snapshots
//! keeps recovery exact for inserts, updates, deletes, savepoint undo and
//! vacuum without having to reproduce the original physical layout.
//!
//! Records use [`COLUMNAR_RMID`] and live under the same per-relation WAL
//! directory as heap tables (`PGDATA/pg_wal/<oid>`).

use std::path::Path;

use rusty_mvcc::{CommandId, TransactionId};
use rusty_types::Datum;
use rusty_types::tsvector::TsVector;
use rusty_wal::{
    DEFAULT_SEGMENT_SIZE, Lsn, ResourceManager, SegmentNaming, TimelineId, WalError, WalReader,
    WalRecord,
};

use crate::column::ColumnKind;
use crate::error::TableError;
use crate::rowmap::StableRowId;
use crate::table::{ColumnarTable, RowVersion};

/// Resource-manager id used by columnar WAL records.
pub const COLUMNAR_RMID: u8 = 7;

const MAGIC: u16 = 0x4357;
const VERSION: u8 = 1;
const SNAPSHOT_INFO: u8 = 1;
const KIND_SNAPSHOT: u8 = 1;

/// The logical contents of a columnar table at one point in time.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnarSnapshot {
    /// Number of columns in every row.
    pub column_count: u32,
    /// Next stable row identifier to hand out after recovery.
    pub next_stable: u64,
    /// Every stored row version paired with its stable row identifier.
    pub rows: Vec<(StableRowId, RowVersion)>,
}

/// One columnar WAL record.
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnarRecord {
    /// A complete table snapshot that replaces the table's logical state.
    Snapshot(ColumnarSnapshot),
}

impl ColumnarRecord {
    /// Returns the info tag stored in the WAL record header.
    #[must_use]
    pub fn info(&self) -> u8 {
        match self {
            Self::Snapshot(_) => SNAPSHOT_INFO,
        }
    }

    /// Encodes the record as a WAL payload.
    ///
    /// # Errors
    ///
    /// Returns [`TableError::Corrupt`] when a value cannot be represented in
    /// the record format.
    pub fn encode(&self) -> Result<Vec<u8>, TableError> {
        let Self::Snapshot(snapshot) = self;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&MAGIC.to_le_bytes());
        bytes.push(VERSION);
        bytes.push(KIND_SNAPSHOT);
        bytes.extend_from_slice(&snapshot.column_count.to_le_bytes());
        bytes.extend_from_slice(&snapshot.next_stable.to_le_bytes());
        bytes.extend_from_slice(&(snapshot.rows.len() as u64).to_le_bytes());
        for (stable, version) in &snapshot.rows {
            bytes.extend_from_slice(&stable.as_u64().to_le_bytes());
            bytes.extend_from_slice(&version.xmin.as_u32().to_le_bytes());
            bytes.extend_from_slice(&version.xmax.as_u32().to_le_bytes());
            bytes.extend_from_slice(&version.cid.as_u32().to_le_bytes());
            bytes.extend_from_slice(&(version.row.len() as u32).to_le_bytes());
            for value in &version.row {
                encode_datum(&mut bytes, value)?;
            }
        }
        Ok(bytes)
    }

    /// Decodes a WAL payload.
    ///
    /// # Errors
    ///
    /// Returns [`TableError::Corrupt`] for malformed, truncated or trailing
    /// input and for values of an unsupported type.
    pub fn decode(bytes: &[u8]) -> Result<Self, TableError> {
        let mut reader = Reader::new(bytes);
        let magic = reader.u16()?;
        if magic != MAGIC {
            return Err(TableError::corrupt(format!(
                "columnar WAL record has magic {magic:#06X}"
            )));
        }
        let version = reader.u8()?;
        if version != VERSION {
            return Err(TableError::corrupt(format!(
                "columnar WAL record has version {version}"
            )));
        }
        let kind = reader.u8()?;
        if kind != KIND_SNAPSHOT {
            return Err(TableError::corrupt(format!(
                "unknown columnar WAL record kind {kind}"
            )));
        }
        let column_count = reader.u32()?;
        let next_stable = reader.u64()?;
        let row_count = usize::try_from(reader.u64()?)
            .map_err(|_| TableError::corrupt("columnar snapshot row count does not fit"))?;
        if row_count > crate::MAX_VALUES || row_count > reader.remaining() {
            return Err(TableError::corrupt(
                "columnar snapshot row count exceeds payload",
            ));
        }
        let mut rows = Vec::with_capacity(row_count.min(1024));
        for _ in 0..row_count {
            let stable = StableRowId::from_u64(reader.u64()?);
            let xmin = TransactionId::from_u32(reader.u32()?);
            let xmax = TransactionId::from_u32(reader.u32()?);
            let cid = CommandId::from_u32(reader.u32()?);
            let columns = usize::try_from(reader.u32()?)
                .map_err(|_| TableError::corrupt("columnar snapshot row width does not fit"))?;
            if columns != column_count as usize {
                return Err(TableError::corrupt(
                    "columnar snapshot row width disagrees with header",
                ));
            }
            let mut row = Vec::with_capacity(columns.min(1024));
            for _ in 0..columns {
                row.push(decode_datum(&mut reader)?);
            }
            rows.push((stable, RowVersion::new(row, xmin, xmax, cid)));
        }
        if reader.remaining() != 0 {
            return Err(TableError::corrupt(
                "columnar WAL record has trailing bytes",
            ));
        }
        Ok(Self::Snapshot(ColumnarSnapshot {
            column_count,
            next_stable,
            rows,
        }))
    }
}

/// Applies columnar WAL records to a table during recovery.
pub struct ColumnarRedo<'a> {
    table: &'a mut ColumnarTable,
}

impl<'a> ColumnarRedo<'a> {
    /// Creates a redo manager for `table`.
    pub fn new(table: &'a mut ColumnarTable) -> Self {
        Self { table }
    }

    /// Returns the table the manager replays into.
    pub fn table(&self) -> &ColumnarTable {
        self.table
    }

    /// Applies one decoded record to the table.
    ///
    /// # Errors
    ///
    /// Returns the error reported by the table when a snapshot is invalid.
    pub fn apply(&mut self, record: &ColumnarRecord) -> Result<(), TableError> {
        match record {
            ColumnarRecord::Snapshot(snapshot) => self.table.restore_wal_snapshot(snapshot),
        }
    }
}

impl ResourceManager for ColumnarRedo<'_> {
    fn rmid(&self) -> u8 {
        COLUMNAR_RMID
    }

    fn redo(&mut self, record: &WalRecord) -> Result<(), WalError> {
        let decoded = ColumnarRecord::decode(&record.payload).map_err(to_wal_error)?;
        self.apply(&decoded).map_err(to_wal_error)
    }
}

/// Replays the last columnar snapshot from `dir` into `table`.
///
/// The table is left with its logical state persisted to its directory. A
/// missing WAL directory, or one without columnar records, is a no-op and
/// returns `false`.
///
/// # Errors
///
/// Returns an error when the WAL cannot be read or the snapshot is invalid.
pub fn replay_columnar_wal(dir: &Path, table: &mut ColumnarTable) -> Result<bool, TableError> {
    let naming = SegmentNaming::new(TimelineId::FIRST, DEFAULT_SEGMENT_SIZE)?;
    let has_wal = dir.join(naming.file_name(0)).exists()
        || dir.join(naming.sealed_file_name(0)).exists();
    if !has_wal {
        return Ok(false);
    }
    let mut reader = WalReader::open(dir, TimelineId::FIRST, DEFAULT_SEGMENT_SIZE, Lsn::ZERO)?;
    let mut last: Option<WalRecord> = None;
    while let Some(record) = reader.next_record()? {
        if record.rmid == COLUMNAR_RMID {
            last = Some(record);
        }
    }
    let Some(record) = last else {
        return Ok(false);
    };
    let mut redo = ColumnarRedo::new(table);
    redo.redo(&record)?;
    Ok(true)
}

fn to_wal_error(error: TableError) -> WalError {
    match error {
        TableError::Io(error) => WalError::Io(error),
        other => WalError::Corrupt(other.to_string()),
    }
}

fn encode_datum(out: &mut Vec<u8>, value: &Datum) -> Result<(), TableError> {
    let kind = ColumnKind::of(value)?.unwrap_or(ColumnKind::Null);
    out.push(kind.tag());
    match value {
        Datum::Null => {}
        Datum::Bool(value) => out.push(u8::from(*value)),
        Datum::Int2(value) => out.extend_from_slice(&value.to_le_bytes()),
        Datum::Int4(value) => out.extend_from_slice(&value.to_le_bytes()),
        Datum::Int8(value) => out.extend_from_slice(&value.to_le_bytes()),
        Datum::Float4(value) => out.extend_from_slice(&value.to_bits().to_le_bytes()),
        Datum::Float8(value) => out.extend_from_slice(&value.to_bits().to_le_bytes()),
        Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text) => {
            write_string(out, text)?;
        }
        Datum::Bytea(bytes) => {
            let len = u32::try_from(bytes.len())
                .map_err(|_| TableError::corrupt("bytea value is too long for WAL"))?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(bytes);
        }
        Datum::TsVector(vector) => {
            write_string(out, &vector.to_string())?;
        }
        other => {
            return Err(TableError::UnsupportedType(other.type_name().to_owned()));
        }
    }
    Ok(())
}

fn write_string(out: &mut Vec<u8>, text: &str) -> Result<(), TableError> {
    let len = u32::try_from(text.len())
        .map_err(|_| TableError::corrupt("text value is too long for WAL"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

fn decode_datum(reader: &mut Reader<'_>) -> Result<Datum, TableError> {
    let kind = ColumnKind::from_tag(reader.u8()?)?;
    match kind {
        ColumnKind::Null => Ok(Datum::Null),
        ColumnKind::Bool => Ok(Datum::Bool(reader.u8()? != 0)),
        ColumnKind::Int2 => {
            let bytes = reader.take(2)?;
            Ok(Datum::Int2(i16::from_le_bytes([bytes[0], bytes[1]])))
        }
        ColumnKind::Int4 => {
            let bytes = reader.take(4)?;
            Ok(Datum::Int4(i32::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ])))
        }
        ColumnKind::Int8 => {
            let bytes = reader.take(8)?;
            Ok(Datum::Int8(i64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ])))
        }
        ColumnKind::Float4 => {
            let bytes = reader.take(4)?;
            Ok(Datum::Float4(f32::from_bits(u32::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ]))))
        }
        ColumnKind::Float8 => {
            let bytes = reader.take(8)?;
            Ok(Datum::Float8(f64::from_bits(u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]))))
        }
        ColumnKind::Text => Ok(Datum::Text(read_string(reader)?)),
        ColumnKind::Json => Ok(Datum::Json(read_string(reader)?)),
        ColumnKind::Jsonb => Ok(Datum::Jsonb(read_string(reader)?)),
        ColumnKind::Bytea => {
            let len = usize::try_from(reader.u32()?)
                .map_err(|_| TableError::corrupt("bytea length does not fit"))?;
            Ok(Datum::Bytea(reader.take(len)?.to_vec()))
        }
        ColumnKind::TsVector => {
            let text = read_string(reader)?;
            let vector = TsVector::parse(&text)
                .map_err(|error| TableError::corrupt(format!("invalid tsvector: {error}")))?;
            Ok(Datum::TsVector(vector))
        }
    }
}

fn read_string(reader: &mut Reader<'_>) -> Result<String, TableError> {
    let len = usize::try_from(reader.u32()?)
        .map_err(|_| TableError::corrupt("text length does not fit"))?;
    let bytes = reader.take(len)?;
    String::from_utf8(bytes.to_vec())
        .map_err(|_| TableError::corrupt("text WAL value is not UTF-8"))
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.position)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], TableError> {
        let end = self
            .position
            .checked_add(len)
            .ok_or_else(|| TableError::corrupt("columnar WAL record length overflow"))?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or_else(|| TableError::corrupt("columnar WAL record is truncated"))?;
        self.position = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, TableError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, TableError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, TableError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3],
        ]))
    }

    fn u64(&mut self) -> Result<u64, TableError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(row: Vec<Datum>) -> RowVersion {
        RowVersion::new(
            row,
            TransactionId::from_u32(10),
            TransactionId::from_u32(20),
            CommandId::from_u32(3),
        )
    }

    #[test]
    fn snapshot_roundtrips_supported_datums() {
        let vector = TsVector::parse("cat:1 fat:2").expect("tsvector");
        let snapshot = ColumnarSnapshot {
            column_count: 12,
            next_stable: 42,
            rows: vec![
                (
                    StableRowId::from_u64(7),
                    version(vec![
                        Datum::Null,
                        Datum::Bool(true),
                        Datum::Int2(-2),
                        Datum::Int4(4),
                        Datum::Int8(8),
                        Datum::Float4(1.5),
                        Datum::Float8(2.5),
                        Datum::Text("hello".into()),
                        Datum::Json("{}".into()),
                        Datum::Jsonb("[]".into()),
                        Datum::Bytea(vec![1, 2, 3]),
                        Datum::TsVector(vector),
                    ]),
                ),
                (
                    StableRowId::from_u64(9),
                    version(vec![
                        Datum::Null,
                        Datum::Bool(false),
                        Datum::Int2(0),
                        Datum::Int4(0),
                        Datum::Int8(0),
                        Datum::Float4(0.0),
                        Datum::Float8(0.0),
                        Datum::Text(String::new()),
                        Datum::Json("null".into()),
                        Datum::Jsonb("null".into()),
                        Datum::Bytea(Vec::new()),
                        Datum::TsVector(TsVector::default()),
                    ]),
                ),
            ],
        };
        let record = ColumnarRecord::Snapshot(snapshot);
        let encoded = record.encode().expect("encode");
        let decoded = ColumnarRecord::decode(&encoded).expect("decode");
        assert_eq!(decoded, record);
        assert_eq!(record.info(), SNAPSHOT_INFO);
    }

    #[test]
    fn truncated_and_corrupt_records_are_rejected() {
        let record = ColumnarRecord::Snapshot(ColumnarSnapshot {
            column_count: 1,
            next_stable: 2,
            rows: vec![(
                StableRowId::from_u64(1),
                version(vec![Datum::Text("value".into())]),
            )],
        });
        let encoded = record.encode().expect("encode");
        for cut in 0..encoded.len() {
            assert!(ColumnarRecord::decode(&encoded[..cut]).is_err());
        }
        let mut bad = encoded.clone();
        bad[0] ^= 0xff;
        assert!(ColumnarRecord::decode(&bad).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(ColumnarRecord::decode(&trailing).is_err());
    }
}
