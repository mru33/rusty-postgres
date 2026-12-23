//! The WAL receiver: a standby's side of physical replication.
//!
//! A [`WalReceiver`] talks to a primary over any pair of [`Read`] and [`Write`]
//! streams.  It requests a physical slot, asks to stream from a starting LSN,
//! applies incoming WAL records to its local WAL, and periodically reports its
//! write, flush and apply positions.  Timeline changes are recorded in history
//! files, and [`WalReceiver::promote`] ends streaming and starts a new
//! timeline.

use std::io::{Read, Write};

use rusty_wal::{Lsn, TimelineHistory, TimelineId, WalRecord, WalWriter};

use crate::error::ReplicationError;
use crate::protocol::{
    PrimaryMessage, ReplicationCommand, StandbyMessage, now_pg_micros, read_timeline_history,
};

/// Default number of WAL data messages between automatic status updates.
pub const DEFAULT_STATUS_INTERVAL: u32 = 10;

/// Configuration for a [`WalReceiver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalReceiverConfig {
    /// Timeline followed at start.
    pub timeline: TimelineId,
    /// Number of WAL data messages between automatic status updates.
    pub status_interval: u32,
}

impl WalReceiverConfig {
    /// Creates a configuration with the default status interval.
    pub fn new(timeline: TimelineId) -> Self {
        Self {
            timeline,
            status_interval: DEFAULT_STATUS_INTERVAL,
        }
    }

    /// Sets the status interval.
    pub fn with_status_interval(mut self, status_interval: u32) -> Self {
        self.status_interval = status_interval;
        self
    }
}

/// Lifecycle state of a receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiverState {
    /// Streaming WAL from the primary.
    Streaming,
    /// Promoted: streaming ended and a new timeline was created.
    Promoted,
    /// The primary ended the copy stream.
    Stopped,
}

/// What one call to [`WalReceiver::process_next`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReceiveOutcome {
    /// WAL records were applied to the local WAL.
    Applied {
        /// LSN of the first record in the message.
        start_lsn: Lsn,
        /// LSN just past the last applied record.
        end_lsn: Lsn,
        /// Number of records applied.
        records: usize,
    },
    /// A keepalive arrived; a status update was sent when a reply was asked.
    Keepalive {
        /// End of WAL reported by the primary.
        wal_end: Lsn,
        /// Whether the primary asked for a status update.
        reply_requested: bool,
    },
    /// A message that needs no further action (copy start, row data, ...).
    Idle,
    /// The primary ended the copy stream.
    EndOfStream,
}

/// Receives and applies physical replication WAL.
pub struct WalReceiver<R: Read, W: Write> {
    input: R,
    output: W,
    local_wal: WalWriter,
    config: WalReceiverConfig,
    timeline: TimelineId,
    state: ReceiverState,
    write_lsn: Lsn,
    flush_lsn: Lsn,
    apply_lsn: Lsn,
    primary_wal_end: Lsn,
    messages_since_status: u32,
    statuses_sent: u64,
}

impl<R: Read, W: Write> WalReceiver<R, W> {
    /// Creates a receiver reading `input` and writing feedback to `output`.
    pub fn new(input: R, output: W, local_wal: WalWriter, config: WalReceiverConfig) -> Self {
        Self {
            input,
            output,
            local_wal,
            config,
            timeline: config.timeline,
            state: ReceiverState::Streaming,
            write_lsn: Lsn::ZERO,
            flush_lsn: Lsn::ZERO,
            apply_lsn: Lsn::ZERO,
            primary_wal_end: Lsn::ZERO,
            messages_since_status: 0,
            statuses_sent: 0,
        }
    }

    /// The current timeline.
    pub fn timeline(&self) -> TimelineId {
        self.timeline
    }

    /// The receiver state.
    pub fn state(&self) -> ReceiverState {
        self.state
    }

    /// The last written, flushed and applied LSN.
    pub fn positions(&self) -> (Lsn, Lsn, Lsn) {
        (self.write_lsn, self.flush_lsn, self.apply_lsn)
    }

    /// The end of WAL last reported by the primary.
    pub fn primary_wal_end(&self) -> Lsn {
        self.primary_wal_end
    }

    /// Number of status updates sent.
    pub fn statuses_sent(&self) -> u64 {
        self.statuses_sent
    }

    /// Requests creation of a physical slot.
    ///
    /// # Errors
    ///
    /// Propagates stream write errors.
    pub fn request_slot(&mut self, slot_name: &str) -> Result<(), ReplicationError> {
        self.send_command(&ReplicationCommand::CreatePhysicalSlot {
            slot_name: slot_name.to_owned(),
            temporary: false,
            reserve_wal: true,
        })
    }

    /// Drops a physical slot.
    ///
    /// # Errors
    ///
    /// Propagates stream write errors.
    pub fn request_drop_slot(&mut self, slot_name: &str) -> Result<(), ReplicationError> {
        self.send_command(&ReplicationCommand::DropReplicationSlot {
            slot_name: slot_name.to_owned(),
            wait: true,
        })
    }

    /// Requests creation of a logical slot using `plugin`.
    ///
    /// # Errors
    ///
    /// Propagates stream write errors.
    pub fn request_logical_slot(
        &mut self,
        slot_name: &str,
        plugin: &str,
    ) -> Result<(), ReplicationError> {
        self.send_command(&ReplicationCommand::CreateLogicalSlot {
            slot_name: slot_name.to_owned(),
            plugin: plugin.to_owned(),
            temporary: false,
        })
    }

    /// Asks to stream WAL from `start_lsn` on the current timeline.
    ///
    /// # Errors
    ///
    /// Propagates stream write errors.
    pub fn request_start(
        &mut self,
        slot_name: Option<&str>,
        start_lsn: Lsn,
    ) -> Result<(), ReplicationError> {
        self.send_command(&ReplicationCommand::StartReplication {
            slot_name: slot_name.map(str::to_owned),
            start_lsn,
            timeline: Some(self.timeline),
        })
    }

    /// Requests a timeline history file.
    ///
    /// # Errors
    ///
    /// Propagates stream write errors.
    pub fn request_timeline_history(
        &mut self,
        timeline: TimelineId,
    ) -> Result<(), ReplicationError> {
        self.send_command(&ReplicationCommand::TimelineHistory { timeline })
    }

    fn send_command(&mut self, command: &ReplicationCommand) -> Result<(), ReplicationError> {
        self.output.write_all(&command.encode())?;
        self.output.flush()?;
        Ok(())
    }

    /// Processes one message from the primary.
    ///
    /// WAL data is decoded record by record, appended to the local WAL and
    /// flushed before the reported positions advance.  A keepalive that asks
    /// for a reply triggers a status update.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Server`] for an `ErrorResponse`, protocol
    /// errors for malformed messages or WAL data, and I/O errors from either
    /// stream or the local WAL.
    pub fn process_next(&mut self) -> Result<ReceiveOutcome, ReplicationError> {
        match self.state {
            ReceiverState::Streaming => {}
            ReceiverState::Promoted | ReceiverState::Stopped => {
                return Ok(ReceiveOutcome::EndOfStream);
            }
        }
        let message = PrimaryMessage::decode(&mut self.input)?;
        match message {
            PrimaryMessage::XLogData {
                start_lsn,
                wal_end,
                data,
                ..
            } => {
                self.primary_wal_end = self.primary_wal_end.max(wal_end);
                let mut offset = 0usize;
                let mut lsn = start_lsn;
                let mut records = 0usize;
                while offset < data.len() {
                    let record = WalRecord::decode(&data[offset..], lsn)?;
                    let len = record.total_len();
                    self.local_wal.append_record(&record)?;
                    lsn += len as u64;
                    offset += len;
                    records += 1;
                }
                self.local_wal.flush()?;
                self.write_lsn = self.write_lsn.max(lsn);
                self.flush_lsn = self.write_lsn;
                self.apply_lsn = self.write_lsn;
                self.messages_since_status += 1;
                if self.messages_since_status >= self.config.status_interval.max(1) {
                    self.send_status(false)?;
                }
                Ok(ReceiveOutcome::Applied {
                    start_lsn,
                    end_lsn: lsn,
                    records,
                })
            }
            PrimaryMessage::Keepalive {
                wal_end,
                reply_requested,
                ..
            } => {
                self.primary_wal_end = self.primary_wal_end.max(wal_end);
                if reply_requested {
                    self.send_status(false)?;
                }
                Ok(ReceiveOutcome::Keepalive {
                    wal_end,
                    reply_requested,
                })
            }
            PrimaryMessage::CopyDone => {
                self.state = ReceiverState::Stopped;
                Ok(ReceiveOutcome::EndOfStream)
            }
            PrimaryMessage::ErrorResponse {
                severity,
                code,
                message,
            } => Err(ReplicationError::Server {
                severity,
                code,
                message,
            }),
            PrimaryMessage::CopyBoth
            | PrimaryMessage::CopyOut
            | PrimaryMessage::RowDescription(_)
            | PrimaryMessage::DataRow(_)
            | PrimaryMessage::CommandComplete(_)
            | PrimaryMessage::ReadyForQuery(_)
            | PrimaryMessage::ParameterStatus { .. }
            | PrimaryMessage::BackendKeyData { .. } => Ok(ReceiveOutcome::Idle),
        }
    }

    /// Sends a standby status update with the current positions.
    ///
    /// # Errors
    ///
    /// Propagates encoding and stream write errors.
    pub fn send_status(&mut self, reply_requested: bool) -> Result<(), ReplicationError> {
        let message = StandbyMessage::StatusUpdate {
            write_lsn: self.write_lsn,
            flush_lsn: self.flush_lsn,
            apply_lsn: self.apply_lsn,
            client_time_micros: now_pg_micros(),
            reply_requested,
        };
        self.output.write_all(&message.encode()?)?;
        self.output.flush()?;
        self.statuses_sent += 1;
        self.messages_since_status = 0;
        Ok(())
    }

    /// Sends hot standby feedback with the oldest xids still needed.
    ///
    /// # Errors
    ///
    /// Propagates encoding and stream write errors.
    pub fn send_hot_standby_feedback(
        &mut self,
        xmin: u32,
        epoch: u32,
        catalog_xmin: u32,
        catalog_epoch: u32,
    ) -> Result<(), ReplicationError> {
        let message = StandbyMessage::HotStandbyFeedback {
            xmin,
            epoch,
            catalog_xmin,
            catalog_epoch,
        };
        self.output.write_all(&message.encode()?)?;
        self.output.flush()?;
        Ok(())
    }

    /// Reads a `TIMELINE_HISTORY` response and switches to `timeline`.
    ///
    /// # Errors
    ///
    /// Returns protocol errors for a malformed response, refuses to move to an
    /// older timeline, and propagates WAL errors while recording history.
    pub fn receive_timeline_history(
        &mut self,
        timeline: TimelineId,
    ) -> Result<Vec<u8>, ReplicationError> {
        let content = read_timeline_history(&mut self.input)?;
        self.switch_timeline(timeline)?;
        Ok(content)
    }

    /// Switches to a newer timeline, recording a history stub.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Protocol`] for an older timeline and
    /// propagates WAL errors while writing the history file.
    pub fn switch_timeline(&mut self, timeline: TimelineId) -> Result<(), ReplicationError> {
        if timeline < self.timeline {
            return Err(ReplicationError::protocol(format!(
                "cannot move from timeline {} back to {}",
                self.timeline, timeline
            )));
        }
        if timeline == self.timeline {
            return Ok(());
        }
        TimelineHistory::new(self.local_wal.dir(), timeline)
            .write_stub(self.timeline, self.write_lsn)?;
        self.timeline = timeline;
        Ok(())
    }

    /// Ends streaming and starts a new timeline.
    ///
    /// The first call writes `<new timeline>.history` with the current
    /// positions as the switchpoint and returns the new timeline.  Later calls
    /// return the already promoted timeline unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::TimelineOverflow`] when no higher timeline
    /// identifier exists and propagates WAL errors while writing history.
    pub fn promote(&mut self) -> Result<TimelineId, ReplicationError> {
        if self.state == ReceiverState::Promoted {
            return Ok(self.timeline);
        }
        let parent = self.timeline;
        let next = parent
            .as_u32()
            .checked_add(1)
            .ok_or(ReplicationError::TimelineOverflow)?;
        let timeline = TimelineId::new(next);
        TimelineHistory::new(self.local_wal.dir(), timeline).write_stub(parent, self.write_lsn)?;
        self.timeline = timeline;
        self.state = ReceiverState::Promoted;
        Ok(timeline)
    }
}

#[cfg(test)]
mod tests {
    use rusty_wal::{Lsn, TimelineId, WalConfig, WalReader, WalRecord, WalWriter};

    use super::{ReceiveOutcome, ReceiverState, WalReceiver, WalReceiverConfig};
    use crate::error::ReplicationError;
    use crate::protocol::{
        PrimaryMessage, ReplicationCommand, StandbyMessage, encode_timeline_history, read_command,
    };
    use crate::stream::{DuplexStream, duplex};
    use crate::test_support::TempDir;

    const SEGMENT_SIZE: u64 = 1024;

    struct Harness {
        dir: TempDir,
        standby: WalReceiver<DuplexStream, DuplexStream>,
        primary: DuplexStream,
    }

    fn harness(tag: &str, status_interval: u32) -> Harness {
        let dir = TempDir::new(tag);
        let local_wal = WalWriter::create(dir.path(), WalConfig::new(SEGMENT_SIZE)).unwrap();
        let (standby_end, primary) = duplex();
        let config =
            WalReceiverConfig::new(TimelineId::FIRST).with_status_interval(status_interval);
        let standby = WalReceiver::new(standby_end.clone(), standby_end, local_wal, config);
        Harness {
            dir,
            standby,
            primary,
        }
    }

    /// Writes two records into a scratch WAL and returns their start LSN, end
    /// LSN and encoded bytes.
    fn source_wal(dir: &TempDir) -> (Lsn, Lsn, Vec<u8>) {
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(SEGMENT_SIZE)).unwrap();
        writer.append(1, 1, 0, b"one").unwrap();
        writer.append(2, 1, 0, b"two").unwrap();
        writer.flush().unwrap();
        let end = writer.write_lsn();
        drop(writer);
        let mut reader =
            WalReader::open(dir.path(), TimelineId::FIRST, SEGMENT_SIZE, Lsn::ZERO).unwrap();
        let records: Vec<WalRecord> = reader.records().map(|record| record.unwrap()).collect();
        let start = records[0].lsn;
        let mut raw = Vec::new();
        for record in &records {
            raw.extend_from_slice(&record.encode().unwrap());
        }
        (start, end, raw)
    }

    fn local_payloads(dir: &TempDir) -> Vec<Vec<u8>> {
        let mut reader =
            WalReader::open(dir.path(), TimelineId::FIRST, SEGMENT_SIZE, Lsn::ZERO).unwrap();
        reader
            .records()
            .map(|record| record.unwrap().payload)
            .collect()
    }

    #[test]
    fn applies_xlog_data_and_acknowledges() {
        let source_dir = TempDir::new("receiver_source");
        let (start, end, raw) = source_wal(&source_dir);
        let mut harness = harness("receiver_apply", 1);
        let message = PrimaryMessage::XLogData {
            start_lsn: start,
            wal_end: end,
            send_time_micros: 0,
            data: raw,
        }
        .encode()
        .unwrap();
        harness.primary.send_bytes(&message);

        let outcome = harness.standby.process_next().unwrap();
        assert_eq!(
            outcome,
            ReceiveOutcome::Applied {
                start_lsn: start,
                end_lsn: end,
                records: 2,
            }
        );
        assert_eq!(harness.standby.positions(), (end, end, end));
        assert_eq!(harness.standby.primary_wal_end(), end);
        assert_eq!(
            local_payloads(&harness.dir),
            [b"one".to_vec(), b"two".to_vec()]
        );

        let status = harness.primary.take_received();
        match StandbyMessage::decode(&mut status.as_slice()).unwrap() {
            StandbyMessage::StatusUpdate {
                flush_lsn,
                apply_lsn,
                write_lsn,
                ..
            } => {
                assert_eq!((write_lsn, flush_lsn, apply_lsn), (end, end, end));
            }
            other => panic!("expected status update, got {other:?}"),
        }
        assert_eq!(harness.standby.statuses_sent(), 1);
    }

    #[test]
    fn no_status_is_sent_before_the_interval() {
        let source_dir = TempDir::new("receiver_interval_source");
        let (start, end, raw) = source_wal(&source_dir);
        let mut harness = harness("receiver_interval", 5);
        let message = PrimaryMessage::XLogData {
            start_lsn: start,
            wal_end: end,
            send_time_micros: 0,
            data: raw,
        }
        .encode()
        .unwrap();
        harness.primary.send_bytes(&message);
        harness.standby.process_next().unwrap();
        assert!(harness.primary.take_received().is_empty());
        assert_eq!(harness.standby.statuses_sent(), 0);
    }

    #[test]
    fn keepalive_reply_request_sends_status() {
        let mut harness = harness("receiver_keepalive", 100);
        let message = PrimaryMessage::Keepalive {
            wal_end: Lsn::new(0x100),
            send_time_micros: 0,
            reply_requested: true,
        }
        .encode()
        .unwrap();
        harness.primary.send_bytes(&message);
        assert_eq!(
            harness.standby.process_next().unwrap(),
            ReceiveOutcome::Keepalive {
                wal_end: Lsn::new(0x100),
                reply_requested: true,
            }
        );
        assert_eq!(harness.standby.primary_wal_end(), Lsn::new(0x100));
        let status = harness.primary.take_received();
        match StandbyMessage::decode(&mut status.as_slice()).unwrap() {
            StandbyMessage::StatusUpdate {
                reply_requested, ..
            } => assert!(!reply_requested),
            other => panic!("expected status update, got {other:?}"),
        }
    }

    #[test]
    fn keepalive_without_reply_request_sends_nothing() {
        let mut harness = harness("receiver_keepalive_quiet", 100);
        let message = PrimaryMessage::Keepalive {
            wal_end: Lsn::new(0x100),
            send_time_micros: 0,
            reply_requested: false,
        }
        .encode()
        .unwrap();
        harness.primary.send_bytes(&message);
        harness.standby.process_next().unwrap();
        assert!(harness.primary.take_received().is_empty());
    }

    #[test]
    fn timeline_switch_records_history_and_refuses_to_go_back() {
        let mut harness = harness("receiver_timeline", 100);
        harness.standby.switch_timeline(TimelineId::new(2)).unwrap();
        assert_eq!(harness.standby.timeline(), TimelineId::new(2));
        assert!(harness.dir.path().join("00000002.history").exists());
        assert!(matches!(
            harness.standby.switch_timeline(TimelineId::FIRST),
            Err(ReplicationError::Protocol(_))
        ));
        // Switching to the current timeline is a no-op.
        harness.standby.switch_timeline(TimelineId::new(2)).unwrap();
    }

    #[test]
    fn receives_a_timeline_history_file() {
        let mut harness = harness("receiver_history", 100);
        let content = b"1\t0/1000000\tpromoted\n";
        harness
            .primary
            .send_bytes(&encode_timeline_history(content).unwrap());
        let received = harness
            .standby
            .receive_timeline_history(TimelineId::new(2))
            .unwrap();
        assert_eq!(received, content);
        assert_eq!(harness.standby.timeline(), TimelineId::new(2));
    }

    #[test]
    fn promote_bumps_the_timeline_and_ends_streaming() {
        let mut harness = harness("receiver_promote", 100);
        let timeline = harness.standby.promote().unwrap();
        assert_eq!(timeline, TimelineId::new(2));
        assert_eq!(harness.standby.state(), ReceiverState::Promoted);
        assert_eq!(harness.standby.timeline(), TimelineId::new(2));
        assert_eq!(harness.standby.promote().unwrap(), timeline);
        assert_eq!(
            harness.standby.process_next().unwrap(),
            ReceiveOutcome::EndOfStream
        );
        let history = std::fs::read_to_string(harness.dir.path().join("00000002.history")).unwrap();
        assert!(history.starts_with("1\t0/0\t"), "{history}");
    }

    #[test]
    fn copy_done_stops_the_receiver() {
        let mut harness = harness("receiver_done", 100);
        harness
            .primary
            .send_bytes(&PrimaryMessage::CopyDone.encode().unwrap());
        assert_eq!(
            harness.standby.process_next().unwrap(),
            ReceiveOutcome::EndOfStream
        );
        assert_eq!(harness.standby.state(), ReceiverState::Stopped);
        assert_eq!(
            harness.standby.process_next().unwrap(),
            ReceiveOutcome::EndOfStream
        );
    }

    #[test]
    fn server_errors_are_surfaced() {
        let mut harness = harness("receiver_error", 100);
        let message = PrimaryMessage::ErrorResponse {
            severity: "ERROR".to_owned(),
            code: "55006".to_owned(),
            message: "slot is active".to_owned(),
        }
        .encode()
        .unwrap();
        harness.primary.send_bytes(&message);
        match harness.standby.process_next() {
            Err(ReplicationError::Server {
                severity,
                code,
                message,
            }) => {
                assert_eq!(severity, "ERROR");
                assert_eq!(code, "55006");
                assert_eq!(message, "slot is active");
            }
            other => panic!("expected server error, got {other:?}"),
        }
    }

    #[test]
    fn commands_are_written_to_the_primary() {
        let mut harness = harness("receiver_commands", 100);
        harness.standby.request_slot("standby_1").unwrap();
        harness
            .standby
            .request_start(Some("standby_1"), Lsn::new(0x20))
            .unwrap();
        harness.standby.request_drop_slot("standby_1").unwrap();
        harness
            .standby
            .request_logical_slot("sub", "pgoutput")
            .unwrap();
        harness
            .standby
            .request_timeline_history(TimelineId::new(3))
            .unwrap();

        let bytes = harness.primary.take_received();
        let mut cursor = bytes.as_slice();
        assert_eq!(
            read_command(&mut cursor).unwrap(),
            ReplicationCommand::CreatePhysicalSlot {
                slot_name: "standby_1".to_owned(),
                temporary: false,
                reserve_wal: true,
            }
        );
        assert_eq!(
            read_command(&mut cursor).unwrap(),
            ReplicationCommand::StartReplication {
                slot_name: Some("standby_1".to_owned()),
                start_lsn: Lsn::new(0x20),
                timeline: Some(TimelineId::FIRST),
            }
        );
        assert_eq!(
            read_command(&mut cursor).unwrap(),
            ReplicationCommand::DropReplicationSlot {
                slot_name: "standby_1".to_owned(),
                wait: true,
            }
        );
        assert_eq!(
            read_command(&mut cursor).unwrap(),
            ReplicationCommand::CreateLogicalSlot {
                slot_name: "sub".to_owned(),
                plugin: "pgoutput".to_owned(),
                temporary: false,
            }
        );
        assert_eq!(
            read_command(&mut cursor).unwrap(),
            ReplicationCommand::TimelineHistory {
                timeline: TimelineId::new(3),
            }
        );
    }

    #[test]
    fn hot_standby_feedback_is_sent() {
        let mut harness = harness("receiver_feedback", 100);
        harness
            .standby
            .send_hot_standby_feedback(100, 1, 50, 2)
            .unwrap();
        let bytes = harness.primary.take_received();
        assert_eq!(
            StandbyMessage::decode(&mut bytes.as_slice()).unwrap(),
            StandbyMessage::HotStandbyFeedback {
                xmin: 100,
                epoch: 1,
                catalog_xmin: 50,
                catalog_epoch: 2,
            }
        );
    }
}
