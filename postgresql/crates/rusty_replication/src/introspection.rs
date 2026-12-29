//! Introspection rows and view definitions for replication.
//!
//! The providers in this module turn in-memory and persisted replication state
//! into the shapes PostgreSQL exposes as `pg_replication_slots`,
//! `pg_stat_replication`, `pg_replication_origin` and `pg_stat_subscription`.
//! Each provider has a companion `CREATE VIEW` renderer so the server can
//! register the catalog views once the underlying row functions exist.
//!
//! WAL status follows PostgreSQL's vocabulary:
//!
//! * `reserved` - the slot retains WAL but is within the configured limit.
//! * `extended` - the slot has forced WAL retention past the limit.
//! * `unreserved` - the slot no longer retains any WAL.
//! * `lost` - WAL the slot needs has already been removed.

use std::collections::HashMap;
use std::time::Duration;

use rusty_wal::Lsn;

use crate::error::ReplicationError;
use crate::origin::ReplicationOrigin;
use crate::protocol::StandbyMessage;
use crate::slot::{ReplicationSlot, SlotKind, SlotStore};
use crate::subscription::SubscriptionCatalog;

/// Kind of a replication slot as shown in `pg_replication_slots`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotType {
    /// Physical WAL streaming.
    Physical,
    /// Logical decoding.
    Logical,
}

impl SlotType {
    /// The text representation used by the view.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Physical => "physical",
            Self::Logical => "logical",
        }
    }
}

impl From<SlotKind> for SlotType {
    fn from(kind: SlotKind) -> Self {
        match kind {
            SlotKind::Physical => Self::Physical,
            SlotKind::Logical => Self::Logical,
        }
    }
}

/// WAL retention status of a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalStatus {
    /// WAL is retained within the configured limit.
    Reserved,
    /// WAL has been retained past the configured limit.
    Extended,
    /// The slot retains no WAL.
    Unreserved,
    /// WAL needed by the slot has been removed.
    Lost,
}

impl WalStatus {
    /// The text representation used by the view.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Extended => "extended",
            Self::Unreserved => "unreserved",
            Self::Lost => "lost",
        }
    }
}

/// WAL positions used to judge slot retention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalRetention {
    /// Oldest WAL position still present on disk.
    pub oldest_available_lsn: Lsn,
    /// Current end of WAL.
    pub current_lsn: Lsn,
    /// Configured WAL size limit in bytes.
    pub max_wal_size: u64,
}

impl WalRetention {
    /// Creates a retention window.
    pub fn new(oldest_available_lsn: Lsn, current_lsn: Lsn, max_wal_size: u64) -> Self {
        Self {
            oldest_available_lsn,
            current_lsn,
            max_wal_size,
        }
    }
}

/// Computes a slot's WAL status from its restart position.
pub fn wal_status(restart_lsn: Lsn, retention: &WalRetention) -> WalStatus {
    if restart_lsn < retention.oldest_available_lsn {
        return WalStatus::Lost;
    }
    if restart_lsn >= retention.current_lsn {
        return WalStatus::Unreserved;
    }
    if retained_bytes(restart_lsn, retention) >= retention.max_wal_size {
        WalStatus::Extended
    } else {
        WalStatus::Reserved
    }
}

fn retained_bytes(restart_lsn: Lsn, retention: &WalRetention) -> u64 {
    retention
        .current_lsn
        .as_u64()
        .saturating_sub(restart_lsn.as_u64())
}

/// Computes how many more WAL bytes can be written before the slot's retained
/// WAL reaches the configured limit.
pub fn safe_wal_size(restart_lsn: Lsn, retention: &WalRetention) -> u64 {
    if wal_status(restart_lsn, retention) == WalStatus::Lost {
        return 0;
    }
    retention
        .max_wal_size
        .saturating_sub(retained_bytes(restart_lsn, retention))
}

/// One row of `pg_replication_slots`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationSlotRow {
    /// Slot name.
    pub slot_name: String,
    /// Output plugin for logical slots.
    pub plugin: Option<String>,
    /// Physical or logical.
    pub slot_type: SlotType,
    /// Database of a logical slot.
    pub database: Option<String>,
    /// Owning process, when active.
    pub active_pid: Option<u32>,
    /// Oldest transaction id needed.
    pub xmin: Option<u32>,
    /// Oldest catalog transaction id needed.
    pub catalog_xmin: Option<u32>,
    /// Restart position.
    pub restart_lsn: Lsn,
    /// Confirmed flush position for logical slots.
    pub confirmed_flush_lsn: Option<Lsn>,
    /// WAL retention status.
    pub wal_status: WalStatus,
    /// Bytes that may still be written before hitting the WAL limit.
    pub safe_wal_size: u64,
    /// Whether the slot retained two-phase state.
    pub two_phase: bool,
}

/// Builds `pg_replication_slots` rows from the slot store.
///
/// Missing slots yield an empty list.  A corrupt slot file is an error rather
/// than a silently omitted row.
///
/// # Errors
///
/// Propagates slot directory I/O and corruption errors.
pub fn replication_slot_rows(
    store: &SlotStore,
    retention: &WalRetention,
) -> Result<Vec<ReplicationSlotRow>, ReplicationError> {
    Ok(store
        .list()?
        .iter()
        .map(|slot| replication_slot_row(slot, retention))
        .collect())
}

/// Builds one `pg_replication_slots` row from a slot.
pub fn replication_slot_row(
    slot: &ReplicationSlot,
    retention: &WalRetention,
) -> ReplicationSlotRow {
    ReplicationSlotRow {
        slot_name: slot.name.clone(),
        plugin: slot.plugin.clone(),
        slot_type: slot.kind.into(),
        database: slot.database.clone(),
        active_pid: slot.active_pid,
        xmin: (slot.xmin != 0).then_some(slot.xmin),
        catalog_xmin: (slot.catalog_xmin != 0).then_some(slot.catalog_xmin),
        restart_lsn: slot.restart_lsn,
        confirmed_flush_lsn: if slot.kind == SlotKind::Logical {
            Some(slot.confirmed_flush_lsn)
        } else {
            None
        },
        wal_status: wal_status(slot.restart_lsn, retention),
        safe_wal_size: safe_wal_size(slot.restart_lsn, retention),
        two_phase: slot.two_phase,
    }
}

/// State of a WAL sender in `pg_stat_replication`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalSenderState {
    /// Connection is starting.
    Startup,
    /// Catching up with the primary.
    Catchup,
    /// Streaming live WAL.
    Streaming,
    /// Sending a base backup.
    Backup,
}

impl WalSenderState {
    /// The text representation used by the view.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Catchup => "catchup",
            Self::Streaming => "streaming",
            Self::Backup => "backup",
        }
    }
}

/// Synchronous replication state of a standby.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncState {
    /// Not a synchronous standby.
    Async,
    /// Priority-based synchronous standby.
    Sync,
    /// Quorum synchronous standby.
    Quorum,
}

impl SyncState {
    /// The text representation used by the view.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Async => "async",
            Self::Sync => "sync",
            Self::Quorum => "quorum",
        }
    }
}

/// A standby status update as shown in `pg_stat_replication`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StandbyStatus {
    /// Last LSN written by the standby.
    pub write_lsn: Lsn,
    /// Last LSN flushed by the standby.
    pub flush_lsn: Lsn,
    /// Last LSN replayed by the standby.
    pub apply_lsn: Lsn,
    /// Standby clock in microseconds since PostgreSQL's epoch.
    pub client_time_micros: i64,
    /// Whether the standby asked for a reply.
    pub reply_requested: bool,
}

impl StandbyStatus {
    /// Extracts a status update from a standby protocol message.
    pub fn from_message(message: &StandbyMessage) -> Option<Self> {
        match message {
            StandbyMessage::StatusUpdate {
                write_lsn,
                flush_lsn,
                apply_lsn,
                client_time_micros,
                reply_requested,
            } => Some(Self {
                write_lsn: *write_lsn,
                flush_lsn: *flush_lsn,
                apply_lsn: *apply_lsn,
                client_time_micros: *client_time_micros,
                reply_requested: *reply_requested,
            }),
            StandbyMessage::HotStandbyFeedback { .. } => None,
        }
    }
}

/// One row of `pg_stat_replication`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationStatRow {
    /// WAL sender process id.
    pub pid: u32,
    /// Role name of the standby.
    pub usename: Option<String>,
    /// Application name reported by the standby.
    pub application_name: String,
    /// Client address, when connected over TCP.
    pub client_addr: Option<String>,
    /// Sender state.
    pub state: WalSenderState,
    /// Last LSN sent.
    pub sent_lsn: Option<Lsn>,
    /// Last LSN written by the standby.
    pub write_lsn: Option<Lsn>,
    /// Last LSN flushed by the standby.
    pub flush_lsn: Option<Lsn>,
    /// Last LSN replayed by the standby.
    pub replay_lsn: Option<Lsn>,
    /// Time since the standby last advanced its write position.
    pub write_lag: Option<Duration>,
    /// Time since the standby last advanced its flush position.
    pub flush_lag: Option<Duration>,
    /// Time since the standby last advanced its replay position.
    pub replay_lag: Option<Duration>,
    /// Synchronous replication priority.
    pub sync_priority: u32,
    /// Synchronous replication state.
    pub sync_state: SyncState,
}

/// Tracks one standby's WAL sender for `pg_stat_replication`.
#[derive(Clone, Debug)]
pub struct StandbySession {
    /// WAL sender process id.
    pub pid: u32,
    /// Role name of the standby.
    pub usename: Option<String>,
    /// Application name reported by the standby.
    pub application_name: String,
    /// Client address.
    pub client_addr: Option<String>,
    /// Sender state.
    pub state: WalSenderState,
    /// Last LSN sent.
    pub sent_lsn: Option<Lsn>,
    /// Synchronous replication priority.
    pub sync_priority: u32,
    /// Synchronous replication state.
    pub sync_state: SyncState,
    status: Option<StandbyStatus>,
    write_changed_at: Option<i64>,
    flush_changed_at: Option<i64>,
    replay_changed_at: Option<i64>,
}

impl StandbySession {
    /// Creates a streaming-ready session with no status yet.
    pub fn new(
        pid: u32,
        usename: Option<String>,
        application_name: impl Into<String>,
        client_addr: Option<String>,
    ) -> Self {
        Self {
            pid,
            usename,
            application_name: application_name.into(),
            client_addr,
            state: WalSenderState::Startup,
            sent_lsn: None,
            sync_priority: 0,
            sync_state: SyncState::Async,
            status: None,
            write_changed_at: None,
            flush_changed_at: None,
            replay_changed_at: None,
        }
    }

    /// Sets the last sent LSN.
    pub fn with_sent_lsn(mut self, sent_lsn: Lsn) -> Self {
        self.sent_lsn = Some(sent_lsn);
        self
    }

    /// Sets the synchronous replication fields.
    pub fn with_sync(mut self, priority: u32, state: SyncState) -> Self {
        self.sync_priority = priority;
        self.sync_state = state;
        self
    }

    /// Changes the sender state.
    pub fn set_state(&mut self, state: WalSenderState) {
        self.state = state;
    }

    /// Records a standby status update received at `server_time_micros`.
    ///
    /// Positions are monotonic.  The lag timestamps only move when the
    /// corresponding position advances, so a repeated or stale update does not
    /// rejuvenate an old position.
    pub fn observe(&mut self, update: &StandbyStatus, server_time_micros: i64) {
        let previous = self.status.unwrap_or(StandbyStatus {
            write_lsn: Lsn::ZERO,
            flush_lsn: Lsn::ZERO,
            apply_lsn: Lsn::ZERO,
            client_time_micros: 0,
            reply_requested: false,
        });
        if update.write_lsn > previous.write_lsn {
            self.write_changed_at = Some(server_time_micros);
        }
        if update.flush_lsn > previous.flush_lsn {
            self.flush_changed_at = Some(server_time_micros);
        }
        if update.apply_lsn > previous.apply_lsn {
            self.replay_changed_at = Some(server_time_micros);
        }
        self.status = Some(StandbyStatus {
            write_lsn: previous.write_lsn.max(update.write_lsn),
            flush_lsn: previous.flush_lsn.max(update.flush_lsn),
            apply_lsn: previous.apply_lsn.max(update.apply_lsn),
            client_time_micros: update.client_time_micros,
            reply_requested: update.reply_requested,
        });
        if self.state == WalSenderState::Startup {
            self.state = WalSenderState::Streaming;
        }
    }

    /// Builds the `pg_stat_replication` row at `now_micros`.
    pub fn row(&self, now_micros: i64) -> ReplicationStatRow {
        let status = self.status;
        ReplicationStatRow {
            pid: self.pid,
            usename: self.usename.clone(),
            application_name: self.application_name.clone(),
            client_addr: self.client_addr.clone(),
            state: self.state,
            sent_lsn: self.sent_lsn,
            write_lsn: status
                .filter(|status| status.write_lsn > Lsn::ZERO)
                .map(|status| status.write_lsn),
            flush_lsn: status
                .filter(|status| status.flush_lsn > Lsn::ZERO)
                .map(|status| status.flush_lsn),
            replay_lsn: status
                .filter(|status| status.apply_lsn > Lsn::ZERO)
                .map(|status| status.apply_lsn),
            write_lag: lag(self.write_changed_at, now_micros),
            flush_lag: lag(self.flush_changed_at, now_micros),
            replay_lag: lag(self.replay_changed_at, now_micros),
            sync_priority: self.sync_priority,
            sync_state: self.sync_state,
        }
    }
}

fn lag(changed_at: Option<i64>, now_micros: i64) -> Option<Duration> {
    changed_at
        .map(|changed| Duration::from_micros(now_micros.saturating_sub(changed).max(0) as u64))
}

/// One row of `pg_replication_origin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginRow {
    /// Origin OID.
    pub oid: u32,
    /// Origin name.
    pub name: String,
    /// Locally applied LSN.
    pub local_lsn: Lsn,
    /// Remote LSN.
    pub remote_lsn: Lsn,
}

impl From<ReplicationOrigin> for OriginRow {
    fn from(origin: ReplicationOrigin) -> Self {
        Self {
            oid: origin.oid,
            name: origin.name,
            local_lsn: origin.local_lsn,
            remote_lsn: origin.remote_lsn,
        }
    }
}

/// Worker state behind a `pg_stat_subscription` row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionWorker {
    /// Worker process id.
    pub pid: Option<u32>,
    /// Relation the worker is currently processing.
    pub relid: Option<u32>,
    /// Last LSN received from the publisher.
    pub received_lsn: Lsn,
    /// Time the last message was sent, in microseconds since the epoch.
    pub last_msg_send_time: Option<i64>,
    /// Time the last message was received, in microseconds since the epoch.
    pub last_msg_receipt_time: Option<i64>,
    /// Latest end LSN.
    pub latest_end_lsn: Lsn,
    /// Time of `latest_end_lsn`.
    pub latest_end_time: Option<i64>,
}

/// One row of `pg_stat_subscription`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionStatRow {
    /// Subscription OID.
    pub subid: u32,
    /// Subscription name.
    pub subname: String,
    /// Apply worker process id.
    pub pid: Option<u32>,
    /// Relation being processed.
    pub relid: Option<u32>,
    /// Last LSN received.
    pub received_lsn: Lsn,
    /// Time the last message was sent.
    pub last_msg_send_time: Option<i64>,
    /// Time the last message was received.
    pub last_msg_receipt_time: Option<i64>,
    /// Latest end LSN.
    pub latest_end_lsn: Lsn,
    /// Time of the latest end LSN.
    pub latest_end_time: Option<i64>,
}

/// Deterministic subscription OID derived from its name.
pub fn subscription_oid(name: &str) -> u32 {
    let mut hash = 2_166_136_261u32;
    for byte in name.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

/// Builds `pg_stat_subscription` rows from the catalog and worker states.
///
/// A subscription without a worker entry gets a row with null pid and zero
/// positions, matching a stopped worker.
///
/// # Errors
///
/// Propagates subscription catalog errors.
pub fn subscription_stat_rows(
    catalog: &SubscriptionCatalog,
    workers: &HashMap<String, SubscriptionWorker>,
) -> Result<Vec<SubscriptionStatRow>, ReplicationError> {
    let mut rows = Vec::new();
    for subscription in catalog.list()? {
        let worker = workers.get(&subscription.name).copied().unwrap_or_default();
        rows.push(SubscriptionStatRow {
            subid: subscription_oid(&subscription.name),
            subname: subscription.name,
            pid: worker.pid,
            relid: worker.relid,
            received_lsn: worker.received_lsn,
            last_msg_send_time: worker.last_msg_send_time,
            last_msg_receipt_time: worker.last_msg_receipt_time,
            latest_end_lsn: worker.latest_end_lsn,
            latest_end_time: worker.latest_end_time,
        });
    }
    Ok(rows)
}

/// `CREATE VIEW` text for `pg_replication_slots`.
pub fn pg_replication_slots_view() -> &'static str {
    "CREATE VIEW pg_replication_slots AS\nSELECT\n    slot_name,\n    plugin,\n    slot_type,\n    database,\n    active_pid,\n    xmin,\n    catalog_xmin,\n    restart_lsn,\n    confirmed_flush_lsn,\n    wal_status,\n    safe_wal_size,\n    two_phase\nFROM pg_catalog.pg_replication_slots_rows();\n"
}

/// `CREATE VIEW` text for `pg_stat_replication`.
pub fn pg_stat_replication_view() -> &'static str {
    "CREATE VIEW pg_stat_replication AS\nSELECT\n    pid,\n    usename,\n    application_name,\n    client_addr,\n    state,\n    sent_lsn,\n    write_lsn,\n    flush_lsn,\n    replay_lsn,\n    write_lag,\n    flush_lag,\n    replay_lag,\n    sync_priority,\n    sync_state\nFROM pg_catalog.pg_stat_replication_rows();\n"
}

/// `CREATE VIEW` text for `pg_replication_origin`.
pub fn pg_replication_origin_view() -> &'static str {
    "CREATE VIEW pg_replication_origin AS\nSELECT\n    oid,\n    name,\n    local_lsn,\n    remote_lsn\nFROM pg_catalog.pg_replication_origin_rows();\n"
}

/// `CREATE VIEW` text for `pg_stat_subscription`.
pub fn pg_stat_subscription_view() -> &'static str {
    "CREATE VIEW pg_stat_subscription AS\nSELECT\n    subid,\n    subname,\n    pid,\n    relid,\n    received_lsn,\n    last_msg_send_time,\n    last_msg_receipt_time,\n    latest_end_lsn,\n    latest_end_time\nFROM pg_catalog.pg_stat_subscription_rows();\n"
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use rusty_wal::Lsn;

    use super::{
        StandbySession, StandbyStatus, SubscriptionWorker, SyncState, WalRetention, WalSenderState,
        WalStatus, pg_replication_origin_view, pg_replication_slots_view, pg_stat_replication_view,
        pg_stat_subscription_view, replication_slot_rows, safe_wal_size, subscription_oid,
        subscription_stat_rows, wal_status,
    };
    use crate::protocol::StandbyMessage;
    use crate::slot::SlotStore;
    use crate::subscription::SubscriptionCatalog;
    use crate::test_support::TempDir;

    fn retention() -> WalRetention {
        WalRetention::new(Lsn::new(100), Lsn::new(1100), 800)
    }

    #[test]
    fn wal_status_transitions() {
        let retention = retention();
        // Within the limit and WAL present.
        assert_eq!(wal_status(Lsn::new(500), &retention), WalStatus::Reserved);
        // Retained 800 bytes reaches the limit.
        assert_eq!(wal_status(Lsn::new(300), &retention), WalStatus::Extended);
        // Nothing retained.
        assert_eq!(
            wal_status(Lsn::new(1200), &retention),
            WalStatus::Unreserved
        );
        // Needed WAL already removed.
        assert_eq!(wal_status(Lsn::new(50), &retention), WalStatus::Lost);
        assert_eq!(WalStatus::Reserved.as_str(), "reserved");
        assert_eq!(WalStatus::Extended.as_str(), "extended");
        assert_eq!(WalStatus::Unreserved.as_str(), "unreserved");
        assert_eq!(WalStatus::Lost.as_str(), "lost");
    }

    #[test]
    fn safe_wal_size_shrinks_with_retention() {
        let retention = retention();
        assert_eq!(safe_wal_size(Lsn::new(500), &retention), 200);
        assert_eq!(safe_wal_size(Lsn::new(1000), &retention), 700);
        assert_eq!(safe_wal_size(Lsn::new(50), &retention), 0);
    }

    #[test]
    fn slot_rows_report_all_fields() {
        let dir = TempDir::new("introspection_slots");
        let store = SlotStore::new(dir.path().join("pg_replslot"));
        store
            .create_logical("sub", "pgoutput", Lsn::new(400))
            .unwrap();
        store.set_database("sub", Some("app".to_owned())).unwrap();
        store.set_xmin("sub", 12).unwrap();
        store.set_catalog_xmin("sub", 11).unwrap();
        store.set_two_phase("sub", true).unwrap();
        store.reserve("sub", 77).unwrap();
        store.create("physical", Lsn::new(900)).unwrap();

        let rows = replication_slot_rows(&store, &retention()).unwrap();
        assert_eq!(rows.len(), 2);
        let logical = rows.iter().find(|row| row.slot_name == "sub").unwrap();
        assert_eq!(logical.plugin.as_deref(), Some("pgoutput"));
        assert_eq!(logical.slot_type.as_str(), "logical");
        assert_eq!(logical.database.as_deref(), Some("app"));
        assert_eq!(logical.active_pid, Some(77));
        assert_eq!(logical.xmin, Some(12));
        assert_eq!(logical.catalog_xmin, Some(11));
        assert_eq!(logical.confirmed_flush_lsn, Some(Lsn::new(400)));
        assert_eq!(logical.wal_status, WalStatus::Reserved);
        assert!(logical.two_phase);
        let physical = rows.iter().find(|row| row.slot_name == "physical").unwrap();
        assert_eq!(physical.slot_type.as_str(), "physical");
        assert_eq!(physical.confirmed_flush_lsn, None);
        assert_eq!(physical.xmin, None);
    }

    #[test]
    fn slot_rows_mark_lost_wal() {
        let dir = TempDir::new("introspection_lost");
        let store = SlotStore::new(dir.path().join("pg_replslot"));
        store.create("s", Lsn::new(50)).unwrap();
        let rows = replication_slot_rows(&store, &retention()).unwrap();
        assert_eq!(rows[0].wal_status, WalStatus::Lost);
        assert_eq!(rows[0].safe_wal_size, 0);
    }

    #[test]
    fn standby_rows_follow_status_updates() {
        let mut session = StandbySession::new(
            42,
            Some("replicator".to_owned()),
            "standby1",
            Some("10.0.0.2".to_owned()),
        )
        .with_sent_lsn(Lsn::new(500))
        .with_sync(1, SyncState::Sync);
        assert_eq!(session.row(0).state, WalSenderState::Startup);

        session.observe(
            &StandbyStatus {
                write_lsn: Lsn::new(100),
                flush_lsn: Lsn::new(90),
                apply_lsn: Lsn::new(80),
                client_time_micros: 1,
                reply_requested: false,
            },
            1_000,
        );
        session.observe(
            &StandbyStatus {
                write_lsn: Lsn::new(110),
                flush_lsn: Lsn::new(90),
                apply_lsn: Lsn::new(85),
                client_time_micros: 2,
                reply_requested: true,
            },
            2_000,
        );
        let row = session.row(3_000);
        assert_eq!(row.pid, 42);
        assert_eq!(row.state, WalSenderState::Streaming);
        assert_eq!(row.write_lsn, Some(Lsn::new(110)));
        assert_eq!(row.flush_lsn, Some(Lsn::new(90)));
        assert_eq!(row.replay_lsn, Some(Lsn::new(85)));
        assert_eq!(row.write_lag, Some(Duration::from_micros(1_000)));
        assert_eq!(row.flush_lag, Some(Duration::from_micros(2_000)));
        assert_eq!(row.replay_lag, Some(Duration::from_micros(1_000)));
        assert_eq!(row.sync_state, SyncState::Sync);
        assert_eq!(row.sync_priority, 1);
    }

    #[test]
    fn standby_positions_never_move_backwards() {
        let mut session = StandbySession::new(1, None, "s", None);
        session.observe(
            &StandbyStatus {
                write_lsn: Lsn::new(100),
                flush_lsn: Lsn::new(100),
                apply_lsn: Lsn::new(100),
                client_time_micros: 0,
                reply_requested: false,
            },
            10,
        );
        session.observe(
            &StandbyStatus {
                write_lsn: Lsn::new(50),
                flush_lsn: Lsn::new(50),
                apply_lsn: Lsn::new(50),
                client_time_micros: 0,
                reply_requested: false,
            },
            20,
        );
        let row = session.row(30);
        assert_eq!(row.write_lsn, Some(Lsn::new(100)));
        assert_eq!(row.write_lag, Some(Duration::from_micros(20)));
    }

    #[test]
    fn standby_states_and_status_extraction() {
        for (state, text) in [
            (WalSenderState::Startup, "startup"),
            (WalSenderState::Catchup, "catchup"),
            (WalSenderState::Streaming, "streaming"),
            (WalSenderState::Backup, "backup"),
        ] {
            assert_eq!(state.as_str(), text);
        }
        for (state, text) in [
            (SyncState::Async, "async"),
            (SyncState::Sync, "sync"),
            (SyncState::Quorum, "quorum"),
        ] {
            assert_eq!(state.as_str(), text);
        }
        let message = StandbyMessage::StatusUpdate {
            write_lsn: Lsn::new(3),
            flush_lsn: Lsn::new(2),
            apply_lsn: Lsn::new(1),
            client_time_micros: 9,
            reply_requested: true,
        };
        let status = StandbyStatus::from_message(&message).unwrap();
        assert_eq!(status.write_lsn, Lsn::new(3));
        assert_eq!(status.client_time_micros, 9);
        assert!(status.reply_requested);
        assert!(
            StandbyStatus::from_message(&StandbyMessage::HotStandbyFeedback {
                xmin: 1,
                epoch: 0,
                catalog_xmin: 0,
                catalog_epoch: 0,
            })
            .is_none()
        );
    }

    #[test]
    fn subscription_rows_combine_catalog_and_workers() {
        let dir = TempDir::new("introspection_subscriptions");
        let catalog = SubscriptionCatalog::new(dir.path().join("pg_subscription"));
        catalog
            .create_subscription("sub", "host=db", vec!["pub".to_owned()], "slot")
            .unwrap();
        let mut workers = HashMap::new();
        workers.insert(
            "sub".to_owned(),
            SubscriptionWorker {
                pid: Some(99),
                relid: Some(16_384),
                received_lsn: Lsn::new(100),
                last_msg_send_time: Some(10),
                last_msg_receipt_time: Some(11),
                latest_end_lsn: Lsn::new(90),
                latest_end_time: Some(9),
            },
        );
        let rows = subscription_stat_rows(&catalog, &workers).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].subid, subscription_oid("sub"));
        assert_eq!(rows[0].subname, "sub");
        assert_eq!(rows[0].pid, Some(99));
        assert_eq!(rows[0].relid, Some(16_384));
        assert_eq!(rows[0].received_lsn, Lsn::new(100));
        assert_eq!(rows[0].latest_end_lsn, Lsn::new(90));

        let rows = subscription_stat_rows(&catalog, &HashMap::new()).unwrap();
        assert_eq!(rows[0].pid, None);
        assert_eq!(rows[0].received_lsn, Lsn::ZERO);
    }

    #[test]
    fn subscription_oid_is_deterministic() {
        assert_eq!(subscription_oid("sub"), subscription_oid("sub"));
        assert_ne!(subscription_oid("sub"), subscription_oid("other"));
    }

    #[test]
    fn view_text_is_stable() {
        assert_eq!(
            pg_replication_slots_view(),
            "CREATE VIEW pg_replication_slots AS\nSELECT\n    slot_name,\n    plugin,\n    slot_type,\n    database,\n    active_pid,\n    xmin,\n    catalog_xmin,\n    restart_lsn,\n    confirmed_flush_lsn,\n    wal_status,\n    safe_wal_size,\n    two_phase\nFROM pg_catalog.pg_replication_slots_rows();\n"
        );
        assert_eq!(
            pg_stat_replication_view(),
            "CREATE VIEW pg_stat_replication AS\nSELECT\n    pid,\n    usename,\n    application_name,\n    client_addr,\n    state,\n    sent_lsn,\n    write_lsn,\n    flush_lsn,\n    replay_lsn,\n    write_lag,\n    flush_lag,\n    replay_lag,\n    sync_priority,\n    sync_state\nFROM pg_catalog.pg_stat_replication_rows();\n"
        );
        assert_eq!(
            pg_replication_origin_view(),
            "CREATE VIEW pg_replication_origin AS\nSELECT\n    oid,\n    name,\n    local_lsn,\n    remote_lsn\nFROM pg_catalog.pg_replication_origin_rows();\n"
        );
        assert_eq!(
            pg_stat_subscription_view(),
            "CREATE VIEW pg_stat_subscription AS\nSELECT\n    subid,\n    subname,\n    pid,\n    relid,\n    received_lsn,\n    last_msg_send_time,\n    last_msg_receipt_time,\n    latest_end_lsn,\n    latest_end_time\nFROM pg_catalog.pg_stat_subscription_rows();\n"
        );
    }
}
