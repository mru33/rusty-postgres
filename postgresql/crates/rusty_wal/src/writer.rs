//! The WAL writer and group-commit queue.
//!
//! [`WalWriter`] appends records to the WAL, assigns their LSNs and tracks how
//! far the log has been made durable.  Writes are not flushed eagerly: a
//! backend appends its record and then asks for a flush through the
//! [`GroupCommitQueue`].  Draining the queue once and flushing to the highest
//! requested LSN lets many commits share a single `fsync`.
//!
//! Segment files are opened lazily as the stream crosses segment boundaries
//! and are recycled (truncated) when their name is reused.  A completed segment
//! may be renamed to `<name>.ready` for archival; see [`crate::segment`].

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use crate::compression::{NO_COMPRESSION, WalCodec, WalStats};
use crate::error::WalError;
use crate::fsutil::fsync_dir;
use crate::lsn::Lsn;
use crate::record::{EncodedRecord, WalRecord};
use crate::rotation::rotate_segment;
use crate::segment::{DEFAULT_SEGMENT_SIZE, SegmentNaming};
use crate::timeline::TimelineId;

/// Configuration for a [`WalWriter`].
#[derive(Clone, Copy)]
pub struct WalConfig {
    /// Bytes per WAL segment.
    pub segment_size: u64,
    /// Timeline written into segment names.
    pub timeline: TimelineId,
    /// Whether completed segments are sealed with the crash-safe rotation
    /// protocol.
    ///
    /// Sealing syncs a segment before the writer moves past it, which keeps at
    /// most the current segment dirty.  It is required for the single
    /// `fdatasync` barrier used by group commit.
    pub seal_segments: bool,
    /// Codec used for record-payload compression.
    pub codec: &'static dyn WalCodec,
}

impl fmt::Debug for WalConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalConfig")
            .field("segment_size", &self.segment_size)
            .field("timeline", &self.timeline)
            .field("seal_segments", &self.seal_segments)
            .field("codec", &"<wal codec>")
            .finish()
    }
}

impl Default for WalConfig {
    fn default() -> Self {
        Self {
            segment_size: DEFAULT_SEGMENT_SIZE,
            timeline: TimelineId::FIRST,
            seal_segments: false,
            codec: &NO_COMPRESSION,
        }
    }
}

impl WalConfig {
    /// Creates a configuration with the given segment size on timeline 1.
    pub fn new(segment_size: u64) -> Self {
        Self {
            segment_size,
            ..Self::default()
        }
    }

    /// Returns a copy of the configuration for another timeline.
    pub fn with_timeline(mut self, timeline: TimelineId) -> Self {
        self.timeline = timeline;
        self
    }

    /// Returns a copy with segment sealing enabled or disabled.
    pub fn with_sealing(mut self, seal_segments: bool) -> Self {
        self.seal_segments = seal_segments;
        self
    }

    /// Returns a copy using `codec` for record payloads.
    pub fn with_codec(mut self, codec: &'static dyn WalCodec) -> Self {
        self.codec = codec;
        self
    }
}

/// A pending commit waiting to be made durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitRequest {
    /// Monotonic request id assigned by the queue.
    pub id: u64,
    /// LSN that must be flushed for this commit to be durable.
    pub lsn: Lsn,
}

/// A single-threaded group-commit queue.
///
/// Backends push the end LSN of their commit record; the walwriter drains the
/// queue and flushes up to the highest LSN in one batch.  A multi-threaded
/// implementation can keep the same interface behind a lock.
#[derive(Debug, Default)]
pub struct GroupCommitQueue {
    entries: Vec<CommitRequest>,
    next_id: u64,
}

impl GroupCommitQueue {
    /// Creates an empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a commit request for `lsn` and returns its request id.
    pub fn push(&mut self, lsn: Lsn) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(CommitRequest { id, lsn });
        id
    }

    /// Number of pending requests.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the queue is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The highest LSN requested so far, if any.
    pub fn max_lsn(&self) -> Option<Lsn> {
        self.entries.iter().map(|entry| entry.lsn).max()
    }

    /// Removes and returns all pending requests in arrival order.
    pub fn drain(&mut self) -> Vec<CommitRequest> {
        std::mem::take(&mut self.entries)
    }
}

/// Appends WAL records, assigns LSNs and tracks durability.
pub struct WalWriter {
    dir: PathBuf,
    naming: SegmentNaming,
    write_lsn: Lsn,
    flushed_lsn: Lsn,
    prev_lsn: Lsn,
    current_segment: u64,
    file: Option<BufWriter<File>>,
    file_offset: u64,
    seal_segments: bool,
    dirty_segments: BTreeSet<u64>,
    commits: GroupCommitQueue,
    records_written: u64,
    codec: &'static dyn WalCodec,
    stats: WalStats,
}

impl WalWriter {
    /// Creates a writer that starts a fresh log at LSN `0/0` in `dir`.
    ///
    /// `dir` is created if necessary.  The first segment is truncated, so
    /// callers should point this at `pg_wal` only when starting a new log or
    /// after the old one has been archived.
    pub fn create(dir: impl AsRef<Path>, config: WalConfig) -> Result<Self, WalError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let naming = SegmentNaming::new(config.timeline, config.segment_size)?;
        crate::format::WalFormat::current().write(&dir)?;
        let file = open_segment(&naming, &dir, 0)?;
        fsync_dir(&dir)?;
        Ok(Self {
            dir,
            naming,
            write_lsn: Lsn::ZERO,
            flushed_lsn: Lsn::ZERO,
            prev_lsn: Lsn::ZERO,
            current_segment: 0,
            file: Some(BufWriter::new(file)),
            file_offset: 0,
            seal_segments: config.seal_segments,
            dirty_segments: BTreeSet::new(),
            commits: GroupCommitQueue::new(),
            records_written: 0,
            codec: config.codec,
            stats: WalStats::default(),
        })
    }

    /// Opens an existing WAL directory, rebuilding its record index from
    /// disk and repairing a torn active tail.
    ///
    /// The writer is positioned at the end of the valid log.  The returned
    /// [`WalIndex`] is a fresh scan; no state from before a crash is trusted.
    pub fn open(
        dir: impl AsRef<Path>,
        config: WalConfig,
    ) -> Result<(Self, crate::recovery::WalIndex), WalError> {
        let dir = dir.as_ref().to_path_buf();
        let naming = SegmentNaming::new(config.timeline, config.segment_size)?;
        let index = crate::recovery::scan_directory_with_codec(&dir, &naming, config.codec)?;
        let end_lsn = index.end_lsn();
        let current_segment = naming.segment_number(end_lsn);
        let file_offset = end_lsn.offset_in_segment(config.segment_size);
        let path = naming.path(&dir, current_segment);
        let mut file = if path.exists() {
            OpenOptions::new().read(true).write(true).open(&path)?
        } else {
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&path)?;
            fsync_dir(&dir)?;
            file
        };
        file.seek(SeekFrom::Start(file_offset))?;
        let writer = Self {
            dir,
            naming,
            write_lsn: end_lsn,
            flushed_lsn: end_lsn,
            prev_lsn: index.last_record_lsn(),
            current_segment,
            file: Some(BufWriter::new(file)),
            file_offset,
            seal_segments: config.seal_segments,
            dirty_segments: BTreeSet::new(),
            commits: GroupCommitQueue::new(),
            records_written: index.len() as u64,
            codec: config.codec,
            stats: WalStats::default(),
        };
        Ok((writer, index))
    }

    /// The WAL directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The segment size in bytes.
    pub fn segment_size(&self) -> u64 {
        self.naming.segment_size()
    }

    /// The timeline used for segment names.
    pub fn timeline(&self) -> TimelineId {
        self.naming.timeline()
    }

    /// The LSN at which the next record will start.
    pub fn write_lsn(&self) -> Lsn {
        self.write_lsn
    }

    /// The highest LSN known to be durable.
    pub fn flushed_lsn(&self) -> Lsn {
        self.flushed_lsn
    }

    /// The LSN of the most recently appended record (zero before any append).
    pub fn prev_lsn(&self) -> Lsn {
        self.prev_lsn
    }

    /// Number of records appended so far.
    pub fn records_written(&self) -> u64 {
        self.records_written
    }

    /// The group-commit queue.
    pub fn commit_queue(&self) -> &GroupCommitQueue {
        &self.commits
    }

    /// Appends a record and returns its starting LSN.
    pub fn append(
        &mut self,
        xid: u32,
        rmid: u8,
        info: u8,
        payload: &[u8],
    ) -> Result<Lsn, WalError> {
        // Encode straight from the borrowed payload: the writer's own
        // previous-LSN chain is authoritative, so no WalRecord needs to be
        // constructed, cloned or payload-copied on this hot path.
        let encoded = WalRecord::encode_parts(self.prev_lsn, xid, rmid, info, payload, self.codec)?;
        self.write_encoded(encoded)
    }

    /// Appends `record`, chaining it to the previous record, and returns its
    /// starting LSN.
    ///
    /// The record's own `prev` and `lsn` fields are ignored and replaced by
    /// the writer's bookkeeping.  The payload is borrowed during encoding
    /// rather than cloned.
    pub fn append_record(&mut self, record: &WalRecord) -> Result<Lsn, WalError> {
        let encoded = record.encode_chained(self.prev_lsn, self.codec)?;
        self.write_encoded(encoded)
    }

    /// Writes an already-encoded record at the current LSN and advances the
    /// writer's chain bookkeeping.
    fn write_encoded(&mut self, encoded: EncodedRecord) -> Result<Lsn, WalError> {
        let start = self.write_lsn;
        self.write_bytes(&encoded.bytes)?;
        self.stats.observe(
            encoded.raw_payload_len,
            encoded.stored_payload_len,
            encoded.compressed,
        );
        self.prev_lsn = start;
        self.records_written += 1;
        Ok(start)
    }

    /// Compression and record statistics.
    pub fn stats(&self) -> WalStats {
        self.stats
    }

    /// The configured record codec.
    pub fn codec(&self) -> &'static dyn WalCodec {
        self.codec
    }

    fn write_bytes(&mut self, mut bytes: &[u8]) -> Result<(), WalError> {
        if self.file_offset == self.naming.segment_size() {
            self.flush_file_buffer()?;
            self.rollover()?;
        }
        while !bytes.is_empty() {
            let space = self.naming.segment_size() - self.file_offset;
            let take = usize::try_from(space.min(bytes.len() as u64))
                .expect("chunk fits in the record size");
            self.file
                .as_mut()
                .expect("the writer always holds an open segment")
                .write_all(&bytes[..take])?;
            self.dirty_segments.insert(self.current_segment);
            self.file_offset += take as u64;
            self.write_lsn += take as u64;
            bytes = &bytes[take..];
            if self.file_offset == self.naming.segment_size() && !bytes.is_empty() {
                self.flush_file_buffer()?;
                self.rollover()?;
            }
        }
        Ok(())
    }

    fn flush_file_buffer(&mut self) -> Result<(), WalError> {
        if let Some(file) = self.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }

    fn rollover(&mut self) -> Result<(), WalError> {
        let next = self.current_segment + 1;
        if self.seal_segments {
            let mut current = self
                .file
                .take()
                .expect("the writer always holds an open segment");
            current.flush()?;
            let current = current.into_inner().map_err(|e| e.into_error())?;
            let next_file = rotate_segment(
                &self.dir,
                &self.naming,
                self.current_segment,
                next,
                current,
                &mut |_step| Ok(()),
            )?;
            self.dirty_segments.remove(&self.current_segment);
            self.file = Some(BufWriter::new(next_file));
        } else {
            if let Some(mut file) = self.file.take() {
                file.flush()?;
            }
            self.file = Some(BufWriter::new(open_segment(&self.naming, &self.dir, next)?));
            fsync_dir(&self.dir)?;
        }
        self.current_segment = next;
        self.file_offset = 0;
        Ok(())
    }

    /// Queues a commit for `lsn` and returns its request id.
    pub fn queue_commit(&mut self, lsn: Lsn) -> u64 {
        self.commits.push(lsn)
    }

    /// Flushes every dirty segment and marks the log durable through
    /// `write_lsn`.
    pub fn flush(&mut self) -> Result<Lsn, WalError> {
        self.flush_upto(self.write_lsn)
    }

    /// Flushes up to `lsn` and returns the (possibly already higher) flushed
    /// LSN.
    ///
    /// `lsn` must not be past [`WalWriter::write_lsn`].  Because `fsync`
    /// operates on whole segments, the data actually made durable may extend
    /// past `lsn`, but the reported flushed LSN never claims more than asked.
    pub fn flush_upto(&mut self, lsn: Lsn) -> Result<Lsn, WalError> {
        if lsn > self.write_lsn {
            return Err(WalError::InvalidLsn(lsn));
        }
        if lsn <= self.flushed_lsn {
            return Ok(self.flushed_lsn);
        }
        self.flush_file_buffer()?;
        while let Some(&segment) = self.dirty_segments.iter().next() {
            // The active segment already has an open, writable descriptor in
            // `self.file`; sync it directly instead of reopening the path on
            // every commit.  Reopening per flush cost an extra path lookup,
            // open(2) and close(2) for no additional durability: fdatasync on
            // any descriptor for the same inode flushes the same dirty pages.
            // Only older segments (left dirty by a rollover without an
            // intervening flush) are reopened by name.
            let synced_open_descriptor = if segment == self.current_segment {
                if let Some(file) = self.file.as_ref() {
                    rusty_sys::fdatasync(file.get_ref().as_raw_fd())?;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !synced_open_descriptor {
                let path = self.naming.path(&self.dir, segment);
                let file = OpenOptions::new().read(true).write(true).open(&path)?;
                rusty_sys::fdatasync(file.as_raw_fd())?;
            }
            self.dirty_segments.remove(&segment);
        }
        self.flushed_lsn = lsn;
        Ok(lsn)
    }

    /// Drains the group-commit queue and flushes to its highest LSN.
    ///
    /// Returns `None` when no commit was pending.
    pub fn flush_group(&mut self) -> Result<Option<Lsn>, WalError> {
        let Some(max) = self.commits.max_lsn() else {
            return Ok(None);
        };
        self.commits.drain();
        self.flush_upto(max).map(Some)
    }

    /// Renames a completed segment to its `.ready` archival name.
    ///
    /// The segment must not be the one currently being written.
    pub fn archive_segment(&self, segment: u64) -> Result<(), WalError> {
        self.naming.archive_ready(&self.dir, segment)
    }

    /// Recycles a segment name so it can be reused.
    ///
    /// The segment must not be the one currently being written and must no
    /// longer be needed for crash recovery.
    pub fn recycle_segment(&self, segment: u64) -> Result<(), WalError> {
        self.naming.recycle(&self.dir, segment)
    }

    /// Recycles a segment only if no replication slot still needs it.
    ///
    /// Returns whether the segment was recycled.
    pub fn recycle_segment_if_unretained(
        &self,
        segment: u64,
        slots: &crate::replication::ReplicationSlots,
    ) -> Result<bool, WalError> {
        if !slots.can_recycle(&self.naming, segment) {
            return Ok(false);
        }
        self.recycle_segment(segment)?;
        Ok(true)
    }

    /// Recycles a segment only if both `wal_keep_size` and replication slots
    /// allow it.
    ///
    /// Returns whether the segment was recycled.
    pub fn recycle_segment_with_retention(
        &self,
        segment: u64,
        retention: &crate::replication::RetentionPolicy,
    ) -> Result<bool, WalError> {
        if !retention.can_recycle(&self.naming, segment, self.write_lsn) {
            return Ok(false);
        }
        self.recycle_segment(segment)?;
        Ok(true)
    }
}

fn open_segment(naming: &SegmentNaming, dir: &Path, segment: u64) -> Result<File, WalError> {
    let path = naming.path(dir, segment);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::{GroupCommitQueue, WalConfig, WalWriter};
    use crate::error::WalError;
    use crate::lsn::Lsn;
    use crate::record::WalRecord;
    use crate::test_support::TempDir;

    fn writer(dir: &TempDir, segment_size: u64) -> WalWriter {
        WalWriter::create(dir.path(), WalConfig::new(segment_size)).unwrap()
    }

    #[test]
    fn group_commit_queue_preserves_order_and_max() {
        let mut queue = GroupCommitQueue::new();
        assert!(queue.is_empty());
        assert_eq!(queue.max_lsn(), None);
        assert_eq!(queue.push(Lsn::new(10)), 0);
        assert_eq!(queue.push(Lsn::new(30)), 1);
        assert_eq!(queue.push(Lsn::new(20)), 2);
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.max_lsn(), Some(Lsn::new(30)));
        let drained = queue.drain();
        assert_eq!(
            drained
                .iter()
                .map(|request| request.lsn)
                .collect::<Vec<_>>(),
            [Lsn::new(10), Lsn::new(30), Lsn::new(20)]
        );
        assert_eq!(
            drained.iter().map(|request| request.id).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn compression_statistics_are_tracked() {
        static RLE: crate::compression::RleCodec = crate::compression::RleCodec;
        let dir = TempDir::new("writer_stats");
        let mut writer =
            WalWriter::create(dir.path(), WalConfig::new(4096).with_codec(&RLE)).unwrap();
        writer.append(1, 1, 0, &[0xAAu8; 400]).unwrap();
        let incompressible: Vec<u8> = (0u8..=255).cycle().take(512).collect();
        writer.append(1, 1, 0, &incompressible).unwrap();
        let stats = writer.stats();
        assert_eq!(stats.records_written, 2);
        assert_eq!(stats.compressed_records, 1);
        assert!(stats.bytes_saved > 0);
        assert_eq!(stats.raw_payload_bytes, 400 + 512);
        assert!(stats.stored_payload_bytes < stats.raw_payload_bytes);
        assert!(stats.ratio() < 1.0);
        assert!(stats.saving_ratio() > 0.0);
    }

    #[test]
    fn writer_assigns_increasing_lsns() {
        let dir = TempDir::new("writer_lsn");
        let mut writer = writer(&dir, 1024);
        assert_eq!(writer.write_lsn(), Lsn::ZERO);
        let first = writer.append(1, 1, 0, b"first").unwrap();
        let first_len = WalRecord::new(Lsn::ZERO, 1, 1, 0, b"first".to_vec()).total_len() as u64;
        assert_eq!(first, Lsn::ZERO);
        assert_eq!(writer.write_lsn(), Lsn::new(first_len));
        let second = writer.append(1, 1, 0, b"second").unwrap();
        assert_eq!(second, Lsn::new(first_len));
        assert!(second > first);
        assert_eq!(writer.prev_lsn(), second);
        assert_eq!(writer.records_written(), 2);
        assert_eq!(writer.flushed_lsn(), Lsn::ZERO);
    }

    #[test]
    fn flush_advances_monotonically_and_rejects_the_future() {
        let dir = TempDir::new("writer_flush");
        let mut writer = writer(&dir, 1024);
        writer.append(1, 1, 0, b"one").unwrap();
        let after_one = writer.write_lsn();
        writer.append(1, 1, 0, b"two").unwrap();
        let after_two = writer.write_lsn();

        assert_eq!(writer.flush_upto(after_one).unwrap(), after_one);
        assert_eq!(writer.flushed_lsn(), after_one);
        assert_eq!(writer.flush_upto(after_one).unwrap(), after_one);
        assert_eq!(writer.flush().unwrap(), after_two);
        assert_eq!(writer.flushed_lsn(), after_two);
        assert!(matches!(
            writer.flush_upto(after_two + 1),
            Err(WalError::InvalidLsn(_))
        ));
    }

    #[test]
    fn group_commit_flush_ordering() {
        let dir = TempDir::new("writer_group");
        let mut writer = writer(&dir, 1024);
        writer.append(1, 1, 0, b"a").unwrap();
        let end_a = writer.write_lsn();
        writer.append(1, 1, 0, b"b").unwrap();
        let end_b = writer.write_lsn();
        writer.append(1, 1, 0, b"c").unwrap();
        let end_c = writer.write_lsn();

        writer.queue_commit(end_a);
        writer.queue_commit(end_b);
        writer.queue_commit(end_c);
        assert_eq!(writer.flush_group().unwrap(), Some(end_c));
        assert_eq!(writer.flushed_lsn(), end_c);
        assert_eq!(writer.flush_group().unwrap(), None);
    }

    #[test]
    fn segment_rollover_creates_multiple_files() {
        let dir = TempDir::new("writer_rollover");
        let mut writer = writer(&dir, 64);
        writer.append(1, 1, 0, &[0xAB; 100]).unwrap();
        writer.append(1, 1, 0, &[0xCD; 100]).unwrap();
        assert!(writer.write_lsn().as_u64() > 200);
        let naming =
            crate::segment::SegmentNaming::new(crate::timeline::TimelineId::FIRST, 64).unwrap();
        for segment in 0..=3 {
            assert!(
                naming.path(dir.path(), segment).exists(),
                "segment {segment} should exist"
            );
        }
        writer.flush().unwrap();
        assert_eq!(writer.flushed_lsn(), writer.write_lsn());
    }

    #[test]
    fn archive_and_recycle_through_the_writer() {
        let dir = TempDir::new("writer_archive");
        let mut writer = writer(&dir, 64);
        writer.append(1, 1, 0, &[0u8; 100]).unwrap();
        let naming =
            crate::segment::SegmentNaming::new(crate::timeline::TimelineId::FIRST, 64).unwrap();
        assert!(naming.path(dir.path(), 0).exists());
        writer.archive_segment(0).unwrap();
        assert!(naming.ready_path(dir.path(), 0).exists());
        writer.recycle_segment(0).unwrap();
        assert!(!naming.ready_path(dir.path(), 0).exists());
    }

    #[test]
    fn recycling_stops_at_the_oldest_replication_slot() {
        let dir = TempDir::new("writer_slots");
        let writer = writer(&dir, 64);
        let naming =
            crate::segment::SegmentNaming::new(crate::timeline::TimelineId::FIRST, 64).unwrap();
        std::fs::write(naming.path(dir.path(), 2), b"two").unwrap();
        std::fs::write(naming.path(dir.path(), 5), b"five").unwrap();
        let mut slots = crate::replication::ReplicationSlots::new();
        slots.upsert("standby", naming.segment_start(3));
        assert!(!writer.recycle_segment_if_unretained(5, &slots).unwrap());
        assert!(naming.path(dir.path(), 5).exists());
        assert!(writer.recycle_segment_if_unretained(2, &slots).unwrap());
        assert!(!naming.path(dir.path(), 2).exists());
        slots.remove("standby");
        assert!(writer.recycle_segment_if_unretained(5, &slots).unwrap());
        assert!(!naming.path(dir.path(), 5).exists());
    }

    #[test]
    fn recycling_respects_keep_size_and_slots() {
        let dir = TempDir::new("writer_retention");
        let mut writer = writer(&dir, 64);
        writer.append(1, 1, 0, &[0u8; 400]).unwrap();
        let current = writer.write_lsn();
        let naming =
            crate::segment::SegmentNaming::new(crate::timeline::TimelineId::FIRST, 64).unwrap();
        let mut slots = crate::replication::ReplicationSlots::new();
        slots.upsert("standby", naming.segment_start(2));
        let mut retention = crate::replication::RetentionPolicy::new(128).with_slots(slots);

        assert!(
            !writer
                .recycle_segment_with_retention(5, &retention)
                .unwrap()
        );
        assert!(
            !writer
                .recycle_segment_with_retention(3, &retention)
                .unwrap()
        );
        assert!(
            writer
                .recycle_segment_with_retention(1, &retention)
                .unwrap()
        );
        assert!(current > naming.segment_start(4));

        retention.slots_mut().remove("standby");
        assert!(
            writer
                .recycle_segment_with_retention(3, &retention)
                .unwrap()
        );
        assert!(
            !writer
                .recycle_segment_with_retention(5, &retention)
                .unwrap()
        );
    }
}
