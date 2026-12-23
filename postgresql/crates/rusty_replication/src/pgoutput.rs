//! The `pgoutput` logical replication message format.
//!
//! `pgoutput` is PostgreSQL's built-in logical decoding output plugin.  Its
//! messages travel inside `CopyData` frames after the logical replication
//! protocol has started.  The layouts implemented here are:
//!
//! | tag | message |
//! |-----|---------|
//! | `B` | Begin |
//! | `C` | Commit |
//! | `O` | Origin |
//! | `R` | Relation |
//! | `Y` | Type |
//! | `I` | Insert |
//! | `U` | Update |
//! | `D` | Delete |
//! | `T` | Truncate |
//! | `M` | Logical message |
//!
//! Every decoder validates lengths before reading, rejects unknown tags and
//! refuses trailing bytes, so a malformed stream cannot be mistaken for a
//! valid change.

use std::io::Read;

use rusty_wal::Lsn;

use crate::error::ReplicationError;
use crate::protocol::MAX_REPLICATION_MESSAGE;

/// Largest number of columns accepted in a relation or tuple.
pub const MAX_TUPLE_COLUMNS: usize = 1600;

/// Bit in a relation column's flags meaning "part of the replica identity key".
pub const COLUMN_FLAG_KEY: u8 = 1;

/// Truncate option: cascade to dependent tables.
pub const TRUNCATE_CASCADE: u8 = 1;

/// Truncate option: restart identity sequences.
pub const TRUNCATE_RESTART_IDENTITY: u8 = 2;

const TAG_BEGIN: u8 = b'B';
const TAG_COMMIT: u8 = b'C';
const TAG_ORIGIN: u8 = b'O';
const TAG_RELATION: u8 = b'R';
const TAG_TYPE: u8 = b'Y';
const TAG_INSERT: u8 = b'I';
const TAG_UPDATE: u8 = b'U';
const TAG_DELETE: u8 = b'D';
const TAG_TRUNCATE: u8 = b'T';
const TAG_MESSAGE: u8 = b'M';
const TAG_STREAM_START: u8 = b'S';
const TAG_STREAM_STOP: u8 = b'E';
const TAG_STREAM_COMMIT: u8 = b'c';
const TAG_STREAM_ABORT: u8 = b'A';
const TAG_STREAM_PREPARE: u8 = b'p';
const TAG_BEGIN_PREPARE: u8 = b'b';
const TAG_PREPARE: u8 = b'P';
const TAG_COMMIT_PREPARED: u8 = b'K';
const TAG_ROLLBACK_PREPARED: u8 = b'r';
const TAG_SEQUENCE: u8 = b'q';

const TUPLE_NEW: u8 = b'N';
const TUPLE_KEY: u8 = b'K';
const TUPLE_OLD: u8 = b'O';

/// One column value in a tuple.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TupleColumn {
    /// SQL `NULL`.
    Null,
    /// An unchanged TOAST value the subscriber keeps from the old row.
    UnchangedToast,
    /// Text-format value.
    Text(Vec<u8>),
    /// Binary-format value.
    Binary(Vec<u8>),
}

/// The column values of one tuple.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TupleData {
    /// Values in relation column order.
    pub columns: Vec<TupleColumn>,
}

impl TupleData {
    /// Creates a tuple from its column values.
    pub fn new(columns: Vec<TupleColumn>) -> Self {
        Self { columns }
    }

    /// Number of columns.
    pub fn len(&self) -> usize {
        self.columns.len()
    }

    /// Whether the tuple has no columns.
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    fn encode(&self, out: &mut Vec<u8>) -> Result<(), ReplicationError> {
        if self.columns.len() > MAX_TUPLE_COLUMNS {
            return Err(ReplicationError::protocol(format!(
                "tuple has {} columns, more than {MAX_TUPLE_COLUMNS}",
                self.columns.len()
            )));
        }
        out.extend_from_slice(&(self.columns.len() as i16).to_be_bytes());
        for column in &self.columns {
            match column {
                TupleColumn::Null => out.push(b'n'),
                TupleColumn::UnchangedToast => out.push(b'u'),
                TupleColumn::Text(bytes) | TupleColumn::Binary(bytes) => {
                    out.push(if matches!(column, TupleColumn::Text(_)) {
                        b't'
                    } else {
                        b'b'
                    });
                    let len = i32::try_from(bytes.len()).map_err(|_| {
                        ReplicationError::protocol("tuple value does not fit in i32")
                    })?;
                    out.extend_from_slice(&len.to_be_bytes());
                    out.extend_from_slice(bytes);
                }
            }
        }
        Ok(())
    }

    fn decode(cursor: &mut Cursor<'_>) -> Result<Self, ReplicationError> {
        let count = cursor.i16()?;
        if count < 0 {
            return Err(ReplicationError::protocol("negative tuple column count"));
        }
        let count = count as usize;
        if count > MAX_TUPLE_COLUMNS {
            return Err(ReplicationError::protocol(format!(
                "tuple has {count} columns, more than {MAX_TUPLE_COLUMNS}"
            )));
        }
        let mut columns = Vec::with_capacity(count);
        for _ in 0..count {
            let marker = cursor.u8()?;
            columns.push(match marker {
                b'n' => TupleColumn::Null,
                b'u' => TupleColumn::UnchangedToast,
                b't' => {
                    let len = cursor.i32()?;
                    if len < 0 {
                        return Err(ReplicationError::protocol("negative text value length"));
                    }
                    TupleColumn::Text(cursor.take(len as usize)?.to_vec())
                }
                b'b' => {
                    let len = cursor.i32()?;
                    if len < 0 {
                        return Err(ReplicationError::protocol("negative binary value length"));
                    }
                    TupleColumn::Binary(cursor.take(len as usize)?.to_vec())
                }
                other => {
                    return Err(ReplicationError::protocol(format!(
                        "unknown tuple column marker {:?}",
                        other as char
                    )));
                }
            });
        }
        Ok(Self { columns })
    }
}

/// An old tuple sent with an update or delete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OldTuple {
    /// Only the replica identity key columns (`'K'`).
    Key(TupleData),
    /// The full old row (`'O'`).
    Old(TupleData),
}

impl OldTuple {
    fn marker(&self) -> u8 {
        match self {
            Self::Key(_) => TUPLE_KEY,
            Self::Old(_) => TUPLE_OLD,
        }
    }

    /// The tuple carried by this old value.
    pub fn tuple(&self) -> &TupleData {
        match self {
            Self::Key(tuple) | Self::Old(tuple) => tuple,
        }
    }

    fn encode(&self, out: &mut Vec<u8>) -> Result<(), ReplicationError> {
        out.push(self.marker());
        self.tuple().encode(out)
    }
}

/// One column of a relation message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationColumn {
    /// Flags; [`COLUMN_FLAG_KEY`] marks replica identity key columns.
    pub flags: u8,
    /// Column name.
    pub name: String,
    /// Data type OID.
    pub type_oid: u32,
    /// Type modifier, or `-1` for none.
    pub type_modifier: i32,
}

/// Description of a relation published by the primary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationMessage {
    /// Relation OID.
    pub relation_id: u32,
    /// Schema name.
    pub namespace: String,
    /// Relation name.
    pub name: String,
    /// Replica identity setting (`'d'`, `'n'`, `'f'`, `'i'`).
    pub replica_identity: u8,
    /// Columns in table order.
    pub columns: Vec<RelationColumn>,
}

impl RelationMessage {
    /// Index of a column by name.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column.name == name)
    }
}

/// A sequence state update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceMessage {
    /// Sequence relation OID.
    pub sequence_id: u32,
    /// Transaction state: `0` outside a transaction, `1` inside one, `2`
    /// inside a subtransaction.
    pub transaction_state: u8,
    /// Last value handed out.
    pub last_value: i64,
    /// Increment between values.
    pub increment: i64,
    /// Maximum value.
    pub max_value: i64,
    /// Minimum value.
    pub min_value: i64,
    /// Values cached per backend.
    pub cache: i64,
}

/// A decoded `pgoutput` message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PgOutputMessage {
    /// Start of a transaction.
    Begin {
        /// LSN of the transaction's final record.
        final_lsn: Lsn,
        /// Commit time in microseconds since PostgreSQL's epoch.
        commit_time: i64,
        /// Transaction id.
        xid: u32,
    },
    /// End of a transaction.
    Commit {
        /// Flags reserved by PostgreSQL.
        flags: u8,
        /// LSN of the commit record.
        commit_lsn: Lsn,
        /// LSN just past the commit record.
        end_lsn: Lsn,
        /// Commit time in microseconds since PostgreSQL's epoch.
        commit_time: i64,
    },
    /// Name of the replication origin that produced the changes.
    Origin {
        /// LSN of the commit record on the origin.
        commit_lsn: Lsn,
        /// Origin name.
        name: String,
    },
    /// Definition of a relation.
    Relation(RelationMessage),
    /// Definition of a data type.
    Type {
        /// Type OID.
        type_oid: u32,
        /// Schema name.
        namespace: String,
        /// Type name.
        name: String,
    },
    /// A new row.
    Insert {
        /// Relation OID.
        relation_id: u32,
        /// New tuple.
        new: TupleData,
    },
    /// An updated row.
    Update {
        /// Relation OID.
        relation_id: u32,
        /// Optional old tuple.
        old: Option<OldTuple>,
        /// New tuple.
        new: TupleData,
    },
    /// A deleted row.
    Delete {
        /// Relation OID.
        relation_id: u32,
        /// Old tuple.
        old: OldTuple,
    },
    /// One or more relations truncated.
    Truncate {
        /// Truncate option bits.
        options: u8,
        /// Truncated relation OIDs.
        relation_ids: Vec<u32>,
    },
    /// A logical message.
    Message {
        /// Flags: `1` transactional, `2` prefix-only.
        flags: u8,
        /// LSN of the message.
        lsn: Lsn,
        /// Message prefix.
        prefix: String,
        /// Message contents.
        content: Vec<u8>,
    },
    /// Start of a streamed transaction segment.
    StreamStart {
        /// Transaction id.
        xid: u32,
        /// Whether this is the first segment for the transaction.
        first_segment: bool,
    },
    /// End of a streamed transaction segment.
    StreamStop,
    /// A streamed transaction committed.
    StreamCommit {
        /// Transaction id.
        xid: u32,
        /// Flags reserved by PostgreSQL.
        flags: u8,
        /// LSN of the commit.
        commit_lsn: Lsn,
        /// LSN just past the commit.
        end_lsn: Lsn,
        /// Commit time in microseconds since PostgreSQL's epoch.
        commit_time: i64,
    },
    /// A streamed transaction or subtransaction aborted.
    StreamAbort {
        /// Top-level transaction id.
        xid: u32,
        /// Subtransaction id, equal to `xid` for a top-level abort.
        subxid: u32,
    },
    /// A streamed transaction was prepared for two-phase commit.
    StreamPrepare {
        /// Flags reserved by PostgreSQL.
        flags: u8,
        /// LSN of the prepare.
        prepare_lsn: Lsn,
        /// LSN just past the prepare.
        end_lsn: Lsn,
        /// Prepare time in microseconds since PostgreSQL's epoch.
        prepare_time: i64,
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
    },
    /// A transaction begins the prepare phase of two-phase commit.
    BeginPrepare {
        /// LSN of the prepare.
        prepare_lsn: Lsn,
        /// LSN just past the prepare.
        end_lsn: Lsn,
        /// Prepare time in microseconds since PostgreSQL's epoch.
        prepare_time: i64,
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
    },
    /// A transaction is prepared and ready to commit.
    Prepare {
        /// Flags reserved by PostgreSQL.
        flags: u8,
        /// LSN of the prepare.
        prepare_lsn: Lsn,
        /// LSN just past the prepare.
        end_lsn: Lsn,
        /// Prepare time in microseconds since PostgreSQL's epoch.
        prepare_time: i64,
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
    },
    /// A prepared transaction committed.
    CommitPrepared {
        /// Flags reserved by PostgreSQL.
        flags: u8,
        /// LSN of the commit.
        commit_lsn: Lsn,
        /// LSN just past the commit.
        end_lsn: Lsn,
        /// Commit time in microseconds since PostgreSQL's epoch.
        commit_time: i64,
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
    },
    /// A prepared transaction rolled back.
    RollbackPrepared {
        /// Flags reserved by PostgreSQL.
        flags: u8,
        /// End LSN of the prepare.
        prepare_end_lsn: Lsn,
        /// End LSN of the rollback.
        rollback_end_lsn: Lsn,
        /// Prepare time in microseconds since PostgreSQL's epoch.
        prepare_time: i64,
        /// Rollback time in microseconds since PostgreSQL's epoch.
        rollback_time: i64,
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
    },
    /// A sequence value update (protocol version 4).
    Sequence(SequenceMessage),
}

impl PgOutputMessage {
    /// Encodes the message payload (without the `CopyData` frame).
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::TooLarge`] when the payload exceeds
    /// [`MAX_REPLICATION_MESSAGE`] and [`ReplicationError::Protocol`] for
    /// values that cannot be represented.
    pub fn encode(&self) -> Result<Vec<u8>, ReplicationError> {
        let mut out = Vec::new();
        match self {
            Self::Begin {
                final_lsn,
                commit_time,
                xid,
            } => {
                out.push(TAG_BEGIN);
                out.extend_from_slice(&(final_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&commit_time.to_be_bytes());
                out.extend_from_slice(&xid.to_be_bytes());
            }
            Self::Commit {
                flags,
                commit_lsn,
                end_lsn,
                commit_time,
            } => {
                out.push(TAG_COMMIT);
                out.push(*flags);
                out.extend_from_slice(&(commit_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&(end_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&commit_time.to_be_bytes());
            }
            Self::Origin { commit_lsn, name } => {
                out.push(TAG_ORIGIN);
                out.extend_from_slice(&(commit_lsn.as_u64() as i64).to_be_bytes());
                push_cstr(&mut out, name);
            }
            Self::Relation(relation) => {
                out.push(TAG_RELATION);
                out.extend_from_slice(&relation.relation_id.to_be_bytes());
                push_cstr(&mut out, &relation.namespace);
                push_cstr(&mut out, &relation.name);
                out.push(relation.replica_identity);
                if relation.columns.len() > MAX_TUPLE_COLUMNS {
                    return Err(ReplicationError::protocol("too many relation columns"));
                }
                out.extend_from_slice(&(relation.columns.len() as i16).to_be_bytes());
                for column in &relation.columns {
                    out.push(column.flags);
                    push_cstr(&mut out, &column.name);
                    out.extend_from_slice(&column.type_oid.to_be_bytes());
                    out.extend_from_slice(&column.type_modifier.to_be_bytes());
                }
            }
            Self::Type {
                type_oid,
                namespace,
                name,
            } => {
                out.push(TAG_TYPE);
                out.extend_from_slice(&type_oid.to_be_bytes());
                push_cstr(&mut out, namespace);
                push_cstr(&mut out, name);
            }
            Self::Insert { relation_id, new } => {
                out.push(TAG_INSERT);
                out.extend_from_slice(&relation_id.to_be_bytes());
                out.push(TUPLE_NEW);
                new.encode(&mut out)?;
            }
            Self::Update {
                relation_id,
                old,
                new,
            } => {
                out.push(TAG_UPDATE);
                out.extend_from_slice(&relation_id.to_be_bytes());
                if let Some(old) = old {
                    old.encode(&mut out)?;
                }
                out.push(TUPLE_NEW);
                new.encode(&mut out)?;
            }
            Self::Delete { relation_id, old } => {
                out.push(TAG_DELETE);
                out.extend_from_slice(&relation_id.to_be_bytes());
                old.encode(&mut out)?;
            }
            Self::Truncate {
                options,
                relation_ids,
            } => {
                out.push(TAG_TRUNCATE);
                let count = i32::try_from(relation_ids.len())
                    .map_err(|_| ReplicationError::protocol("too many truncated relations"))?;
                out.extend_from_slice(&count.to_be_bytes());
                out.push(*options);
                for relation_id in relation_ids {
                    out.extend_from_slice(&relation_id.to_be_bytes());
                }
            }
            Self::Message {
                flags,
                lsn,
                prefix,
                content,
            } => {
                out.push(TAG_MESSAGE);
                out.push(*flags);
                out.extend_from_slice(&(lsn.as_u64() as i64).to_be_bytes());
                push_cstr(&mut out, prefix);
                let len = i32::try_from(content.len())
                    .map_err(|_| ReplicationError::protocol("message content is too long"))?;
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(content);
            }
            Self::StreamStart { xid, first_segment } => {
                out.push(TAG_STREAM_START);
                out.extend_from_slice(&xid.to_be_bytes());
                out.push(u8::from(*first_segment));
            }
            Self::StreamStop => out.push(TAG_STREAM_STOP),
            Self::StreamCommit {
                xid,
                flags,
                commit_lsn,
                end_lsn,
                commit_time,
            } => {
                out.push(TAG_STREAM_COMMIT);
                out.extend_from_slice(&xid.to_be_bytes());
                out.push(*flags);
                out.extend_from_slice(&(commit_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&(end_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&commit_time.to_be_bytes());
            }
            Self::StreamAbort { xid, subxid } => {
                out.push(TAG_STREAM_ABORT);
                out.extend_from_slice(&xid.to_be_bytes());
                out.extend_from_slice(&subxid.to_be_bytes());
            }
            Self::StreamPrepare {
                flags,
                prepare_lsn,
                end_lsn,
                prepare_time,
                xid,
                gid,
            } => {
                out.push(TAG_STREAM_PREPARE);
                out.push(*flags);
                out.extend_from_slice(&(prepare_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&(end_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&prepare_time.to_be_bytes());
                out.extend_from_slice(&xid.to_be_bytes());
                push_cstr(&mut out, gid);
            }
            Self::BeginPrepare {
                prepare_lsn,
                end_lsn,
                prepare_time,
                xid,
                gid,
            } => {
                out.push(TAG_BEGIN_PREPARE);
                out.extend_from_slice(&(prepare_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&(end_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&prepare_time.to_be_bytes());
                out.extend_from_slice(&xid.to_be_bytes());
                push_cstr(&mut out, gid);
            }
            Self::Prepare {
                flags,
                prepare_lsn,
                end_lsn,
                prepare_time,
                xid,
                gid,
            } => {
                out.push(TAG_PREPARE);
                out.push(*flags);
                out.extend_from_slice(&(prepare_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&(end_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&prepare_time.to_be_bytes());
                out.extend_from_slice(&xid.to_be_bytes());
                push_cstr(&mut out, gid);
            }
            Self::CommitPrepared {
                flags,
                commit_lsn,
                end_lsn,
                commit_time,
                xid,
                gid,
            } => {
                out.push(TAG_COMMIT_PREPARED);
                out.push(*flags);
                out.extend_from_slice(&(commit_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&(end_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&commit_time.to_be_bytes());
                out.extend_from_slice(&xid.to_be_bytes());
                push_cstr(&mut out, gid);
            }
            Self::RollbackPrepared {
                flags,
                prepare_end_lsn,
                rollback_end_lsn,
                prepare_time,
                rollback_time,
                xid,
                gid,
            } => {
                out.push(TAG_ROLLBACK_PREPARED);
                out.push(*flags);
                out.extend_from_slice(&(prepare_end_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&(rollback_end_lsn.as_u64() as i64).to_be_bytes());
                out.extend_from_slice(&prepare_time.to_be_bytes());
                out.extend_from_slice(&rollback_time.to_be_bytes());
                out.extend_from_slice(&xid.to_be_bytes());
                push_cstr(&mut out, gid);
            }
            Self::Sequence(sequence) => {
                out.push(TAG_SEQUENCE);
                out.extend_from_slice(&sequence.sequence_id.to_be_bytes());
                out.push(sequence.transaction_state);
                out.extend_from_slice(&sequence.last_value.to_be_bytes());
                out.extend_from_slice(&sequence.increment.to_be_bytes());
                out.extend_from_slice(&sequence.max_value.to_be_bytes());
                out.extend_from_slice(&sequence.min_value.to_be_bytes());
                out.extend_from_slice(&sequence.cache.to_be_bytes());
            }
        }
        if out.len() > MAX_REPLICATION_MESSAGE {
            return Err(ReplicationError::TooLarge {
                len: out.len(),
                max: MAX_REPLICATION_MESSAGE,
            });
        }
        Ok(out)
    }

    /// Decodes exactly one message payload.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::TooLarge`] for payloads over the limit and
    /// [`ReplicationError::Protocol`] for malformed messages or trailing bytes.
    pub fn decode(payload: &[u8]) -> Result<Self, ReplicationError> {
        let (message, consumed) = Self::decode_prefix(payload)?;
        if consumed != payload.len() {
            return Err(ReplicationError::protocol(
                "trailing bytes in pgoutput message",
            ));
        }
        Ok(message)
    }

    /// Decodes the first message and reports how many bytes it used.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::TooLarge`] for payloads over the limit and
    /// [`ReplicationError::Protocol`] for malformed messages.
    pub fn decode_prefix(payload: &[u8]) -> Result<(Self, usize), ReplicationError> {
        if payload.len() > MAX_REPLICATION_MESSAGE {
            return Err(ReplicationError::TooLarge {
                len: payload.len(),
                max: MAX_REPLICATION_MESSAGE,
            });
        }
        let mut cursor = Cursor::new(payload);
        let tag = cursor.u8()?;
        let message = match tag {
            TAG_BEGIN => Self::Begin {
                final_lsn: Lsn::new(cursor.i64()? as u64),
                commit_time: cursor.i64()?,
                xid: cursor.u32()?,
            },
            TAG_COMMIT => Self::Commit {
                flags: cursor.u8()?,
                commit_lsn: Lsn::new(cursor.i64()? as u64),
                end_lsn: Lsn::new(cursor.i64()? as u64),
                commit_time: cursor.i64()?,
            },
            TAG_ORIGIN => Self::Origin {
                commit_lsn: Lsn::new(cursor.i64()? as u64),
                name: cursor.cstr()?.to_owned(),
            },
            TAG_RELATION => {
                let relation_id = cursor.u32()?;
                let namespace = cursor.cstr()?.to_owned();
                let name = cursor.cstr()?.to_owned();
                let replica_identity = cursor.u8()?;
                let count = cursor.i16()?;
                if count < 0 {
                    return Err(ReplicationError::protocol("negative relation column count"));
                }
                let count = count as usize;
                if count > MAX_TUPLE_COLUMNS {
                    return Err(ReplicationError::protocol("too many relation columns"));
                }
                let mut columns = Vec::with_capacity(count);
                for _ in 0..count {
                    columns.push(RelationColumn {
                        flags: cursor.u8()?,
                        name: cursor.cstr()?.to_owned(),
                        type_oid: cursor.u32()?,
                        type_modifier: cursor.i32()?,
                    });
                }
                Self::Relation(RelationMessage {
                    relation_id,
                    namespace,
                    name,
                    replica_identity,
                    columns,
                })
            }
            TAG_TYPE => Self::Type {
                type_oid: cursor.u32()?,
                namespace: cursor.cstr()?.to_owned(),
                name: cursor.cstr()?.to_owned(),
            },
            TAG_INSERT => {
                let relation_id = cursor.u32()?;
                expect_marker(&mut cursor, TUPLE_NEW)?;
                Self::Insert {
                    relation_id,
                    new: TupleData::decode(&mut cursor)?,
                }
            }
            TAG_UPDATE => {
                let relation_id = cursor.u32()?;
                let old = match cursor.peek() {
                    Some(TUPLE_KEY) | Some(TUPLE_OLD) => Some(decode_old_tuple(&mut cursor)?),
                    _ => None,
                };
                expect_marker(&mut cursor, TUPLE_NEW)?;
                Self::Update {
                    relation_id,
                    old,
                    new: TupleData::decode(&mut cursor)?,
                }
            }
            TAG_DELETE => {
                let relation_id = cursor.u32()?;
                Self::Delete {
                    relation_id,
                    old: decode_old_tuple(&mut cursor)?,
                }
            }
            TAG_TRUNCATE => {
                let count = cursor.i32()?;
                if count < 0 {
                    return Err(ReplicationError::protocol(
                        "negative truncate relation count",
                    ));
                }
                if count as usize > cursor.remaining() / 4 {
                    return Err(ReplicationError::protocol(
                        "truncate relation count exceeds the payload",
                    ));
                }
                let options = cursor.u8()?;
                let mut relation_ids = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    relation_ids.push(cursor.u32()?);
                }
                Self::Truncate {
                    options,
                    relation_ids,
                }
            }
            TAG_MESSAGE => {
                let flags = cursor.u8()?;
                let lsn = Lsn::new(cursor.i64()? as u64);
                let prefix = cursor.cstr()?.to_owned();
                let len = cursor.i32()?;
                if len < 0 {
                    return Err(ReplicationError::protocol("negative message length"));
                }
                let content = cursor.take(len as usize)?.to_vec();
                Self::Message {
                    flags,
                    lsn,
                    prefix,
                    content,
                }
            }
            TAG_STREAM_START => Self::StreamStart {
                xid: cursor.u32()?,
                first_segment: cursor.u8()? != 0,
            },
            TAG_STREAM_STOP => Self::StreamStop,
            TAG_STREAM_COMMIT => Self::StreamCommit {
                xid: cursor.u32()?,
                flags: cursor.u8()?,
                commit_lsn: Lsn::new(cursor.i64()? as u64),
                end_lsn: Lsn::new(cursor.i64()? as u64),
                commit_time: cursor.i64()?,
            },
            TAG_STREAM_ABORT => Self::StreamAbort {
                xid: cursor.u32()?,
                subxid: cursor.u32()?,
            },
            TAG_STREAM_PREPARE => Self::StreamPrepare {
                flags: cursor.u8()?,
                prepare_lsn: Lsn::new(cursor.i64()? as u64),
                end_lsn: Lsn::new(cursor.i64()? as u64),
                prepare_time: cursor.i64()?,
                xid: cursor.u32()?,
                gid: cursor.cstr()?.to_owned(),
            },
            TAG_BEGIN_PREPARE => Self::BeginPrepare {
                prepare_lsn: Lsn::new(cursor.i64()? as u64),
                end_lsn: Lsn::new(cursor.i64()? as u64),
                prepare_time: cursor.i64()?,
                xid: cursor.u32()?,
                gid: cursor.cstr()?.to_owned(),
            },
            TAG_PREPARE => Self::Prepare {
                flags: cursor.u8()?,
                prepare_lsn: Lsn::new(cursor.i64()? as u64),
                end_lsn: Lsn::new(cursor.i64()? as u64),
                prepare_time: cursor.i64()?,
                xid: cursor.u32()?,
                gid: cursor.cstr()?.to_owned(),
            },
            TAG_COMMIT_PREPARED => Self::CommitPrepared {
                flags: cursor.u8()?,
                commit_lsn: Lsn::new(cursor.i64()? as u64),
                end_lsn: Lsn::new(cursor.i64()? as u64),
                commit_time: cursor.i64()?,
                xid: cursor.u32()?,
                gid: cursor.cstr()?.to_owned(),
            },
            TAG_ROLLBACK_PREPARED => Self::RollbackPrepared {
                flags: cursor.u8()?,
                prepare_end_lsn: Lsn::new(cursor.i64()? as u64),
                rollback_end_lsn: Lsn::new(cursor.i64()? as u64),
                prepare_time: cursor.i64()?,
                rollback_time: cursor.i64()?,
                xid: cursor.u32()?,
                gid: cursor.cstr()?.to_owned(),
            },
            TAG_SEQUENCE => Self::Sequence(SequenceMessage {
                sequence_id: cursor.u32()?,
                transaction_state: cursor.u8()?,
                last_value: cursor.i64()?,
                increment: cursor.i64()?,
                max_value: cursor.i64()?,
                min_value: cursor.i64()?,
                cache: cursor.i64()?,
            }),
            other => {
                return Err(ReplicationError::protocol(format!(
                    "unknown pgoutput message tag {:?}",
                    other as char
                )));
            }
        };
        let consumed = payload.len() - cursor.remaining();
        Ok((message, consumed))
    }

    /// Decodes every concatenated message in a payload.
    ///
    /// This is the shape carried by one logical `XLogData` message, which may
    /// hold several `pgoutput` messages back to back.
    ///
    /// # Errors
    ///
    /// Propagates the errors of [`PgOutputMessage::decode_prefix`].
    pub fn decode_many(payload: &[u8]) -> Result<Vec<Self>, ReplicationError> {
        let mut messages = Vec::new();
        let mut offset = 0usize;
        while offset < payload.len() {
            let (message, consumed) = Self::decode_prefix(&payload[offset..])?;
            if consumed == 0 {
                return Err(ReplicationError::protocol("empty pgoutput message"));
            }
            offset += consumed;
            messages.push(message);
        }
        Ok(messages)
    }

    /// Encodes the message inside a `CopyData` frame.
    ///
    /// # Errors
    ///
    /// Same as [`PgOutputMessage::encode`].
    pub fn encode_framed(&self) -> Result<Vec<u8>, ReplicationError> {
        let payload = self.encode()?;
        let len = i32::try_from(payload.len() + 4)
            .map_err(|_| ReplicationError::protocol("frame length does not fit in i32"))?;
        let mut out = Vec::with_capacity(payload.len() + 5);
        out.push(b'd');
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// Reads one `CopyData` frame and decodes the `pgoutput` message inside.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::TooLarge`] when the frame length exceeds
    /// [`MAX_REPLICATION_MESSAGE`], [`ReplicationError::Protocol`] for a
    /// non-`CopyData` tag or malformed payload, and I/O errors on truncation.
    pub fn decode_framed<R: Read>(reader: &mut R) -> Result<Self, ReplicationError> {
        let mut tag = [0u8; 1];
        reader.read_exact(&mut tag)?;
        if tag[0] != b'd' {
            return Err(ReplicationError::protocol(format!(
                "expected CopyData, got tag {:?}",
                tag[0] as char
            )));
        }
        let mut length_bytes = [0u8; 4];
        reader.read_exact(&mut length_bytes)?;
        let claimed = i32::from_be_bytes(length_bytes);
        if claimed < 4 {
            return Err(ReplicationError::protocol(
                "CopyData length is smaller than 4",
            ));
        }
        let claimed = claimed as usize;
        if claimed > MAX_REPLICATION_MESSAGE {
            return Err(ReplicationError::TooLarge {
                len: claimed,
                max: MAX_REPLICATION_MESSAGE,
            });
        }
        let mut payload = vec![0u8; claimed - 4];
        reader.read_exact(&mut payload)?;
        Self::decode(&payload)
    }
}

fn decode_old_tuple(cursor: &mut Cursor<'_>) -> Result<OldTuple, ReplicationError> {
    match cursor.u8()? {
        TUPLE_KEY => Ok(OldTuple::Key(TupleData::decode(cursor)?)),
        TUPLE_OLD => Ok(OldTuple::Old(TupleData::decode(cursor)?)),
        other => Err(ReplicationError::protocol(format!(
            "expected an old tuple marker, got {:?}",
            other as char
        ))),
    }
}

fn expect_marker(cursor: &mut Cursor<'_>, expected: u8) -> Result<(), ReplicationError> {
    let found = cursor.u8()?;
    if found == expected {
        Ok(())
    } else {
        Err(ReplicationError::protocol(format!(
            "expected tuple marker {:?}, got {:?}",
            expected as char, found as char
        )))
    }
}

fn push_cstr(out: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    out.extend_from_slice(&bytes[..end]);
    out.push(0);
}

struct Cursor<'a> {
    data: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ReplicationError> {
        if self.data.len() < len {
            return Err(ReplicationError::protocol("truncated pgoutput payload"));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    fn peek(&self) -> Option<u8> {
        self.data.first().copied()
    }

    fn remaining(&self) -> usize {
        self.data.len()
    }

    fn u8(&mut self) -> Result<u8, ReplicationError> {
        Ok(self.take(1)?[0])
    }

    fn i16(&mut self) -> Result<i16, ReplicationError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| ReplicationError::protocol("truncated i16"))?;
        Ok(i16::from_be_bytes(bytes))
    }

    fn u32(&mut self) -> Result<u32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::protocol("truncated u32"))?;
        Ok(u32::from_be_bytes(bytes))
    }

    fn i32(&mut self) -> Result<i32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::protocol("truncated i32"))?;
        Ok(i32::from_be_bytes(bytes))
    }

    fn i64(&mut self) -> Result<i64, ReplicationError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| ReplicationError::protocol("truncated i64"))?;
        Ok(i64::from_be_bytes(bytes))
    }

    fn cstr(&mut self) -> Result<&'a str, ReplicationError> {
        let bytes: &[u8] = self.data;
        let end = bytes
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| ReplicationError::protocol("unterminated pgoutput string"))?;
        let text = std::str::from_utf8(&bytes[..end])
            .map_err(|_| ReplicationError::protocol("pgoutput string is not UTF-8"))?;
        self.data = &bytes[end + 1..];
        Ok(text)
    }

    #[cfg(test)]
    fn finish(&self) -> Result<(), ReplicationError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(ReplicationError::protocol(
                "trailing bytes in pgoutput message",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_TUPLE_COLUMNS, OldTuple, PgOutputMessage, RelationColumn, RelationMessage,
        SequenceMessage, TupleColumn, TupleData,
    };
    use crate::error::ReplicationError;
    use crate::protocol::MAX_REPLICATION_MESSAGE;
    use rusty_wal::Lsn;

    fn relation() -> RelationMessage {
        RelationMessage {
            relation_id: 16_384,
            namespace: "public".to_owned(),
            name: "items".to_owned(),
            replica_identity: b'd',
            columns: vec![
                RelationColumn {
                    flags: 1,
                    name: "id".to_owned(),
                    type_oid: 23,
                    type_modifier: -1,
                },
                RelationColumn {
                    flags: 0,
                    name: "name".to_owned(),
                    type_oid: 25,
                    type_modifier: -1,
                },
            ],
        }
    }

    fn tuple() -> TupleData {
        TupleData::new(vec![
            TupleColumn::Text(b"1".to_vec()),
            TupleColumn::Text(b"widget".to_vec()),
        ])
    }

    fn roundtrip(message: PgOutputMessage) {
        let encoded = message.encode().unwrap();
        let decoded = PgOutputMessage::decode(&encoded).unwrap();
        assert_eq!(decoded, message);
        let framed = message.encode_framed().unwrap();
        assert_eq!(
            PgOutputMessage::decode_framed(&mut framed.as_slice()).unwrap(),
            message
        );
    }

    #[test]
    fn begin_roundtrip() {
        roundtrip(PgOutputMessage::Begin {
            final_lsn: Lsn::new(0x1000),
            commit_time: 123,
            xid: 42,
        });
    }

    #[test]
    fn commit_roundtrip() {
        roundtrip(PgOutputMessage::Commit {
            flags: 0,
            commit_lsn: Lsn::new(0x2000),
            end_lsn: Lsn::new(0x2040),
            commit_time: 456,
        });
    }

    #[test]
    fn origin_roundtrip() {
        roundtrip(PgOutputMessage::Origin {
            commit_lsn: Lsn::new(0x3000),
            name: "upstream".to_owned(),
        });
    }

    #[test]
    fn relation_roundtrip() {
        roundtrip(PgOutputMessage::Relation(relation()));
    }

    #[test]
    fn type_roundtrip() {
        roundtrip(PgOutputMessage::Type {
            type_oid: 23,
            namespace: "pg_catalog".to_owned(),
            name: "int4".to_owned(),
        });
    }

    #[test]
    fn insert_roundtrip() {
        roundtrip(PgOutputMessage::Insert {
            relation_id: 16_384,
            new: tuple(),
        });
    }

    #[test]
    fn update_roundtrips_with_and_without_old_tuples() {
        roundtrip(PgOutputMessage::Update {
            relation_id: 16_384,
            old: None,
            new: tuple(),
        });
        roundtrip(PgOutputMessage::Update {
            relation_id: 16_384,
            old: Some(OldTuple::Key(tuple())),
            new: tuple(),
        });
        roundtrip(PgOutputMessage::Update {
            relation_id: 16_384,
            old: Some(OldTuple::Old(tuple())),
            new: tuple(),
        });
    }

    #[test]
    fn delete_roundtrip() {
        roundtrip(PgOutputMessage::Delete {
            relation_id: 16_384,
            old: OldTuple::Key(tuple()),
        });
        roundtrip(PgOutputMessage::Delete {
            relation_id: 16_384,
            old: OldTuple::Old(tuple()),
        });
    }

    #[test]
    fn truncate_roundtrip() {
        roundtrip(PgOutputMessage::Truncate {
            options: 3,
            relation_ids: vec![16_384, 16_385],
        });
    }

    #[test]
    fn message_roundtrip() {
        roundtrip(PgOutputMessage::Message {
            flags: 1,
            lsn: Lsn::new(0x4000),
            prefix: "audit".to_owned(),
            content: b"hello".to_vec(),
        });
    }

    #[test]
    fn tuple_roundtrips_every_column_kind() {
        let tuple = TupleData::new(vec![
            TupleColumn::Null,
            TupleColumn::UnchangedToast,
            TupleColumn::Text(b"text".to_vec()),
            TupleColumn::Binary(vec![0, 1, 2]),
        ]);
        let mut out = Vec::new();
        tuple.encode(&mut out).unwrap();
        let mut cursor = super::Cursor::new(&out);
        assert_eq!(TupleData::decode(&mut cursor).unwrap(), tuple);
        cursor.finish().unwrap();
    }

    #[test]
    fn concatenated_messages_are_split() {
        let messages = [
            PgOutputMessage::Begin {
                final_lsn: Lsn::new(1),
                commit_time: 2,
                xid: 3,
            },
            PgOutputMessage::Relation(relation()),
            PgOutputMessage::Commit {
                flags: 0,
                commit_lsn: Lsn::new(4),
                end_lsn: Lsn::new(5),
                commit_time: 6,
            },
        ];
        let mut payload = Vec::new();
        for message in &messages {
            payload.extend_from_slice(&message.encode().unwrap());
        }
        assert_eq!(PgOutputMessage::decode_many(&payload).unwrap(), messages);
        assert!(PgOutputMessage::decode(&payload).is_err());
    }

    #[test]
    fn streaming_two_phase_and_sequence_messages_roundtrip() {
        for message in [
            PgOutputMessage::StreamStart {
                xid: 1,
                first_segment: true,
            },
            PgOutputMessage::StreamStop,
            PgOutputMessage::StreamCommit {
                xid: 1,
                flags: 0,
                commit_lsn: Lsn::new(2),
                end_lsn: Lsn::new(3),
                commit_time: 4,
            },
            PgOutputMessage::StreamAbort { xid: 1, subxid: 2 },
            PgOutputMessage::StreamPrepare {
                flags: 0,
                prepare_lsn: Lsn::new(5),
                end_lsn: Lsn::new(6),
                prepare_time: 7,
                xid: 1,
                gid: "g".to_owned(),
            },
            PgOutputMessage::BeginPrepare {
                prepare_lsn: Lsn::new(8),
                end_lsn: Lsn::new(9),
                prepare_time: 10,
                xid: 1,
                gid: "g".to_owned(),
            },
            PgOutputMessage::Prepare {
                flags: 0,
                prepare_lsn: Lsn::new(11),
                end_lsn: Lsn::new(12),
                prepare_time: 13,
                xid: 1,
                gid: "g".to_owned(),
            },
            PgOutputMessage::CommitPrepared {
                flags: 0,
                commit_lsn: Lsn::new(14),
                end_lsn: Lsn::new(15),
                commit_time: 16,
                xid: 1,
                gid: "g".to_owned(),
            },
            PgOutputMessage::RollbackPrepared {
                flags: 0,
                prepare_end_lsn: Lsn::new(17),
                rollback_end_lsn: Lsn::new(18),
                prepare_time: 19,
                rollback_time: 20,
                xid: 1,
                gid: "g".to_owned(),
            },
            PgOutputMessage::Sequence(SequenceMessage {
                sequence_id: 42,
                transaction_state: 1,
                last_value: 100,
                increment: 1,
                max_value: i64::MAX,
                min_value: 1,
                cache: 10,
            }),
        ] {
            roundtrip(message);
        }
    }

    #[test]
    fn malformed_stream_and_sequence_messages_are_rejected() {
        let cases: Vec<Vec<u8>> = vec![
            // Stream Start without a first-segment byte.
            vec![b'S', 0, 0, 0, 1],
            // Stream Abort with trailing bytes.
            vec![b'A', 0, 0, 0, 1, 0, 0, 0, 1, 0],
            // Prepare without a GID terminator.
            vec![
                b'P', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
            ],
            // Sequence with a truncated value.
            vec![b'q', 0, 0, 0, 1, 0, 0, 0, 0],
        ];
        for bytes in cases {
            let result = PgOutputMessage::decode(&bytes);
            assert!(
                matches!(result, Err(ReplicationError::Protocol(_))),
                "expected protocol error for {bytes:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn malformed_messages_are_rejected() {
        let cases: Vec<Vec<u8>> = vec![
            // Truncated Begin.
            vec![b'B', 0, 0],
            // Unknown tag.
            vec![b'?'],
            // Insert with a bad tuple marker.
            vec![b'I', 0, 0, 0, 1, b'X'],
            // Tuple column with a negative length.
            vec![b'I', 0, 0, 0, 1, b'N', 0, 1, b't', 0xff, 0xff, 0xff, 0xff],
            // Update without the new tuple marker.
            vec![b'U', 0, 0, 0, 1, b'K', 0, 0],
            // Delete without an old tuple.
            vec![b'D', 0, 0, 0, 1],
            // Truncate with a negative relation count.
            vec![b'T', 0xff, 0xff, 0xff, 0xff, 0],
            // Message with a negative content length.
            vec![
                b'M', 0, 0, 0, 0, 0, 0, 0, 0, 0, b'p', 0, 0xff, 0xff, 0xff, 0xff,
            ],
            // Trailing bytes after a complete Begin.
            {
                let mut bytes = PgOutputMessage::Begin {
                    final_lsn: Lsn::ZERO,
                    commit_time: 0,
                    xid: 1,
                }
                .encode()
                .unwrap();
                bytes.push(0);
                bytes
            },
        ];
        for bytes in cases {
            let result = PgOutputMessage::decode(&bytes);
            assert!(
                matches!(result, Err(ReplicationError::Protocol(_))),
                "expected protocol error for {bytes:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn oversized_messages_are_rejected() {
        let payload = vec![0u8; MAX_REPLICATION_MESSAGE + 1];
        assert!(matches!(
            PgOutputMessage::decode(&payload),
            Err(ReplicationError::TooLarge { .. })
        ));
        let mut framed = vec![b'd'];
        framed.extend_from_slice(&((MAX_REPLICATION_MESSAGE + 1) as i32).to_be_bytes());
        assert!(matches!(
            PgOutputMessage::decode_framed(&mut framed.as_slice()),
            Err(ReplicationError::TooLarge { .. })
        ));
        let mut wrong_tag = vec![b'x'];
        wrong_tag.extend_from_slice(&4i32.to_be_bytes());
        assert!(matches!(
            PgOutputMessage::decode_framed(&mut wrong_tag.as_slice()),
            Err(ReplicationError::Protocol(_))
        ));
    }

    #[test]
    fn too_many_tuple_columns_are_rejected() {
        let mut out = Vec::new();
        out.extend_from_slice(&((MAX_TUPLE_COLUMNS + 1) as i16).to_be_bytes());
        let mut cursor = super::Cursor::new(&out);
        assert!(TupleData::decode(&mut cursor).is_err());
    }
}
