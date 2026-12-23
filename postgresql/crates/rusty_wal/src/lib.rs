//! Write-ahead logging for Rusty PostgreSQL.
//!
//! The WAL is an append-only byte stream identified by [`Lsn`] (log sequence
//! number) values.  It is split into fixed-size segment files under `pg_wal`
//! whose names follow PostgreSQL's 24-hex-digit convention
//! (`<timeline><log><segment>`).  Records carry a CRC32C checksum so that a
//! torn write at the end of the log can be distinguished from a valid record.
//!
//! The crate is organised as follows:
//!
//! * [`lsn`] - log sequence numbers and PostgreSQL-style formatting.
//! * [`pitr`] - recovery targets, signals and point-in-time recovery records.
//! * [`record`] - the self-describing record format.
//! * [`compression`] - pluggable payload codecs and compression statistics.
//! * [`format`] - the WAL directory format marker and its version.
//! * [`segment`] - segment sizing, naming, archiving and recycling.
//! * [`writer`] - the WAL writer, group-commit queue and flush bookkeeping.
//! * [`reader`] - sequential replay that stops cleanly at a torn tail.
//! * [`redo`] - the resource-manager redo framework and a page-image manager.
//! * [`control`] - checkpoint metadata (`pg_control`) and the checkpointer.
//! * [`checkpoint`] - lineage-identified checkpoint manifests and ordered
//!   publication.
//! * [`timeline`] - timeline ids and `.history` files.
//! * [`replay`] - pure record replay over a byte slice.
//! * [`recovery`] - on-disk index rebuild, gap detection and tail repair.
//! * [`rotation`] - crash-safe segment rotation.
//! * [`group_commit`] - completion-token group commit.
//! * [`two_phase`] - prepared-transaction records and directory.
//! * [`fpi`] - full-page writes and torn-page repair.
//! * [`archiver`] - archival, restore and the background archiver.
//! * [`replication`] - WAL retention for replication slots.
//! * [`commit_ts`] - commit timestamp records and the `pg_commit_ts` SLRU.
//! * [`wal_summary`] - per-segment relation/block summaries.
//! * [`wal_records`] - heap and logical record payloads used by tooling.
//! * [`waldump`] - a small record dumper and its command-line front end.
//!
//! Everything is safe Rust.  `fsync` is performed through [`rusty_sys`], the
//! workspace's single `unsafe` boundary.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod ab_control;
pub mod archiver;
pub mod checkpoint;
pub mod commit_ts;
pub mod compression;
pub mod control;
pub mod error;
pub mod format;
pub mod fpi;
pub mod group_commit;
pub mod lsn;
pub mod pitr;
pub mod reader;
pub mod record;
pub mod recovery;
pub mod redo;
pub mod replay;
pub mod replication;
pub mod rotation;
pub mod segment;
pub mod timeline;
pub mod two_phase;
pub mod wal_records;
pub mod wal_summary;
pub mod waldump;
pub mod writer;

pub use ab_control::{AB_CONTROL_SIZE, AB_SLOT_SIZE, AbControl, AbSlot};
pub use archiver::{ArchiveConfig, ArchiveReport, Archiver, BackgroundArchiver};
pub use checkpoint::{
    CHECKPOINT_MANIFEST_MAGIC, CHECKPOINT_MANIFEST_SIZE, CHECKPOINT_MANIFEST_VERSION, CheckpointId,
    CheckpointLineage, CheckpointManifest, CheckpointRecovery, PublicationStage,
    PublishedCheckpoint, publish_checkpoint, recover_checkpoint, retire_segments_before,
};
pub use commit_ts::{
    COMMIT_TS_ENTRY_SIZE, CommitTimestampRecord, CommitTimestampStore, DEFAULT_COMMIT_TS_ENTRIES,
    XACT_COMMIT,
};
pub use compression::{
    LZ4, Lz4Codec, MAX_LZ4_OUTPUT, NO_COMPRESSION, NoCompression, RLE, RleCodec, WalCodec, WalStats,
};
pub use control::{
    CheckpointBatch, CheckpointConfig, CheckpointPlan, CheckpointPolicy, CheckpointTrigger,
    Checkpointer, ControlFile, ControlFileState,
};
pub use error::WalError;
pub use format::{LEGACY_WAL_FORMAT_VERSION, WAL_FORMAT_VERSION, WalFormat};
pub use fpi::{
    FPI_IMAGE, FPI_RMID, FpiResourceManager, FullPageImage, FullPageWrites, MIN_HOLE_LEN,
    PageChange,
};
pub use group_commit::{Completion, GroupCommitConfig, GroupCommitStats, GroupCommitWriter};
pub use lsn::Lsn;
pub use pitr::{
    END_OF_RECOVERY_INFO, EndOfRecoveryRecord, PITR_RMID, RESTORE_POINT_INFO, RecoveryFinish,
    RecoveryOutcome, RecoveryPause, RecoverySignal, RecoveryTarget, RecoveryTargetAction,
    RecoveryTargetConfig, RestorePointRecord, SharedRecoveryPause,
};
pub use reader::{Records, WalReader};
pub use record::{
    EncodedRecord, MAX_RECORD_SIZE, MAX_UNCOMPRESSED_PAYLOAD, MIN_COMPRESSION_SAVING, RecordHeader,
    WalRecord,
};
pub use recovery::{WalIndex, scan_directory, scan_directory_with_codec};
pub use redo::{
    PAGE_IMAGE_RMID, PageImage, PageImageCallback, PageImageResourceManager, RecoveryManager,
    ResourceManager,
};
pub use replay::{TailState, replay, replay_with_codec};
pub use replication::{ReplicationSlot, ReplicationSlots, RetentionPolicy};
pub use rotation::{RotationStep, rotate_segment};
pub use segment::{DEFAULT_SEGMENT_SIZE, MAX_SEGMENT_SIZE, SegmentNaming};
pub use timeline::{HistoryEntry, TimelineHistory, TimelineId};
pub use two_phase::{
    PreparedResolution, PreparedTransaction, PreparedXactDir, PreparedXacts, TwoPhaseCoordinator,
    TwoPhaseKind, TwoPhaseManager, TwoPhaseRecord, XACT_ABORT_PREPARED, XACT_COMMIT_PREPARED,
    XACT_PREPARE, XACT_RMID,
};
pub use wal_records::{
    HEAP_DELETE, HEAP_INSERT, HEAP_RMID, HEAP_UPDATE, HeapRecord, LOGICAL_MESSAGE, LOGICAL_RMID,
    LogicalRecord, heap_op_name,
};
pub use wal_summary::{BlockRange, SegmentSummary, WalSummarizer};
pub use waldump::{format_record, format_record_decoded, rmid_name};
pub use writer::{CommitRequest, GroupCommitQueue, WalConfig, WalWriter};

#[cfg(test)]
mod test_support;

mod fsutil;
