//! Server statistics snapshot backing the `pg_stat_get_*` functions.
//!
//! The function registry has no access to the server's statistics, so the
//! embedding server installs a provider through [`set_stats_provider`]. The
//! provider returns a plain snapshot of the server's counters; without a
//! provider the getters report their zero/NULL defaults.

use std::sync::{Arc, Mutex};

/// Cumulative counters for one database, backing `pg_stat_get_db_*`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DatabaseStat {
    /// Database OID.
    pub oid: u32,
    /// Committed transactions.
    pub xact_commit: i64,
    /// Rolled-back transactions.
    pub xact_rollback: i64,
    /// Blocks read from disk.
    pub blks_read: i64,
    /// Blocks found in cache.
    pub blks_hit: i64,
    /// Rows returned by scans.
    pub tup_returned: i64,
    /// Rows fetched by index scans.
    pub tup_fetched: i64,
    /// Rows inserted.
    pub tup_inserted: i64,
    /// Rows updated.
    pub tup_updated: i64,
    /// Rows deleted.
    pub tup_deleted: i64,
    /// Total query conflicts.
    pub conflicts: i64,
    /// Temporary files created.
    pub temp_files: i64,
    /// Bytes written to temporary files.
    pub temp_bytes: i64,
    /// Deadlocks detected.
    pub deadlocks: i64,
    /// Time spent reading blocks, in milliseconds.
    pub blk_read_time: f64,
    /// Time spent writing blocks, in milliseconds.
    pub blk_write_time: f64,
    /// Sessions established.
    pub sessions: i64,
    /// Sessions abandoned.
    pub sessions_abandoned: i64,
    /// Sessions terminated fatally.
    pub sessions_fatal: i64,
    /// Sessions terminated by the administrator.
    pub sessions_killed: i64,
    /// When the counters were last reset, in microseconds since the
    /// PostgreSQL epoch (2000-01-01 UTC).
    pub stats_reset: Option<i64>,
}

/// Cumulative counters for one relation or index, backing
/// `pg_stat_get_*` relation getters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RelationStat {
    /// Relation OID.
    pub oid: u32,
    /// Sequential plus index scans.
    pub numscans: i64,
    /// Rows returned by sequential scans.
    pub tuples_returned: i64,
    /// Rows fetched by index scans.
    pub tuples_fetched: i64,
    /// Rows inserted.
    pub tuples_inserted: i64,
    /// Rows updated.
    pub tuples_updated: i64,
    /// Rows deleted.
    pub tuples_deleted: i64,
    /// Blocks fetched from disk or cache.
    pub blocks_fetched: i64,
    /// Blocks found in cache.
    pub blocks_hit: i64,
    /// Last scan time, in microseconds since the PostgreSQL epoch.
    pub lastscan: Option<i64>,
    /// Estimated live rows.
    pub live_tuples: i64,
    /// Estimated dead rows.
    pub dead_tuples: i64,
}

/// Current activity of one backend session, backing the
/// `pg_stat_get_backend_*` functions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionStat {
    /// Backend process id.
    pub pid: i32,
    /// Database OID.
    pub database_oid: u32,
    /// Authenticated user OID.
    pub user_oid: u32,
    /// Current query text.
    pub activity: String,
    /// Current backend state.
    pub state: String,
    /// Backend start time, in microseconds since the PostgreSQL epoch.
    pub backend_start: Option<i64>,
    /// Current transaction start time, in microseconds since the PostgreSQL
    /// epoch.
    pub xact_start: Option<i64>,
    /// Current query start time, in microseconds since the PostgreSQL epoch.
    pub query_start: Option<i64>,
    /// Last state change time, in microseconds since the PostgreSQL epoch.
    pub state_change: Option<i64>,
    /// Client IP address, when known.
    pub client_addr: Option<String>,
    /// Client port, `-1` for local sockets.
    pub client_port: i32,
    /// Wait event class, when waiting.
    pub wait_event_type: Option<String>,
    /// Wait event name, when waiting.
    pub wait_event: Option<String>,
}

/// Plain-data snapshot returned by an installed statistics provider.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatsSnapshot {
    /// When the statistics were started, in microseconds since the
    /// PostgreSQL epoch.
    pub started: Option<i64>,
    /// One entry per tracked database.
    pub databases: Vec<DatabaseStat>,
    /// One entry per tracked relation or index.
    pub relations: Vec<RelationStat>,
    /// One entry per live session.
    pub sessions: Vec<SessionStat>,
    /// Function entries as `(name or oid text, calls, total_time_ms,
    /// self_time_ms)`.
    pub function_calls: Vec<(String, i64, f64, f64)>,
}

/// Callback that produces the current statistics snapshot.
pub type StatsProvider = Arc<dyn Fn() -> StatsSnapshot + Send + Sync>;

/// Installed statistics provider.
static STATS_PROVIDER: Mutex<Option<StatsProvider>> = Mutex::new(None);

/// Installs the statistics provider used by the `pg_stat_get_*` functions.
///
/// Passing `None` clears the provider and restores the zero/NULL defaults.
pub fn set_stats_provider(provider: Option<StatsProvider>) {
    let mut slot = STATS_PROVIDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = provider;
}

/// Returns the current statistics snapshot, if a provider is installed.
#[must_use]
pub fn stats_snapshot() -> Option<StatsSnapshot> {
    let provider = STATS_PROVIDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    provider.map(|provider| provider.as_ref()())
}
