//! The Rusty custom archive container.
//!
//! # Format
//!
//! An archive is a header followed by length-prefixed records:
//!
//! ```text
//! header:  magic "RUSTYDMP" (8 bytes), version u16 LE,
//!          data-block codec u16 LE (0 none, 1 RLE)
//! record:  tag u8, payload length u32 LE, payload, CRC32C(payload) u32 LE
//! ```
//!
//! The first record is always metadata (tag `1`) holding the database name,
//! the encoding, the session header SQL, the database owner, the space
//! separated ACL items and the database comment, each as a length-prefixed
//! UTF-8 string. Then come catalog entries
//! (tag `2`) and data blocks (tag `3`), in restore order, and a final end
//! record (tag `4`) whose payload is the record count as a `u64` LE. Every
//! record's CRC32C covers only its payload, so a damaged archive is detected
//! record by record.
//!
//! Catalog entry payload:
//!
//! ```text
//! kind u8, section u8, name str, table str, sql str, drop str, drop_if_exists str
//! ```
//!
//! An empty `table` means the entry is not attached to a table. Empty drop
//! strings mean the entry cannot be dropped on its own.
//!
//! Data block payload:
//!
//! ```text
//! table str, sql str, row count u64, data length u32, data bytes
//! ```
//!
//! When `sql` is a `COPY ... FROM stdin` statement, `data` is its text payload.
//! When `sql` is empty, `data` holds `INSERT` statements instead.
//!
//! A string is a `u32` LE byte length followed by UTF-8 bytes.

use std::fmt;
use std::io::{Read, Write};

use crate::codec::{ArchiveCodec, CodecError, rle_compress, rle_decompress};
use crate::crc32c::crc32c;

/// Archive magic bytes.
pub const MAGIC: [u8; 8] = *b"RUSTYDMP";

/// Archive format version.
pub const VERSION: u16 = 1;

/// Largest payload a reader accepts, matching the wire-protocol bound.
pub const MAX_PAYLOAD: u32 = 1 << 30;

const TAG_META: u8 = 1;
const TAG_ENTRY: u8 = 2;
const TAG_DATA: u8 = 3;
const TAG_END: u8 = 4;

/// What a catalog entry represents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    /// A schema.
    Schema,
    /// An extension.
    Extension,
    /// A type, domain or composite.
    Type,
    /// A function or procedure.
    Function,
    /// A sequence.
    Sequence,
    /// A table, including partitions and foreign tables.
    Table,
    /// A view.
    View,
    /// A materialized view.
    MaterializedView,
    /// A sequence-to-column ownership link.
    SequenceOwner,
    /// A sequence value.
    SequenceValue,
    /// A materialized view refresh.
    Refresh,
    /// An index.
    Index,
    /// A table constraint.
    Constraint,
    /// A trigger.
    Trigger,
    /// An object comment.
    Comment,
    /// An object owner change.
    Owner,
    /// An object privilege change.
    Acl,
    /// A row-level security policy.
    Policy,
    /// A publication.
    Publication,
    /// A subscription.
    Subscription,
    /// A collation.
    Collation,
    /// An extended statistics object.
    Statistics,
    /// A storage parameter change.
    StorageParameter,
    /// A column privilege change.
    ColumnAcl,
    /// A security label.
    SecurityLabel,
    /// An event trigger.
    EventTrigger,
    /// A foreign server.
    ForeignServer,
    /// A user mapping.
    UserMapping,
    /// A rewrite rule.
    Rule,
    /// A large object's metadata.
    LargeObject,
    /// A large object's data.
    LargeObjectData,
    /// An object that belongs to an extension.
    ExtensionMember,
    /// Anything else.
    #[default]
    Other,
}

impl EntryKind {
    /// The stable byte stored in the archive.
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Schema => 1,
            Self::Extension => 2,
            Self::Type => 3,
            Self::Function => 4,
            Self::Sequence => 5,
            Self::Table => 6,
            Self::View => 7,
            Self::MaterializedView => 8,
            Self::SequenceOwner => 9,
            Self::SequenceValue => 10,
            Self::Refresh => 18,
            Self::Index => 11,
            Self::Constraint => 12,
            Self::Trigger => 13,
            Self::Comment => 14,
            Self::Owner => 15,
            Self::Acl => 16,
            Self::Policy => 19,
            Self::Publication => 20,
            Self::Subscription => 21,
            Self::Collation => 22,
            Self::Statistics => 23,
            Self::StorageParameter => 24,
            Self::ColumnAcl => 25,
            Self::SecurityLabel => 26,
            Self::EventTrigger => 27,
            Self::ForeignServer => 28,
            Self::UserMapping => 29,
            Self::Rule => 31,
            Self::LargeObject => 32,
            Self::LargeObjectData => 33,
            Self::ExtensionMember => 30,
            Self::Other => 17,
        }
    }

    /// Decodes a stored byte.
    ///
    /// # Errors
    ///
    /// Returns [`ArchiveError::BadEntryKind`] for an unknown value.
    pub fn from_u8(value: u8) -> Result<Self, ArchiveError> {
        Ok(match value {
            1 => Self::Schema,
            2 => Self::Extension,
            3 => Self::Type,
            4 => Self::Function,
            5 => Self::Sequence,
            6 => Self::Table,
            7 => Self::View,
            8 => Self::MaterializedView,
            9 => Self::SequenceOwner,
            10 => Self::SequenceValue,
            18 => Self::Refresh,
            11 => Self::Index,
            12 => Self::Constraint,
            13 => Self::Trigger,
            14 => Self::Comment,
            15 => Self::Owner,
            16 => Self::Acl,
            19 => Self::Policy,
            20 => Self::Publication,
            21 => Self::Subscription,
            22 => Self::Collation,
            23 => Self::Statistics,
            24 => Self::StorageParameter,
            25 => Self::ColumnAcl,
            26 => Self::SecurityLabel,
            27 => Self::EventTrigger,
            28 => Self::ForeignServer,
            29 => Self::UserMapping,
            30 => Self::ExtensionMember,
            31 => Self::Rule,
            32 => Self::LargeObject,
            33 => Self::LargeObjectData,
            17 => Self::Other,
            other => return Err(ArchiveError::BadEntryKind(other)),
        })
    }

    /// A short human-readable name used by `pg_restore --list`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Schema => "SCHEMA",
            Self::Extension => "EXTENSION",
            Self::Type => "TYPE",
            Self::Function => "FUNCTION",
            Self::Sequence => "SEQUENCE",
            Self::Table => "TABLE",
            Self::View => "VIEW",
            Self::MaterializedView => "MATERIALIZED VIEW",
            Self::SequenceOwner => "SEQUENCE OWNER",
            Self::SequenceValue => "SEQUENCE VALUE",
            Self::Refresh => "REFRESH",
            Self::Index => "INDEX",
            Self::Constraint => "CONSTRAINT",
            Self::Trigger => "TRIGGER",
            Self::Comment => "COMMENT",
            Self::Owner => "OWNER",
            Self::Acl => "ACL",
            Self::Policy => "POLICY",
            Self::Publication => "PUBLICATION",
            Self::Subscription => "SUBSCRIPTION",
            Self::Collation => "COLLATION",
            Self::Statistics => "STATISTICS",
            Self::StorageParameter => "STORAGE PARAMETER",
            Self::ColumnAcl => "COLUMN ACL",
            Self::SecurityLabel => "SECURITY LABEL",
            Self::EventTrigger => "EVENT TRIGGER",
            Self::ForeignServer => "FOREIGN SERVER",
            Self::UserMapping => "USER MAPPING",
            Self::Rule => "RULE",
            Self::LargeObject => "LARGE OBJECT",
            Self::LargeObjectData => "LARGE OBJECT DATA",
            Self::ExtensionMember => "EXTENSION MEMBER",
            Self::Other => "OTHER",
        }
    }
}

/// Restore section of an archive entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Section {
    /// Definitions that must exist before data: types, functions, tables.
    #[default]
    PreData,
    /// Data and things that must follow it, such as sequence values.
    Data,
    /// Objects that must follow data: indexes, constraints, triggers.
    PostData,
}

impl Section {
    /// The stable byte stored in the archive.
    pub fn as_u8(self) -> u8 {
        match self {
            Self::PreData => 0,
            Self::Data => 1,
            Self::PostData => 2,
        }
    }

    /// Decodes a stored byte.
    ///
    /// # Errors
    ///
    /// Returns [`ArchiveError::BadSection`] for an unknown value.
    pub fn from_u8(value: u8) -> Result<Self, ArchiveError> {
        match value {
            0 => Ok(Self::PreData),
            1 => Ok(Self::Data),
            2 => Ok(Self::PostData),
            other => Err(ArchiveError::BadSection(other)),
        }
    }

    /// The name used by `pg_restore --section`.
    pub fn name(self) -> &'static str {
        match self {
            Self::PreData => "pre-data",
            Self::Data => "data",
            Self::PostData => "post-data",
        }
    }

    /// Parses a `--section` value.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pre-data" => Some(Self::PreData),
            "data" => Some(Self::Data),
            "post-data" => Some(Self::PostData),
            _ => None,
        }
    }
}

/// Archive-wide metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveMeta {
    /// Database the archive was taken from.
    pub database: String,
    /// Encoding recorded for the dump.
    pub encoding: String,
    /// Session setup SQL emitted before the entries.
    pub header: String,
    /// Owner role of the database.
    pub owner: String,
    /// ACL items of the database.
    pub acl: Vec<String>,
    /// Comment of the database.
    pub comment: String,
}

/// One catalog entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Entry kind.
    pub kind: EntryKind,
    /// Restore section this entry belongs to.
    pub section: Section,
    /// Display name, usually a qualified object name.
    pub name: String,
    /// Qualified table this entry belongs to, when any.
    pub table: Option<String>,
    /// SQL that creates the object.
    pub sql: String,
    /// SQL that drops the object, or `None`.
    pub drop: Option<String>,
    /// SQL that drops the object with `IF EXISTS`, or `None`.
    pub drop_if_exists: Option<String>,
}

/// One block of table data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DataBlock {
    /// Qualified table name.
    pub table: String,
    /// `COPY ... FROM stdin` statement, or empty for `INSERT` data.
    pub sql: String,
    /// Number of rows.
    pub rows: u64,
    /// COPY payload or `INSERT` statements.
    pub data: Vec<u8>,
}

/// One archive record, in restore order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// A catalog entry.
    Entry(ArchiveEntry),
    /// A table data block.
    Data(DataBlock),
}

/// A complete archive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Archive {
    /// Archive metadata.
    pub meta: ArchiveMeta,
    /// Records in restore order.
    pub records: Vec<Record>,
}

/// Errors produced while reading or writing an archive.
#[derive(Debug)]
pub enum ArchiveError {
    /// An I/O error from the underlying reader or writer.
    Io(std::io::Error),
    /// The stream does not start with [`MAGIC`].
    InvalidMagic,
    /// The version is not supported.
    UnsupportedVersion(u16),
    /// A record's checksum does not match.
    Corrupt {
        /// Zero-based record index.
        record: usize,
        /// Checksum stored in the archive.
        expected: u32,
        /// Checksum computed from the payload.
        actual: u32,
    },
    /// The stream ended in the middle of a record.
    Truncated,
    /// A string was not valid UTF-8.
    BadString,
    /// An unknown record tag.
    BadTag(u8),
    /// An unknown entry kind.
    BadEntryKind(u8),
    /// An unknown restore section.
    BadSection(u8),
    /// A tar header checksum does not match.
    TarChecksum {
        /// Member whose header is damaged.
        member: String,
    },
    /// A tar header is malformed.
    TarHeader(String),
    /// A data-block codec failed.
    Codec(CodecError),
    /// A payload length exceeded [`MAX_PAYLOAD`].
    TooLarge(u32),
    /// Records ran out before the end record.
    MissingEnd,
    /// The end record's count differs from the records read.
    RecordCountMismatch {
        /// Count stored in the end record.
        expected: u64,
        /// Records actually read.
        actual: u64,
    },
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "archive I/O error: {error}"),
            Self::InvalidMagic => write!(f, "not a Rusty dump archive"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported archive version {version}")
            }
            Self::Corrupt {
                record,
                expected,
                actual,
            } => write!(
                f,
                "archive record {record} is corrupt: checksum {expected:#010x}, computed {actual:#010x}"
            ),
            Self::Truncated => write!(f, "archive is truncated"),
            Self::BadString => write!(f, "archive contains an invalid UTF-8 string"),
            Self::BadTag(tag) => write!(f, "archive contains an unknown record tag {tag}"),
            Self::BadEntryKind(kind) => write!(f, "archive contains an unknown entry kind {kind}"),
            Self::BadSection(section) => {
                write!(f, "archive contains an unknown section {section}")
            }
            Self::TarChecksum { member } => {
                write!(f, "tar member {member:?} has a bad header checksum")
            }
            Self::TarHeader(message) => write!(f, "malformed tar header: {message}"),
            Self::Codec(error) => write!(f, "archive codec error: {error}"),
            Self::TooLarge(length) => write!(f, "archive payload of {length} bytes is too large"),
            Self::MissingEnd => write!(f, "archive has no end record"),
            Self::RecordCountMismatch { expected, actual } => write!(
                f,
                "archive end record counts {expected} records but {actual} were read"
            ),
        }
    }
}

impl std::error::Error for ArchiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ArchiveError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<CodecError> for ArchiveError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

/// Whether `bytes` start with the archive magic.
pub fn is_archive(bytes: &[u8]) -> bool {
    bytes.starts_with(&MAGIC)
}

/// Streaming archive writer.
///
/// Records are written as they are produced, in restore order. The writer
/// keeps no record payloads, only the record count needed by the end record.
pub struct ArchiveWriter<W: Write> {
    writer: W,
    records: u64,
    codec: ArchiveCodec,
}

impl<W: Write> ArchiveWriter<W> {
    /// Writes the archive header with no compression.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the writer fails.
    pub fn new(writer: W) -> Result<Self, ArchiveError> {
        Self::with_codec(writer, ArchiveCodec::None)
    }

    /// Writes the archive header with a data-block codec.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the writer fails.
    pub fn with_codec(mut writer: W, codec: ArchiveCodec) -> Result<Self, ArchiveError> {
        writer.write_all(&MAGIC)?;
        writer.write_all(&VERSION.to_le_bytes())?;
        writer.write_all(&u16::from(codec.id()).to_le_bytes())?;
        Ok(Self {
            writer,
            records: 0,
            codec,
        })
    }

    /// The codec used for data blocks.
    pub fn codec(&self) -> ArchiveCodec {
        self.codec
    }

    /// Writes the metadata record.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the writer fails.
    pub fn write_meta(&mut self, meta: &ArchiveMeta) -> Result<(), ArchiveError> {
        let mut payload = Vec::new();
        push_string(&mut payload, &meta.database)?;
        push_string(&mut payload, &meta.encoding)?;
        push_string(&mut payload, &meta.header)?;
        push_string(&mut payload, &meta.owner)?;
        push_string(&mut payload, &meta.acl.join(" "))?;
        push_string(&mut payload, &meta.comment)?;
        write_record(&mut self.writer, TAG_META, &payload)
    }

    /// Writes one catalog entry.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the writer fails.
    pub fn write_entry(&mut self, entry: &ArchiveEntry) -> Result<(), ArchiveError> {
        let mut payload = Vec::new();
        payload.push(entry.kind.as_u8());
        payload.push(entry.section.as_u8());
        push_string(&mut payload, &entry.name)?;
        push_string(&mut payload, entry.table.as_deref().unwrap_or(""))?;
        push_string(&mut payload, &entry.sql)?;
        push_string(&mut payload, entry.drop.as_deref().unwrap_or(""))?;
        push_string(&mut payload, entry.drop_if_exists.as_deref().unwrap_or(""))?;
        write_record(&mut self.writer, TAG_ENTRY, &payload)?;
        self.records += 1;
        Ok(())
    }

    /// Writes one data block.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the writer fails or the block is too large.
    pub fn write_data(&mut self, block: &DataBlock) -> Result<(), ArchiveError> {
        let mut payload = Vec::new();
        push_string(&mut payload, &block.table)?;
        push_string(&mut payload, &block.sql)?;
        payload.extend_from_slice(&block.rows.to_le_bytes());
        let data = encode_data(&block.data, self.codec)?;
        let length = checked_length(data.len())?;
        payload.extend_from_slice(&length.to_le_bytes());
        payload.extend_from_slice(&data);
        write_record(&mut self.writer, TAG_DATA, &payload)?;
        self.records += 1;
        Ok(())
    }

    /// Writes the end record and flushes the writer.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the writer fails.
    pub fn finish(mut self) -> Result<W, ArchiveError> {
        write_record(&mut self.writer, TAG_END, &self.records.to_le_bytes())?;
        self.writer.flush()?;
        Ok(self.writer)
    }
}

/// Writes `archive` to `writer`.
///
/// # Errors
///
/// Returns [`ArchiveError::Io`] if the writer fails.
pub fn write<W: Write>(writer: &mut W, archive: &Archive) -> Result<(), ArchiveError> {
    let mut stream = ArchiveWriter::new(writer)?;
    stream.write_meta(&archive.meta)?;
    for record in &archive.records {
        match record {
            Record::Entry(entry) => stream.write_entry(entry)?,
            Record::Data(block) => stream.write_data(block)?,
        }
    }
    stream.finish()?;
    Ok(())
}

fn write_record<W: Write>(writer: &mut W, tag: u8, payload: &[u8]) -> Result<(), ArchiveError> {
    writer.write_all(&[tag])?;
    let length = checked_length(payload.len())?;
    writer.write_all(&length.to_le_bytes())?;
    writer.write_all(payload)?;
    writer.write_all(&crc32c(payload).to_le_bytes())?;
    Ok(())
}

fn encode_data(data: &[u8], codec: ArchiveCodec) -> Result<Vec<u8>, ArchiveError> {
    match codec {
        ArchiveCodec::None => Ok(data.to_vec()),
        ArchiveCodec::Rle => {
            let mut out = Vec::with_capacity(data.len());
            let length = u32::try_from(data.len()).map_err(|_| ArchiveError::TooLarge(u32::MAX))?;
            out.extend_from_slice(&length.to_le_bytes());
            out.extend_from_slice(&rle_compress(data));
            Ok(out)
        }
    }
}

fn decode_data(data: Vec<u8>, codec: ArchiveCodec) -> Result<Vec<u8>, ArchiveError> {
    match codec {
        ArchiveCodec::None => Ok(data),
        ArchiveCodec::Rle => {
            let Some((length, compressed)) = data.split_at_checked(4) else {
                return Err(ArchiveError::Codec(CodecError::Truncated));
            };
            let mut expected = [0u8; 4];
            expected.copy_from_slice(length);
            let expected = u32::from_le_bytes(expected) as usize;
            Ok(rle_decompress(compressed, expected)?)
        }
    }
}

fn checked_length(length: usize) -> Result<u32, ArchiveError> {
    let length = u32::try_from(length).map_err(|_| ArchiveError::TooLarge(u32::MAX))?;
    if length > MAX_PAYLOAD {
        return Err(ArchiveError::TooLarge(length));
    }
    Ok(length)
}

/// Reads an archive from `reader`.
///
/// # Errors
///
/// Returns an [`ArchiveError`] for I/O failures, a bad magic or version, a
/// truncated stream, an unknown tag or a checksum mismatch.
pub fn read<R: Read>(reader: &mut R) -> Result<Archive, ArchiveError> {
    let mut magic = [0u8; 8];
    reader.read_exact(&mut magic).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            ArchiveError::Truncated
        } else {
            ArchiveError::Io(error)
        }
    })?;
    if magic != MAGIC {
        return Err(ArchiveError::InvalidMagic);
    }
    let mut fixed = [0u8; 4];
    read_exact(reader, &mut fixed)?;
    let version = u16::from_le_bytes([fixed[0], fixed[1]]);
    if version != VERSION {
        return Err(ArchiveError::UnsupportedVersion(version));
    }
    let codec = ArchiveCodec::from_id(fixed[2])?;

    let mut archive = Archive::default();
    let mut index = 0usize;
    loop {
        let mut tag = [0u8; 1];
        read_exact(reader, &mut tag)?;
        let mut length_bytes = [0u8; 4];
        read_exact(reader, &mut length_bytes)?;
        let length = u32::from_le_bytes(length_bytes);
        if length > MAX_PAYLOAD {
            return Err(ArchiveError::TooLarge(length));
        }
        let mut payload = vec![0u8; length as usize];
        read_exact(reader, &mut payload)?;
        let mut crc_bytes = [0u8; 4];
        read_exact(reader, &mut crc_bytes)?;
        let stored = u32::from_le_bytes(crc_bytes);
        let computed = crc32c(&payload);
        if stored != computed {
            return Err(ArchiveError::Corrupt {
                record: index,
                expected: stored,
                actual: computed,
            });
        }

        match tag[0] {
            TAG_META => {
                let mut cursor = Payload::new(&payload);
                archive.meta.database = cursor.string()?;
                archive.meta.encoding = cursor.string()?;
                archive.meta.header = cursor.string()?;
                archive.meta.owner = cursor.string()?;
                archive.meta.acl = cursor
                    .string()?
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect();
                archive.meta.comment = cursor.string()?;
            }
            TAG_ENTRY => {
                let mut cursor = Payload::new(&payload);
                let kind = EntryKind::from_u8(cursor.byte()?)?;
                let section = Section::from_u8(cursor.byte()?)?;
                let name = cursor.string()?;
                let table = cursor.string()?;
                let sql = cursor.string()?;
                let drop = cursor.string()?;
                let drop_if_exists = cursor.string()?;
                archive.records.push(Record::Entry(ArchiveEntry {
                    kind,
                    section,
                    name,
                    table: (!table.is_empty()).then_some(table),
                    sql,
                    drop: (!drop.is_empty()).then_some(drop),
                    drop_if_exists: (!drop_if_exists.is_empty()).then_some(drop_if_exists),
                }));
            }
            TAG_DATA => {
                let mut cursor = Payload::new(&payload);
                let table = cursor.string()?;
                let sql = cursor.string()?;
                let rows = cursor.u64()?;
                let data = decode_data(cursor.bytes()?.to_vec(), codec)?;
                archive.records.push(Record::Data(DataBlock {
                    table,
                    sql,
                    rows,
                    data,
                }));
            }
            TAG_END => {
                let mut cursor = Payload::new(&payload);
                let expected = cursor.u64()?;
                let actual = u64::try_from(archive.records.len()).unwrap_or(u64::MAX);
                if expected != actual {
                    return Err(ArchiveError::RecordCountMismatch { expected, actual });
                }
                return Ok(archive);
            }
            other => return Err(ArchiveError::BadTag(other)),
        }
        index += 1;
    }
}

/// Streaming archive reader.
///
/// Records are decoded one at a time, so restoring does not hold the whole
/// archive in memory. Data blocks are still materialized per table, matching
/// the archive record layout.
pub struct ArchiveReader<R: Read> {
    reader: R,
    index: usize,
    records: u64,
    done: bool,
    codec: ArchiveCodec,
}

impl<R: Read> ArchiveReader<R> {
    /// Reads the archive header and metadata record.
    ///
    /// # Errors
    ///
    /// Returns an [`ArchiveError`] for a bad magic or version, a truncated
    /// stream, a checksum mismatch or an unexpected first record.
    pub fn new(mut reader: R) -> Result<(ArchiveMeta, Self), ArchiveError> {
        let mut magic = [0u8; 8];
        read_exact(&mut reader, &mut magic)?;
        if magic != MAGIC {
            return Err(ArchiveError::InvalidMagic);
        }
        let mut fixed = [0u8; 4];
        read_exact(&mut reader, &mut fixed)?;
        let version = u16::from_le_bytes([fixed[0], fixed[1]]);
        if version != VERSION {
            return Err(ArchiveError::UnsupportedVersion(version));
        }
        let codec = ArchiveCodec::from_id(fixed[2])?;
        let mut stream = Self {
            reader,
            index: 0,
            records: 0,
            done: false,
            codec,
        };
        let (tag, payload) = stream.read_record()?;
        if tag != TAG_META {
            return Err(ArchiveError::BadTag(tag));
        }
        let mut cursor = Payload::new(&payload);
        let meta = ArchiveMeta {
            database: cursor.string()?,
            encoding: cursor.string()?,
            header: cursor.string()?,
            owner: cursor.string()?,
            acl: cursor
                .string()?
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            comment: cursor.string()?,
        };
        Ok((meta, stream))
    }

    /// Reads the next record, or `None` after the end record.
    ///
    /// # Errors
    ///
    /// Returns an [`ArchiveError`] for I/O failures, checksum mismatches, a
    /// truncated stream, an unknown tag or a record-count mismatch.
    pub fn next_record(&mut self) -> Result<Option<Record>, ArchiveError> {
        if self.done {
            return Ok(None);
        }
        let (tag, payload) = self.read_record()?;
        match tag {
            TAG_ENTRY => {
                self.records += 1;
                let mut cursor = Payload::new(&payload);
                let kind = EntryKind::from_u8(cursor.byte()?)?;
                let section = Section::from_u8(cursor.byte()?)?;
                let name = cursor.string()?;
                let table = cursor.string()?;
                let sql = cursor.string()?;
                let drop = cursor.string()?;
                let drop_if_exists = cursor.string()?;
                Ok(Some(Record::Entry(ArchiveEntry {
                    kind,
                    section,
                    name,
                    table: (!table.is_empty()).then_some(table),
                    sql,
                    drop: (!drop.is_empty()).then_some(drop),
                    drop_if_exists: (!drop_if_exists.is_empty()).then_some(drop_if_exists),
                })))
            }
            TAG_DATA => {
                self.records += 1;
                let mut cursor = Payload::new(&payload);
                let table = cursor.string()?;
                let sql = cursor.string()?;
                let rows = cursor.u64()?;
                let data = decode_data(cursor.bytes()?.to_vec(), self.codec)?;
                Ok(Some(Record::Data(DataBlock {
                    table,
                    sql,
                    rows,
                    data,
                })))
            }
            TAG_END => {
                let mut cursor = Payload::new(&payload);
                let expected = cursor.u64()?;
                if expected != self.records {
                    return Err(ArchiveError::RecordCountMismatch {
                        expected,
                        actual: self.records,
                    });
                }
                self.done = true;
                Ok(None)
            }
            other => Err(ArchiveError::BadTag(other)),
        }
    }

    fn read_record(&mut self) -> Result<(u8, Vec<u8>), ArchiveError> {
        let mut tag = [0u8; 1];
        read_exact(&mut self.reader, &mut tag)?;
        let mut length_bytes = [0u8; 4];
        read_exact(&mut self.reader, &mut length_bytes)?;
        let length = u32::from_le_bytes(length_bytes);
        if length > MAX_PAYLOAD {
            return Err(ArchiveError::TooLarge(length));
        }
        let mut payload = vec![0u8; length as usize];
        read_exact(&mut self.reader, &mut payload)?;
        let mut crc_bytes = [0u8; 4];
        read_exact(&mut self.reader, &mut crc_bytes)?;
        let stored = u32::from_le_bytes(crc_bytes);
        let computed = crc32c(&payload);
        if stored != computed {
            return Err(ArchiveError::Corrupt {
                record: self.index,
                expected: stored,
                actual: computed,
            });
        }
        self.index += 1;
        Ok((tag[0], payload))
    }
}

fn read_exact<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<(), ArchiveError> {
    reader.read_exact(buffer).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            ArchiveError::Truncated
        } else {
            ArchiveError::Io(error)
        }
    })
}

fn push_string(out: &mut Vec<u8>, value: &str) -> Result<(), ArchiveError> {
    let length = checked_length(value.len())?;
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

struct Payload<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Payload<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], ArchiveError> {
        let end = self
            .position
            .checked_add(length)
            .filter(|&end| end <= self.data.len())
            .ok_or(ArchiveError::Truncated)?;
        let slice = &self.data[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn byte(&mut self) -> Result<u8, ArchiveError> {
        Ok(self.take(1)?[0])
    }

    fn u64(&mut self) -> Result<u64, ArchiveError> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(array))
    }

    fn bytes(&mut self) -> Result<&'a [u8], ArchiveError> {
        let mut length = [0u8; 4];
        length.copy_from_slice(self.take(4)?);
        let length = u32::from_le_bytes(length);
        if length > MAX_PAYLOAD {
            return Err(ArchiveError::TooLarge(length));
        }
        self.take(length as usize)
    }

    fn string(&mut self) -> Result<String, ArchiveError> {
        let bytes = self.bytes()?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| ArchiveError::BadString)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Archive {
        Archive {
            meta: ArchiveMeta {
                database: "app".to_owned(),
                encoding: "UTF8".to_owned(),
                header: "SET client_encoding = 'UTF8';\n".to_owned(),
                owner: "owner".to_owned(),
                acl: vec!["owner=CTc/owner".to_owned()],
                comment: "the app database".to_owned(),
            },
            records: vec![
                Record::Entry(ArchiveEntry {
                    kind: EntryKind::Table,
                    section: Section::PreData,
                    name: "\"public\".\"users\"".to_owned(),
                    table: Some("\"public\".\"users\"".to_owned()),
                    sql: "CREATE TABLE \"public\".\"users\" (\"id\" integer);\n".to_owned(),
                    drop: Some("DROP TABLE \"public\".\"users\";\n".to_owned()),
                    drop_if_exists: Some(
                        "DROP TABLE IF EXISTS \"public\".\"users\";\n".to_owned(),
                    ),
                }),
                Record::Data(DataBlock {
                    table: "\"public\".\"users\"".to_owned(),
                    sql: "COPY \"public\".\"users\" (\"id\") FROM stdin;\n".to_owned(),
                    rows: 2,
                    data: b"1\n2\n".to_vec(),
                }),
                Record::Entry(ArchiveEntry {
                    kind: EntryKind::Trigger,
                    section: Section::PostData,
                    name: "\"t\" on \"public\".\"users\"".to_owned(),
                    table: Some("\"public\".\"users\"".to_owned()),
                    sql: "CREATE TRIGGER t BEFORE INSERT ON \"public\".\"users\" EXECUTE FUNCTION f();\n"
                        .to_owned(),
                    drop: None,
                    drop_if_exists: None,
                }),
            ],
        }
    }

    fn encoded() -> Vec<u8> {
        let mut out = Vec::new();
        write(&mut out, &sample()).unwrap();
        out
    }

    #[test]
    fn roundtrip() {
        let archive = sample();
        let mut out = Vec::new();
        write(&mut out, &archive).unwrap();
        let decoded = read(&mut out.as_slice()).unwrap();
        assert_eq!(decoded, archive);
    }

    #[test]
    fn magic_is_recognized() {
        let bytes = encoded();
        assert!(is_archive(&bytes));
        assert!(!is_archive(b"SET statement_timeout = 0;\n"));
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut bytes = encoded();
        bytes[0] = b'X';
        assert!(matches!(
            read(&mut bytes.as_slice()),
            Err(ArchiveError::InvalidMagic)
        ));
    }

    #[test]
    fn unsupported_version_is_rejected() {
        let mut bytes = encoded();
        bytes[8] = 99;
        assert!(matches!(
            read(&mut bytes.as_slice()),
            Err(ArchiveError::UnsupportedVersion(99))
        ));
    }

    #[test]
    fn corrupted_payload_is_detected() {
        let mut bytes = encoded();
        let position = bytes.len() / 2;
        bytes[position] ^= 0xff;
        match read(&mut bytes.as_slice()) {
            Err(ArchiveError::Corrupt { .. }) => {}
            other => panic!("expected a checksum error, got {other:?}"),
        }
    }

    #[test]
    fn truncated_archive_is_detected() {
        let bytes = encoded();
        let truncated = &bytes[..bytes.len() - 6];
        assert!(matches!(
            read(&mut truncated.to_vec().as_slice()),
            Err(ArchiveError::Truncated)
        ));
    }

    #[test]
    fn missing_end_record_is_detected() {
        let archive = Archive {
            meta: ArchiveMeta::default(),
            records: Vec::new(),
        };
        let mut out = Vec::new();
        write(&mut out, &archive).unwrap();
        // Strip the final end record: tag, length, payload and checksum.
        out.truncate(out.len() - (1 + 4 + 8 + 4));
        assert!(matches!(
            read(&mut out.as_slice()),
            Err(ArchiveError::Truncated)
        ));
    }

    #[test]
    fn every_entry_kind_roundtrips() {
        let kinds = [
            EntryKind::Schema,
            EntryKind::Extension,
            EntryKind::Type,
            EntryKind::Function,
            EntryKind::Sequence,
            EntryKind::Table,
            EntryKind::View,
            EntryKind::MaterializedView,
            EntryKind::SequenceOwner,
            EntryKind::SequenceValue,
            EntryKind::Refresh,
            EntryKind::Index,
            EntryKind::Constraint,
            EntryKind::Trigger,
            EntryKind::Comment,
            EntryKind::Owner,
            EntryKind::Acl,
            EntryKind::Policy,
            EntryKind::Publication,
            EntryKind::Subscription,
            EntryKind::Collation,
            EntryKind::Statistics,
            EntryKind::StorageParameter,
            EntryKind::ColumnAcl,
            EntryKind::SecurityLabel,
            EntryKind::EventTrigger,
            EntryKind::ForeignServer,
            EntryKind::UserMapping,
            EntryKind::Rule,
            EntryKind::LargeObject,
            EntryKind::LargeObjectData,
            EntryKind::ExtensionMember,
            EntryKind::Other,
        ];
        for kind in kinds {
            assert_eq!(EntryKind::from_u8(kind.as_u8()).unwrap(), kind);
            assert!(!kind.name().is_empty());
        }
        assert!(matches!(
            EntryKind::from_u8(200),
            Err(ArchiveError::BadEntryKind(200))
        ));
    }

    #[test]
    fn compressed_archive_roundtrips() {
        let archive = Archive {
            meta: ArchiveMeta::default(),
            records: vec![Record::Data(DataBlock {
                table: "\"public\".\"t\"".to_owned(),
                sql: "COPY \"public\".\"t\" (\"v\") FROM stdin;\n".to_owned(),
                rows: 1,
                data: vec![7u8; 4096],
            })],
        };
        let mut plain = Vec::new();
        write(&mut plain, &archive).unwrap();
        let mut compressed = Vec::new();
        {
            let mut writer = ArchiveWriter::with_codec(&mut compressed, ArchiveCodec::Rle).unwrap();
            writer.write_meta(&archive.meta).unwrap();
            for record in &archive.records {
                match record {
                    Record::Entry(entry) => writer.write_entry(entry).unwrap(),
                    Record::Data(block) => writer.write_data(block).unwrap(),
                }
            }
            writer.finish().unwrap();
        }
        assert!(compressed.len() < plain.len());
        assert_eq!(read(&mut compressed.as_slice()).unwrap(), archive);
    }

    #[test]
    fn unknown_codec_is_rejected() {
        let mut bytes = encoded();
        bytes[10] = 200;
        assert!(matches!(
            read(&mut bytes.as_slice()),
            Err(ArchiveError::Codec(CodecError::UnknownCodec(200)))
        ));
    }

    #[test]
    fn streaming_reader_matches_buffered_read() {
        let bytes = encoded();
        let expected = read(&mut bytes.as_slice()).unwrap();
        let (meta, mut reader) = ArchiveReader::new(bytes.as_slice()).unwrap();
        assert_eq!(meta, expected.meta);
        let mut records = Vec::new();
        while let Some(record) = reader.next_record().unwrap() {
            records.push(record);
        }
        assert_eq!(records, expected.records);
    }

    #[test]
    fn streaming_reader_reports_truncation() {
        let bytes = encoded();
        let truncated = &bytes[..bytes.len() - 6];
        let mut reader = ArchiveReader::new(truncated).unwrap().1;
        loop {
            match reader.next_record() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("expected truncation"),
                Err(ArchiveError::Truncated) => break,
                Err(other) => panic!("unexpected error {other:?}"),
            }
        }
    }

    #[test]
    fn record_count_mismatch_is_detected() {
        let archive = sample();
        let mut out = Vec::new();
        write(&mut out, &archive).unwrap();
        // The end record is the last 17 bytes; its payload starts after tag+len.
        let payload_start = out.len() - 4 - 8;
        out[payload_start] = 99;
        // Recompute the checksum so only the count is wrong.
        let payload = out[payload_start..payload_start + 8].to_vec();
        let crc = crc32c(&payload);
        let crc_start = payload_start + 8;
        out[crc_start..crc_start + 4].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            read(&mut out.as_slice()),
            Err(ArchiveError::RecordCountMismatch { .. })
        ));
    }
}
