//! Physical replication for Rusty PostgreSQL.
//!
//! This crate provides the foundations a streaming standby needs:
//!
//! * [`protocol`] - replication commands and messages over PostgreSQL wire
//!   framing, including strict length checks and a hard message size bound.
//! * [`slot`] - physical replication slots persisted in CRC-checked files,
//!   with reservation, feedback advancement and WAL retention.
//! * [`wal_sender`] - the primary's streaming side, reading records from
//!   `rusty_wal` in bounded chunks and waiting politely for new WAL.
//! * [`wal_receiver`] - the standby's side: request a slot, apply streamed
//!   WAL, report positions, follow timelines and promote.
//! * [`basebackup`] - the local `BASE_BACKUP` subset: copy a data directory,
//!   pin the consistent WAL range, and write `backup_label` and
//!   `tablespace_map`.
//! * [`sync`] - a synchronous replication coordinator implementing quorum and
//!   priority rules with a timeout.
//!
//! Everything is `std`-only safe Rust with no third-party dependencies.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod basebackup;
pub mod error;
pub mod protocol;
pub mod slot;
pub mod sync;
pub mod wal_receiver;
pub mod wal_sender;

pub use basebackup::{
    BACKUP_LABEL_FILE, BaseBackupConfig, BaseBackupOptions, BaseBackupResult, TABLESPACE_MAP_FILE,
    perform_base_backup,
};
pub use error::ReplicationError;
pub use protocol::{
    BaseBackupRequest, MAX_REPLICATION_MESSAGE, PrimaryMessage, ReplicationCommand, StandbyMessage,
};
pub use slot::{MAX_SLOT_NAME_LEN, PhysicalSlot, SlotStore, is_valid_slot_name};
pub use sync::{SyncRepConfig, SyncRepCoordinator, SyncStandby};
pub use wal_receiver::{ReceiveOutcome, ReceiverState, WalReceiver, WalReceiverConfig};
pub use wal_sender::{WalChunk, WalSender, WalSenderConfig, WalWakeup};

#[cfg(test)]
mod stream;
#[cfg(test)]
mod test_support;
