//! The WAL sender: the primary's side of physical replication.
//!
//! A [`WalSender`] reads WAL records from [`rusty_wal`] starting at the LSN a
//! standby asked for and hands them out in bounded chunks.  When the requested
//! WAL has not been written yet, it waits on a [`WalWakeup`] condition variable
//! with a timeout instead of spinning, so the caller can send a keepalive and
//! check for client input in the meantime.

use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rusty_wal::{Lsn, TimelineId, WalError, WalReader, WalRecord};

use crate::error::ReplicationError;
use crate::protocol::{PrimaryMessage, StandbyMessage, now_pg_micros};

/// Default cap on the WAL bytes carried by one chunk.
pub const DEFAULT_MAX_CHUNK_BYTES: usize = 64 * 1024;

/// Default time to wait for new WAL before returning control to the caller.
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_millis(500);

/// A shared "end of WAL" position that senders can wait on.
#[derive(Debug)]
pub struct WalWakeup {
    end: Mutex<Lsn>,
    condvar: Condvar,
}

impl WalWakeup {
    /// Creates a wakeup object with the current WAL end.
    pub fn new(end: Lsn) -> Self {
        Self {
            end: Mutex::new(end),
            condvar: Condvar::new(),
        }
    }

    /// The current WAL end.
    pub fn end(&self) -> Lsn {
        *self.end.lock().expect("wal wakeup mutex is not poisoned")
    }

    /// Publishes a new WAL end, waking every waiter.
    ///
    /// The position only moves forward.
    pub fn advance(&self, end: Lsn) {
        let mut current = self.end.lock().expect("wal wakeup mutex is not poisoned");
        if end > *current {
            *current = end;
        }
        drop(current);
        self.condvar.notify_all();
    }

    /// Waits until the WAL end reaches `target` or `timeout` elapses.
    ///
    /// Returns `true` when the target was reached.
    pub fn wait_until(&self, target: Lsn, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut current = self.end.lock().expect("wal wakeup mutex is not poisoned");
        while *current < target {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline - now;
            let (guard, result) = self
                .condvar
                .wait_timeout(current, remaining)
                .expect("wal wakeup mutex is not poisoned");
            current = guard;
            if result.timed_out() && *current < target {
                return false;
            }
        }
        true
    }
}

/// Configuration for a [`WalSender`].
#[derive(Clone, Debug)]
pub struct WalSenderConfig {
    /// Directory holding the WAL segments.
    pub wal_dir: PathBuf,
    /// WAL segment size in bytes.
    pub segment_size: u64,
    /// Timeline to read.
    pub timeline: TimelineId,
    /// Maximum bytes of WAL in one chunk.
    pub max_chunk_bytes: usize,
    /// How long to wait for new WAL before returning `None`.
    pub wait_timeout: Duration,
}

impl WalSenderConfig {
    /// Creates a configuration with the default chunk size and wait timeout.
    pub fn new(wal_dir: impl Into<PathBuf>, segment_size: u64) -> Self {
        Self {
            wal_dir: wal_dir.into(),
            segment_size,
            timeline: TimelineId::FIRST,
            max_chunk_bytes: DEFAULT_MAX_CHUNK_BYTES,
            wait_timeout: DEFAULT_WAIT_TIMEOUT,
        }
    }

    /// Sets the timeline.
    pub fn with_timeline(mut self, timeline: TimelineId) -> Self {
        self.timeline = timeline;
        self
    }

    /// Sets the maximum chunk size.
    pub fn with_max_chunk_bytes(mut self, max_chunk_bytes: usize) -> Self {
        self.max_chunk_bytes = max_chunk_bytes;
        self
    }

    /// Sets the wait timeout.
    pub fn with_wait_timeout(mut self, wait_timeout: Duration) -> Self {
        self.wait_timeout = wait_timeout;
        self
    }
}

/// A bounded run of WAL records read by a sender.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalChunk {
    /// LSN of the first record.
    pub start_lsn: Lsn,
    /// LSN just past the last record.
    pub end_lsn: Lsn,
    /// The records in the chunk.
    pub records: Vec<WalRecord>,
}

impl WalChunk {
    /// Re-encodes the records into the raw WAL bytes they came from.
    pub fn raw_bytes(&self) -> Result<Vec<u8>, ReplicationError> {
        let mut out = Vec::new();
        for record in &self.records {
            out.extend_from_slice(&record.encode()?);
        }
        Ok(out)
    }

    /// Builds the `XLogData` message carrying this chunk.
    pub fn xlog_data(
        &self,
        wal_end: Lsn,
        send_time_micros: i64,
    ) -> Result<PrimaryMessage, ReplicationError> {
        Ok(PrimaryMessage::XLogData {
            start_lsn: self.start_lsn,
            wal_end,
            send_time_micros,
            data: self.raw_bytes()?,
        })
    }
}

/// Streams WAL records from one starting position.
#[derive(Debug)]
pub struct WalSender {
    config: WalSenderConfig,
    wakeup: Arc<WalWakeup>,
    position: Lsn,
    confirmed_flush: Lsn,
    standby_write: Lsn,
    standby_flush: Lsn,
    standby_apply: Lsn,
    standby_catalog_xmin: Option<u32>,
    reply_due: bool,
    want_reply: bool,
}

impl WalSender {
    /// Creates a sender positioned at `start_lsn`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Config`] when the chunk size is zero.
    pub fn new(
        config: WalSenderConfig,
        start_lsn: Lsn,
        wakeup: Arc<WalWakeup>,
    ) -> Result<Self, ReplicationError> {
        if config.max_chunk_bytes == 0 {
            return Err(ReplicationError::Config(
                "maximum chunk size must be non-zero".to_owned(),
            ));
        }
        Ok(Self {
            config,
            wakeup,
            position: start_lsn,
            confirmed_flush: start_lsn,
            standby_write: Lsn::ZERO,
            standby_flush: Lsn::ZERO,
            standby_apply: Lsn::ZERO,
            standby_catalog_xmin: None,
            reply_due: false,
            want_reply: false,
        })
    }

    /// The next LSN that will be sent.
    pub fn position(&self) -> Lsn {
        self.position
    }

    /// The current end of WAL known to the sender.
    pub fn wal_end(&self) -> Lsn {
        self.wakeup.end()
    }

    /// The highest LSN the standby confirmed it flushed.
    pub fn confirmed_flush_lsn(&self) -> Lsn {
        self.confirmed_flush
    }

    /// The standby's last reported write/flush/apply positions.
    pub fn standby_positions(&self) -> (Lsn, Lsn, Lsn) {
        (self.standby_write, self.standby_flush, self.standby_apply)
    }

    /// The standby's last reported catalog xmin, if any.
    pub fn standby_catalog_xmin(&self) -> Option<u32> {
        self.standby_catalog_xmin
    }

    /// Whether the standby asked for a keepalive that has not been sent yet.
    pub fn reply_due(&self) -> bool {
        self.reply_due
    }

    /// Asks the standby for a status update in the next keepalive.
    pub fn request_reply(&mut self) {
        self.want_reply = true;
    }

    /// Reads the next bounded chunk of WAL.
    ///
    /// Returns `Ok(None)` when no WAL is available: either the log has not
    /// reached `position` yet (after waiting up to the configured timeout) or
    /// the current segment ends at a torn tail.  The caller can then send a
    /// keepalive and try again.
    ///
    /// # Errors
    ///
    /// Propagates WAL I/O and corruption errors other than a missing segment.
    pub fn next_chunk(&mut self) -> Result<Option<WalChunk>, ReplicationError> {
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

        let mut records = Vec::new();
        let mut bytes = 0usize;
        while bytes < self.config.max_chunk_bytes {
            match reader.next_record()? {
                Some(record) => {
                    let len = record.total_len();
                    if !records.is_empty() && bytes + len > self.config.max_chunk_bytes {
                        break;
                    }
                    bytes += len;
                    records.push(record);
                }
                None => break,
            }
        }
        if records.is_empty() {
            return Ok(None);
        }
        let start_lsn = self.position;
        self.position += bytes as u64;
        Ok(Some(WalChunk {
            start_lsn,
            end_lsn: self.position,
            records,
        }))
    }

    /// Reads the history file of `timeline`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Protocol`] when the timeline has no history
    /// file, and [`ReplicationError::Io`] for other read failures.
    pub fn timeline_history(&self, timeline: TimelineId) -> Result<Vec<u8>, ReplicationError> {
        let path = self
            .config
            .wal_dir
            .join(format!("{:08X}.history", timeline.as_u32()));
        match std::fs::read(&path) {
            Ok(contents) => Ok(contents),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Err(ReplicationError::protocol(format!(
                    "requested timeline {} is not a child of this server's history",
                    timeline.as_u32()
                )))
            }
            Err(err) => Err(ReplicationError::Io(err)),
        }
    }

    /// Builds the complete `TIMELINE_HISTORY` response for `timeline`.
    ///
    /// # Errors
    ///
    /// Same as [`WalSender::timeline_history`], plus message-size limits.
    pub fn timeline_history_message(
        &self,
        timeline: TimelineId,
    ) -> Result<Vec<u8>, ReplicationError> {
        let content = self.timeline_history(timeline)?;
        crate::protocol::encode_timeline_history(&content)
    }

    /// Applies a standby message, returning the confirmed flush LSN for a
    /// status update.
    ///
    /// Positions are monotonic: a stale report never moves them backwards.
    ///
    /// # Errors
    ///
    /// Currently never fails; the signature leaves room for validation.
    pub fn apply_feedback(
        &mut self,
        message: &StandbyMessage,
    ) -> Result<Option<Lsn>, ReplicationError> {
        match message {
            StandbyMessage::StatusUpdate {
                write_lsn,
                flush_lsn,
                apply_lsn,
                reply_requested,
                ..
            } => {
                self.standby_write = self.standby_write.max(*write_lsn);
                self.standby_flush = self.standby_flush.max(*flush_lsn);
                self.standby_apply = self.standby_apply.max(*apply_lsn);
                self.confirmed_flush = self.confirmed_flush.max(*flush_lsn);
                if *reply_requested {
                    self.reply_due = true;
                }
                Ok(Some(self.confirmed_flush))
            }
            StandbyMessage::HotStandbyFeedback { catalog_xmin, .. } => {
                self.standby_catalog_xmin = Some(*catalog_xmin);
                Ok(None)
            }
        }
    }

    /// Builds a keepalive carrying the current WAL end.
    ///
    /// Any pending reply request from the standby is cleared, and a pending
    /// request for the standby to answer is consumed.
    pub fn keepalive(&mut self) -> PrimaryMessage {
        self.reply_due = false;
        let reply_requested = std::mem::take(&mut self.want_reply);
        PrimaryMessage::Keepalive {
            wal_end: self.wakeup.end(),
            send_time_micros: now_pg_micros(),
            reply_requested,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use rusty_wal::{Lsn, TimelineId, WalConfig, WalReader, WalRecord, WalWriter};

    use super::{WalChunk, WalSender, WalSenderConfig, WalWakeup};
    use crate::protocol::StandbyMessage;
    use crate::test_support::TempDir;

    const SEGMENT_SIZE: u64 = 1024;

    struct Fixture {
        dir: TempDir,
        end: Lsn,
        records: Vec<WalRecord>,
    }

    fn fixture(tag: &str) -> Fixture {
        let dir = TempDir::new(tag);
        let mut writer = WalWriter::create(dir.path(), WalConfig::new(SEGMENT_SIZE)).unwrap();
        for (index, payload) in [b"alpha".as_slice(), b"beta", b"gamma", b"delta"]
            .into_iter()
            .enumerate()
        {
            writer.append(index as u32 + 1, 1, 0, payload).unwrap();
        }
        writer.flush().unwrap();
        let end = writer.write_lsn();
        drop(writer);
        let mut reader =
            WalReader::open(dir.path(), TimelineId::FIRST, SEGMENT_SIZE, Lsn::ZERO).unwrap();
        let records = reader.records().map(|record| record.unwrap()).collect();
        Fixture { dir, end, records }
    }

    fn sender(fixture: &Fixture, start: Lsn, wakeup: Arc<WalWakeup>) -> WalSender {
        let config = WalSenderConfig::new(fixture.dir.path(), SEGMENT_SIZE)
            .with_wait_timeout(Duration::from_millis(50));
        WalSender::new(config, start, wakeup).unwrap()
    }

    #[test]
    fn sender_streams_from_the_requested_lsn() {
        let fixture = fixture("sender_start");
        let second = fixture.records[1].lsn;
        let wakeup = Arc::new(WalWakeup::new(fixture.end));
        let mut sender = sender(&fixture, second, wakeup);
        let chunk = sender.next_chunk().unwrap().unwrap();
        assert_eq!(chunk.start_lsn, second);
        assert_eq!(chunk.end_lsn, fixture.end);
        assert_eq!(chunk.records.len(), 3);
        assert_eq!(chunk.records[0].payload, b"beta");
        assert_eq!(chunk.records[2].payload, b"delta");
        assert_eq!(sender.position(), fixture.end);
        assert!(sender.next_chunk().unwrap().is_none());
    }

    #[test]
    fn sender_respects_the_chunk_bound() {
        let fixture = fixture("sender_bound");
        let wakeup = Arc::new(WalWakeup::new(fixture.end));
        let config = WalSenderConfig::new(fixture.dir.path(), SEGMENT_SIZE)
            .with_max_chunk_bytes(fixture.records[0].total_len() + 1);
        let mut sender = WalSender::new(config, Lsn::ZERO, wakeup).unwrap();
        let first = sender.next_chunk().unwrap().unwrap();
        assert_eq!(first.records.len(), 1);
        assert_eq!(first.records[0].payload, b"alpha");
        let second = sender.next_chunk().unwrap().unwrap();
        assert_eq!(second.records.len(), 1);
        assert_eq!(second.records[0].payload, b"beta");
        assert_eq!(second.start_lsn, first.end_lsn);
    }

    #[test]
    fn oversized_record_is_still_sent_whole() {
        let fixture = fixture("sender_oversized");
        let wakeup = Arc::new(WalWakeup::new(fixture.end));
        let config = WalSenderConfig::new(fixture.dir.path(), SEGMENT_SIZE).with_max_chunk_bytes(1);
        let mut sender = WalSender::new(config, Lsn::ZERO, wakeup).unwrap();
        let chunk = sender.next_chunk().unwrap().unwrap();
        assert_eq!(chunk.records.len(), 1);
        assert_eq!(chunk.records[0].payload, b"alpha");
    }

    #[test]
    fn sender_times_out_when_no_wal_is_available() {
        let fixture = fixture("sender_timeout");
        let wakeup = Arc::new(WalWakeup::new(fixture.end));
        let config = WalSenderConfig::new(fixture.dir.path(), SEGMENT_SIZE)
            .with_wait_timeout(Duration::from_millis(30));
        let mut sender = WalSender::new(config, fixture.end, wakeup).unwrap();
        let started = Instant::now();
        assert!(sender.next_chunk().unwrap().is_none());
        assert!(started.elapsed() >= Duration::from_millis(15));
    }

    #[test]
    fn advancing_wal_end_wakes_the_sender() {
        let fixture = fixture("sender_wake");
        let wakeup = Arc::new(WalWakeup::new(Lsn::ZERO));
        let config = WalSenderConfig::new(fixture.dir.path(), SEGMENT_SIZE)
            .with_wait_timeout(Duration::from_secs(5));
        let mut sender = WalSender::new(config, Lsn::ZERO, wakeup.clone()).unwrap();
        let handle = std::thread::spawn(move || sender.next_chunk());
        std::thread::sleep(Duration::from_millis(20));
        wakeup.advance(fixture.end);
        let chunk = handle.join().unwrap().unwrap().unwrap();
        assert_eq!(chunk.records.len(), 4);
    }

    #[test]
    fn feedback_updates_positions_and_keepalive_flags() {
        let fixture = fixture("sender_feedback");
        let wakeup = Arc::new(WalWakeup::new(fixture.end));
        let mut sender = sender(&fixture, Lsn::ZERO, wakeup);
        let update = StandbyMessage::StatusUpdate {
            write_lsn: Lsn::new(30),
            flush_lsn: Lsn::new(20),
            apply_lsn: Lsn::new(10),
            client_time_micros: 0,
            reply_requested: true,
        };
        assert_eq!(sender.apply_feedback(&update).unwrap(), Some(Lsn::new(20)));
        assert_eq!(
            sender.standby_positions(),
            (Lsn::new(30), Lsn::new(20), Lsn::new(10))
        );
        assert!(sender.reply_due());
        let keepalive = sender.keepalive();
        assert!(!sender.reply_due());
        match keepalive {
            crate::protocol::PrimaryMessage::Keepalive {
                wal_end,
                reply_requested,
                ..
            } => {
                assert_eq!(wal_end, fixture.end);
                assert!(!reply_requested);
            }
            other => panic!("expected keepalive, got {other:?}"),
        }

        sender.request_reply();
        match sender.keepalive() {
            crate::protocol::PrimaryMessage::Keepalive {
                reply_requested, ..
            } => assert!(reply_requested),
            other => panic!("expected keepalive, got {other:?}"),
        }

        // Stale feedback never moves positions backwards.
        let stale = StandbyMessage::StatusUpdate {
            write_lsn: Lsn::new(5),
            flush_lsn: Lsn::new(5),
            apply_lsn: Lsn::new(5),
            client_time_micros: 0,
            reply_requested: false,
        };
        sender.apply_feedback(&stale).unwrap();
        assert_eq!(sender.confirmed_flush_lsn(), Lsn::new(20));
        assert_eq!(
            sender.standby_positions(),
            (Lsn::new(30), Lsn::new(20), Lsn::new(10))
        );
    }

    #[test]
    fn hot_standby_feedback_is_recorded() {
        let fixture = fixture("sender_hot_standby");
        let wakeup = Arc::new(WalWakeup::new(fixture.end));
        let mut sender = sender(&fixture, Lsn::ZERO, wakeup);
        let feedback = StandbyMessage::HotStandbyFeedback {
            xmin: 10,
            epoch: 1,
            catalog_xmin: 4,
            catalog_epoch: 1,
        };
        assert_eq!(sender.apply_feedback(&feedback).unwrap(), None);
        assert_eq!(sender.standby_catalog_xmin(), Some(4));
    }

    #[test]
    fn chunk_reencodes_into_the_same_wal_bytes() {
        let fixture = fixture("sender_raw");
        let wakeup = Arc::new(WalWakeup::new(fixture.end));
        let mut sender = sender(&fixture, Lsn::ZERO, wakeup);
        let chunk: WalChunk = sender.next_chunk().unwrap().unwrap();
        let raw = chunk.raw_bytes().unwrap();
        let mut offset = 0;
        let mut lsn = chunk.start_lsn;
        for expected in &fixture.records {
            let decoded = WalRecord::decode(&raw[offset..], lsn).unwrap();
            assert_eq!(decoded.payload, expected.payload);
            assert_eq!(decoded.prev, expected.prev);
            offset += decoded.total_len();
            lsn += decoded.total_len() as u64;
        }
        assert_eq!(offset, raw.len());
        assert_eq!(lsn, chunk.end_lsn);
    }

    #[test]
    fn timeline_history_is_served_as_copy_out() {
        use rusty_wal::TimelineId;

        let fixture = fixture("sender_timeline");
        let history = fixture.dir.path().join("00000002.history");
        std::fs::write(&history, b"1\t0/16B6C50\tpromoted\n").unwrap();
        let wakeup = Arc::new(WalWakeup::new(fixture.end));
        let sender = sender(&fixture, Lsn::ZERO, wakeup);
        assert_eq!(
            sender.timeline_history(TimelineId::new(2)).unwrap(),
            b"1\t0/16B6C50\tpromoted\n"
        );
        assert!(
            sender
                .timeline_history_message(TimelineId::new(3))
                .is_err()
        );
        let message = sender.timeline_history_message(TimelineId::new(2)).unwrap();
        let mut cursor = std::io::Cursor::new(message);
        assert_eq!(
            crate::protocol::read_timeline_history(&mut cursor).unwrap(),
            b"1\t0/16B6C50\tpromoted\n"
        );
    }

    #[test]
    fn zero_chunk_size_is_rejected() {
        let fixture = fixture("sender_zero");
        let wakeup = Arc::new(WalWakeup::new(fixture.end));
        let config = WalSenderConfig::new(fixture.dir.path(), SEGMENT_SIZE).with_max_chunk_bytes(0);
        assert!(WalSender::new(config, Lsn::ZERO, wakeup).is_err());
    }

    #[test]
    fn wakeup_never_moves_backwards() {
        let wakeup = WalWakeup::new(Lsn::new(10));
        wakeup.advance(Lsn::new(5));
        assert_eq!(wakeup.end(), Lsn::new(10));
        wakeup.advance(Lsn::new(20));
        assert_eq!(wakeup.end(), Lsn::new(20));
        assert!(wakeup.wait_until(Lsn::new(15), Duration::from_millis(1)));
        assert!(!wakeup.wait_until(Lsn::new(25), Duration::from_millis(1)));
    }
}
