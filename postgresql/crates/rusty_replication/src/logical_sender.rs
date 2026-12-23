//! The logical WAL sender: streaming decoded changes to a subscriber.
//!
//! A [`LogicalWalSender`] is created from a
//! `START_REPLICATION SLOT <slot> LOGICAL <lsn> (...)` command.  It scans WAL
//! from the requested LSN with [`rusty_wal`]'s reader, feeds each record to a
//! [`LogicalDecoder`], and turns committed transactions into `pgoutput`
//! messages.  A [`LogicalStreamBatch`] carries those messages, framed as
//! `XLogData` inside `CopyData` by [`LogicalStreamBatch::xlog_data`].
//!
//! Standby replies advance `confirmed_flush_lsn`.  [`LogicalWalSender`] can
//! also write the decoder's horizons back into a slot and prune WAL segments
//! that are no longer needed.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rusty_wal::{Lsn, TimelineId, WalError, WalReader};

use crate::error::ReplicationError;
use crate::logical_decoder::{
    Change, ColumnValue, LogicalDecoder, RelationInfo, StreamEvent, Transaction,
};
use crate::pgoutput::{
    OldTuple, PgOutputMessage, RelationColumn, RelationMessage, TupleColumn, TupleData,
};
use crate::protocol::{PrimaryMessage, ReplicationCommand, StandbyMessage, now_pg_micros};
use crate::publication::{ChangeOp, Publication, any_allows, published_columns};
use crate::slot::{ReplicationSlot, SlotHorizon, SlotStore};
use crate::wal_sender::{DEFAULT_WAIT_TIMEOUT, WalWakeup};

/// Configuration for a [`LogicalWalSender`].
#[derive(Clone, Debug)]
pub struct LogicalSenderConfig {
    /// Directory holding the WAL segments.
    pub wal_dir: PathBuf,
    /// WAL segment size in bytes.
    pub segment_size: u64,
    /// Timeline to read.
    pub timeline: TimelineId,
    /// How long to wait for new WAL before returning control.
    pub wait_timeout: Duration,
    /// Whether the decoder emits streaming events for in-progress
    /// transactions instead of only completed ones.
    pub streaming: bool,
}

impl LogicalSenderConfig {
    /// Creates a configuration with default timeline and wait timeout.
    pub fn new(wal_dir: impl Into<PathBuf>, segment_size: u64) -> Self {
        Self {
            wal_dir: wal_dir.into(),
            segment_size,
            timeline: TimelineId::FIRST,
            wait_timeout: DEFAULT_WAIT_TIMEOUT,
            streaming: false,
        }
    }

    /// Enables or disables streaming of in-progress transactions.
    pub fn with_streaming(mut self, streaming: bool) -> Self {
        self.streaming = streaming;
        self
    }

    /// Sets the timeline.
    pub fn with_timeline(mut self, timeline: TimelineId) -> Self {
        self.timeline = timeline;
        self
    }

    /// Sets the wait timeout.
    pub fn with_wait_timeout(mut self, wait_timeout: Duration) -> Self {
        self.wait_timeout = wait_timeout;
        self
    }
}

/// A run of `pgoutput` messages produced from committed transactions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalStreamBatch {
    /// WAL LSN where the batch starts.
    pub start_lsn: Lsn,
    /// WAL LSN just past the last decoded commit.
    pub end_lsn: Lsn,
    /// Messages in order: Begin, relations and changes, Commit.
    pub messages: Vec<PgOutputMessage>,
}

impl LogicalStreamBatch {
    /// Concatenates the encoded `pgoutput` messages.
    ///
    /// # Errors
    ///
    /// Propagates message encoding errors.
    pub fn payload(&self) -> Result<Vec<u8>, ReplicationError> {
        let mut out = Vec::new();
        for message in &self.messages {
            out.extend_from_slice(&message.encode()?);
        }
        Ok(out)
    }

    /// Builds the `XLogData` message carrying this batch.
    ///
    /// # Errors
    ///
    /// Propagates message encoding errors.
    pub fn xlog_data(
        &self,
        wal_end: Lsn,
        send_time_micros: i64,
    ) -> Result<PrimaryMessage, ReplicationError> {
        Ok(PrimaryMessage::XLogData {
            start_lsn: self.start_lsn,
            wal_end,
            send_time_micros,
            data: self.payload()?,
        })
    }
}

/// Result of writing a decoder horizon back to a slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotMaintenance {
    /// Updated slot state.
    pub slot: ReplicationSlot,
    /// WAL segment numbers that must be kept.
    pub retained_segments: Vec<u64>,
}

/// Streams logical changes decoded from local WAL.
pub struct LogicalWalSender {
    config: LogicalSenderConfig,
    decoder: LogicalDecoder,
    wakeup: Arc<WalWakeup>,
    position: Lsn,
    confirmed_flush_lsn: Lsn,
    slot_name: String,
    proto_version: u32,
    publication_names: Vec<String>,
    publications: Vec<Publication>,
    sent_relations: HashSet<u32>,
    relation_generation: u64,
    reply_due: bool,
    want_reply: bool,
    batches: u64,
}

impl LogicalWalSender {
    /// Starts a sender from a logical `START_REPLICATION` command.
    ///
    /// `publications` are the already-loaded publications named by the
    /// command; filtering uses the union of their table and column rules.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Config`] when the command is not a logical
    /// start or asks for an unsupported protocol version.
    pub fn start(
        config: LogicalSenderConfig,
        command: &ReplicationCommand,
        publications: Vec<Publication>,
        wakeup: Arc<WalWakeup>,
    ) -> Result<Self, ReplicationError> {
        let ReplicationCommand::StartLogicalReplication {
            slot_name,
            start_lsn,
            proto_version,
            publication_names,
        } = command
        else {
            return Err(ReplicationError::Config(
                "LogicalWalSender needs START_REPLICATION ... LOGICAL".to_owned(),
            ));
        };
        if !(1..=4).contains(proto_version) {
            return Err(ReplicationError::Config(format!(
                "unsupported logical protocol version {proto_version}"
            )));
        }
        let mut decoder = LogicalDecoder::new();
        decoder.set_streaming(config.streaming);
        Ok(Self {
            config,
            decoder,
            wakeup,
            position: *start_lsn,
            confirmed_flush_lsn: *start_lsn,
            slot_name: slot_name.clone(),
            proto_version: *proto_version,
            publication_names: publication_names.clone(),
            publications,
            sent_relations: HashSet::new(),
            relation_generation: 0,
            reply_due: false,
            want_reply: false,
            batches: 0,
        })
    }

    /// The next WAL LSN the sender will read.
    pub fn position(&self) -> Lsn {
        self.position
    }

    /// The last confirmed flush position.
    pub fn confirmed_flush_lsn(&self) -> Lsn {
        self.confirmed_flush_lsn
    }

    /// The slot this sender streams from.
    pub fn slot_name(&self) -> &str {
        &self.slot_name
    }

    /// The negotiated output protocol version.
    pub fn proto_version(&self) -> u32 {
        self.proto_version
    }

    /// Publications named by the start command.
    pub fn publication_names(&self) -> &[String] {
        &self.publication_names
    }

    /// Number of batches produced.
    pub fn batches(&self) -> u64 {
        self.batches
    }

    /// The decoder, including its relation cache and pending transactions.
    pub fn decoder(&self) -> &LogicalDecoder {
        &self.decoder
    }

    /// Whether the subscriber asked for a keepalive that has not been sent.
    pub fn reply_due(&self) -> bool {
        self.reply_due
    }

    /// Asks the subscriber for a status update in the next keepalive.
    pub fn request_reply(&mut self) {
        self.want_reply = true;
    }

    /// The current end of WAL known to the sender.
    pub fn wal_end(&self) -> Lsn {
        self.wakeup.end()
    }

    /// Reads WAL until a transaction commits and returns its messages.
    ///
    /// `Ok(None)` means no complete transaction is available yet: the WAL end
    /// was reached (after waiting up to the configured timeout) or the current
    /// segment has a torn tail.  The caller can send a keepalive and retry.
    ///
    /// # Errors
    ///
    /// Propagates WAL, heap and decoding errors.
    pub fn next_batch(&mut self) -> Result<Option<LogicalStreamBatch>, ReplicationError> {
        let batch_start = self.position;
        if self.position >= self.wakeup.end() {
            let Some(target) = self.position.checked_add(1) else {
                return Ok(None);
            };
            if !self.wakeup.wait_until(target, self.config.wait_timeout) {
                return Ok(None);
            }
        }
        let mut reader = match WalReader::open(
            &self.config.wal_dir,
            self.config.timeline,
            self.config.segment_size,
            self.position,
        ) {
            Ok(reader) => reader,
            Err(WalError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        loop {
            match reader.next_record()? {
                Some(record) => {
                    self.position = record.lsn + record.total_len() as u64;
                    self.decoder.process(&record)?;
                    let completed = self.decoder.take_completed();
                    if self.config.streaming {
                        let events = self.decoder.take_stream_events();
                        if !events.is_empty() {
                            self.confirmed_flush_lsn = self
                                .confirmed_flush_lsn
                                .max(self.decoder.confirmed_flush_lsn());
                            let batch = self.build_stream_batch(events, batch_start)?;
                            self.batches += 1;
                            return Ok(Some(batch));
                        }
                        continue;
                    }
                    if !completed.is_empty() {
                        self.confirmed_flush_lsn = self
                            .confirmed_flush_lsn
                            .max(self.decoder.confirmed_flush_lsn());
                        let batch = self.build_batch(completed)?;
                        self.batches += 1;
                        return Ok(Some(batch));
                    }
                }
                None => return Ok(None),
            }
        }
    }

    fn build_batch(
        &mut self,
        transactions: Vec<Transaction>,
    ) -> Result<LogicalStreamBatch, ReplicationError> {
        let start_lsn = transactions
            .first()
            .map(|transaction| transaction.begin_lsn)
            .unwrap_or(self.position);
        let end_lsn = transactions
            .last()
            .map(|transaction| transaction.end_lsn)
            .unwrap_or(self.position);
        let mut messages = Vec::new();
        for transaction in transactions {
            messages.push(PgOutputMessage::Begin {
                final_lsn: transaction.commit_lsn,
                commit_time: transaction.commit_time,
                xid: transaction.xid,
            });
            for change in transaction.changes {
                let Some(change) = self.filter_change(change) else {
                    continue;
                };
                if let Some(relation_id) = change_relation_id(&change) {
                    self.emit_relation(relation_id, &mut messages);
                }
                messages.push(change_to_message(change, transaction.commit_lsn));
            }
            messages.push(PgOutputMessage::Commit {
                flags: 0,
                commit_lsn: transaction.commit_lsn,
                end_lsn: transaction.end_lsn,
                commit_time: transaction.commit_time,
            });
        }
        Ok(LogicalStreamBatch {
            start_lsn,
            end_lsn,
            messages,
        })
    }

    fn build_stream_batch(
        &mut self,
        events: Vec<StreamEvent>,
        start_lsn: Lsn,
    ) -> Result<LogicalStreamBatch, ReplicationError> {
        let end_lsn = self.position;
        let mut messages = Vec::new();
        for event in events {
            match event {
                StreamEvent::Start { xid, first_segment } => {
                    messages.push(PgOutputMessage::StreamStart { xid, first_segment });
                }
                StreamEvent::Change { change, .. } => {
                    self.push_change_message(change, end_lsn, &mut messages);
                }
                StreamEvent::Stop { .. } => messages.push(PgOutputMessage::StreamStop),
                StreamEvent::Commit {
                    xid,
                    commit_lsn,
                    end_lsn,
                    commit_time,
                } => messages.push(PgOutputMessage::StreamCommit {
                    xid,
                    flags: 0,
                    commit_lsn,
                    end_lsn,
                    commit_time,
                }),
                StreamEvent::Abort { xid, subxid } => {
                    messages.push(PgOutputMessage::StreamAbort { xid, subxid });
                }
                StreamEvent::Prepare {
                    xid,
                    gid,
                    prepare_lsn,
                    end_lsn,
                    prepare_time,
                    changes,
                } => {
                    messages.push(PgOutputMessage::BeginPrepare {
                        prepare_lsn,
                        end_lsn,
                        prepare_time,
                        xid,
                        gid: gid.clone(),
                    });
                    for change in changes {
                        self.push_change_message(change, end_lsn, &mut messages);
                    }
                    messages.push(PgOutputMessage::Prepare {
                        flags: 0,
                        prepare_lsn,
                        end_lsn,
                        prepare_time,
                        xid,
                        gid,
                    });
                }
                StreamEvent::StreamPrepare {
                    xid,
                    gid,
                    prepare_lsn,
                    end_lsn,
                    prepare_time,
                } => messages.push(PgOutputMessage::StreamPrepare {
                    flags: 0,
                    prepare_lsn,
                    end_lsn,
                    prepare_time,
                    xid,
                    gid,
                }),
                StreamEvent::CommitPrepared {
                    xid,
                    gid,
                    commit_lsn,
                    end_lsn,
                    commit_time,
                } => messages.push(PgOutputMessage::CommitPrepared {
                    flags: 0,
                    commit_lsn,
                    end_lsn,
                    commit_time,
                    xid,
                    gid,
                }),
                StreamEvent::RollbackPrepared {
                    xid,
                    gid,
                    prepare_end_lsn,
                    rollback_end_lsn,
                    prepare_time,
                    rollback_time,
                } => messages.push(PgOutputMessage::RollbackPrepared {
                    flags: 0,
                    prepare_end_lsn,
                    rollback_end_lsn,
                    prepare_time,
                    rollback_time,
                    xid,
                    gid,
                }),
            }
        }
        Ok(LogicalStreamBatch {
            start_lsn,
            end_lsn,
            messages,
        })
    }

    fn push_change_message(
        &mut self,
        change: Change,
        lsn: Lsn,
        messages: &mut Vec<PgOutputMessage>,
    ) {
        let Some(change) = self.filter_change(change) else {
            return;
        };
        if let Some(relation_id) = change_relation_id(&change) {
            self.emit_relation(relation_id, messages);
        }
        messages.push(change_to_message(change, lsn));
    }

    fn filter_change(&self, change: Change) -> Option<Change> {
        if self.publications.is_empty() {
            return Some(change);
        }
        match change {
            Change::Insert { relation_id, tuple } => {
                if !any_allows(&self.publications, relation_id, ChangeOp::Insert) {
                    return None;
                }
                let allowed = published_columns(&self.publications, relation_id, ChangeOp::Insert);
                project_tuple(tuple, allowed.as_deref())
                    .map(|tuple| Change::Insert { relation_id, tuple })
            }
            Change::Update {
                relation_id,
                old,
                new,
            } => {
                if !any_allows(&self.publications, relation_id, ChangeOp::Update) {
                    return None;
                }
                let allowed = published_columns(&self.publications, relation_id, ChangeOp::Update);
                let old = old.and_then(|tuple| project_tuple(tuple, allowed.as_deref()));
                let new = project_tuple(new, allowed.as_deref())?;
                Some(Change::Update {
                    relation_id,
                    old,
                    new,
                })
            }
            Change::Delete { relation_id, old } => {
                if !any_allows(&self.publications, relation_id, ChangeOp::Delete) {
                    return None;
                }
                let allowed = published_columns(&self.publications, relation_id, ChangeOp::Delete);
                project_tuple(old, allowed.as_deref())
                    .map(|old| Change::Delete { relation_id, old })
            }
            Change::Truncate { relation_ids } => {
                let relation_ids: Vec<u32> = relation_ids
                    .into_iter()
                    .filter(|relation_id| {
                        any_allows(&self.publications, *relation_id, ChangeOp::Truncate)
                    })
                    .collect();
                if relation_ids.is_empty() {
                    None
                } else {
                    Some(Change::Truncate { relation_ids })
                }
            }
            Change::Message { prefix, content } => Some(Change::Message { prefix, content }),
        }
    }

    fn emit_relation(&mut self, relation_id: u32, messages: &mut Vec<PgOutputMessage>) {
        let generation = self.decoder.relations().generation();
        if generation != self.relation_generation {
            self.sent_relations.clear();
            self.relation_generation = generation;
        }
        if self.sent_relations.contains(&relation_id) {
            return;
        }
        let relation = self
            .decoder
            .relations()
            .get(relation_id)
            .map(relation_message);
        if let Some(relation) = relation {
            messages.push(PgOutputMessage::Relation(relation));
            self.sent_relations.insert(relation_id);
        }
    }

    /// Applies a standby reply.
    ///
    /// A status update advances the confirmed flush LSN, optionally updates
    /// the persisted slot, and remembers a keepalive request.  Hot standby
    /// feedback is accepted but has no effect on the logical horizon.
    ///
    /// # Errors
    ///
    /// Propagates slot I/O and consistency errors.
    pub fn apply_feedback(
        &mut self,
        message: &StandbyMessage,
        store: Option<&SlotStore>,
    ) -> Result<Option<Lsn>, ReplicationError> {
        match message {
            StandbyMessage::StatusUpdate {
                flush_lsn,
                reply_requested,
                ..
            } => {
                let target = self
                    .confirmed_flush_lsn
                    .max(*flush_lsn)
                    .max(self.decoder.confirmed_flush_lsn());
                if target > self.decoder.confirmed_flush_lsn() {
                    self.decoder.set_confirmed_flush(target)?;
                }
                self.confirmed_flush_lsn = target;
                if let Some(store) = store {
                    let slot = store.load(&self.slot_name)?;
                    if target > slot.confirmed_flush_lsn {
                        store.advance_confirmed_flush(&self.slot_name, target)?;
                    }
                }
                if *reply_requested {
                    self.reply_due = true;
                }
                Ok(Some(target))
            }
            StandbyMessage::HotStandbyFeedback { .. } => Ok(None),
        }
    }

    /// Builds a keepalive carrying the current WAL end.
    ///
    /// A pending reply request from the subscriber is cleared and a pending
    /// request for the subscriber to answer is consumed.
    pub fn keepalive(&mut self) -> PrimaryMessage {
        self.reply_due = false;
        let reply_requested = std::mem::take(&mut self.want_reply);
        PrimaryMessage::Keepalive {
            wal_end: self.wakeup.end(),
            send_time_micros: now_pg_micros(),
            reply_requested,
        }
    }

    /// Writes the decoder horizon into the slot and computes retained WAL.
    ///
    /// `restart_lsn` is the LSN of the oldest running transaction, or the
    /// confirmed flush position when nothing is in flight.  When `prune` is
    /// set, WAL segments below the slot's restart position are removed; only
    /// do that when no other slot needs them.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::InvalidLsn`] when a horizon would move
    /// backwards and propagates slot I/O errors.
    pub fn maintain_slot(
        &self,
        store: &SlotStore,
        prune: bool,
    ) -> Result<SlotMaintenance, ReplicationError> {
        let confirmed = self
            .confirmed_flush_lsn
            .max(self.decoder.confirmed_flush_lsn());
        let restart = self.decoder.oldest_pending_lsn().unwrap_or(confirmed);
        let horizon = SlotHorizon {
            confirmed_flush_lsn: confirmed,
            restart_lsn: restart,
            catalog_xmin: self.decoder.catalog_xmin(),
            xmin: self.decoder.xmin(),
        };
        let slot = store.maintain(&self.slot_name, horizon)?;
        let retained_segments = if prune {
            store.prune_wal(
                &self.slot_name,
                &self.config.wal_dir,
                self.position,
                self.config.segment_size,
                self.config.timeline,
            )?
        } else {
            store.wal_segments_to_retain(
                &self.slot_name,
                self.position,
                self.config.segment_size,
                self.config.timeline,
            )?
        };
        Ok(SlotMaintenance {
            slot,
            retained_segments,
        })
    }
}

fn project_tuple(tuple: Vec<ColumnValue>, allowed: Option<&[String]>) -> Option<Vec<ColumnValue>> {
    let projected: Vec<ColumnValue> = match allowed {
        Some(allowed) => tuple
            .into_iter()
            .filter(|column| allowed.iter().any(|name| name == &column.name))
            .collect(),
        None => tuple,
    };
    if projected.is_empty() {
        None
    } else {
        Some(projected)
    }
}

fn change_relation_id(change: &Change) -> Option<u32> {
    match change {
        Change::Insert { relation_id, .. }
        | Change::Update { relation_id, .. }
        | Change::Delete { relation_id, .. } => Some(*relation_id),
        Change::Truncate { .. } | Change::Message { .. } => None,
    }
}

fn relation_message(relation: &RelationInfo) -> RelationMessage {
    RelationMessage {
        relation_id: relation.relation_id,
        namespace: relation.namespace.clone(),
        name: relation.name.clone(),
        replica_identity: relation.replica_identity,
        columns: relation
            .columns
            .iter()
            .map(|column| RelationColumn {
                flags: column.flags,
                name: column.name.clone(),
                type_oid: column.type_oid,
                type_modifier: column.type_modifier,
            })
            .collect(),
    }
}

fn tuple_data(tuple: Vec<ColumnValue>) -> TupleData {
    TupleData::new(
        tuple
            .into_iter()
            .map(|column| match column.value {
                Some(value) => TupleColumn::Text(value.into_bytes()),
                None => TupleColumn::Null,
            })
            .collect(),
    )
}

fn change_to_message(change: Change, commit_lsn: Lsn) -> PgOutputMessage {
    match change {
        Change::Insert { relation_id, tuple } => PgOutputMessage::Insert {
            relation_id,
            new: tuple_data(tuple),
        },
        Change::Update {
            relation_id,
            old,
            new,
        } => PgOutputMessage::Update {
            relation_id,
            old: old.map(|tuple| OldTuple::Old(tuple_data(tuple))),
            new: tuple_data(new),
        },
        Change::Delete { relation_id, old } => PgOutputMessage::Delete {
            relation_id,
            old: OldTuple::Old(tuple_data(old)),
        },
        Change::Truncate { relation_ids } => PgOutputMessage::Truncate {
            options: 0,
            relation_ids,
        },
        Change::Message { prefix, content } => PgOutputMessage::Message {
            flags: 1,
            lsn: commit_lsn,
            prefix,
            content,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rusty_heap::{HEAP_RMID, HeapRecord, encode_tuple};
    use rusty_mvcc::{CommandId, HeapTupleHeader, TransactionId};
    use rusty_types::Datum;
    use rusty_wal::{Lsn, SegmentNaming, TimelineId, WalConfig, WalWriter};

    use super::{LogicalSenderConfig, LogicalWalSender};
    use crate::logical_client::{HandleOutcome, LogicalReplicationClient, MemorySink};
    use crate::logical_decoder::{ColumnInfo, LogicalRecord, RelationInfo};
    use crate::pgoutput::PgOutputMessage;
    use crate::protocol::{PrimaryMessage, ReplicationCommand, StandbyMessage};
    use crate::publication::{Publication, PublicationTable};
    use crate::slot::SlotStore;
    use crate::test_support::TempDir;
    use crate::wal_sender::WalWakeup;

    const RELATION_ID: u32 = 16_384;

    struct Fixture {
        dir: TempDir,
        writer: WalWriter,
    }

    impl Fixture {
        fn new(tag: &str, segment_size: u64) -> Self {
            let dir = TempDir::new(tag);
            let writer = WalWriter::create(dir.path(), WalConfig::new(segment_size)).unwrap();
            Self { dir, writer }
        }

        fn end(&self) -> Lsn {
            self.writer.write_lsn()
        }

        fn logical(&mut self, record: LogicalRecord) -> Lsn {
            let wal = record.to_wal_record().unwrap();
            self.writer.append_record(&wal).unwrap()
        }

        fn heap(&mut self, record: &HeapRecord) {
            self.writer
                .append(
                    record.xid,
                    HEAP_RMID,
                    record.info(),
                    &record.encode().unwrap(),
                )
                .unwrap();
        }

        fn finish(mut self) -> TempDir {
            self.writer.flush().unwrap();
            drop(self.writer);
            self.dir
        }
    }

    fn relation() -> RelationInfo {
        RelationInfo::new(
            RELATION_ID,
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

    fn command(start: Lsn) -> ReplicationCommand {
        ReplicationCommand::StartLogicalReplication {
            slot_name: "sub".to_owned(),
            start_lsn: start,
            proto_version: 1,
            publication_names: vec!["pub".to_owned()],
        }
    }

    fn write_committed_insert(fixture: &mut Fixture, xid: u32) -> Lsn {
        fixture.logical(LogicalRecord::Begin {
            xid,
            commit_time: 1,
        });
        fixture.logical(LogicalRecord::Relation(relation()));
        fixture.heap(&HeapRecord::insert(
            0,
            0,
            xid,
            tuple(xid, &[Datum::Int4(1), Datum::Text("a".to_owned())]),
        ));
        let commit_lsn = fixture.end();
        let end_lsn = commit_lsn + 32;
        fixture.logical(LogicalRecord::Commit {
            xid,
            commit_lsn,
            end_lsn,
            commit_time: 2,
        });
        end_lsn
    }

    #[test]
    fn streams_begin_relation_insert_commit() {
        let mut fixture = Fixture::new("logical_sender_stream", 1024);
        let end_lsn = write_committed_insert(&mut fixture, 10);
        let wal_end = fixture.end();
        let dir = fixture.finish();

        let config = LogicalSenderConfig::new(dir.path(), 1024);
        let mut sender = LogicalWalSender::start(
            config,
            &command(Lsn::ZERO),
            Vec::new(),
            Arc::new(WalWakeup::new(wal_end)),
        )
        .unwrap();
        let batch = sender.next_batch().unwrap().unwrap();
        assert_eq!(batch.start_lsn, Lsn::ZERO);
        assert_eq!(batch.end_lsn, end_lsn);
        assert_eq!(batch.messages.len(), 4);
        assert!(matches!(
            batch.messages[0],
            PgOutputMessage::Begin { xid: 10, .. }
        ));
        assert!(matches!(batch.messages[1], PgOutputMessage::Relation(_)));
        assert!(matches!(batch.messages[2], PgOutputMessage::Insert { .. }));
        assert!(matches!(batch.messages[3], PgOutputMessage::Commit { .. }));

        let mut expected = Vec::new();
        for message in &batch.messages {
            expected.extend_from_slice(&message.encode().unwrap());
        }
        assert_eq!(batch.payload().unwrap(), expected);
        match batch.xlog_data(wal_end, 123).unwrap() {
            PrimaryMessage::XLogData {
                start_lsn,
                wal_end: reported,
                send_time_micros,
                data,
            } => {
                assert_eq!(start_lsn, batch.start_lsn);
                assert_eq!(reported, wal_end);
                assert_eq!(send_time_micros, 123);
                assert_eq!(data, expected);
            }
            other => panic!("expected XLogData, got {other:?}"),
        }
    }

    #[test]
    fn batch_applies_through_the_subscriber() {
        let mut fixture = Fixture::new("logical_sender_end_to_end", 1024);
        write_committed_insert(&mut fixture, 15);
        let wal_end = fixture.end();
        let dir = fixture.finish();
        let config = LogicalSenderConfig::new(dir.path(), 1024);
        let mut sender = LogicalWalSender::start(
            config,
            &command(Lsn::ZERO),
            Vec::new(),
            Arc::new(WalWakeup::new(wal_end)),
        )
        .unwrap();
        let batch = sender.next_batch().unwrap().unwrap();
        let mut client = LogicalReplicationClient::new(MemorySink::new());
        let outcomes = client.handle_xlog_data(&batch.payload().unwrap()).unwrap();
        assert!(matches!(outcomes[0], HandleOutcome::Began(15)));
        assert_eq!(client.sink().applied.len(), 1);
        assert_eq!(client.sink().commits.len(), 1);
    }

    #[test]
    fn confirmed_lsn_advances_from_feedback() {
        let mut fixture = Fixture::new("logical_sender_feedback", 1024);
        let end_lsn = write_committed_insert(&mut fixture, 10);
        let wal_end = fixture.end();
        let dir = fixture.finish();
        let store = SlotStore::new(dir.path().join("pg_replslot"));
        store.create_logical("sub", "pgoutput", Lsn::ZERO).unwrap();

        let config = LogicalSenderConfig::new(dir.path(), 1024);
        let mut sender = LogicalWalSender::start(
            config,
            &command(Lsn::ZERO),
            Vec::new(),
            Arc::new(WalWakeup::new(wal_end)),
        )
        .unwrap();
        sender.next_batch().unwrap().unwrap();
        let feedback = StandbyMessage::StatusUpdate {
            write_lsn: end_lsn,
            flush_lsn: end_lsn,
            apply_lsn: end_lsn,
            client_time_micros: 0,
            reply_requested: true,
        };
        assert_eq!(
            sender.apply_feedback(&feedback, Some(&store)).unwrap(),
            Some(end_lsn)
        );
        assert_eq!(sender.confirmed_flush_lsn(), end_lsn);
        assert!(sender.reply_due());
        assert_eq!(store.load("sub").unwrap().confirmed_flush_lsn, end_lsn);

        // Stale feedback never moves the position backwards.
        let stale = StandbyMessage::StatusUpdate {
            write_lsn: Lsn::new(1),
            flush_lsn: Lsn::new(1),
            apply_lsn: Lsn::new(1),
            client_time_micros: 0,
            reply_requested: false,
        };
        assert_eq!(
            sender.apply_feedback(&stale, Some(&store)).unwrap(),
            Some(end_lsn)
        );
        assert_eq!(sender.confirmed_flush_lsn(), end_lsn);
    }

    #[test]
    fn keepalive_honours_reply_requests() {
        let fixture = Fixture::new("logical_sender_keepalive", 1024);
        let wal_end = fixture.end();
        let dir = fixture.finish();
        let config =
            LogicalSenderConfig::new(dir.path(), 1024).with_wait_timeout(Duration::from_millis(10));
        let mut sender = LogicalWalSender::start(
            config,
            &command(Lsn::ZERO),
            Vec::new(),
            Arc::new(WalWakeup::new(wal_end)),
        )
        .unwrap();
        assert!(sender.next_batch().unwrap().is_none());
        match sender.keepalive() {
            PrimaryMessage::Keepalive {
                wal_end: reported,
                reply_requested,
                ..
            } => {
                assert_eq!(reported, wal_end);
                assert!(!reply_requested);
            }
            other => panic!("expected keepalive, got {other:?}"),
        }
        sender.request_reply();
        match sender.keepalive() {
            PrimaryMessage::Keepalive {
                reply_requested, ..
            } => assert!(reply_requested),
            other => panic!("expected keepalive, got {other:?}"),
        }
    }

    #[test]
    fn publication_filters_the_stream() {
        let publication = Publication::new("pub")
            .with_table(PublicationTable::all(RELATION_ID).with_ops(true, false, true, false));
        let mut fixture = Fixture::new("logical_sender_filter", 1024);
        fixture.logical(LogicalRecord::Begin {
            xid: 20,
            commit_time: 0,
        });
        fixture.logical(LogicalRecord::Relation(relation()));
        fixture.heap(&HeapRecord::insert(
            0,
            0,
            20,
            tuple(20, &[Datum::Int4(1), Datum::Text("a".to_owned())]),
        ));
        fixture.heap(&HeapRecord::update_hot(
            0,
            0,
            1,
            2,
            20,
            0,
            tuple(20, &[Datum::Int4(1), Datum::Text("b".to_owned())]),
        ));
        let commit_lsn = fixture.end();
        fixture.logical(LogicalRecord::Commit {
            xid: 20,
            commit_lsn,
            end_lsn: commit_lsn + 8,
            commit_time: 0,
        });
        let wal_end = fixture.end();
        let dir = fixture.finish();

        let config = LogicalSenderConfig::new(dir.path(), 1024);
        let mut sender = LogicalWalSender::start(
            config,
            &command(Lsn::ZERO),
            vec![publication],
            Arc::new(WalWakeup::new(wal_end)),
        )
        .unwrap();
        let batch = sender.next_batch().unwrap().unwrap();
        let updates = batch
            .messages
            .iter()
            .filter(|message| matches!(message, PgOutputMessage::Update { .. }))
            .count();
        let inserts = batch
            .messages
            .iter()
            .filter(|message| matches!(message, PgOutputMessage::Insert { .. }))
            .count();
        assert_eq!(inserts, 1);
        assert_eq!(updates, 0);
    }

    #[test]
    fn slot_horizon_tracks_pending_transaction_and_retains_wal() {
        let mut fixture = Fixture::new("logical_sender_horizon", 64);
        write_committed_insert(&mut fixture, 30);
        let begin_lsn = fixture.logical(LogicalRecord::Begin {
            xid: 31,
            commit_time: 0,
        });
        fixture.logical(LogicalRecord::Relation(relation()));
        fixture.heap(&HeapRecord::insert(
            0,
            1,
            31,
            tuple(31, &[Datum::Int4(2), Datum::Text("b".to_owned())]),
        ));
        let wal_end = fixture.end();
        let dir = fixture.finish();

        let store = SlotStore::new(dir.path().join("pg_replslot"));
        store.create_logical("sub", "pgoutput", Lsn::ZERO).unwrap();
        let config =
            LogicalSenderConfig::new(dir.path(), 64).with_wait_timeout(Duration::from_millis(10));
        let mut sender = LogicalWalSender::start(
            config,
            &command(Lsn::ZERO),
            Vec::new(),
            Arc::new(WalWakeup::new(wal_end)),
        )
        .unwrap();
        sender.next_batch().unwrap().unwrap();
        let first = sender.maintain_slot(&store, false).unwrap();
        assert_eq!(first.slot.restart_lsn, sender.confirmed_flush_lsn());

        assert!(sender.next_batch().unwrap().is_none());
        let maintenance = sender.maintain_slot(&store, true).unwrap();
        assert_eq!(maintenance.slot.xmin, 31);
        assert_eq!(maintenance.slot.restart_lsn, begin_lsn);
        assert!(
            maintenance.retained_segments.contains(
                &SegmentNaming::new(TimelineId::FIRST, 64)
                    .unwrap()
                    .segment_number(begin_lsn)
            )
        );
        assert!(
            !SegmentNaming::new(TimelineId::FIRST, 64)
                .unwrap()
                .path(dir.path(), 0)
                .exists()
        );
    }

    #[test]
    fn streaming_sender_emits_stream_messages() {
        let mut fixture = Fixture::new("logical_sender_streaming", 1024);
        fixture.logical(LogicalRecord::Begin {
            xid: 50,
            commit_time: 0,
        });
        fixture.logical(LogicalRecord::Relation(relation()));
        fixture.heap(&HeapRecord::insert(
            0,
            0,
            50,
            tuple(50, &[Datum::Int4(1), Datum::Text("a".to_owned())]),
        ));
        let commit_lsn = fixture.end();
        fixture.logical(LogicalRecord::Commit {
            xid: 50,
            commit_lsn,
            end_lsn: commit_lsn + 8,
            commit_time: 0,
        });
        let wal_end = fixture.end();
        let dir = fixture.finish();

        let config = LogicalSenderConfig::new(dir.path(), 1024).with_streaming(true);
        let mut sender = LogicalWalSender::start(
            config,
            &command(Lsn::ZERO),
            Vec::new(),
            Arc::new(WalWakeup::new(wal_end)),
        )
        .unwrap();
        let mut messages = Vec::new();
        while let Some(batch) = sender.next_batch().unwrap() {
            let done = batch
                .messages
                .iter()
                .any(|message| matches!(message, PgOutputMessage::StreamCommit { .. }));
            messages.extend(batch.messages);
            if done {
                break;
            }
        }
        assert!(
            matches!(messages[0], PgOutputMessage::StreamStart { xid: 50, .. }),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, PgOutputMessage::Relation(_)))
        );
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, PgOutputMessage::Insert { .. }))
        );
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, PgOutputMessage::StreamStop))
        );
        assert!(matches!(
            messages.last(),
            Some(PgOutputMessage::StreamCommit { xid: 50, .. })
        ));
    }

    #[test]
    fn restart_from_slot_lsn_skips_earlier_changes() {
        let mut fixture = Fixture::new("logical_sender_restart", 1024);
        write_committed_insert(&mut fixture, 40);
        let restart = fixture.end();
        fixture.logical(LogicalRecord::Begin {
            xid: 41,
            commit_time: 0,
        });
        fixture.logical(LogicalRecord::Relation(relation()));
        fixture.heap(&HeapRecord::insert(
            0,
            1,
            41,
            tuple(41, &[Datum::Int4(3), Datum::Text("c".to_owned())]),
        ));
        let commit_lsn = fixture.end();
        fixture.logical(LogicalRecord::Commit {
            xid: 41,
            commit_lsn,
            end_lsn: commit_lsn + 8,
            commit_time: 0,
        });
        let wal_end = fixture.end();
        let dir = fixture.finish();
        let store = SlotStore::new(dir.path().join("pg_replslot"));
        store.create_logical("sub", "pgoutput", restart).unwrap();

        let config = LogicalSenderConfig::new(dir.path(), 1024);
        let mut sender = LogicalWalSender::start(
            config,
            &command(restart),
            Vec::new(),
            Arc::new(WalWakeup::new(wal_end)),
        )
        .unwrap();
        let batch = sender.next_batch().unwrap().unwrap();
        assert_eq!(batch.start_lsn, restart);
        assert!(matches!(
            batch.messages[0],
            PgOutputMessage::Begin { xid: 41, .. }
        ));
    }
}
