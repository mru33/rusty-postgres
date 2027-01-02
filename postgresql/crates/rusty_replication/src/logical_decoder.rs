//! Logical decoding: turning WAL into ordered, committed change sets.
//!
//! A [`LogicalDecoder`] scans WAL records from a slot's `restart_lsn`.  Heap
//! tuple records ([`rusty_heap::HEAP_RMID`]) become row changes, while
//! transaction-control records ([`LOGICAL_RMID`]) delimit transactions,
//! subtransactions, origins, catalog updates and logical messages.  Changes are
//! buffered by top-level transaction id and released in commit order: aborted
//! transactions and aborted subtransactions are discarded.
//!
//! Relations are cached in a [`RelationCache`].  A catalog change invalidates
//! the whole cache so no stale schema can be used for later rows.
//!
//! The heap WAL record does not carry a relation OID, so the most recent
//! [`LogicalRecord::Relation`] record names the relation for following heap
//! records.  This is the decoding contract between the WAL producer and this
//! decoder.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use rusty_heap::{HEAP_RMID, HeapError, HeapRecord, HeapRecordKind, decode_tuple};
use rusty_types::Datum;
use rusty_wal::{Lsn, TimelineId, WalReader, WalRecord};

use crate::error::ReplicationError;
use crate::publication::{ChangeOp, Publication};

/// Resource-manager id used by logical decoding control records.
pub const LOGICAL_RMID: u8 = 240;

/// First relation OID that denotes a user relation rather than a catalog.
pub const FIRST_NORMAL_RELATION_OID: u32 = 16_384;

const LOGICAL_MAGIC: u16 = 0x4C57;
const LOGICAL_VERSION: u8 = 1;
const MAX_LOGICAL_STRING: usize = 1024 * 1024;
const MAX_LOGICAL_COLUMNS: usize = 1600;
const MAX_SUBXACT_DEPTH: usize = 64;

const KIND_BEGIN: u8 = 1;
const KIND_COMMIT: u8 = 2;
const KIND_ABORT: u8 = 3;
const KIND_SUBTRANSACTION: u8 = 4;
const KIND_SUBCOMMIT: u8 = 5;
const KIND_SUBABORT: u8 = 6;
const KIND_ORIGIN: u8 = 7;
const KIND_RELATION: u8 = 8;
const KIND_TYPE: u8 = 9;
const KIND_MESSAGE: u8 = 10;
const KIND_TRUNCATE: u8 = 11;
const KIND_CATALOG_CHANGE: u8 = 12;
const KIND_PREPARE: u8 = 13;
const KIND_COMMIT_PREPARED: u8 = 14;
const KIND_ROLLBACK_PREPARED: u8 = 15;
const KIND_SUBPREPARE: u8 = 16;
const KIND_ROLLBACK_TO_SAVEPOINT: u8 = 17;

/// One column of a decoded tuple.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnValue {
    /// Column name from the relation metadata, or a positional fallback.
    pub name: String,
    /// Text-format value; `None` is SQL `NULL`.
    pub value: Option<String>,
}

impl ColumnValue {
    /// Creates a column value.
    pub fn new(name: impl Into<String>, value: Option<String>) -> Self {
        Self {
            name: name.into(),
            value,
        }
    }
}

/// A decoded row change or logical message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// A new row.
    Insert {
        /// Relation OID.
        relation_id: u32,
        /// New tuple.
        tuple: Vec<ColumnValue>,
    },
    /// An updated row.
    Update {
        /// Relation OID.
        relation_id: u32,
        /// Old tuple when it could be reconstructed.
        old: Option<Vec<ColumnValue>>,
        /// New tuple.
        new: Vec<ColumnValue>,
    },
    /// A deleted row.
    Delete {
        /// Relation OID.
        relation_id: u32,
        /// Old tuple.
        old: Vec<ColumnValue>,
    },
    /// Relations truncated in one operation.
    Truncate {
        /// Truncated relation OIDs.
        relation_ids: Vec<u32>,
    },
    /// A logical message.
    Message {
        /// Message prefix.
        prefix: String,
        /// Message contents.
        content: Vec<u8>,
    },
}

/// A committed transaction with its changes in commit order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    /// Transaction id.
    pub xid: u32,
    /// LSN of the first record buffered for the transaction.
    pub begin_lsn: Lsn,
    /// LSN of the commit record.
    pub commit_lsn: Lsn,
    /// LSN just past the commit record.
    pub end_lsn: Lsn,
    /// Commit time in microseconds since PostgreSQL's epoch.
    pub commit_time: i64,
    /// Replication origin name, if any.
    pub origin: Option<String>,
    /// Changes that survived filtering.
    pub changes: Vec<Change>,
}

/// One column of a relation definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnInfo {
    /// Column name.
    pub name: String,
    /// Data type OID.
    pub type_oid: u32,
    /// Type modifier, or `-1`.
    pub type_modifier: i32,
    /// Column flags.
    pub flags: u8,
}

/// Relation metadata used to decode tuples and filter publications.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationInfo {
    /// Relation OID.
    pub relation_id: u32,
    /// Schema name.
    pub namespace: String,
    /// Relation name.
    pub name: String,
    /// Replica identity setting.
    pub replica_identity: u8,
    /// Columns in table order.
    pub columns: Vec<ColumnInfo>,
}

impl RelationInfo {
    /// Creates a relation with the given columns.
    pub fn new(
        relation_id: u32,
        namespace: impl Into<String>,
        name: impl Into<String>,
        columns: Vec<ColumnInfo>,
    ) -> Self {
        Self {
            relation_id,
            namespace: namespace.into(),
            name: name.into(),
            replica_identity: b'd',
            columns,
        }
    }

    /// Index of a column by name.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column.name == name)
    }

    /// Column names in table order.
    pub fn column_names(&self) -> Vec<String> {
        self.columns
            .iter()
            .map(|column| column.name.clone())
            .collect()
    }
}

/// Cached relation definitions with a generation counter.
#[derive(Clone, Debug, Default)]
pub struct RelationCache {
    relations: HashMap<u32, RelationInfo>,
    generation: u64,
    invalidations: u64,
}

impl RelationCache {
    /// Creates an empty cache at generation zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a cached relation.
    pub fn get(&self, relation_id: u32) -> Option<&RelationInfo> {
        self.relations.get(&relation_id)
    }

    /// Inserts or replaces a relation.
    pub fn insert(&mut self, relation: RelationInfo) {
        self.relations.insert(relation.relation_id, relation);
    }

    /// Removes a relation.
    pub fn remove(&mut self, relation_id: u32) -> Option<RelationInfo> {
        self.relations.remove(&relation_id)
    }

    /// Drops every cached relation and bumps the generation.
    ///
    /// Called when a catalog change makes previously seen schemas stale.
    pub fn invalidate_all(&mut self) {
        self.relations.clear();
        self.generation += 1;
        self.invalidations += 1;
    }

    /// Current cache generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Number of invalidations so far.
    pub fn invalidations(&self) -> u64 {
        self.invalidations
    }

    /// Number of cached relations.
    pub fn len(&self) -> usize {
        self.relations.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.relations.is_empty()
    }
}

/// A data type definition seen in the WAL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeInfo {
    /// Type OID.
    pub type_oid: u32,
    /// Schema name.
    pub namespace: String,
    /// Type name.
    pub name: String,
}

/// A transaction-control or metadata record written to WAL for decoding.
///
/// These records use [`LOGICAL_RMID`] and are the decoding contract between
/// the WAL producer and [`LogicalDecoder`].  They are intentionally small and
/// self-describing so a damaged payload is rejected rather than misinterpreted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogicalRecord {
    /// A transaction started.
    Begin {
        /// Transaction id.
        xid: u32,
        /// Commit time in microseconds since PostgreSQL's epoch.
        commit_time: i64,
    },
    /// A transaction committed.
    Commit {
        /// Transaction id.
        xid: u32,
        /// LSN of the commit record.
        commit_lsn: Lsn,
        /// LSN just past the commit record.
        end_lsn: Lsn,
        /// Commit time in microseconds since PostgreSQL's epoch.
        commit_time: i64,
    },
    /// A transaction aborted.
    Abort {
        /// Transaction id.
        xid: u32,
    },
    /// A subtransaction started, mapping `subxid` to its parent `xid`.
    Subtransaction {
        /// Parent transaction id.
        xid: u32,
        /// Subtransaction id.
        subxid: u32,
    },
    /// A subtransaction committed (its changes wait for the top-level commit).
    Subcommit {
        /// Subtransaction id.
        subxid: u32,
    },
    /// A subtransaction aborted; its changes must be discarded.
    Subabort {
        /// Subtransaction id.
        subxid: u32,
    },
    /// A replication origin produced the following changes.
    Origin {
        /// Origin name.
        name: String,
    },
    /// A relation definition was (re)published.
    Relation(RelationInfo),
    /// A data type definition was published.
    Type {
        /// Type OID.
        type_oid: u32,
        /// Schema name.
        namespace: String,
        /// Type name.
        name: String,
    },
    /// A logical message.
    Message {
        /// Transaction id the message belongs to.
        xid: u32,
        /// Message prefix.
        prefix: String,
        /// Message contents.
        content: Vec<u8>,
    },
    /// Relations were truncated.
    Truncate {
        /// Transaction id the operation belongs to.
        xid: u32,
        /// Truncated relation OIDs.
        relation_ids: Vec<u32>,
    },
    /// A catalog change that invalidates cached relation metadata.
    CatalogChange {
        /// Relation OID that changed.
        relation_id: u32,
    },
    /// A transaction was prepared for two-phase commit.
    Prepare {
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
        /// LSN of the prepare.
        prepare_lsn: Lsn,
        /// LSN just past the prepare.
        end_lsn: Lsn,
        /// Prepare time in microseconds since PostgreSQL's epoch.
        prepare_time: i64,
    },
    /// A prepared transaction committed.
    CommitPrepared {
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
        /// LSN of the commit.
        commit_lsn: Lsn,
        /// LSN just past the commit.
        end_lsn: Lsn,
        /// Commit time in microseconds since PostgreSQL's epoch.
        commit_time: i64,
    },
    /// A prepared transaction rolled back.
    RollbackPrepared {
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
        /// End LSN of the prepare.
        prepare_end_lsn: Lsn,
        /// End LSN of the rollback.
        rollback_end_lsn: Lsn,
        /// Prepare time in microseconds since PostgreSQL's epoch.
        prepare_time: i64,
        /// Rollback time in microseconds since PostgreSQL's epoch.
        rollback_time: i64,
    },
    /// A subtransaction was prepared, promoting it to a prepared xid.
    Subprepare {
        /// Parent transaction id.
        xid: u32,
        /// Subtransaction id being prepared.
        subxid: u32,
        /// Global transaction identifier.
        gid: String,
    },
    /// Rollback to a savepoint: discard one subtransaction.
    RollbackToSavepoint {
        /// Subtransaction id to discard.
        subxid: u32,
    },
}

impl LogicalRecord {
    /// The byte that identifies this record kind in the WAL `info` field.
    pub fn kind(&self) -> u8 {
        match self {
            Self::Begin { .. } => KIND_BEGIN,
            Self::Commit { .. } => KIND_COMMIT,
            Self::Abort { .. } => KIND_ABORT,
            Self::Subtransaction { .. } => KIND_SUBTRANSACTION,
            Self::Subcommit { .. } => KIND_SUBCOMMIT,
            Self::Subabort { .. } => KIND_SUBABORT,
            Self::Origin { .. } => KIND_ORIGIN,
            Self::Relation(_) => KIND_RELATION,
            Self::Type { .. } => KIND_TYPE,
            Self::Message { .. } => KIND_MESSAGE,
            Self::Truncate { .. } => KIND_TRUNCATE,
            Self::CatalogChange { .. } => KIND_CATALOG_CHANGE,
            Self::Prepare { .. } => KIND_PREPARE,
            Self::CommitPrepared { .. } => KIND_COMMIT_PREPARED,
            Self::RollbackPrepared { .. } => KIND_ROLLBACK_PREPARED,
            Self::Subprepare { .. } => KIND_SUBPREPARE,
            Self::RollbackToSavepoint { .. } => KIND_ROLLBACK_TO_SAVEPOINT,
        }
    }

    /// The transaction id carried by this record, if any.
    pub fn xid(&self) -> Option<u32> {
        match self {
            Self::Begin { xid, .. }
            | Self::Commit { xid, .. }
            | Self::Abort { xid }
            | Self::Subtransaction { xid, .. }
            | Self::Message { xid, .. }
            | Self::Truncate { xid, .. } => Some(*xid),
            Self::Subcommit { subxid } | Self::Subabort { subxid } => Some(*subxid),
            Self::Prepare { xid, .. }
            | Self::CommitPrepared { xid, .. }
            | Self::RollbackPrepared { xid, .. }
            | Self::Subprepare { xid, .. } => Some(*xid),
            Self::RollbackToSavepoint { subxid } => Some(*subxid),
            Self::Origin { .. }
            | Self::Relation(_)
            | Self::Type { .. }
            | Self::CatalogChange { .. } => None,
        }
    }

    /// Encodes the record payload.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Protocol`] when a string or column count is
    /// too large to represent.
    pub fn encode(&self) -> Result<Vec<u8>, ReplicationError> {
        let mut out = Vec::new();
        out.extend_from_slice(&LOGICAL_MAGIC.to_le_bytes());
        out.push(LOGICAL_VERSION);
        out.push(self.kind());
        match self {
            Self::Begin { xid, commit_time } => {
                out.extend_from_slice(&xid.to_le_bytes());
                out.extend_from_slice(&commit_time.to_le_bytes());
            }
            Self::Commit {
                xid,
                commit_lsn,
                end_lsn,
                commit_time,
            } => {
                out.extend_from_slice(&xid.to_le_bytes());
                out.extend_from_slice(&commit_lsn.as_u64().to_le_bytes());
                out.extend_from_slice(&end_lsn.as_u64().to_le_bytes());
                out.extend_from_slice(&commit_time.to_le_bytes());
            }
            Self::Abort { xid } => out.extend_from_slice(&xid.to_le_bytes()),
            Self::Subtransaction { xid, subxid } => {
                out.extend_from_slice(&xid.to_le_bytes());
                out.extend_from_slice(&subxid.to_le_bytes());
            }
            Self::Subcommit { subxid } | Self::Subabort { subxid } => {
                out.extend_from_slice(&subxid.to_le_bytes());
            }
            Self::Origin { name } => put_str(&mut out, name)?,
            Self::Relation(relation) => {
                out.extend_from_slice(&relation.relation_id.to_le_bytes());
                put_str(&mut out, &relation.namespace)?;
                put_str(&mut out, &relation.name)?;
                out.push(relation.replica_identity);
                if relation.columns.len() > MAX_LOGICAL_COLUMNS {
                    return Err(ReplicationError::protocol("too many relation columns"));
                }
                out.extend_from_slice(&(relation.columns.len() as u16).to_le_bytes());
                for column in &relation.columns {
                    out.push(column.flags);
                    put_str(&mut out, &column.name)?;
                    out.extend_from_slice(&column.type_oid.to_le_bytes());
                    out.extend_from_slice(&column.type_modifier.to_le_bytes());
                }
            }
            Self::Type {
                type_oid,
                namespace,
                name,
            } => {
                out.extend_from_slice(&type_oid.to_le_bytes());
                put_str(&mut out, namespace)?;
                put_str(&mut out, name)?;
            }
            Self::Message {
                xid,
                prefix,
                content,
            } => {
                out.extend_from_slice(&xid.to_le_bytes());
                put_str(&mut out, prefix)?;
                put_bytes(&mut out, content)?;
            }
            Self::Truncate { xid, relation_ids } => {
                out.extend_from_slice(&xid.to_le_bytes());
                let count = u32::try_from(relation_ids.len())
                    .map_err(|_| ReplicationError::protocol("too many truncated relations"))?;
                out.extend_from_slice(&count.to_le_bytes());
                for relation_id in relation_ids {
                    out.extend_from_slice(&relation_id.to_le_bytes());
                }
            }
            Self::CatalogChange { relation_id } => {
                out.extend_from_slice(&relation_id.to_le_bytes());
            }
            Self::Prepare {
                xid,
                gid,
                prepare_lsn,
                end_lsn,
                prepare_time,
            } => {
                out.extend_from_slice(&xid.to_le_bytes());
                put_str(&mut out, gid)?;
                out.extend_from_slice(&prepare_lsn.as_u64().to_le_bytes());
                out.extend_from_slice(&end_lsn.as_u64().to_le_bytes());
                out.extend_from_slice(&prepare_time.to_le_bytes());
            }
            Self::CommitPrepared {
                xid,
                gid,
                commit_lsn,
                end_lsn,
                commit_time,
            } => {
                out.extend_from_slice(&xid.to_le_bytes());
                put_str(&mut out, gid)?;
                out.extend_from_slice(&commit_lsn.as_u64().to_le_bytes());
                out.extend_from_slice(&end_lsn.as_u64().to_le_bytes());
                out.extend_from_slice(&commit_time.to_le_bytes());
            }
            Self::RollbackPrepared {
                xid,
                gid,
                prepare_end_lsn,
                rollback_end_lsn,
                prepare_time,
                rollback_time,
            } => {
                out.extend_from_slice(&xid.to_le_bytes());
                put_str(&mut out, gid)?;
                out.extend_from_slice(&prepare_end_lsn.as_u64().to_le_bytes());
                out.extend_from_slice(&rollback_end_lsn.as_u64().to_le_bytes());
                out.extend_from_slice(&prepare_time.to_le_bytes());
                out.extend_from_slice(&rollback_time.to_le_bytes());
            }
            Self::Subprepare { xid, subxid, gid } => {
                out.extend_from_slice(&xid.to_le_bytes());
                out.extend_from_slice(&subxid.to_le_bytes());
                put_str(&mut out, gid)?;
            }
            Self::RollbackToSavepoint { subxid } => {
                out.extend_from_slice(&subxid.to_le_bytes());
            }
        }
        Ok(out)
    }

    /// Decodes a record payload.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Corrupt`] for a bad magic number, version,
    /// kind, length or trailing bytes.
    pub fn decode(payload: &[u8]) -> Result<Self, ReplicationError> {
        let mut cursor = Cursor::new(payload);
        if cursor.u16()? != LOGICAL_MAGIC {
            return Err(ReplicationError::corrupt(
                "logical WAL record magic mismatch",
            ));
        }
        let version = cursor.u8()?;
        if version != LOGICAL_VERSION {
            return Err(ReplicationError::corrupt(format!(
                "unsupported logical WAL record version {version}"
            )));
        }
        let kind = cursor.u8()?;
        let record = match kind {
            KIND_BEGIN => Self::Begin {
                xid: cursor.u32()?,
                commit_time: cursor.i64()?,
            },
            KIND_COMMIT => Self::Commit {
                xid: cursor.u32()?,
                commit_lsn: Lsn::new(cursor.u64()?),
                end_lsn: Lsn::new(cursor.u64()?),
                commit_time: cursor.i64()?,
            },
            KIND_ABORT => Self::Abort { xid: cursor.u32()? },
            KIND_SUBTRANSACTION => Self::Subtransaction {
                xid: cursor.u32()?,
                subxid: cursor.u32()?,
            },
            KIND_SUBCOMMIT => Self::Subcommit {
                subxid: cursor.u32()?,
            },
            KIND_SUBABORT => Self::Subabort {
                subxid: cursor.u32()?,
            },
            KIND_ORIGIN => Self::Origin {
                name: cursor.string()?,
            },
            KIND_RELATION => {
                let relation_id = cursor.u32()?;
                let namespace = cursor.string()?;
                let name = cursor.string()?;
                let replica_identity = cursor.u8()?;
                let count = cursor.u16()? as usize;
                if count > MAX_LOGICAL_COLUMNS {
                    return Err(ReplicationError::corrupt("too many relation columns"));
                }
                let mut columns = Vec::with_capacity(count);
                for _ in 0..count {
                    columns.push(ColumnInfo {
                        flags: cursor.u8()?,
                        name: cursor.string()?,
                        type_oid: cursor.u32()?,
                        type_modifier: cursor.i32()?,
                    });
                }
                Self::Relation(RelationInfo {
                    relation_id,
                    namespace,
                    name,
                    replica_identity,
                    columns,
                })
            }
            KIND_TYPE => Self::Type {
                type_oid: cursor.u32()?,
                namespace: cursor.string()?,
                name: cursor.string()?,
            },
            KIND_MESSAGE => Self::Message {
                xid: cursor.u32()?,
                prefix: cursor.string()?,
                content: cursor.bytes()?,
            },
            KIND_TRUNCATE => {
                let xid = cursor.u32()?;
                let count = cursor.u32()? as usize;
                let mut relation_ids = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    relation_ids.push(cursor.u32()?);
                }
                Self::Truncate { xid, relation_ids }
            }
            KIND_CATALOG_CHANGE => Self::CatalogChange {
                relation_id: cursor.u32()?,
            },
            KIND_PREPARE => Self::Prepare {
                xid: cursor.u32()?,
                gid: cursor.string()?,
                prepare_lsn: Lsn::new(cursor.u64()?),
                end_lsn: Lsn::new(cursor.u64()?),
                prepare_time: cursor.i64()?,
            },
            KIND_COMMIT_PREPARED => Self::CommitPrepared {
                xid: cursor.u32()?,
                gid: cursor.string()?,
                commit_lsn: Lsn::new(cursor.u64()?),
                end_lsn: Lsn::new(cursor.u64()?),
                commit_time: cursor.i64()?,
            },
            KIND_ROLLBACK_PREPARED => Self::RollbackPrepared {
                xid: cursor.u32()?,
                gid: cursor.string()?,
                prepare_end_lsn: Lsn::new(cursor.u64()?),
                rollback_end_lsn: Lsn::new(cursor.u64()?),
                prepare_time: cursor.i64()?,
                rollback_time: cursor.i64()?,
            },
            KIND_SUBPREPARE => Self::Subprepare {
                xid: cursor.u32()?,
                subxid: cursor.u32()?,
                gid: cursor.string()?,
            },
            KIND_ROLLBACK_TO_SAVEPOINT => Self::RollbackToSavepoint {
                subxid: cursor.u32()?,
            },
            other => {
                return Err(ReplicationError::corrupt(format!(
                    "unknown logical WAL record kind {other}"
                )));
            }
        };
        cursor.finish()?;
        Ok(record)
    }

    /// Wraps the record in a [`WalRecord`] ready for the WAL writer.
    ///
    /// # Errors
    ///
    /// Same as [`LogicalRecord::encode`].
    pub fn to_wal_record(&self) -> Result<WalRecord, ReplicationError> {
        Ok(WalRecord::new(
            Lsn::ZERO,
            self.xid().unwrap_or(0),
            LOGICAL_RMID,
            self.kind(),
            self.encode()?,
        ))
    }
}

fn put_str(out: &mut Vec<u8>, value: &str) -> Result<(), ReplicationError> {
    if value.len() > u16::MAX as usize {
        return Err(ReplicationError::protocol("logical string is too long"));
    }
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn put_bytes(out: &mut Vec<u8>, value: &[u8]) -> Result<(), ReplicationError> {
    let len = u32::try_from(value.len())
        .map_err(|_| ReplicationError::protocol("logical message is too long"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(value);
    Ok(())
}

#[derive(Debug)]
struct PendingChange {
    xid: u32,
    change: Change,
}

#[derive(Debug)]
struct PendingTransaction {
    xid: u32,
    begin_lsn: Lsn,
    commit_time: i64,
    origin: Option<String>,
    changes: Vec<PendingChange>,
}

impl PendingTransaction {
    fn new(xid: u32, begin_lsn: Lsn, commit_time: i64) -> Self {
        Self {
            xid,
            begin_lsn,
            commit_time,
            origin: None,
            changes: Vec::new(),
        }
    }

    fn into_transaction(self, commit_lsn: Lsn, end_lsn: Lsn, commit_time: i64) -> Transaction {
        Transaction {
            xid: self.xid,
            begin_lsn: self.begin_lsn,
            commit_lsn,
            end_lsn,
            commit_time,
            origin: self.origin,
            changes: self
                .changes
                .into_iter()
                .map(|pending| pending.change)
                .collect(),
        }
    }
}

/// A transaction-level event produced while decoding.
///
/// Streaming events are emitted as WAL is scanned, before the final
/// commit or abort, so a subscriber can buffer changes per transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    /// A streamed transaction segment started.
    Start {
        /// Transaction id.
        xid: u32,
        /// Whether this is the first segment.
        first_segment: bool,
    },
    /// A change belonging to a streamed transaction.
    Change {
        /// Top-level transaction id.
        xid: u32,
        /// The change.
        change: Change,
    },
    /// A streamed transaction segment ended.
    Stop {
        /// Transaction id.
        xid: u32,
    },
    /// A streamed transaction committed.
    Commit {
        /// Transaction id.
        xid: u32,
        /// LSN of the commit.
        commit_lsn: Lsn,
        /// LSN just past the commit.
        end_lsn: Lsn,
        /// Commit time in microseconds since PostgreSQL's epoch.
        commit_time: i64,
    },
    /// A streamed transaction or subtransaction aborted.
    Abort {
        /// Top-level transaction id.
        xid: u32,
        /// Subtransaction id, equal to `xid` for a top-level abort.
        subxid: u32,
    },
    /// A transaction prepared for two-phase commit without streaming.
    Prepare {
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
        /// LSN of the prepare.
        prepare_lsn: Lsn,
        /// LSN just past the prepare.
        end_lsn: Lsn,
        /// Prepare time in microseconds since PostgreSQL's epoch.
        prepare_time: i64,
        /// Changes in the prepared transaction.
        changes: Vec<Change>,
    },
    /// A streamed transaction prepared for two-phase commit.
    StreamPrepare {
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
        /// LSN of the prepare.
        prepare_lsn: Lsn,
        /// LSN just past the prepare.
        end_lsn: Lsn,
        /// Prepare time in microseconds since PostgreSQL's epoch.
        prepare_time: i64,
    },
    /// A prepared transaction committed.
    CommitPrepared {
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
        /// LSN of the commit.
        commit_lsn: Lsn,
        /// LSN just past the commit.
        end_lsn: Lsn,
        /// Commit time in microseconds since PostgreSQL's epoch.
        commit_time: i64,
    },
    /// A prepared transaction rolled back.
    RollbackPrepared {
        /// Transaction id.
        xid: u32,
        /// Global transaction identifier.
        gid: String,
        /// End LSN of the prepare.
        prepare_end_lsn: Lsn,
        /// End LSN of the rollback.
        rollback_end_lsn: Lsn,
        /// Prepare time in microseconds since PostgreSQL's epoch.
        prepare_time: i64,
        /// Rollback time in microseconds since PostgreSQL's epoch.
        rollback_time: i64,
    },
}

/// Decodes WAL into committed logical transactions.
#[derive(Debug)]
pub struct LogicalDecoder {
    relations: RelationCache,
    publication: Option<Publication>,
    pending: BTreeMap<u32, PendingTransaction>,
    prepared: HashMap<u32, PendingTransaction>,
    subxacts: HashMap<u32, u32>,
    aborted_xids: HashSet<u32>,
    completed: Vec<Transaction>,
    types: HashMap<u32, TypeInfo>,
    current_relation: Option<u32>,
    next_origin: Option<String>,
    tuple_store: HashMap<(u32, u16), Vec<Datum>>,
    confirmed_flush_lsn: Lsn,
    skipped_changes: u64,
    aborted_transactions: u64,
    streaming: bool,
    stream_started: HashSet<u32>,
    stream_events: Vec<StreamEvent>,
}

impl LogicalDecoder {
    /// Creates a decoder over an empty relation cache.
    pub fn new() -> Self {
        Self::with_relations(RelationCache::new())
    }

    /// Creates a decoder that starts from an existing relation cache.
    pub fn with_relations(relations: RelationCache) -> Self {
        Self {
            relations,
            publication: None,
            pending: BTreeMap::new(),
            prepared: HashMap::new(),
            subxacts: HashMap::new(),
            aborted_xids: HashSet::new(),
            completed: Vec::new(),
            types: HashMap::new(),
            current_relation: None,
            next_origin: None,
            tuple_store: HashMap::new(),
            confirmed_flush_lsn: Lsn::ZERO,
            skipped_changes: 0,
            aborted_transactions: 0,
            streaming: false,
            stream_started: HashSet::new(),
            stream_events: Vec::new(),
        }
    }

    /// Restricts decoding to one publication.
    pub fn with_publication(mut self, publication: Publication) -> Self {
        self.publication = Some(publication);
        self
    }

    /// Enables or disables streaming event emission.
    pub fn set_streaming(&mut self, enabled: bool) {
        self.streaming = enabled;
    }

    /// Whether streaming events are emitted.
    pub fn streaming(&self) -> bool {
        self.streaming
    }

    /// Removes and returns the stream events collected so far.
    pub fn take_stream_events(&mut self) -> Vec<StreamEvent> {
        std::mem::take(&mut self.stream_events)
    }

    /// Number of prepared transactions waiting for commit or rollback.
    pub fn prepared_count(&self) -> usize {
        self.prepared.len()
    }

    /// The publication used for filtering.
    pub fn publication(&self) -> Option<&Publication> {
        self.publication.as_ref()
    }

    /// The relation cache.
    pub fn relations(&self) -> &RelationCache {
        &self.relations
    }

    /// Mutable access to the relation cache.
    pub fn relations_mut(&mut self) -> &mut RelationCache {
        &mut self.relations
    }

    /// Types seen so far, keyed by OID.
    pub fn types(&self) -> &HashMap<u32, TypeInfo> {
        &self.types
    }

    /// Transactions completed so far, in commit order.
    pub fn completed(&self) -> &[Transaction] {
        &self.completed
    }

    /// Removes and returns completed transactions.
    pub fn take_completed(&mut self) -> Vec<Transaction> {
        std::mem::take(&mut self.completed)
    }

    /// LSN up to which changes have been decoded and acknowledged internally.
    pub fn confirmed_flush_lsn(&self) -> Lsn {
        self.confirmed_flush_lsn
    }

    /// Records a consumer acknowledgement, never moving backwards.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::InvalidLsn`] for a position before the
    /// current confirmed LSN.
    pub fn set_confirmed_flush(&mut self, lsn: Lsn) -> Result<(), ReplicationError> {
        if lsn < self.confirmed_flush_lsn {
            return Err(ReplicationError::InvalidLsn(lsn));
        }
        self.confirmed_flush_lsn = lsn;
        Ok(())
    }

    /// Changes dropped by publication filtering or aborted subtransactions.
    pub fn skipped_changes(&self) -> u64 {
        self.skipped_changes
    }

    /// Number of aborted top-level transactions discarded.
    pub fn aborted_transactions(&self) -> u64 {
        self.aborted_transactions
    }

    /// Number of transactions still buffered.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// LSN of the oldest buffered transaction, if any.
    pub fn oldest_pending_lsn(&self) -> Option<Lsn> {
        self.pending
            .values()
            .map(|transaction| transaction.begin_lsn)
            .min()
    }

    /// Xid of the oldest buffered transaction, if any.
    pub fn oldest_pending_xid(&self) -> Option<u32> {
        self.pending.keys().next().copied()
    }

    /// Oldest transaction id a snapshot would still need, or zero.
    pub fn xmin(&self) -> u32 {
        self.oldest_pending_xid().unwrap_or(0)
    }

    /// Oldest catalog transaction id still needed by cached relations.
    ///
    /// Zero when no relation or type metadata is cached or no transaction is
    /// in flight.
    pub fn catalog_xmin(&self) -> u32 {
        if self.relations.is_empty() && self.types.is_empty() {
            0
        } else {
            self.xmin()
        }
    }

    /// Decodes every record from `start_lsn` in the WAL directory.
    ///
    /// # Errors
    ///
    /// Propagates WAL, heap and logical-record errors.
    pub fn decode_from(
        &mut self,
        wal_dir: impl AsRef<Path>,
        timeline: TimelineId,
        segment_size: u64,
        start_lsn: Lsn,
    ) -> Result<(), ReplicationError> {
        let mut reader = WalReader::open(wal_dir, timeline, segment_size, start_lsn)?;
        self.decode(&mut reader)
    }

    /// Decodes every remaining record in `reader`.
    ///
    /// # Errors
    ///
    /// Propagates WAL, heap and logical-record errors.
    pub fn decode(&mut self, reader: &mut WalReader) -> Result<(), ReplicationError> {
        while let Some(record) = reader.next_record()? {
            self.process(&record)?;
        }
        Ok(())
    }

    /// Decodes one WAL record.
    ///
    /// Records from resource managers other than the heap and logical decoding
    /// are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Corrupt`] for malformed payloads and
    /// [`ReplicationError::Protocol`] when a heap record appears before any
    /// relation is known.
    pub fn process(&mut self, record: &WalRecord) -> Result<(), ReplicationError> {
        match record.rmid {
            HEAP_RMID => self.process_heap(record),
            LOGICAL_RMID => {
                let logical = LogicalRecord::decode(&record.payload)?;
                self.process_logical(record.lsn, logical)
            }
            _ => Ok(()),
        }
    }

    fn process_logical(&mut self, lsn: Lsn, record: LogicalRecord) -> Result<(), ReplicationError> {
        match record {
            LogicalRecord::Begin { xid, commit_time } => {
                {
                    let entry = self
                        .pending
                        .entry(xid)
                        .or_insert_with(|| PendingTransaction::new(xid, lsn, commit_time));
                    if entry.origin.is_none() {
                        entry.origin = self.next_origin.take();
                    }
                }
                if self.streaming && self.stream_started.insert(xid) {
                    self.stream_events.push(StreamEvent::Start {
                        xid,
                        first_segment: true,
                    });
                }
            }
            LogicalRecord::Commit {
                xid,
                commit_lsn,
                end_lsn,
                commit_time,
            } => {
                let aborted = self.chain_aborted(xid);
                if let Some(mut transaction) = self.pending.remove(&xid) {
                    let commit_time = if commit_time == 0 {
                        transaction.commit_time
                    } else {
                        commit_time
                    };
                    let before = transaction.changes.len();
                    transaction
                        .changes
                        .retain(|pending| !self.chain_aborted(pending.xid));
                    self.skipped_changes += (before - transaction.changes.len()) as u64;
                    if aborted {
                        self.aborted_transactions += 1;
                    } else {
                        self.completed.push(transaction.into_transaction(
                            commit_lsn,
                            end_lsn,
                            commit_time,
                        ));
                    }
                }
                self.cleanup_subxacts(xid);
                self.confirmed_flush_lsn = self.confirmed_flush_lsn.max(end_lsn);
                if self.stream_started.remove(&xid) {
                    self.stream_events.push(StreamEvent::Stop { xid });
                    self.stream_events.push(StreamEvent::Commit {
                        xid,
                        commit_lsn,
                        end_lsn,
                        commit_time,
                    });
                }
            }
            LogicalRecord::Abort { xid } => {
                self.aborted_xids.insert(xid);
                self.pending.remove(&xid);
                self.aborted_transactions += 1;
                self.cleanup_subxacts(xid);
                if self.stream_started.remove(&xid) {
                    self.stream_events.push(StreamEvent::Stop { xid });
                    self.stream_events
                        .push(StreamEvent::Abort { xid, subxid: xid });
                }
            }
            LogicalRecord::Subtransaction { xid, subxid } => {
                self.subxacts.insert(subxid, xid);
            }
            LogicalRecord::Subcommit { subxid } => {
                self.aborted_xids.remove(&subxid);
            }
            LogicalRecord::Subabort { subxid } => {
                self.aborted_xids.insert(subxid);
                if self.streaming {
                    let top = self.top_xid(subxid);
                    self.stream_events
                        .push(StreamEvent::Abort { xid: top, subxid });
                }
            }
            LogicalRecord::Origin { name } => {
                if let Some(transaction) = self.pending.values_mut().next_back() {
                    transaction.origin = Some(name);
                } else {
                    self.next_origin = Some(name);
                }
            }
            LogicalRecord::Relation(relation) => {
                self.current_relation = Some(relation.relation_id);
                self.relations.insert(relation);
            }
            LogicalRecord::Type {
                type_oid,
                namespace,
                name,
            } => {
                self.types.insert(
                    type_oid,
                    TypeInfo {
                        type_oid,
                        namespace,
                        name,
                    },
                );
            }
            LogicalRecord::Message {
                xid,
                prefix,
                content,
            } => {
                self.push_change(xid, Change::Message { prefix, content }, lsn);
            }
            LogicalRecord::Truncate { xid, relation_ids } => {
                self.push_change(xid, Change::Truncate { relation_ids }, lsn);
            }
            LogicalRecord::CatalogChange { relation_id } => {
                if relation_id != 0 {
                    self.relations.invalidate_all();
                }
            }
            LogicalRecord::Prepare {
                xid,
                gid,
                prepare_lsn,
                end_lsn,
                prepare_time,
            } => {
                if let Some(transaction) = self.pending.remove(&xid) {
                    if self.streaming {
                        self.stream_started.remove(&xid);
                        self.stream_events.push(StreamEvent::Stop { xid });
                        self.stream_events.push(StreamEvent::StreamPrepare {
                            xid,
                            gid: gid.clone(),
                            prepare_lsn,
                            end_lsn,
                            prepare_time,
                        });
                    } else {
                        let changes = transaction
                            .changes
                            .iter()
                            .map(|pending| pending.change.clone())
                            .collect();
                        self.stream_events.push(StreamEvent::Prepare {
                            xid,
                            gid: gid.clone(),
                            prepare_lsn,
                            end_lsn,
                            prepare_time,
                            changes,
                        });
                    }
                    self.prepared.insert(xid, transaction);
                }
            }
            LogicalRecord::CommitPrepared {
                xid,
                gid,
                commit_lsn,
                end_lsn,
                commit_time,
            } => {
                if let Some(prepared) = self.prepared.remove(&xid) {
                    self.completed.push(prepared.into_transaction(
                        commit_lsn,
                        end_lsn,
                        commit_time,
                    ));
                }
                self.cleanup_subxacts(xid);
                self.confirmed_flush_lsn = self.confirmed_flush_lsn.max(end_lsn);
                self.stream_events.push(StreamEvent::CommitPrepared {
                    xid,
                    gid,
                    commit_lsn,
                    end_lsn,
                    commit_time,
                });
            }
            LogicalRecord::RollbackPrepared {
                xid,
                gid,
                prepare_end_lsn,
                rollback_end_lsn,
                prepare_time,
                rollback_time,
            } => {
                self.prepared.remove(&xid);
                self.cleanup_subxacts(xid);
                self.stream_events.push(StreamEvent::RollbackPrepared {
                    xid,
                    gid,
                    prepare_end_lsn,
                    rollback_end_lsn,
                    prepare_time,
                    rollback_time,
                });
            }
            LogicalRecord::Subprepare { subxid, gid, .. } => {
                self.stream_events.push(StreamEvent::Prepare {
                    xid: subxid,
                    gid,
                    prepare_lsn: lsn,
                    end_lsn: lsn,
                    prepare_time: 0,
                    changes: Vec::new(),
                });
            }
            LogicalRecord::RollbackToSavepoint { subxid } => {
                self.aborted_xids.insert(subxid);
            }
        }
        Ok(())
    }

    fn process_heap(&mut self, record: &WalRecord) -> Result<(), ReplicationError> {
        let heap = HeapRecord::decode(&record.payload).map_err(map_heap_error)?;
        let xid = if heap.xid != 0 { heap.xid } else { record.xid };
        if self.chain_aborted(xid) {
            self.skipped_changes += 1;
            return Ok(());
        }
        let Some(relation_id) = self.current_relation else {
            return Err(ReplicationError::protocol(
                "heap record appears before any relation definition",
            ));
        };
        let relation = self.relations.get(relation_id).cloned();
        let lsn = record.lsn;
        match heap.kind {
            HeapRecordKind::Insert => {
                let (_, values) = decode_tuple(&heap.tuple).map_err(map_heap_error)?;
                self.tuple_store
                    .insert((heap.block, heap.offset), values.clone());
                let columns = columns_for(relation.as_ref(), &values);
                if let Some(tuple) = self.publish(relation_id, ChangeOp::Insert, columns) {
                    self.push_change(xid, Change::Insert { relation_id, tuple }, lsn);
                }
            }
            HeapRecordKind::MultiInsert => {
                let items = heap.multi_insert_items().map_err(map_heap_error)?;
                for (offset, tuple_bytes) in items {
                    let (_, values) = decode_tuple(tuple_bytes).map_err(map_heap_error)?;
                    self.tuple_store
                        .insert((heap.block, offset), values.clone());
                    let columns = columns_for(relation.as_ref(), &values);
                    if let Some(tuple) = self.publish(relation_id, ChangeOp::Insert, columns) {
                        self.push_change(xid, Change::Insert { relation_id, tuple }, lsn);
                    }
                }
            }
            HeapRecordKind::UpdateHot => {
                let old_values = self.tuple_store.get(&(heap.block, heap.offset)).cloned();
                let (_, new_values) = decode_tuple(&heap.tuple).map_err(map_heap_error)?;
                self.tuple_store
                    .insert((heap.new_block, heap.new_offset), new_values.clone());
                let old = old_values.and_then(|values| {
                    self.publish(
                        relation_id,
                        ChangeOp::Update,
                        columns_for(relation.as_ref(), &values),
                    )
                });
                if let Some(new) = self.publish(
                    relation_id,
                    ChangeOp::Update,
                    columns_for(relation.as_ref(), &new_values),
                ) {
                    self.push_change(
                        xid,
                        Change::Update {
                            relation_id,
                            old,
                            new,
                        },
                        lsn,
                    );
                }
            }
            HeapRecordKind::MarkDeleted => {
                if let Some(values) = self.tuple_store.remove(&(heap.block, heap.offset)) {
                    if let Some(old) = self.publish(
                        relation_id,
                        ChangeOp::Delete,
                        columns_for(relation.as_ref(), &values),
                    ) {
                        self.push_change(xid, Change::Delete { relation_id, old }, lsn);
                    }
                }
            }
            HeapRecordKind::MultiDelete => {
                for offset in heap.multi_delete_offsets().map_err(map_heap_error)? {
                    if let Some(values) = self.tuple_store.remove(&(heap.block, offset)) {
                        if let Some(old) = self.publish(
                            relation_id,
                            ChangeOp::Delete,
                            columns_for(relation.as_ref(), &values),
                        ) {
                            self.push_change(xid, Change::Delete { relation_id, old }, lsn);
                        }
                    }
                }
            }
            HeapRecordKind::MarkUpdated => {}
        }
        if relation_id < FIRST_NORMAL_RELATION_OID {
            self.relations.invalidate_all();
        }
        Ok(())
    }

    fn publish(
        &self,
        relation_id: u32,
        op: ChangeOp,
        columns: Vec<ColumnValue>,
    ) -> Option<Vec<ColumnValue>> {
        let Some(publication) = &self.publication else {
            return Some(columns);
        };
        if !publication.allows(relation_id, op) {
            return None;
        }
        match publication.column_filter(relation_id, op) {
            Some(allowed) => {
                let projected: Vec<ColumnValue> = columns
                    .into_iter()
                    .filter(|column| allowed.iter().any(|name| name == &column.name))
                    .collect();
                if projected.is_empty() {
                    None
                } else {
                    Some(projected)
                }
            }
            None => Some(columns),
        }
    }

    fn push_change(&mut self, xid: u32, change: Change, lsn: Lsn) {
        if self.chain_aborted(xid) {
            self.skipped_changes += 1;
            return;
        }
        let top = self.top_xid(xid);
        if self.streaming && self.stream_started.contains(&top) {
            self.stream_events.push(StreamEvent::Change {
                xid: top,
                change: change.clone(),
            });
        }
        let entry = self
            .pending
            .entry(top)
            .or_insert_with(|| PendingTransaction::new(top, lsn, 0));
        entry.changes.push(PendingChange { xid, change });
    }

    fn top_xid(&self, xid: u32) -> u32 {
        let mut current = xid;
        for _ in 0..MAX_SUBXACT_DEPTH {
            match self.subxacts.get(&current) {
                Some(parent) if *parent != current => current = *parent,
                _ => return current,
            }
        }
        current
    }

    fn chain_aborted(&self, xid: u32) -> bool {
        let mut current = xid;
        for _ in 0..MAX_SUBXACT_DEPTH {
            if self.aborted_xids.contains(&current) {
                return true;
            }
            match self.subxacts.get(&current) {
                Some(parent) if *parent != current => current = *parent,
                _ => return false,
            }
        }
        false
    }

    fn cleanup_subxacts(&mut self, top: u32) {
        let stale: Vec<u32> = self
            .subxacts
            .keys()
            .copied()
            .filter(|subxid| self.top_xid(*subxid) == top)
            .collect();
        for subxid in stale {
            self.subxacts.remove(&subxid);
            self.aborted_xids.remove(&subxid);
        }
        self.aborted_xids.remove(&top);
    }
}

impl Default for LogicalDecoder {
    fn default() -> Self {
        Self::new()
    }
}

fn columns_for(relation: Option<&RelationInfo>, values: &[Datum]) -> Vec<ColumnValue> {
    values
        .iter()
        .enumerate()
        .map(|(index, datum)| {
            let name = relation
                .and_then(|relation| relation.columns.get(index))
                .map(|column| column.name.clone())
                .unwrap_or_else(|| format!("column{index}"));
            ColumnValue {
                name,
                value: datum_to_text(datum),
            }
        })
        .collect()
}

fn datum_to_text(datum: &Datum) -> Option<String> {
    match datum {
        Datum::Null => None,
        other => Some(other.to_string()),
    }
}

fn map_heap_error(error: HeapError) -> ReplicationError {
    match error {
        HeapError::Io(error) => ReplicationError::Io(error),
        other => ReplicationError::Corrupt(other.to_string()),
    }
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
            return Err(ReplicationError::corrupt("logical WAL record is truncated"));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, ReplicationError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, ReplicationError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u16"))?;
        Ok(u16::from_le_bytes(bytes))
    }

    fn u32(&mut self) -> Result<u32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u32"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn i32(&mut self) -> Result<i32, ReplicationError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated i32"))?;
        Ok(i32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, ReplicationError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated u64"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn i64(&mut self) -> Result<i64, ReplicationError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| ReplicationError::corrupt("truncated i64"))?;
        Ok(i64::from_le_bytes(bytes))
    }

    fn string(&mut self) -> Result<String, ReplicationError> {
        let len = self.u16()? as usize;
        if len > MAX_LOGICAL_STRING {
            return Err(ReplicationError::corrupt("logical string is too long"));
        }
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| ReplicationError::corrupt("logical string is not UTF-8"))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, ReplicationError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn finish(&self) -> Result<(), ReplicationError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(ReplicationError::corrupt(
                "trailing bytes in logical WAL record",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use rusty_heap::{HEAP_RMID, HeapRecord, encode_tuple};
    use rusty_mvcc::{CommandId, HeapTupleHeader, TransactionId};
    use rusty_types::Datum;
    use rusty_wal::{Lsn, TimelineId, WalConfig, WalWriter};

    use super::{Change, ColumnInfo, LogicalDecoder, LogicalRecord, RelationInfo, StreamEvent};
    use crate::error::ReplicationError;
    use crate::publication::{Publication, PublicationTable};
    use crate::slot::SlotStore;
    use crate::test_support::TempDir;

    const SEGMENT_SIZE: u64 = 1024;
    const RELATION_ID: u32 = 16_384;

    struct WalFixture {
        dir: TempDir,
        writer: WalWriter,
    }

    impl WalFixture {
        fn new(tag: &str) -> Self {
            let dir = TempDir::new(tag);
            let writer = WalWriter::create(dir.path(), WalConfig::new(SEGMENT_SIZE)).unwrap();
            Self { dir, writer }
        }

        fn next_lsn(&self) -> Lsn {
            self.writer.write_lsn()
        }

        fn logical(&mut self, record: LogicalRecord) -> Lsn {
            let wal = record.to_wal_record().unwrap();
            self.writer.append_record(&wal).unwrap()
        }

        fn heap(&mut self, record: &HeapRecord) -> Lsn {
            self.writer
                .append(
                    record.xid,
                    HEAP_RMID,
                    record.info(),
                    &record.encode().unwrap(),
                )
                .unwrap()
        }

        fn finish(mut self) -> TempDir {
            self.writer.flush().unwrap();
            drop(self.writer);
            self.dir
        }
    }

    fn relation(relation_id: u32) -> RelationInfo {
        RelationInfo::new(
            relation_id,
            "public",
            "items",
            vec![
                ColumnInfo {
                    name: "id".to_owned(),
                    type_oid: 23,
                    type_modifier: -1,
                    flags: 1,
                },
                ColumnInfo {
                    name: "name".to_owned(),
                    type_oid: 25,
                    type_modifier: -1,
                    flags: 0,
                },
            ],
        )
    }

    fn tuple(xid: u32, values: &[Datum]) -> Vec<u8> {
        encode_tuple(
            &HeapTupleHeader::new(TransactionId::from_u32(xid), CommandId::from_u32(0)),
            values,
        )
        .unwrap()
    }

    fn decode(dir: &TempDir, publication: Option<Publication>) -> LogicalDecoder {
        decode_from(dir, publication, Lsn::ZERO)
    }

    fn decode_from(dir: &TempDir, publication: Option<Publication>, start: Lsn) -> LogicalDecoder {
        let mut decoder = LogicalDecoder::new();
        if let Some(publication) = publication {
            decoder = decoder.with_publication(publication);
        }
        decoder
            .decode_from(dir.path(), TimelineId::FIRST, SEGMENT_SIZE, start)
            .unwrap();
        decoder
    }

    fn insert(wal: &mut WalFixture, xid: u32, block: u32, offset: u16, values: &[Datum]) -> Lsn {
        wal.heap(&HeapRecord::insert(block, offset, xid, tuple(xid, values)))
    }

    #[test]
    fn committed_transaction_is_emitted() {
        let mut wal = WalFixture::new("logical_committed");
        wal.logical(LogicalRecord::Begin {
            xid: 10,
            commit_time: 5,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(
            &mut wal,
            10,
            0,
            0,
            &[Datum::Int4(1), Datum::Text("a".to_owned())],
        );
        let commit_lsn = wal.next_lsn();
        let end_lsn = commit_lsn + 40;
        wal.logical(LogicalRecord::Commit {
            xid: 10,
            commit_lsn,
            end_lsn,
            commit_time: 9,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert_eq!(decoder.completed().len(), 1);
        let transaction = &decoder.completed()[0];
        assert_eq!(transaction.xid, 10);
        assert_eq!(transaction.commit_lsn, commit_lsn);
        assert_eq!(transaction.end_lsn, end_lsn);
        assert_eq!(transaction.commit_time, 9);
        assert_eq!(transaction.changes.len(), 1);
        match &transaction.changes[0] {
            Change::Insert { relation_id, tuple } => {
                assert_eq!(*relation_id, RELATION_ID);
                assert_eq!(tuple[0].name, "id");
                assert_eq!(tuple[0].value.as_deref(), Some("1"));
                assert_eq!(tuple[1].name, "name");
                assert_eq!(tuple[1].value.as_deref(), Some("a"));
            }
            other => panic!("expected insert, got {other:?}"),
        }
        assert_eq!(decoder.confirmed_flush_lsn(), end_lsn);
        assert_eq!(decoder.pending_count(), 0);
    }

    #[test]
    fn aborted_transaction_is_skipped() {
        let mut wal = WalFixture::new("logical_aborted");
        wal.logical(LogicalRecord::Begin {
            xid: 20,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(&mut wal, 20, 0, 0, &[Datum::Int4(1)]);
        wal.logical(LogicalRecord::Abort { xid: 20 });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert!(decoder.completed().is_empty());
        assert_eq!(decoder.aborted_transactions(), 1);
        assert_eq!(decoder.pending_count(), 0);
    }

    #[test]
    fn subtransaction_changes_join_the_parent() {
        let mut wal = WalFixture::new("logical_subcommit");
        wal.logical(LogicalRecord::Begin {
            xid: 30,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        wal.logical(LogicalRecord::Subtransaction {
            xid: 30,
            subxid: 31,
        });
        insert(&mut wal, 31, 0, 0, &[Datum::Int4(1)]);
        wal.logical(LogicalRecord::Subcommit { subxid: 31 });
        wal.logical(LogicalRecord::Commit {
            xid: 30,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert_eq!(decoder.completed().len(), 1);
        assert_eq!(decoder.completed()[0].xid, 30);
        assert_eq!(decoder.completed()[0].changes.len(), 1);
    }

    #[test]
    fn aborted_subtransaction_changes_are_discarded() {
        let mut wal = WalFixture::new("logical_subabort");
        wal.logical(LogicalRecord::Begin {
            xid: 40,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        wal.logical(LogicalRecord::Subtransaction {
            xid: 40,
            subxid: 41,
        });
        insert(&mut wal, 41, 0, 0, &[Datum::Int4(1)]);
        wal.logical(LogicalRecord::Subabort { subxid: 41 });
        wal.logical(LogicalRecord::Commit {
            xid: 40,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert_eq!(decoder.completed().len(), 1);
        assert!(decoder.completed()[0].changes.is_empty());
        assert_eq!(decoder.skipped_changes(), 1);
    }

    #[test]
    fn origin_is_recorded_on_the_transaction() {
        let mut wal = WalFixture::new("logical_origin");
        wal.logical(LogicalRecord::Begin {
            xid: 50,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Origin {
            name: "node-a".to_owned(),
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(&mut wal, 50, 0, 0, &[Datum::Int4(1)]);
        wal.logical(LogicalRecord::Commit {
            xid: 50,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert_eq!(decoder.completed()[0].origin.as_deref(), Some("node-a"));
    }

    #[test]
    fn catalog_change_invalidates_the_relation_cache() {
        let mut wal = WalFixture::new("logical_catalog");
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        wal.logical(LogicalRecord::CatalogChange { relation_id: 1259 });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert_eq!(decoder.relations().generation(), 1);
        assert_eq!(decoder.relations().invalidations(), 1);
        assert!(decoder.relations().get(RELATION_ID).is_none());
    }

    #[test]
    fn publication_filters_tables_and_operations() {
        let publication = Publication::new("p")
            .with_table(PublicationTable::all(RELATION_ID).with_ops(true, false, true, false));
        let mut wal = WalFixture::new("logical_filter_ops");
        wal.logical(LogicalRecord::Begin {
            xid: 60,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(
            &mut wal,
            60,
            0,
            0,
            &[Datum::Int4(1), Datum::Text("a".to_owned())],
        );
        wal.heap(&HeapRecord::update_hot(
            0,
            0,
            1,
            2,
            60,
            0,
            tuple(60, &[Datum::Int4(2), Datum::Text("b".to_owned())]),
        ));
        wal.logical(LogicalRecord::Commit {
            xid: 60,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, Some(publication));
        let changes = &decoder.completed()[0].changes;
        assert_eq!(changes.len(), 1);
        assert!(matches!(changes[0], Change::Insert { .. }));
    }

    #[test]
    fn publication_filters_columns() {
        let publication = Publication::new("p")
            .with_table(PublicationTable::all(RELATION_ID).with_columns(vec!["id".to_owned()]));
        let mut wal = WalFixture::new("logical_filter_columns");
        wal.logical(LogicalRecord::Begin {
            xid: 70,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(
            &mut wal,
            70,
            0,
            0,
            &[Datum::Int4(7), Datum::Text("hidden".to_owned())],
        );
        wal.logical(LogicalRecord::Commit {
            xid: 70,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, Some(publication));
        match &decoder.completed()[0].changes[0] {
            Change::Insert { tuple, .. } => {
                assert_eq!(tuple.len(), 1);
                assert_eq!(tuple[0].name, "id");
                assert_eq!(tuple[0].value.as_deref(), Some("7"));
            }
            other => panic!("expected insert, got {other:?}"),
        }
    }

    #[test]
    fn delete_reconstructs_the_old_tuple() {
        let mut wal = WalFixture::new("logical_delete");
        wal.logical(LogicalRecord::Begin {
            xid: 80,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(
            &mut wal,
            80,
            0,
            0,
            &[Datum::Int4(1), Datum::Text("gone".to_owned())],
        );
        wal.heap(&HeapRecord::mark_deleted(0, 0, 80, 80, 0));
        wal.logical(LogicalRecord::Commit {
            xid: 80,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        let changes = &decoder.completed()[0].changes;
        assert_eq!(changes.len(), 2);
        match &changes[1] {
            Change::Delete { old, .. } => {
                assert_eq!(old[0].value.as_deref(), Some("1"));
                assert_eq!(old[1].value.as_deref(), Some("gone"));
            }
            other => panic!("expected delete, got {other:?}"),
        }
    }

    #[test]
    fn multi_delete_reconstructs_each_old_tuple() {
        let mut wal = WalFixture::new("logical_multi_delete");
        wal.logical(LogicalRecord::Begin {
            xid: 80,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(
            &mut wal,
            80,
            0,
            0,
            &[Datum::Int4(1), Datum::Text("first".to_owned())],
        );
        insert(
            &mut wal,
            80,
            0,
            1,
            &[Datum::Int4(2), Datum::Text("second".to_owned())],
        );
        wal.heap(&HeapRecord::multi_delete(0, 80, 80, 0, &[1, 0]).unwrap());
        wal.logical(LogicalRecord::Commit {
            xid: 80,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        let changes = &decoder.completed()[0].changes;
        assert_eq!(changes.len(), 4);
        match &changes[2] {
            Change::Delete { old, .. } => {
                assert_eq!(old[0].value.as_deref(), Some("2"));
                assert_eq!(old[1].value.as_deref(), Some("second"));
            }
            other => panic!("expected first delete, got {other:?}"),
        }
        match &changes[3] {
            Change::Delete { old, .. } => {
                assert_eq!(old[0].value.as_deref(), Some("1"));
                assert_eq!(old[1].value.as_deref(), Some("first"));
            }
            other => panic!("expected second delete, got {other:?}"),
        }
    }

    #[test]
    fn hot_update_emits_old_and_new_tuples() {
        let mut wal = WalFixture::new("logical_update");
        wal.logical(LogicalRecord::Begin {
            xid: 90,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(
            &mut wal,
            90,
            0,
            0,
            &[Datum::Int4(1), Datum::Text("old".to_owned())],
        );
        wal.heap(&HeapRecord::update_hot(
            0,
            0,
            1,
            2,
            90,
            0,
            tuple(90, &[Datum::Int4(1), Datum::Text("new".to_owned())]),
        ));
        wal.logical(LogicalRecord::Commit {
            xid: 90,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        match &decoder.completed()[0].changes[1] {
            Change::Update { old, new, .. } => {
                assert_eq!(old.as_ref().unwrap()[1].value.as_deref(), Some("old"));
                assert_eq!(new[1].value.as_deref(), Some("new"));
            }
            other => panic!("expected update, got {other:?}"),
        }
    }

    #[test]
    fn messages_and_truncates_are_transactional() {
        let mut wal = WalFixture::new("logical_messages");
        wal.logical(LogicalRecord::Begin {
            xid: 100,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Message {
            xid: 100,
            prefix: "audit".to_owned(),
            content: b"payload".to_vec(),
        });
        wal.logical(LogicalRecord::Truncate {
            xid: 100,
            relation_ids: vec![1, 2],
        });
        wal.logical(LogicalRecord::Commit {
            xid: 100,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        let changes = &decoder.completed()[0].changes;
        assert_eq!(changes.len(), 2);
        assert!(matches!(&changes[0], Change::Message { prefix, .. } if prefix == "audit"));
        assert!(
            matches!(&changes[1], Change::Truncate { relation_ids } if relation_ids == &[1, 2])
        );
    }

    #[test]
    fn restarting_from_the_slot_lsn_skips_earlier_transactions() {
        let mut wal = WalFixture::new("logical_restart");
        wal.logical(LogicalRecord::Begin {
            xid: 110,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(&mut wal, 110, 0, 0, &[Datum::Int4(1)]);
        wal.logical(LogicalRecord::Commit {
            xid: 110,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let restart = wal.next_lsn();
        wal.logical(LogicalRecord::Begin {
            xid: 111,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(&mut wal, 111, 1, 0, &[Datum::Int4(2)]);
        let commit_lsn = wal.next_lsn();
        let end_lsn = commit_lsn + 10;
        wal.logical(LogicalRecord::Commit {
            xid: 111,
            commit_lsn,
            end_lsn,
            commit_time: 0,
        });
        let dir = wal.finish();

        let store = SlotStore::new(dir.path().join("pg_replslot"));
        let slot = store.create_logical("sub", "pgoutput", restart).unwrap();
        assert_eq!(slot.restart_lsn, restart);
        let decoder = decode_from(&dir, None, slot.restart_lsn);
        assert_eq!(decoder.completed().len(), 1);
        assert_eq!(decoder.completed()[0].xid, 111);
        assert_eq!(decoder.confirmed_flush_lsn(), end_lsn);

        let advanced = store
            .advance_confirmed_flush("sub", decoder.confirmed_flush_lsn())
            .unwrap();
        assert_eq!(advanced.confirmed_flush_lsn, end_lsn);
    }

    #[test]
    fn logical_records_roundtrip() {
        let records = [
            LogicalRecord::Begin {
                xid: 1,
                commit_time: 2,
            },
            LogicalRecord::Commit {
                xid: 1,
                commit_lsn: Lsn::new(3),
                end_lsn: Lsn::new(4),
                commit_time: 5,
            },
            LogicalRecord::Abort { xid: 1 },
            LogicalRecord::Subtransaction { xid: 1, subxid: 2 },
            LogicalRecord::Subcommit { subxid: 2 },
            LogicalRecord::Subabort { subxid: 2 },
            LogicalRecord::Origin {
                name: "o".to_owned(),
            },
            LogicalRecord::Relation(relation(RELATION_ID)),
            LogicalRecord::Type {
                type_oid: 23,
                namespace: "pg_catalog".to_owned(),
                name: "int4".to_owned(),
            },
            LogicalRecord::Message {
                xid: 1,
                prefix: "p".to_owned(),
                content: vec![1, 2, 3],
            },
            LogicalRecord::Truncate {
                xid: 1,
                relation_ids: vec![7, 8],
            },
            LogicalRecord::CatalogChange { relation_id: 1259 },
        ];
        for record in records {
            let encoded = record.encode().unwrap();
            assert_eq!(LogicalRecord::decode(&encoded).unwrap(), record);
            let wal = record.to_wal_record().unwrap();
            assert_eq!(wal.rmid, super::LOGICAL_RMID);
            assert_eq!(wal.info, record.kind());
        }
    }

    #[test]
    fn malformed_logical_records_are_rejected() {
        let encoded = LogicalRecord::Begin {
            xid: 1,
            commit_time: 2,
        }
        .encode()
        .unwrap();
        for cut in [0, 3, encoded.len() - 1] {
            assert!(
                LogicalRecord::decode(&encoded[..cut])
                    .unwrap_err()
                    .is_corrupt()
            );
        }
        let mut bad = encoded.clone();
        bad[0] ^= 0xFF;
        assert!(LogicalRecord::decode(&bad).unwrap_err().is_corrupt());
        let mut trailing = encoded;
        trailing.push(0);
        assert!(LogicalRecord::decode(&trailing).unwrap_err().is_corrupt());
        let unknown = vec![0x57, 0x4C, 1, 99];
        assert!(LogicalRecord::decode(&unknown).unwrap_err().is_corrupt());
    }

    #[test]
    fn streaming_emits_changes_before_commit() {
        let mut wal = WalFixture::new("logical_streaming");
        wal.logical(LogicalRecord::Begin {
            xid: 130,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(&mut wal, 130, 0, 0, &[Datum::Int4(1)]);
        let commit_lsn = wal.next_lsn();
        wal.logical(LogicalRecord::Commit {
            xid: 130,
            commit_lsn,
            end_lsn: commit_lsn + 5,
            commit_time: 0,
        });
        let dir = wal.finish();

        let mut decoder = LogicalDecoder::new();
        decoder.set_streaming(true);
        decoder
            .decode_from(dir.path(), TimelineId::FIRST, SEGMENT_SIZE, Lsn::ZERO)
            .unwrap();
        let events = decoder.take_stream_events();
        assert_eq!(events.len(), 4, "{events:?}");
        assert!(matches!(events[0], StreamEvent::Start { xid: 130, .. }));
        assert!(matches!(events[1], StreamEvent::Change { xid: 130, .. }));
        assert!(matches!(events[2], StreamEvent::Stop { xid: 130 }));
        assert!(matches!(events[3], StreamEvent::Commit { xid: 130, .. }));
        // The final transaction still completes for slot bookkeeping.
        assert_eq!(decoder.completed().len(), 1);
    }

    #[test]
    fn streaming_abort_emits_an_abort_event() {
        let mut wal = WalFixture::new("logical_streaming_abort");
        wal.logical(LogicalRecord::Begin {
            xid: 140,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(&mut wal, 140, 0, 0, &[Datum::Int4(1)]);
        wal.logical(LogicalRecord::Abort { xid: 140 });
        let dir = wal.finish();

        let mut decoder = LogicalDecoder::new();
        decoder.set_streaming(true);
        decoder
            .decode_from(dir.path(), TimelineId::FIRST, SEGMENT_SIZE, Lsn::ZERO)
            .unwrap();
        let events = decoder.take_stream_events();
        assert_eq!(events.len(), 4, "{events:?}");
        assert!(matches!(events[0], StreamEvent::Start { .. }));
        assert!(matches!(events[1], StreamEvent::Change { .. }));
        assert!(matches!(events[2], StreamEvent::Stop { .. }));
        assert!(matches!(
            events[3],
            StreamEvent::Abort {
                xid: 140,
                subxid: 140
            }
        ));
    }

    #[test]
    fn prepare_and_commit_prepared_are_decoded() {
        let mut wal = WalFixture::new("logical_prepare");
        wal.logical(LogicalRecord::Begin {
            xid: 150,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(&mut wal, 150, 0, 0, &[Datum::Int4(1)]);
        wal.logical(LogicalRecord::Prepare {
            xid: 150,
            gid: "g1".to_owned(),
            prepare_lsn: Lsn::new(100),
            end_lsn: Lsn::new(110),
            prepare_time: 5,
        });
        let commit_lsn = wal.next_lsn();
        wal.logical(LogicalRecord::CommitPrepared {
            xid: 150,
            gid: "g1".to_owned(),
            commit_lsn,
            end_lsn: commit_lsn + 5,
            commit_time: 6,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert_eq!(decoder.completed().len(), 1);
        assert_eq!(decoder.completed()[0].xid, 150);
        assert_eq!(decoder.completed()[0].changes.len(), 1);
        assert_eq!(decoder.prepared_count(), 0);
        assert_eq!(decoder.confirmed_flush_lsn(), commit_lsn + 5);
    }

    #[test]
    fn rollback_prepared_discards_the_transaction() {
        let mut wal = WalFixture::new("logical_rollback_prepared");
        wal.logical(LogicalRecord::Begin {
            xid: 160,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(&mut wal, 160, 0, 0, &[Datum::Int4(1)]);
        wal.logical(LogicalRecord::Prepare {
            xid: 160,
            gid: "g2".to_owned(),
            prepare_lsn: Lsn::new(100),
            end_lsn: Lsn::new(110),
            prepare_time: 5,
        });
        wal.logical(LogicalRecord::RollbackPrepared {
            xid: 160,
            gid: "g2".to_owned(),
            prepare_end_lsn: Lsn::new(110),
            rollback_end_lsn: Lsn::new(120),
            prepare_time: 5,
            rollback_time: 7,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert!(decoder.completed().is_empty());
        assert_eq!(decoder.prepared_count(), 0);
    }

    #[test]
    fn rollback_to_savepoint_discards_subtransaction_changes() {
        let mut wal = WalFixture::new("logical_savepoint");
        wal.logical(LogicalRecord::Begin {
            xid: 170,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        wal.logical(LogicalRecord::Subtransaction {
            xid: 170,
            subxid: 171,
        });
        insert(&mut wal, 171, 0, 0, &[Datum::Int4(1)]);
        wal.logical(LogicalRecord::RollbackToSavepoint { subxid: 171 });
        wal.logical(LogicalRecord::Commit {
            xid: 170,
            commit_lsn: Lsn::new(1),
            end_lsn: Lsn::new(2),
            commit_time: 0,
        });
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert_eq!(decoder.completed().len(), 1);
        assert!(decoder.completed()[0].changes.is_empty());
    }

    #[test]
    fn oldest_pending_helpers_track_the_horizon() {
        let mut wal = WalFixture::new("logical_pending_horizon");
        let begin = wal.logical(LogicalRecord::Begin {
            xid: 180,
            commit_time: 0,
        });
        wal.logical(LogicalRecord::Relation(relation(RELATION_ID)));
        insert(&mut wal, 180, 0, 0, &[Datum::Int4(1)]);
        let dir = wal.finish();

        let decoder = decode(&dir, None);
        assert_eq!(decoder.oldest_pending_lsn(), Some(begin));
        assert_eq!(decoder.oldest_pending_xid(), Some(180));
        assert_eq!(decoder.xmin(), 180);
        assert_eq!(decoder.catalog_xmin(), 180);
    }

    #[test]
    fn heap_record_without_relation_is_rejected() {
        let mut wal = WalFixture::new("logical_no_relation");
        insert(&mut wal, 120, 0, 0, &[Datum::Int4(1)]);
        let dir = wal.finish();
        let mut decoder = LogicalDecoder::new();
        let err = decoder
            .decode_from(dir.path(), TimelineId::FIRST, SEGMENT_SIZE, Lsn::ZERO)
            .unwrap_err();
        assert!(matches!(err, ReplicationError::Protocol(_)), "{err}");
    }
}
