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
//! * [`record`] - the self-describing record format.
//! * [`segment`] - segment sizing, naming, archiving and recycling.
//! * [`writer`] - the WAL writer, group-commit queue and flush bookkeeping.
//! * [`reader`] - sequential replay that stops cleanly at a torn tail.
//! * [`redo`] - the resource-manager redo framework and a page-image manager.
//! * [`control`] - checkpoint metadata (`pg_control`) and the checkpointer.
//! * [`timeline`] - timeline ids and `.history` files.
//!
//! Everything is safe Rust.  `fsync` is performed through [`rusty_sys`], the
//! workspace's single `unsafe` boundary.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod ab_control;
pub mod control;
pub mod error;
pub mod group_commit;
pub mod lsn;
pub mod reader;
pub mod record;
pub mod recovery;
pub mod redo;
pub mod replay;
pub mod rotation;
pub mod segment;
pub mod timeline;
pub mod writer;

pub use ab_control::{AB_CONTROL_SIZE, AB_SLOT_SIZE, AbControl, AbSlot};
pub use control::{Checkpointer, ControlFile, ControlFileState};
pub use error::WalError;
pub use group_commit::{Completion, GroupCommitConfig, GroupCommitStats, GroupCommitWriter};
pub use lsn::Lsn;
pub use reader::{Records, WalReader};
pub use record::{MAX_RECORD_SIZE, WalRecord};
pub use recovery::{WalIndex, scan_directory};
pub use redo::{
    PAGE_IMAGE_RMID, PageImage, PageImageCallback, PageImageResourceManager, RecoveryManager,
    ResourceManager,
};
pub use replay::{TailState, replay};
pub use rotation::{RotationStep, rotate_segment};
pub use segment::{DEFAULT_SEGMENT_SIZE, MAX_SEGMENT_SIZE, SegmentNaming};
pub use timeline::{HistoryEntry, TimelineHistory, TimelineId};
pub use writer::{CommitRequest, GroupCommitQueue, WalConfig, WalWriter};

#[cfg(test)]
mod test_support;

mod fsutil;
