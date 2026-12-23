//! Subscriber apply stub for logical replication.
//!
//! [`LogicalReplicationClient`] reads `pgoutput` messages, caches relation and
//! type definitions, converts tuples into named columns and hands changes to an
//! [`ApplySink`].  Sinks decide whether a change applies or conflicts; the
//! client reports conflicts back to the sink and tracks the commit LSN and
//! origin of each committed transaction.
//!
//! [`MemorySink`] is an in-memory sink used by tests and as a reference
//! implementation.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_wal::Lsn;

use crate::error::ReplicationError;
use crate::pgoutput::{PgOutputMessage, RelationMessage, TupleColumn, TupleData};

/// Default bytes of streamed changes kept in memory before spilling to disk.
pub const DEFAULT_SPILL_THRESHOLD: usize = 8 * 1024 * 1024;

/// One named column of a change handed to a sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SinkColumn {
    /// Column name from the relation definition.
    pub name: String,
    /// Text-format value; `None` is SQL `NULL` or an unchanged TOAST value.
    pub value: Option<String>,
}

/// A change handed to a sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkChange {
    /// A new row.
    Insert {
        /// Relation OID.
        relation_id: u32,
        /// New tuple.
        tuple: Vec<SinkColumn>,
    },
    /// An updated row.
    Update {
        /// Relation OID.
        relation_id: u32,
        /// Old tuple when the publisher sent one.
        old: Option<Vec<SinkColumn>>,
        /// New tuple.
        new: Vec<SinkColumn>,
    },
    /// A deleted row.
    Delete {
        /// Relation OID.
        relation_id: u32,
        /// Old tuple.
        old: Vec<SinkColumn>,
    },
    /// A logical message.
    Message {
        /// Message prefix.
        prefix: String,
        /// Message contents.
        content: Vec<u8>,
    },
    /// A sequence state update.
    Sequence {
        /// Sequence relation OID.
        sequence_id: u32,
        /// Transaction state marker.
        transaction_state: u8,
        /// Last value handed out.
        last_value: i64,
        /// Increment between values.
        increment: i64,
        /// Maximum value.
        max_value: i64,
        /// Minimum value.
        min_value: i64,
        /// Cached values per backend.
        cache: i64,
    },
}

/// Category of an apply conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// The row violates a unique constraint (`23505`).
    UniqueViolation,
    /// The target relation does not exist (`42P01`).
    MissingRelation,
    /// The target column does not exist (`42703`).
    MissingColumn,
    /// Any other conflict.
    Other,
}

impl ConflictKind {
    /// Stable lower-case name used in reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UniqueViolation => "unique_violation",
            Self::MissingRelation => "missing relation",
            Self::MissingColumn => "missing column",
            Self::Other => "other",
        }
    }
}

/// A conflict reported by a sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyConflict {
    /// Relation involved.
    pub relation_id: u32,
    /// Conflict category.
    pub kind: ConflictKind,
    /// Why the change could not be applied.
    pub reason: String,
}

/// Result of applying one change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyResult {
    /// The change was applied.
    Applied,
    /// The change conflicts with local state.
    Conflict(ApplyConflict),
}

/// Destination for decoded logical changes.
pub trait ApplySink {
    /// A transaction started.
    ///
    /// # Errors
    ///
    /// Implementations may abort the transaction by returning an error.
    fn begin(&mut self, _xid: u32, _commit_time: i64) -> Result<(), ReplicationError> {
        Ok(())
    }

    /// Applies one change.
    ///
    /// # Errors
    ///
    /// Implementations may reject a change with an error instead of reporting
    /// a conflict.
    fn apply(&mut self, _change: &SinkChange) -> Result<ApplyResult, ReplicationError>;

    /// A transaction committed.
    ///
    /// # Errors
    ///
    /// Implementations may fail to make the transaction durable.
    fn commit(&mut self, _xid: u32, _commit_lsn: Lsn) -> Result<(), ReplicationError> {
        Ok(())
    }

    /// A transaction committed, with the end LSN of its commit record.
    ///
    /// The default forwards to [`ApplySink::commit`].  Sinks that need the end
    /// LSN (for a contiguous apply horizon) override this.
    ///
    /// # Errors
    ///
    /// Same as [`ApplySink::commit`].
    fn commit_at(
        &mut self,
        xid: u32,
        commit_lsn: Lsn,
        _end_lsn: Lsn,
    ) -> Result<(), ReplicationError> {
        self.commit(xid, commit_lsn)
    }

    /// A relation definition arrived; sinks may cache it for later changes.
    ///
    /// # Errors
    ///
    /// Implementations may reject the definition.
    fn relation(&mut self, _relation: &RelationMessage) -> Result<(), ReplicationError> {
        Ok(())
    }

    /// Relations were truncated.
    ///
    /// # Errors
    ///
    /// Implementations may reject the truncate.
    fn truncate(&mut self, _relation_ids: &[u32]) -> Result<ApplyResult, ReplicationError> {
        Ok(ApplyResult::Applied)
    }

    /// A change could not be applied.
    ///
    /// # Errors
    ///
    /// Implementations may fail while logging the conflict.
    fn conflict(&mut self, _conflict: &ApplyConflict) -> Result<(), ReplicationError> {
        Ok(())
    }
}

/// An in-memory [`ApplySink`] that records everything it receives.
#[derive(Debug, Default)]
pub struct MemorySink {
    /// Applied changes in arrival order.
    pub applied: Vec<SinkChange>,
    /// Xids of begun transactions.
    pub begins: Vec<u32>,
    /// `(xid, commit LSN)` of committed transactions.
    pub commits: Vec<(u32, Lsn)>,
    /// Truncated relation lists.
    pub truncates: Vec<Vec<u32>>,
    /// Reported conflicts.
    pub conflicts: Vec<ApplyConflict>,
    conflict_relations: HashSet<u32>,
}

impl MemorySink {
    /// Creates an empty sink.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes every change for `relation_id` report a conflict.
    pub fn with_conflict(mut self, relation_id: u32) -> Self {
        self.conflict_relations.insert(relation_id);
        self
    }
}

impl ApplySink for MemorySink {
    fn begin(&mut self, xid: u32, _commit_time: i64) -> Result<(), ReplicationError> {
        self.begins.push(xid);
        Ok(())
    }

    fn apply(&mut self, change: &SinkChange) -> Result<ApplyResult, ReplicationError> {
        let relation_id = match change {
            SinkChange::Insert { relation_id, .. }
            | SinkChange::Update { relation_id, .. }
            | SinkChange::Delete { relation_id, .. } => Some(*relation_id),
            SinkChange::Message { .. } | SinkChange::Sequence { .. } => None,
        };
        if let Some(relation_id) = relation_id
            && self.conflict_relations.contains(&relation_id)
        {
            return Ok(ApplyResult::Conflict(ApplyConflict {
                relation_id,
                kind: ConflictKind::Other,
                reason: "configured conflict".to_owned(),
            }));
        }
        self.applied.push(change.clone());
        Ok(ApplyResult::Applied)
    }

    fn commit(&mut self, xid: u32, commit_lsn: Lsn) -> Result<(), ReplicationError> {
        self.commits.push((xid, commit_lsn));
        Ok(())
    }

    fn truncate(&mut self, relation_ids: &[u32]) -> Result<ApplyResult, ReplicationError> {
        self.truncates.push(relation_ids.to_vec());
        Ok(ApplyResult::Applied)
    }

    fn conflict(&mut self, conflict: &ApplyConflict) -> Result<(), ReplicationError> {
        self.conflicts.push(conflict.clone());
        Ok(())
    }
}

/// Which replication origins a subscriber accepts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OriginFilter {
    /// Accept changes from every origin.
    #[default]
    Any,
    /// Accept only changes that carry no origin.
    NoOrigin,
    /// Accept only changes from this origin name.
    Named(String),
}

impl OriginFilter {
    /// Parses the subscription option: `any`, `none` or a specific name.
    pub fn parse(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "any" => Self::Any,
            "none" => Self::NoOrigin,
            _ => Self::Named(value.to_owned()),
        }
    }

    /// Whether a change with `origin` is accepted.
    pub fn allows(&self, origin: Option<&str>) -> bool {
        match self {
            Self::Any => true,
            Self::NoOrigin => origin.is_none(),
            Self::Named(name) => origin == Some(name.as_str()),
        }
    }
}

/// Buffered streamed messages for one transaction, spilled to disk past the
/// threshold.
#[derive(Debug, Default)]
struct StreamBuffer {
    bytes: Vec<u8>,
    spill_path: Option<PathBuf>,
}

impl StreamBuffer {
    fn is_empty(&self) -> bool {
        self.bytes.is_empty() && self.spill_path.is_none()
    }

    fn push(
        &mut self,
        message: &PgOutputMessage,
        threshold: usize,
        spill_dir: &Path,
    ) -> Result<bool, ReplicationError> {
        let payload = message.encode()?;
        let len = u32::try_from(payload.len())
            .map_err(|_| ReplicationError::protocol("streamed message is too long"))?;
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&len.to_be_bytes());
        framed.extend_from_slice(&payload);

        if let Some(path) = &self.spill_path {
            let mut file = fs::OpenOptions::new().append(true).open(path)?;
            io_write(&mut file, &framed)?;
            return Ok(false);
        }
        if threshold > 0 && self.bytes.len() + framed.len() > threshold {
            fs::create_dir_all(spill_dir)?;
            let path = next_spill_path(spill_dir);
            let mut file = fs::File::create(&path)?;
            io_write(&mut file, &self.bytes)?;
            io_write(&mut file, &framed)?;
            self.bytes.clear();
            self.spill_path = Some(path);
            return Ok(true);
        }
        self.bytes.extend_from_slice(&framed);
        Ok(false)
    }

    fn messages(&mut self) -> Result<Vec<PgOutputMessage>, ReplicationError> {
        let bytes = match self.spill_path.take() {
            Some(path) => {
                let bytes = fs::read(&path)?;
                let _ = fs::remove_file(&path);
                bytes
            }
            None => std::mem::take(&mut self.bytes),
        };
        let mut messages = Vec::new();
        let mut offset = 0usize;
        while offset < bytes.len() {
            if bytes.len() - offset < 4 {
                return Err(ReplicationError::protocol("truncated stream buffer"));
            }
            let len = u32::from_be_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]) as usize;
            let start = offset + 4;
            let end = start
                .checked_add(len)
                .ok_or_else(|| ReplicationError::protocol("stream buffer length overflow"))?;
            if end > bytes.len() {
                return Err(ReplicationError::protocol(
                    "truncated stream buffer message",
                ));
            }
            messages.push(PgOutputMessage::decode(&bytes[start..end])?);
            offset = end;
        }
        Ok(messages)
    }

    fn discard(&mut self) {
        if let Some(path) = self.spill_path.take() {
            let _ = fs::remove_file(path);
        }
        self.bytes.clear();
    }
}

fn io_write(file: &mut fs::File, bytes: &[u8]) -> Result<(), ReplicationError> {
    use std::io::Write;
    file.write_all(bytes)?;
    Ok(())
}

fn next_spill_path(dir: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        "rusty_replication_stream_{}_{id}.spill",
        std::process::id()
    ))
}

#[derive(Debug)]
struct PreparedBuffer {
    gid: String,
    buffer: StreamBuffer,
    end_lsn: Lsn,
    prepare_time: i64,
}

/// Counters reported by [`LogicalReplicationClient::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientStats {
    /// Messages handled.
    pub messages: u64,
    /// Changes applied by the sink.
    pub applied: u64,
    /// Conflicts reported by the sink.
    pub conflicts: u64,
    /// Messages that needed no sink call.
    pub skipped: u64,
    /// Relations currently cached.
    pub relations: usize,
    /// Stream segments started.
    pub streams_started: u64,
    /// Streamed transactions applied on commit.
    pub streams_committed: u64,
    /// Streamed transactions discarded on abort.
    pub streams_aborted: u64,
    /// Stream buffers that spilled to disk.
    pub streams_spilled: u64,
    /// Prepared transactions waiting for commit or rollback.
    pub prepared_pending: usize,
    /// Changes rejected by the origin filter.
    pub filtered: u64,
}

/// What handling one message did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandleOutcome {
    /// A transaction began.
    Began(u32),
    /// A transaction committed.
    Committed {
        /// Transaction id.
        xid: u32,
        /// LSN just past the commit record.
        end_lsn: Lsn,
    },
    /// A change was applied.
    Applied,
    /// A change conflicted and was reported.
    Conflict(ApplyConflict),
    /// A relation or type definition was cached.
    Cached,
    /// The message needed no sink call.
    Ignored,
    /// A streamed transaction segment started.
    StreamStarted(u32),
    /// A streamed transaction segment stopped.
    StreamStopped,
    /// A change was buffered for a streamed or prepared transaction.
    StreamBuffered,
    /// A streamed transaction was applied on commit.
    StreamCommitted(u32),
    /// A streamed transaction was discarded on abort.
    StreamAborted {
        /// Top-level transaction id.
        xid: u32,
        /// Subtransaction id.
        subxid: u32,
    },
    /// A transaction was prepared and is waiting.
    Prepared(u32),
    /// A prepared transaction was applied on `COMMIT PREPARED`.
    PreparedCommitted(u32),
    /// A prepared transaction was discarded on `ROLLBACK PREPARED`.
    PreparedRolledBack(u32),
}

/// Applies a `pgoutput` stream through an [`ApplySink`].
#[derive(Debug)]
pub struct LogicalReplicationClient<S: ApplySink> {
    sink: S,
    relations: HashMap<u32, RelationMessage>,
    types: HashMap<u32, (String, String)>,
    origin: Option<String>,
    origin_filter: OriginFilter,
    current_xid: Option<u32>,
    applied_lsn: Lsn,
    committed_origins: Vec<Option<String>>,
    stats: ClientStats,
    prepared_transactions: bool,
    spill_threshold: usize,
    spill_dir: PathBuf,
    streams: HashMap<u32, StreamBuffer>,
    current_stream: Option<u32>,
    prepared: HashMap<u32, PreparedBuffer>,
    pending_prepare: Option<PreparedBuffer>,
}

impl<S: ApplySink> LogicalReplicationClient<S> {
    /// Creates a client that applies changes to `sink`.
    pub fn new(sink: S) -> Self {
        Self {
            sink,
            relations: HashMap::new(),
            types: HashMap::new(),
            origin: None,
            origin_filter: OriginFilter::Any,
            current_xid: None,
            applied_lsn: Lsn::ZERO,
            committed_origins: Vec::new(),
            stats: ClientStats::default(),
            prepared_transactions: false,
            spill_threshold: DEFAULT_SPILL_THRESHOLD,
            spill_dir: std::env::temp_dir(),
            streams: HashMap::new(),
            current_stream: None,
            prepared: HashMap::new(),
            pending_prepare: None,
        }
    }

    /// Sets the origin filter.
    pub fn with_origin_filter(mut self, filter: OriginFilter) -> Self {
        self.origin_filter = filter;
        self
    }

    /// Defers prepared transactions until `COMMIT PREPARED`.
    pub fn with_prepared_transactions(mut self, enabled: bool) -> Self {
        self.prepared_transactions = enabled;
        self
    }

    /// Sets the stream spill threshold in bytes (`0` disables spilling).
    pub fn with_spill_threshold(mut self, threshold: usize) -> Self {
        self.spill_threshold = threshold;
        self
    }

    /// Sets the directory used for spilled stream buffers.
    pub fn with_spill_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.spill_dir = dir.into();
        self
    }

    /// The origin filter.
    pub fn origin_filter(&self) -> &OriginFilter {
        &self.origin_filter
    }

    /// Whether prepared transactions are deferred.
    pub fn prepared_transactions(&self) -> bool {
        self.prepared_transactions
    }

    /// The stream spill threshold.
    pub fn spill_threshold(&self) -> usize {
        self.spill_threshold
    }

    /// The sink.
    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// Mutable access to the sink.
    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Cached relation definitions.
    pub fn relations(&self) -> &HashMap<u32, RelationMessage> {
        &self.relations
    }

    /// A cached relation.
    pub fn relation(&self, relation_id: u32) -> Option<&RelationMessage> {
        self.relations.get(&relation_id)
    }

    /// Cached type definitions.
    pub fn types(&self) -> &HashMap<u32, (String, String)> {
        &self.types
    }

    /// The current replication origin.
    pub fn origin(&self) -> Option<&str> {
        self.origin.as_deref()
    }

    /// The last committed end LSN.
    pub fn applied_lsn(&self) -> Lsn {
        self.applied_lsn
    }

    /// Origin recorded for each commit, in order.
    pub fn committed_origins(&self) -> &[Option<String>] {
        &self.committed_origins
    }

    /// Client counters.
    pub fn stats(&self) -> ClientStats {
        self.stats
    }

    /// Handles one message.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Protocol`] for a change whose relation is
    /// unknown or whose tuple does not match the relation, a commit without a
    /// begin, and any error reported by the sink.
    pub fn handle(&mut self, message: &PgOutputMessage) -> Result<HandleOutcome, ReplicationError> {
        self.stats.messages += 1;
        let outcome = match message {
            PgOutputMessage::Begin {
                xid, commit_time, ..
            } => {
                self.current_xid = Some(*xid);
                self.sink.begin(*xid, *commit_time)?;
                HandleOutcome::Began(*xid)
            }
            PgOutputMessage::Commit {
                commit_lsn,
                end_lsn,
                ..
            } => {
                let xid = self.current_xid.take().ok_or_else(|| {
                    ReplicationError::protocol("Commit message without a preceding Begin")
                })?;
                self.sink.commit_at(xid, *commit_lsn, *end_lsn)?;
                self.applied_lsn = self.applied_lsn.max(*end_lsn);
                self.committed_origins.push(self.origin.take());
                HandleOutcome::Committed {
                    xid,
                    end_lsn: *end_lsn,
                }
            }
            PgOutputMessage::Origin { name, .. } => {
                self.origin = Some(name.clone());
                HandleOutcome::Ignored
            }
            PgOutputMessage::Relation(relation) => {
                self.sink.relation(relation)?;
                self.relations
                    .insert(relation.relation_id, relation.clone());
                self.stats.relations = self.relations.len();
                HandleOutcome::Cached
            }
            PgOutputMessage::Type {
                type_oid,
                namespace,
                name,
            } => {
                self.types
                    .insert(*type_oid, (namespace.clone(), name.clone()));
                HandleOutcome::Cached
            }
            PgOutputMessage::Insert { .. }
            | PgOutputMessage::Update { .. }
            | PgOutputMessage::Delete { .. }
            | PgOutputMessage::Truncate { .. }
            | PgOutputMessage::Message { .. }
            | PgOutputMessage::Sequence(_) => self.route_message(message)?,
            PgOutputMessage::StreamStart { xid, first_segment } => {
                let buffer = self.streams.entry(*xid).or_default();
                if *first_segment && !buffer.is_empty() {
                    buffer.discard();
                }
                self.current_stream = Some(*xid);
                self.stats.streams_started += 1;
                HandleOutcome::StreamStarted(*xid)
            }
            PgOutputMessage::StreamStop => {
                self.current_stream = None;
                HandleOutcome::StreamStopped
            }
            PgOutputMessage::StreamCommit {
                xid,
                commit_lsn,
                end_lsn,
                commit_time,
                ..
            } => {
                self.current_stream = None;
                match self.streams.remove(xid) {
                    Some(mut buffer) => {
                        let messages = buffer.messages()?;
                        self.sink.begin(*xid, *commit_time)?;
                        for message in &messages {
                            self.apply_message(message)?;
                        }
                        self.sink.commit(*xid, *commit_lsn)?;
                        self.applied_lsn = self.applied_lsn.max(*end_lsn);
                        self.stats.streams_committed += 1;
                        HandleOutcome::StreamCommitted(*xid)
                    }
                    None => HandleOutcome::Ignored,
                }
            }
            PgOutputMessage::StreamAbort { xid, subxid } => {
                self.current_stream = None;
                if let Some(mut buffer) = self.streams.remove(xid) {
                    buffer.discard();
                }
                self.stats.streams_aborted += 1;
                HandleOutcome::StreamAborted {
                    xid: *xid,
                    subxid: *subxid,
                }
            }
            PgOutputMessage::StreamPrepare {
                xid,
                gid,
                end_lsn,
                prepare_time,
                ..
            } => {
                self.current_stream = None;
                match self.streams.remove(xid) {
                    Some(buffer) => {
                        self.prepare_buffer(*xid, gid.clone(), buffer, *end_lsn, *prepare_time)?
                    }
                    None => HandleOutcome::Ignored,
                }
            }
            PgOutputMessage::BeginPrepare {
                xid,
                gid,
                end_lsn,
                prepare_time,
                ..
            } => {
                self.pending_prepare = Some(PreparedBuffer {
                    gid: gid.clone(),
                    buffer: StreamBuffer::default(),
                    end_lsn: *end_lsn,
                    prepare_time: *prepare_time,
                });
                HandleOutcome::StreamStarted(*xid)
            }
            PgOutputMessage::Prepare {
                xid,
                gid,
                end_lsn,
                prepare_time,
                ..
            } => {
                let prepared = self.pending_prepare.take().ok_or_else(|| {
                    ReplicationError::protocol("Prepare message without Begin Prepare")
                })?;
                self.prepare_buffer(*xid, gid.clone(), prepared.buffer, *end_lsn, *prepare_time)?
            }
            PgOutputMessage::CommitPrepared {
                xid,
                commit_lsn,
                end_lsn,
                ..
            } => match self.prepared.remove(xid) {
                Some(mut prepared) => {
                    let messages = prepared.buffer.messages()?;
                    self.sink.begin(*xid, prepared.prepare_time)?;
                    for message in &messages {
                        self.apply_message(message)?;
                    }
                    self.sink.commit(*xid, *commit_lsn)?;
                    self.applied_lsn = self.applied_lsn.max(*end_lsn).max(prepared.end_lsn);
                    self.stats.prepared_pending = self.prepared.len();
                    HandleOutcome::PreparedCommitted(*xid)
                }
                None => HandleOutcome::Ignored,
            },
            PgOutputMessage::RollbackPrepared { xid, .. } => {
                if let Some(mut prepared) = self.prepared.remove(xid) {
                    prepared.buffer.discard();
                }
                self.stats.prepared_pending = self.prepared.len();
                HandleOutcome::PreparedRolledBack(*xid)
            }
        };
        if matches!(&outcome, HandleOutcome::Ignored) {
            self.stats.skipped += 1;
        }
        Ok(outcome)
    }

    /// The GID of a prepared transaction waiting for commit or rollback.
    pub fn prepared_gid(&self, xid: u32) -> Option<&str> {
        self.prepared
            .get(&xid)
            .map(|prepared| prepared.gid.as_str())
    }

    fn route_message(
        &mut self,
        message: &PgOutputMessage,
    ) -> Result<HandleOutcome, ReplicationError> {
        if !self.origin_filter.allows(self.origin.as_deref()) {
            self.stats.filtered += 1;
            return Ok(HandleOutcome::Ignored);
        }
        if let Some(xid) = self.current_stream {
            let buffer = self.streams.entry(xid).or_default();
            if buffer.push(message, self.spill_threshold, &self.spill_dir)? {
                self.stats.streams_spilled += 1;
            }
            return Ok(HandleOutcome::StreamBuffered);
        }
        if let Some(prepared) = self.pending_prepare.as_mut() {
            if prepared
                .buffer
                .push(message, self.spill_threshold, &self.spill_dir)?
            {
                self.stats.streams_spilled += 1;
            }
            return Ok(HandleOutcome::StreamBuffered);
        }
        self.apply_message(message)
    }

    fn apply_message(
        &mut self,
        message: &PgOutputMessage,
    ) -> Result<HandleOutcome, ReplicationError> {
        match message {
            PgOutputMessage::Insert { relation_id, new } => {
                let tuple = self.tuple_columns(*relation_id, new)?;
                self.apply(SinkChange::Insert {
                    relation_id: *relation_id,
                    tuple,
                })
            }
            PgOutputMessage::Update {
                relation_id,
                old,
                new,
            } => {
                let old = match old {
                    Some(old) => Some(self.tuple_columns(*relation_id, old.tuple())?),
                    None => None,
                };
                let new = self.tuple_columns(*relation_id, new)?;
                self.apply(SinkChange::Update {
                    relation_id: *relation_id,
                    old,
                    new,
                })
            }
            PgOutputMessage::Delete { relation_id, old } => {
                let old = self.tuple_columns(*relation_id, old.tuple())?;
                self.apply(SinkChange::Delete {
                    relation_id: *relation_id,
                    old,
                })
            }
            PgOutputMessage::Truncate { relation_ids, .. } => {
                let result = self.sink.truncate(relation_ids)?;
                self.finish_apply(result)
            }
            PgOutputMessage::Message {
                prefix, content, ..
            } => self.apply(SinkChange::Message {
                prefix: prefix.clone(),
                content: content.clone(),
            }),
            PgOutputMessage::Sequence(sequence) => self.apply(SinkChange::Sequence {
                sequence_id: sequence.sequence_id,
                transaction_state: sequence.transaction_state,
                last_value: sequence.last_value,
                increment: sequence.increment,
                max_value: sequence.max_value,
                min_value: sequence.min_value,
                cache: sequence.cache,
            }),
            _ => Ok(HandleOutcome::Ignored),
        }
    }

    fn prepare_buffer(
        &mut self,
        xid: u32,
        gid: String,
        buffer: StreamBuffer,
        end_lsn: Lsn,
        prepare_time: i64,
    ) -> Result<HandleOutcome, ReplicationError> {
        if self.prepared_transactions {
            self.prepared.insert(
                xid,
                PreparedBuffer {
                    gid,
                    buffer,
                    end_lsn,
                    prepare_time,
                },
            );
            self.stats.prepared_pending = self.prepared.len();
            Ok(HandleOutcome::Prepared(xid))
        } else {
            let mut buffer = buffer;
            let messages = buffer.messages()?;
            self.sink.begin(xid, prepare_time)?;
            for message in &messages {
                self.apply_message(message)?;
            }
            self.sink.commit(xid, end_lsn)?;
            self.applied_lsn = self.applied_lsn.max(end_lsn);
            Ok(HandleOutcome::PreparedCommitted(xid))
        }
    }

    fn apply(&mut self, change: SinkChange) -> Result<HandleOutcome, ReplicationError> {
        let result = self.sink.apply(&change)?;
        self.finish_apply(result)
    }

    fn finish_apply(&mut self, result: ApplyResult) -> Result<HandleOutcome, ReplicationError> {
        match result {
            ApplyResult::Applied => {
                self.stats.applied += 1;
                Ok(HandleOutcome::Applied)
            }
            ApplyResult::Conflict(conflict) => {
                self.stats.conflicts += 1;
                self.sink.conflict(&conflict)?;
                Ok(HandleOutcome::Conflict(conflict))
            }
        }
    }

    fn tuple_columns(
        &self,
        relation_id: u32,
        tuple: &TupleData,
    ) -> Result<Vec<SinkColumn>, ReplicationError> {
        let relation = self.relations.get(&relation_id).ok_or_else(|| {
            ReplicationError::protocol(format!(
                "change for relation {relation_id} before its Relation message"
            ))
        })?;
        tuple_to_columns(relation, tuple)
    }

    /// Handles one logical `XLogData` payload, which may contain several
    /// concatenated `pgoutput` messages.
    ///
    /// # Errors
    ///
    /// Propagates decoding errors and sink errors.
    pub fn handle_xlog_data(
        &mut self,
        data: &[u8],
    ) -> Result<Vec<HandleOutcome>, ReplicationError> {
        let messages = PgOutputMessage::decode_many(data)?;
        messages
            .iter()
            .map(|message| self.handle(message))
            .collect()
    }

    /// Reads framed messages until the stream ends.
    ///
    /// An orderly EOF ends the loop; any other I/O error is returned.
    ///
    /// # Errors
    ///
    /// Propagates decoding errors and sink errors.
    pub fn process_stream<R: Read>(
        &mut self,
        reader: &mut R,
    ) -> Result<Vec<HandleOutcome>, ReplicationError> {
        let mut outcomes = Vec::new();
        loop {
            match PgOutputMessage::decode_framed(reader) {
                Ok(message) => outcomes.push(self.handle(&message)?),
                Err(ReplicationError::Io(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(outcomes)
    }
}

fn tuple_to_columns(
    relation: &RelationMessage,
    tuple: &TupleData,
) -> Result<Vec<SinkColumn>, ReplicationError> {
    if tuple.columns.len() > relation.columns.len() {
        return Err(ReplicationError::protocol(format!(
            "tuple has {} columns but relation {} has {}",
            tuple.columns.len(),
            relation.relation_id,
            relation.columns.len()
        )));
    }
    Ok(tuple
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let value = match column {
                TupleColumn::Null | TupleColumn::UnchangedToast => None,
                TupleColumn::Text(bytes) | TupleColumn::Binary(bytes) => {
                    Some(String::from_utf8_lossy(bytes).into_owned())
                }
            };
            SinkColumn {
                name: relation.columns[index].name.clone(),
                value,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use rusty_wal::Lsn;

    use super::{
        HandleOutcome, LogicalReplicationClient, MemorySink, OriginFilter, SinkChange, SinkColumn,
    };
    use crate::error::ReplicationError;
    use crate::pgoutput::{
        OldTuple, PgOutputMessage, RelationColumn, RelationMessage, SequenceMessage, TupleColumn,
        TupleData,
    };
    use crate::test_support::TempDir;

    const RELATION_ID: u32 = 16_384;

    fn relation() -> RelationMessage {
        RelationMessage {
            relation_id: RELATION_ID,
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

    fn tuple(values: &[Option<&str>]) -> TupleData {
        TupleData::new(
            values
                .iter()
                .map(|value| match value {
                    Some(value) => TupleColumn::Text(value.as_bytes().to_vec()),
                    None => TupleColumn::Null,
                })
                .collect(),
        )
    }

    fn client() -> LogicalReplicationClient<MemorySink> {
        LogicalReplicationClient::new(MemorySink::new())
    }

    #[test]
    fn insert_is_applied_and_relation_cached() {
        let mut client = client();
        assert_eq!(
            client
                .handle(&PgOutputMessage::Relation(relation()))
                .unwrap(),
            HandleOutcome::Cached
        );
        assert!(client.relation(RELATION_ID).is_some());
        assert_eq!(
            client
                .handle(&PgOutputMessage::Insert {
                    relation_id: RELATION_ID,
                    new: tuple(&[Some("1"), Some("widget")]),
                })
                .unwrap(),
            HandleOutcome::Applied
        );
        assert_eq!(
            client.sink().applied[0],
            SinkChange::Insert {
                relation_id: RELATION_ID,
                tuple: vec![
                    SinkColumn {
                        name: "id".to_owned(),
                        value: Some("1".to_owned()),
                    },
                    SinkColumn {
                        name: "name".to_owned(),
                        value: Some("widget".to_owned()),
                    },
                ],
            }
        );
        assert_eq!(client.stats().applied, 1);
    }

    #[test]
    fn update_keeps_the_old_key_tuple() {
        let mut client = client();
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::Update {
                relation_id: RELATION_ID,
                old: Some(OldTuple::Key(tuple(&[Some("1"), None]))),
                new: tuple(&[Some("1"), Some("renamed")]),
            })
            .unwrap();
        match &client.sink().applied[0] {
            SinkChange::Update { old, new, .. } => {
                assert_eq!(old.as_ref().unwrap()[1].value, None);
                assert_eq!(new[1].value.as_deref(), Some("renamed"));
            }
            other => panic!("expected update, got {other:?}"),
        }
    }

    #[test]
    fn delete_and_truncate_are_applied() {
        let mut client = client();
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::Delete {
                relation_id: RELATION_ID,
                old: OldTuple::Old(tuple(&[Some("1"), Some("gone")])),
            })
            .unwrap();
        assert_eq!(
            client
                .handle(&PgOutputMessage::Truncate {
                    options: 0,
                    relation_ids: vec![RELATION_ID],
                })
                .unwrap(),
            HandleOutcome::Applied
        );
        assert!(matches!(
            client.sink().applied[0],
            SinkChange::Delete { .. }
        ));
        assert_eq!(client.sink().truncates, [vec![RELATION_ID]]);
    }

    #[test]
    fn conflicts_are_reported_to_the_sink() {
        let mut client =
            LogicalReplicationClient::new(MemorySink::new().with_conflict(RELATION_ID));
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        match client
            .handle(&PgOutputMessage::Insert {
                relation_id: RELATION_ID,
                new: tuple(&[Some("1"), Some("a")]),
            })
            .unwrap()
        {
            HandleOutcome::Conflict(conflict) => {
                assert_eq!(conflict.relation_id, RELATION_ID);
                assert_eq!(conflict.reason, "configured conflict");
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        assert_eq!(client.sink().conflicts.len(), 1);
        assert_eq!(client.stats().conflicts, 1);
        assert!(client.sink().applied.is_empty());
    }

    #[test]
    fn origin_is_recorded_per_commit() {
        let mut client = client();
        client
            .handle(&PgOutputMessage::Begin {
                final_lsn: Lsn::new(1),
                commit_time: 2,
                xid: 9,
            })
            .unwrap();
        client
            .handle(&PgOutputMessage::Origin {
                commit_lsn: Lsn::new(3),
                name: "node-a".to_owned(),
            })
            .unwrap();
        assert_eq!(client.origin(), Some("node-a"));
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::Insert {
                relation_id: RELATION_ID,
                new: tuple(&[Some("1"), Some("a")]),
            })
            .unwrap();
        assert_eq!(
            client
                .handle(&PgOutputMessage::Commit {
                    flags: 0,
                    commit_lsn: Lsn::new(10),
                    end_lsn: Lsn::new(20),
                    commit_time: 4,
                })
                .unwrap(),
            HandleOutcome::Committed {
                xid: 9,
                end_lsn: Lsn::new(20),
            }
        );
        assert_eq!(client.origin(), None);
        assert_eq!(client.committed_origins(), [Some("node-a".to_owned())]);
        assert_eq!(client.applied_lsn(), Lsn::new(20));
        assert_eq!(client.sink().commits, [(9, Lsn::new(10))]);
    }

    #[test]
    fn commit_without_begin_is_rejected() {
        let mut client = client();
        let err = client
            .handle(&PgOutputMessage::Commit {
                flags: 0,
                commit_lsn: Lsn::ZERO,
                end_lsn: Lsn::ZERO,
                commit_time: 0,
            })
            .unwrap_err();
        assert!(matches!(err, ReplicationError::Protocol(_)), "{err}");
    }

    #[test]
    fn change_without_relation_is_rejected() {
        let mut client = client();
        let err = client
            .handle(&PgOutputMessage::Insert {
                relation_id: RELATION_ID,
                new: tuple(&[Some("1")]),
            })
            .unwrap_err();
        assert!(matches!(err, ReplicationError::Protocol(_)), "{err}");
    }

    #[test]
    fn tuple_longer_than_relation_is_rejected() {
        let mut client = client();
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        let err = client
            .handle(&PgOutputMessage::Insert {
                relation_id: RELATION_ID,
                new: tuple(&[Some("1"), Some("a"), Some("extra")]),
            })
            .unwrap_err();
        assert!(matches!(err, ReplicationError::Protocol(_)), "{err}");
    }

    #[test]
    fn type_definitions_are_cached() {
        let mut client = client();
        assert_eq!(
            client
                .handle(&PgOutputMessage::Type {
                    type_oid: 23,
                    namespace: "pg_catalog".to_owned(),
                    name: "int4".to_owned(),
                })
                .unwrap(),
            HandleOutcome::Cached
        );
        assert_eq!(
            client.types().get(&23),
            Some(&("pg_catalog".to_owned(), "int4".to_owned()))
        );
    }

    #[test]
    fn logical_messages_go_to_the_sink() {
        let mut client = client();
        client
            .handle(&PgOutputMessage::Message {
                flags: 1,
                lsn: Lsn::new(5),
                prefix: "audit".to_owned(),
                content: b"hello".to_vec(),
            })
            .unwrap();
        assert_eq!(
            client.sink().applied[0],
            SinkChange::Message {
                prefix: "audit".to_owned(),
                content: b"hello".to_vec(),
            }
        );
    }

    #[test]
    fn process_stream_reads_until_eof() {
        let mut client = client();
        let messages = [
            PgOutputMessage::Begin {
                final_lsn: Lsn::new(1),
                commit_time: 0,
                xid: 1,
            },
            PgOutputMessage::Relation(relation()),
            PgOutputMessage::Insert {
                relation_id: RELATION_ID,
                new: tuple(&[Some("1"), Some("a")]),
            },
            PgOutputMessage::Commit {
                flags: 0,
                commit_lsn: Lsn::new(2),
                end_lsn: Lsn::new(3),
                commit_time: 0,
            },
        ];
        let mut stream = Vec::new();
        for message in &messages {
            stream.extend_from_slice(&message.encode_framed().unwrap());
        }
        let outcomes = client.process_stream(&mut stream.as_slice()).unwrap();
        assert_eq!(outcomes.len(), 4);
        assert_eq!(client.sink().applied.len(), 1);
        assert_eq!(client.sink().commits.len(), 1);
    }

    fn stream_commit(xid: u32, commit_lsn: u64, end_lsn: u64) -> PgOutputMessage {
        PgOutputMessage::StreamCommit {
            xid,
            flags: 0,
            commit_lsn: Lsn::new(commit_lsn),
            end_lsn: Lsn::new(end_lsn),
            commit_time: 1,
        }
    }

    #[test]
    fn streamed_transaction_applies_on_commit() {
        let mut client = LogicalReplicationClient::new(MemorySink::new());
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::StreamStart {
                xid: 1,
                first_segment: true,
            })
            .unwrap();
        assert_eq!(
            client
                .handle(&PgOutputMessage::Insert {
                    relation_id: RELATION_ID,
                    new: tuple(&[Some("1"), Some("a")]),
                })
                .unwrap(),
            HandleOutcome::StreamBuffered
        );
        client.handle(&PgOutputMessage::StreamStop).unwrap();
        assert!(client.sink().applied.is_empty());
        assert_eq!(
            client.handle(&stream_commit(1, 10, 20)).unwrap(),
            HandleOutcome::StreamCommitted(1)
        );
        assert_eq!(client.sink().applied.len(), 1);
        assert_eq!(client.sink().commits, [(1, Lsn::new(10))]);
        assert_eq!(client.applied_lsn(), Lsn::new(20));
        assert_eq!(client.stats().streams_committed, 1);
    }

    #[test]
    fn streamed_transaction_discards_on_abort() {
        let mut client = LogicalReplicationClient::new(MemorySink::new());
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::StreamStart {
                xid: 2,
                first_segment: true,
            })
            .unwrap();
        client
            .handle(&PgOutputMessage::Insert {
                relation_id: RELATION_ID,
                new: tuple(&[Some("1"), Some("a")]),
            })
            .unwrap();
        assert_eq!(
            client
                .handle(&PgOutputMessage::StreamAbort { xid: 2, subxid: 3 })
                .unwrap(),
            HandleOutcome::StreamAborted { xid: 2, subxid: 3 }
        );
        client.handle(&stream_commit(2, 10, 20)).unwrap();
        assert!(client.sink().applied.is_empty());
        assert_eq!(client.stats().streams_aborted, 1);
    }

    #[test]
    fn streamed_changes_keep_their_order() {
        let mut client = LogicalReplicationClient::new(MemorySink::new());
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::StreamStart {
                xid: 3,
                first_segment: true,
            })
            .unwrap();
        for id in ["1", "2", "3"] {
            client
                .handle(&PgOutputMessage::Insert {
                    relation_id: RELATION_ID,
                    new: tuple(&[Some(id), None]),
                })
                .unwrap();
        }
        client.handle(&stream_commit(3, 10, 20)).unwrap();
        let ids: Vec<&str> = client
            .sink()
            .applied
            .iter()
            .map(|change| match change {
                SinkChange::Insert { tuple, .. } => tuple[0].value.as_deref().unwrap(),
                other => panic!("expected insert, got {other:?}"),
            })
            .collect();
        assert_eq!(ids, ["1", "2", "3"]);
    }

    #[test]
    fn prepared_transaction_defers_until_commit_prepared() {
        let mut client =
            LogicalReplicationClient::new(MemorySink::new()).with_prepared_transactions(true);
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::BeginPrepare {
                prepare_lsn: Lsn::new(10),
                end_lsn: Lsn::new(20),
                prepare_time: 1,
                xid: 4,
                gid: "g4".to_owned(),
            })
            .unwrap();
        client
            .handle(&PgOutputMessage::Insert {
                relation_id: RELATION_ID,
                new: tuple(&[Some("1"), Some("a")]),
            })
            .unwrap();
        assert_eq!(
            client
                .handle(&PgOutputMessage::Prepare {
                    flags: 0,
                    prepare_lsn: Lsn::new(10),
                    end_lsn: Lsn::new(20),
                    prepare_time: 1,
                    xid: 4,
                    gid: "g4".to_owned(),
                })
                .unwrap(),
            HandleOutcome::Prepared(4)
        );
        assert!(client.sink().applied.is_empty());
        assert_eq!(client.stats().prepared_pending, 1);
        assert_eq!(client.prepared_gid(4), Some("g4"));

        assert_eq!(
            client
                .handle(&PgOutputMessage::CommitPrepared {
                    flags: 0,
                    commit_lsn: Lsn::new(30),
                    end_lsn: Lsn::new(40),
                    commit_time: 2,
                    xid: 4,
                    gid: "g4".to_owned(),
                })
                .unwrap(),
            HandleOutcome::PreparedCommitted(4)
        );
        assert_eq!(client.sink().applied.len(), 1);
        assert_eq!(client.stats().prepared_pending, 0);
        assert_eq!(client.applied_lsn(), Lsn::new(40));
    }

    #[test]
    fn prepared_transaction_rollback_discards_changes() {
        let mut client =
            LogicalReplicationClient::new(MemorySink::new()).with_prepared_transactions(true);
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::BeginPrepare {
                prepare_lsn: Lsn::new(10),
                end_lsn: Lsn::new(20),
                prepare_time: 1,
                xid: 5,
                gid: "g5".to_owned(),
            })
            .unwrap();
        client
            .handle(&PgOutputMessage::Insert {
                relation_id: RELATION_ID,
                new: tuple(&[Some("1"), Some("a")]),
            })
            .unwrap();
        client
            .handle(&PgOutputMessage::Prepare {
                flags: 0,
                prepare_lsn: Lsn::new(10),
                end_lsn: Lsn::new(20),
                prepare_time: 1,
                xid: 5,
                gid: "g5".to_owned(),
            })
            .unwrap();
        assert_eq!(
            client
                .handle(&PgOutputMessage::RollbackPrepared {
                    flags: 0,
                    prepare_end_lsn: Lsn::new(20),
                    rollback_end_lsn: Lsn::new(30),
                    prepare_time: 1,
                    rollback_time: 2,
                    xid: 5,
                    gid: "g5".to_owned(),
                })
                .unwrap(),
            HandleOutcome::PreparedRolledBack(5)
        );
        assert!(client.sink().applied.is_empty());
        assert_eq!(client.stats().prepared_pending, 0);
    }

    #[test]
    fn origin_filter_accepts_any_none_or_a_name() {
        assert_eq!(OriginFilter::parse("any"), OriginFilter::Any);
        assert_eq!(OriginFilter::parse("NONE"), OriginFilter::NoOrigin);
        assert_eq!(
            OriginFilter::parse("node-a"),
            OriginFilter::Named("node-a".to_owned())
        );

        let mut any = LogicalReplicationClient::new(MemorySink::new());
        any.handle(&PgOutputMessage::Relation(relation())).unwrap();
        any.handle(&PgOutputMessage::Origin {
            commit_lsn: Lsn::ZERO,
            name: "node-a".to_owned(),
        })
        .unwrap();
        any.handle(&PgOutputMessage::Insert {
            relation_id: RELATION_ID,
            new: tuple(&[Some("1"), None]),
        })
        .unwrap();
        assert_eq!(any.sink().applied.len(), 1);

        let mut none = LogicalReplicationClient::new(MemorySink::new())
            .with_origin_filter(OriginFilter::NoOrigin);
        none.handle(&PgOutputMessage::Relation(relation())).unwrap();
        none.handle(&PgOutputMessage::Origin {
            commit_lsn: Lsn::ZERO,
            name: "node-a".to_owned(),
        })
        .unwrap();
        none.handle(&PgOutputMessage::Insert {
            relation_id: RELATION_ID,
            new: tuple(&[Some("1"), None]),
        })
        .unwrap();
        assert!(none.sink().applied.is_empty());
        assert_eq!(none.stats().filtered, 1);

        let mut named = LogicalReplicationClient::new(MemorySink::new())
            .with_origin_filter(OriginFilter::Named("node-a".to_owned()));
        named
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        for origin in ["node-a", "node-b"] {
            named
                .handle(&PgOutputMessage::Origin {
                    commit_lsn: Lsn::ZERO,
                    name: origin.to_owned(),
                })
                .unwrap();
            named
                .handle(&PgOutputMessage::Insert {
                    relation_id: RELATION_ID,
                    new: tuple(&[Some("1"), None]),
                })
                .unwrap();
        }
        assert_eq!(named.sink().applied.len(), 1);
    }

    #[test]
    fn sequence_message_is_applied() {
        let mut client = LogicalReplicationClient::new(MemorySink::new());
        client
            .handle(&PgOutputMessage::Sequence(SequenceMessage {
                sequence_id: 42,
                transaction_state: 1,
                last_value: 100,
                increment: 2,
                max_value: 1000,
                min_value: 1,
                cache: 5,
            }))
            .unwrap();
        match &client.sink().applied[0] {
            SinkChange::Sequence {
                sequence_id,
                last_value,
                increment,
                ..
            } => {
                assert_eq!(*sequence_id, 42);
                assert_eq!(*last_value, 100);
                assert_eq!(*increment, 2);
            }
            other => panic!("expected sequence, got {other:?}"),
        }
    }

    #[test]
    fn large_streamed_transaction_spills_and_still_applies() {
        let spill = TempDir::new("logical_spill");
        let mut client = LogicalReplicationClient::new(MemorySink::new())
            .with_spill_threshold(1)
            .with_spill_dir(spill.path());
        client
            .handle(&PgOutputMessage::Relation(relation()))
            .unwrap();
        client
            .handle(&PgOutputMessage::StreamStart {
                xid: 6,
                first_segment: true,
            })
            .unwrap();
        for index in 0..20u32 {
            client
                .handle(&PgOutputMessage::Insert {
                    relation_id: RELATION_ID,
                    new: tuple(&[Some(&index.to_string()), Some("payload")]),
                })
                .unwrap();
        }
        assert!(
            std::fs::read_dir(spill.path()).unwrap().next().is_some(),
            "the stream buffer should have spilled"
        );
        client.handle(&stream_commit(6, 10, 20)).unwrap();
        assert_eq!(client.sink().applied.len(), 20);
        assert!(client.stats().streams_spilled >= 1);
        assert!(std::fs::read_dir(spill.path()).unwrap().next().is_none());
    }
}
