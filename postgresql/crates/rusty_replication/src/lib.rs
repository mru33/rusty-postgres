//! Replication for Rusty PostgreSQL.
//!
//! This crate provides the foundations a streaming standby or a logical
//! subscriber needs:
//!
//! * [`protocol`] - replication commands and messages over PostgreSQL wire
//!   framing, including strict length checks and a hard message size bound.
//! * [`slot`] - physical and logical replication slots persisted in
//!   CRC-checked files, with reservation, feedback advancement and WAL
//!   retention.
//! * [`wal_sender`] - the primary's streaming side, reading records from
//!   `rusty_wal` in bounded chunks and waiting politely for new WAL.
//! * [`wal_receiver`] - the standby's side: request a slot, apply streamed
//!   WAL, report positions, follow timelines and promote.
//! * [`basebackup`] - the local `BASE_BACKUP` subset: copy a data directory,
//!   pin the consistent WAL range, and write `backup_label` and
//!   `tablespace_map`.
//! * [`sync`] - a synchronous replication coordinator implementing quorum and
//!   priority rules with a timeout.
//! * [`pgoutput`] - the logical output message format.
//! * [`publication`] - table, operation and column filters persisted in a
//!   catalog file.
//! * [`logical_decoder`] - WAL to committed, ordered change sets.
//! * [`logical_client`] - the subscriber-side apply stub.
//!
//! Everything is `std`-only safe Rust with no third-party dependencies.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod basebackup;
pub mod client_apply;
pub mod error;
pub mod introspection;
pub mod logical_client;
pub mod logical_decoder;
pub mod logical_sender;
pub mod origin;
pub mod parallel_apply;
pub mod pgoutput;
pub mod protocol;
pub mod publication;
pub mod slot;
pub mod subscription;
pub mod sync;
pub mod wal_receiver;
pub mod wal_sender;

pub use basebackup::{
    BACKUP_LABEL_FILE, BaseBackupConfig, BaseBackupOptions, BaseBackupResult, TABLESPACE_MAP_FILE,
    perform_base_backup,
};
pub use client_apply::{ClientApplySink, ClientApplyStats, OnError};
pub use error::ReplicationError;
pub use introspection::{
    OriginRow, ReplicationSlotRow, ReplicationStatRow, SlotType, StandbySession, StandbyStatus,
    SubscriptionStatRow, SubscriptionWorker, SyncState, WalRetention, WalSenderState, WalStatus,
    pg_replication_origin_view, pg_replication_slots_view, pg_stat_replication_view,
    pg_stat_subscription_view, replication_slot_rows, safe_wal_size, subscription_oid,
    subscription_stat_rows, wal_status,
};
pub use logical_client::{
    ApplyConflict, ApplyResult, ApplySink, ClientStats, ConflictKind, HandleOutcome,
    LogicalReplicationClient, MemorySink, SinkChange, SinkColumn,
};
pub use logical_decoder::{
    Change, ColumnInfo, ColumnValue, FIRST_NORMAL_RELATION_OID, LOGICAL_RMID, LogicalDecoder,
    LogicalRecord, RelationCache, RelationInfo, Transaction, TypeInfo,
};
pub use logical_sender::{
    LogicalSenderConfig, LogicalStreamBatch, LogicalWalSender, SlotMaintenance,
};
pub use origin::{OriginCatalog, OriginSession, ReplicationOrigin};
pub use parallel_apply::{
    ApplyTransaction, DependencyKey, ParallelApply, ParallelApplyConfig, ParallelApplyHandle,
    ParallelApplySink, ParallelApplyStats,
};
pub use pgoutput::{
    OldTuple, PgOutputMessage, RelationColumn, RelationMessage, TupleColumn, TupleData,
};
pub use protocol::{
    BaseBackupRequest, MAX_REPLICATION_MESSAGE, PrimaryMessage, ReplicationCommand, StandbyMessage,
};
pub use publication::{ChangeOp, Publication, PublicationCatalog, PublicationTable};
pub use slot::{
    MAX_SLOT_NAME_LEN, PhysicalSlot, ReplicationSlot, SlotHorizon, SlotKind, SlotStore,
    is_valid_slot_name,
};
pub use subscription::{
    MAX_CONNINFO_LEN, MAX_SUBSCRIPTION_NAME_LEN, Subscription, SubscriptionCatalog,
};
pub use sync::{
    SyncRepConfig, SyncRepCoordinator, SyncStandby, parse_synchronous_standby_names,
};
pub use wal_receiver::{ReceiveOutcome, ReceiverState, WalReceiver, WalReceiverConfig};
pub use wal_sender::{WalChunk, WalSender, WalSenderConfig, WalWakeup};

#[cfg(test)]
mod stream;
#[cfg(test)]
mod test_support;
