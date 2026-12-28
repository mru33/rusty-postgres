//! Server statistics shared by every session.
//!
//! [`StatsShared`] is a mutex-protected table of cumulative counters for
//! databases, relations, indexes, functions and normalized statements, plus
//! the live session registry that backs `pg_stat_activity` and the relation
//! lock rows that back `pg_locks`. Every map is bounded: once a map reaches its
//! limit new keys are dropped and an eviction counter is incremented, so a
//! workload that touches millions of relations cannot grow memory without
//! bound.
//!
//! The same handle is owned by the server (for session bookkeeping) and by the
//! engine (for per-relation counters during execution). Counters are updated
//! on the hot path with a single lock acquisition per statement or scan.
//!
//! The `pg_stat_*` relations are exposed as read-only catalog relations whose
//! rows are produced by [`StatsShared::rows_for`] when the executor scans
//! them. See [`BUILTIN_RELATIONS`] for the installed set.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusty_catalog::{Attribute, Catalog, CatalogError, Oid, RelKind, Relation, RelationOptions};
use rusty_funcs::stats::{DatabaseStat, RelationStat, SessionStat, StatsSnapshot};
use rusty_types::catalog::Xid;
use rusty_types::datetime::TimestampTz;
use rusty_types::datum::Datum;
use rusty_types::network::Inet;
use rusty_types::oid;

/// Shared statistics handle.
pub(crate) type StatsHandle = Arc<StatsShared>;

/// Upper bound on tracked relations.
const MAX_RELATIONS: usize = 1024;
/// Upper bound on tracked indexes.
const MAX_INDEXES: usize = 1024;
/// Upper bound on tracked databases.
const MAX_DATABASES: usize = 64;
/// Upper bound on tracked normalized statements.
const MAX_STATEMENTS: usize = 1024;
/// Upper bound on tracked sessions.
const MAX_SESSIONS: usize = 1024;
/// Upper bound on tracked functions.
const MAX_FUNCTIONS: usize = 512;
/// Upper bound on lock rows.
const MAX_LOCKS: usize = 4096;
/// Query text is truncated to this many bytes in the statement and activity
/// tables.
const MAX_QUERY_BYTES: usize = 1024;
/// Seconds between the Unix epoch and the PostgreSQL epoch (2000-01-01).
const POSTGRES_EPOCH_UNIX_SECS: i64 = 946_684_800;

/// The first OID assigned to a built-in statistics relation.
const BUILTIN_OID_BASE: u32 = 9000;

/// Maps a wall-clock instant to a `timestamptz` datum.
fn timestamp_datum(time: Option<SystemTime>) -> Datum {
    match time {
        Some(time) => Datum::TimestampTz(timestamp_tz(time)),
        None => Datum::Null,
    }
}

/// Converts a wall-clock instant to PostgreSQL's epoch-based representation.
fn timestamp_tz(time: SystemTime) -> TimestampTz {
    let micros = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_micros() as i128);
    let since_epoch = micros - i128::from(POSTGRES_EPOCH_UNIX_SECS) * 1_000_000;
    TimestampTz::from_micros(i64::try_from(since_epoch).unwrap_or(0))
}

/// Renders a duration in milliseconds as PostgreSQL does for timing columns.
fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

/// Converts an optional wall-clock instant to microseconds since the
/// PostgreSQL epoch.
fn stat_micros(time: Option<SystemTime>) -> Option<i64> {
    time.map(|time| timestamp_tz(time).micros())
}

/// One tracked database.
#[derive(Clone, Debug)]
struct DatabaseEntry {
    name: String,
    counters: DatabaseCounters,
}

/// Cumulative counters for one database.
#[derive(Clone, Debug, Default)]
struct DatabaseCounters {
    xact_commit: u64,
    xact_rollback: u64,
    blks_read: u64,
    blks_hit: u64,
    tup_returned: u64,
    tup_fetched: u64,
    tup_inserted: u64,
    tup_updated: u64,
    tup_deleted: u64,
    conflicts: u64,
    temp_files: u64,
    temp_bytes: u64,
    deadlocks: u64,
    blk_read_time: f64,
    blk_write_time: f64,
    sessions: u64,
    sessions_abandoned: u64,
    sessions_fatal: u64,
    sessions_killed: u64,
    stats_reset: Option<SystemTime>,
}

/// A relation known to the statistics directory.
#[derive(Clone, Debug)]
struct RelationEntry {
    name: String,
    schema: String,
    is_index: bool,
    is_system: bool,
    /// Owning table of an index entry.
    table: Option<u32>,
}

/// Cumulative counters for one relation.
#[derive(Clone, Debug, Default)]
struct TableCounters {
    seq_scan: u64,
    seq_tup_read: u64,
    idx_scan: u64,
    idx_tup_fetch: u64,
    n_tup_ins: u64,
    n_tup_upd: u64,
    n_tup_del: u64,
    live_tuples: i64,
    dead_tuples: i64,
    last_seq_scan: Option<SystemTime>,
    last_idx_scan: Option<SystemTime>,
    blocks_cached: u64,
    blocks_read: u64,
    blocks_hit: u64,
}

/// Cumulative counters for one index.
#[derive(Clone, Debug, Default)]
struct IndexCounters {
    idx_scan: u64,
    idx_tup_read: u64,
    idx_tup_fetch: u64,
    last_idx_scan: Option<SystemTime>,
}

/// Cumulative counters for one function.
#[derive(Clone, Debug, Default)]
struct FunctionCounters {
    calls: u64,
    total_time: Duration,
    self_time: Duration,
}

/// Cumulative counters for one normalized statement.
#[derive(Clone, Debug)]
struct StatementCounters {
    query: String,
    calls: u64,
    rows: u64,
    total_exec_time: f64,
    min_exec_time: f64,
    max_exec_time: f64,
    shared_blks_hit: u64,
    shared_blks_read: u64,
    temp_blks_written: u64,
    blk_read_time: f64,
    blk_write_time: f64,
    stats_since: SystemTime,
}

impl StatementCounters {
    fn new(query: String, stats_since: SystemTime) -> Self {
        Self {
            query,
            calls: 0,
            rows: 0,
            total_exec_time: 0.0,
            min_exec_time: f64::MAX,
            max_exec_time: 0.0,
            shared_blks_hit: 0,
            shared_blks_read: 0,
            temp_blks_written: 0,
            blk_read_time: 0.0,
            blk_write_time: 0.0,
            stats_since,
        }
    }
}

/// One session's current activity, backing `pg_stat_activity`.
#[derive(Clone, Debug)]
struct SessionActivity {
    pid: i32,
    datid: u32,
    datname: String,
    usesysid: u32,
    usename: String,
    application_name: String,
    client_addr: Option<IpAddr>,
    client_port: i32,
    backend_start: SystemTime,
    xact_start: Option<SystemTime>,
    query_start: Option<SystemTime>,
    state_change: SystemTime,
    wait_event_type: Option<&'static str>,
    wait_event: Option<&'static str>,
    state: &'static str,
    backend_xid: Option<u32>,
    query: String,
    ssl: bool,
}

/// One lock held or awaited by a session, backing `pg_locks`.
#[derive(Clone, Debug)]
struct LockEntry {
    pid: i32,
    relation: u32,
    mode: &'static str,
    granted: bool,
    waitstart: Option<SystemTime>,
}

/// Everything protected by the statistics mutex.
struct StatsData {
    started: SystemTime,
    databases: BTreeMap<u32, DatabaseEntry>,
    roles: BTreeMap<u32, String>,
    relations: BTreeMap<u32, RelationEntry>,
    tables: BTreeMap<u32, TableCounters>,
    indexes: BTreeMap<u32, IndexCounters>,
    functions: BTreeMap<String, FunctionCounters>,
    statements: BTreeMap<String, StatementCounters>,
    sessions: BTreeMap<i32, SessionActivity>,
    locks: Vec<LockEntry>,
    evictions: BTreeMap<&'static str, u64>,
}

impl StatsData {
    fn evict(&mut self, kind: &'static str) {
        *self.evictions.entry(kind).or_default() += 1;
    }

    fn table(&mut self, oid: u32) -> Option<&mut TableCounters> {
        if !self.tables.contains_key(&oid) && self.tables.len() >= MAX_RELATIONS {
            self.evict("tables");
            return None;
        }
        Some(self.tables.entry(oid).or_default())
    }

    fn index(&mut self, oid: u32) -> Option<&mut IndexCounters> {
        if !self.indexes.contains_key(&oid) && self.indexes.len() >= MAX_INDEXES {
            self.evict("indexes");
            return None;
        }
        Some(self.indexes.entry(oid).or_default())
    }
}

/// Server statistics shared by every session and by the engine.
pub(crate) struct StatsShared {
    inner: Mutex<StatsData>,
}

impl std::fmt::Debug for StatsShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatsShared").finish_non_exhaustive()
    }
}

impl StatsShared {
    /// Creates an empty statistics table started at the current instant.
    pub(crate) fn new() -> StatsHandle {
        Arc::new(Self {
            inner: Mutex::new(StatsData {
                started: SystemTime::now(),
                databases: BTreeMap::new(),
                roles: BTreeMap::new(),
                relations: BTreeMap::new(),
                tables: BTreeMap::new(),
                indexes: BTreeMap::new(),
                functions: BTreeMap::new(),
                statements: BTreeMap::new(),
                sessions: BTreeMap::new(),
                locks: Vec::new(),
                evictions: BTreeMap::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, StatsData> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Returns when the server started.
    pub(crate) fn started(&self) -> SystemTime {
        self.lock().started
    }

    /// Resets every cumulative counter, like `pg_stat_reset()`.
    pub(crate) fn reset(&self) {
        let now = SystemTime::now();
        let mut data = self.lock();
        for entry in data.databases.values_mut() {
            entry.counters = DatabaseCounters {
                stats_reset: Some(now),
                ..DatabaseCounters::default()
            };
        }
        data.tables.clear();
        data.indexes.clear();
        data.functions.clear();
        data.statements.clear();
    }

    /// Resets the counters of one relation, like
    /// `pg_stat_reset_single_table_counters(oid)`.
    pub(crate) fn reset_table(&self, oid: u32) {
        let mut data = self.lock();
        data.tables.remove(&oid);
        let indexes: Vec<u32> = data
            .relations
            .iter()
            .filter(|(_, entry)| entry.is_index && entry.table == Some(oid))
            .map(|(index_oid, _)| *index_oid)
            .collect();
        for index_oid in indexes {
            data.indexes.remove(&index_oid);
        }
    }

    /// Records a database from the catalog.
    pub(crate) fn register_database(&self, oid: u32, name: &str) {
        let mut data = self.lock();
        if !data.databases.contains_key(&oid) && data.databases.len() >= MAX_DATABASES {
            data.evict("databases");
            return;
        }
        let started = data.started;
        data.databases
            .entry(oid)
            .or_insert_with(|| DatabaseEntry {
                name: name.to_owned(),
                counters: DatabaseCounters {
                    stats_reset: Some(started),
                    ..DatabaseCounters::default()
                },
            })
            .name = name.to_owned();
    }

    /// Records a role from the catalog.
    pub(crate) fn register_role(&self, oid: u32, name: &str) {
        self.lock().roles.insert(oid, name.to_owned());
    }

    /// Records a relation or index from the catalog.
    pub(crate) fn register_relation(
        &self,
        oid: u32,
        name: &str,
        schema: &str,
        is_index: bool,
        is_system: bool,
        table: Option<u32>,
    ) {
        let mut data = self.lock();
        if !data.relations.contains_key(&oid) && data.relations.len() >= MAX_RELATIONS {
            data.evict("relation directory");
            return;
        }
        data.relations.insert(
            oid,
            RelationEntry {
                name: name.to_owned(),
                schema: schema.to_owned(),
                is_index,
                is_system,
                table,
            },
        );
    }

    /// Forgets a relation or index.
    pub(crate) fn unregister_relation(&self, oid: u32) {
        let mut data = self.lock();
        data.relations.remove(&oid);
        data.tables.remove(&oid);
        data.indexes.remove(&oid);
    }

    /// Resolves a database name to its OID, or `0` when unknown.
    pub(crate) fn database_oid(&self, name: &str) -> u32 {
        self.lock()
            .databases
            .iter()
            .find(|(_, entry)| entry.name == name)
            .map_or(0, |(oid, _)| *oid)
    }

    /// Counts the active sessions connected to `database`.
    pub(crate) fn active_for_database(&self, database: &str) -> i64 {
        self.lock()
            .sessions
            .values()
            .filter(|session| session.datname == database)
            .count() as i64
    }

    /// Counts the active sessions logged in as `user`.
    pub(crate) fn active_for_user(&self, user: &str) -> i64 {
        self.lock()
            .sessions
            .values()
            .filter(|session| session.usename == user)
            .count() as i64
    }

    /// Registers a new session before its first statement.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn session_connected(
        &self,
        pid: i32,
        database: &str,
        user: &str,
        application_name: &str,
        client_addr: Option<IpAddr>,
        client_port: i32,
        ssl: bool,
    ) {
        let now = SystemTime::now();
        let mut data = self.lock();
        if !data.sessions.contains_key(&pid) && data.sessions.len() >= MAX_SESSIONS {
            data.evict("sessions");
            return;
        }
        let datid = data
            .databases
            .iter()
            .find(|(_, entry)| entry.name == database)
            .map_or(0, |(oid, _)| *oid);
        let usesysid = data
            .roles
            .iter()
            .find(|(_, entry)| entry.as_str() == user)
            .map_or(0, |(oid, _)| *oid);
        if let Some(entry) = data.databases.get_mut(&datid) {
            entry.counters.sessions += 1;
        }
        data.sessions.insert(
            pid,
            SessionActivity {
                pid,
                datid,
                datname: database.to_owned(),
                usesysid,
                usename: user.to_owned(),
                application_name: application_name.to_owned(),
                client_addr,
                client_port,
                backend_start: now,
                xact_start: None,
                query_start: None,
                state_change: now,
                wait_event_type: Some("Client"),
                wait_event: Some("ClientRead"),
                state: "idle",
                backend_xid: None,
                query: String::new(),
                ssl,
            },
        );
    }

    /// Removes a session when its connection ends.
    pub(crate) fn session_disconnected(&self, pid: i32) {
        let mut data = self.lock();
        data.sessions.remove(&pid);
        data.locks.retain(|lock| lock.pid != pid);
    }

    /// Marks a session as running a statement.
    pub(crate) fn statement_started(&self, pid: i32, query: &str, xid: Option<u32>) {
        let now = SystemTime::now();
        let mut data = self.lock();
        if let Some(session) = data.sessions.get_mut(&pid) {
            session.state = "active";
            session.state_change = now;
            session.query_start = Some(now);
            session.query = truncate_query(query);
            session.wait_event_type = None;
            session.wait_event = None;
            session.backend_xid = xid;
            if session.xact_start.is_none() {
                session.xact_start = Some(now);
            }
        }
    }

    /// Marks a session idle after a statement.
    pub(crate) fn statement_finished(
        &self,
        pid: i32,
        in_transaction: bool,
        failed: bool,
        query: &str,
        xid: Option<u32>,
    ) {
        let now = SystemTime::now();
        let mut data = self.lock();
        if let Some(session) = data.sessions.get_mut(&pid) {
            session.state = if failed {
                "idle in transaction (aborted)"
            } else if in_transaction {
                "idle in transaction"
            } else {
                "idle"
            };
            session.state_change = now;
            session.wait_event_type = Some("Client");
            session.wait_event = Some("ClientRead");
            session.query = truncate_query(query);
            session.backend_xid = xid;
            if !in_transaction {
                session.xact_start = None;
            }
        }
    }

    /// Records one completed statement in the database and statement tables.
    pub(crate) fn record_statement(
        &self,
        database_oid: u32,
        fingerprint: &str,
        query: &str,
        duration: Duration,
        rows: u64,
        success: bool,
        in_explicit_transaction: bool,
    ) {
        let now = SystemTime::now();
        let mut data = self.lock();
        if let Some(entry) = data.databases.get_mut(&database_oid) {
            let counters = &mut entry.counters;
            if success {
                counters.tup_returned = counters.tup_returned.saturating_add(rows);
            }
            if !in_explicit_transaction {
                if success {
                    counters.xact_commit += 1;
                } else {
                    counters.xact_rollback += 1;
                }
            }
        }
        let elapsed = millis(duration);
        if let Some(entry) = data.statements.get_mut(fingerprint) {
            entry.calls += 1;
            entry.rows = entry.rows.saturating_add(rows);
            entry.total_exec_time += elapsed;
            entry.min_exec_time = entry.min_exec_time.min(elapsed);
            entry.max_exec_time = entry.max_exec_time.max(elapsed);
        } else if data.statements.len() < MAX_STATEMENTS {
            let mut entry = StatementCounters::new(truncate_query(query), now);
            entry.calls = 1;
            entry.rows = rows;
            entry.total_exec_time = elapsed;
            entry.min_exec_time = elapsed;
            entry.max_exec_time = elapsed;
            data.statements.insert(fingerprint.to_owned(), entry);
        } else {
            data.evict("statements");
        }
    }

    /// Records the end of an explicit transaction.
    pub(crate) fn record_transaction(&self, database_oid: u32, committed: bool) {
        let mut data = self.lock();
        if let Some(entry) = data.databases.get_mut(&database_oid) {
            if committed {
                entry.counters.xact_commit += 1;
            } else {
                entry.counters.xact_rollback += 1;
            }
        }
    }

    /// Adds counters for one sequential scan of `oid`.
    pub(crate) fn record_table_scan(&self, oid: u32, rows: u64, blocks: u64) {
        let now = SystemTime::now();
        let mut data = self.lock();
        let (read, hit) = {
            let Some(entry) = data.table(oid) else {
                return;
            };
            entry.seq_scan += 1;
            entry.seq_tup_read = entry.seq_tup_read.saturating_add(rows);
            entry.last_seq_scan = Some(now);
            let cached = entry.blocks_cached.min(blocks);
            entry.blocks_hit = entry.blocks_hit.saturating_add(cached);
            entry.blocks_read = entry.blocks_read.saturating_add(blocks - cached);
            entry.blocks_cached = entry.blocks_cached.max(blocks);
            (blocks - cached, cached)
        };
        if let Some(database) = data.databases.values_mut().next() {
            database.counters.blks_read = database.counters.blks_read.saturating_add(read);
            database.counters.blks_hit = database.counters.blks_hit.saturating_add(hit);
        }
    }

    /// Adds counters for one index scan.
    pub(crate) fn record_index_scan(&self, index_oid: u32, table_oid: u32, tuples: u64) {
        let now = SystemTime::now();
        let mut data = self.lock();
        if let Some(entry) = data.index(index_oid) {
            entry.idx_scan += 1;
            entry.idx_tup_read = entry.idx_tup_read.saturating_add(tuples);
            entry.idx_tup_fetch = entry.idx_tup_fetch.saturating_add(tuples);
            entry.last_idx_scan = Some(now);
        }
        if let Some(entry) = data.table(table_oid) {
            entry.idx_scan += 1;
            entry.idx_tup_fetch = entry.idx_tup_fetch.saturating_add(tuples);
            entry.last_idx_scan = Some(now);
        }
    }

    /// Adds modification counters for one relation.
    pub(crate) fn record_modification(&self, oid: u32, inserted: u64, updated: u64, deleted: u64) {
        let mut data = self.lock();
        let Some(entry) = data.table(oid) else {
            return;
        };
        entry.n_tup_ins = entry.n_tup_ins.saturating_add(inserted);
        entry.n_tup_upd = entry.n_tup_upd.saturating_add(updated);
        entry.n_tup_del = entry.n_tup_del.saturating_add(deleted);
        entry.live_tuples = entry
            .live_tuples
            .saturating_add(i64::try_from(inserted).unwrap_or(i64::MAX))
            .saturating_sub(i64::try_from(deleted).unwrap_or(i64::MAX))
            .max(0);
        entry.dead_tuples = entry
            .dead_tuples
            .saturating_add(i64::try_from(updated.saturating_add(deleted)).unwrap_or(i64::MAX));
    }

    /// Returns the activity counters of one relation:
    /// `(live_tuples, inserted, updated, deleted)`.
    pub(crate) fn table_activity(&self, oid: u32) -> Option<(i64, u64, u64, u64)> {
        let data = self.lock();
        data.tables.get(&oid).map(|entry| {
            (
                entry.live_tuples,
                entry.n_tup_ins,
                entry.n_tup_upd,
                entry.n_tup_del,
            )
        })
    }

    /// Records that a vacuum pass removed the dead tuples of `oid`.
    pub(crate) fn record_vacuum(&self, oid: u32) {
        let mut data = self.lock();
        if let Some(entry) = data.tables.get_mut(&oid) {
            entry.dead_tuples = 0;
        }
    }

    /// Records a function call.
    pub(crate) fn record_function(&self, name: &str, duration: Duration) {
        let mut data = self.lock();
        if !data.functions.contains_key(name) && data.functions.len() >= MAX_FUNCTIONS {
            data.evict("functions");
            return;
        }
        let entry = data.functions.entry(name.to_owned()).or_default();
        entry.calls += 1;
        entry.total_time = entry.total_time.saturating_add(duration);
        entry.self_time = entry.self_time.saturating_add(duration);
    }

    /// Records a deadlock in every database, like PostgreSQL's per-database
    /// deadlock counter.
    pub(crate) fn record_deadlock(&self) {
        let mut data = self.lock();
        for entry in data.databases.values_mut() {
            entry.counters.deadlocks += 1;
        }
    }

    /// Records a granted relation lock for a session.
    pub(crate) fn acquire_relation_lock(&self, pid: i32, relation: u32, mode: &'static str) {
        let mut data = self.lock();
        if data
            .locks
            .iter()
            .any(|lock| lock.pid == pid && lock.relation == relation && lock.mode == mode)
        {
            return;
        }
        if data.locks.len() >= MAX_LOCKS {
            data.evict("locks");
            return;
        }
        data.locks.push(LockEntry {
            pid,
            relation,
            mode,
            granted: true,
            waitstart: None,
        });
    }

    /// Drops every lock row of a session, at transaction end or disconnect.
    pub(crate) fn release_locks(&self, pid: i32) {
        let mut data = self.lock();
        data.locks.retain(|lock| lock.pid != pid);
        if let Some(session) = data.sessions.get_mut(&pid)
            && session.wait_event_type == Some("Lock")
        {
            session.wait_event_type = None;
            session.wait_event = None;
        }
    }

    /// Captures a plain snapshot of the live statistics for the
    /// `pg_stat_get_*` functions.
    pub(crate) fn snapshot(&self) -> StatsSnapshot {
        let data = self.lock();
        let databases = data
            .databases
            .iter()
            .map(|(oid, entry)| {
                let counters = &entry.counters;
                DatabaseStat {
                    oid: *oid,
                    xact_commit: counters.xact_commit as i64,
                    xact_rollback: counters.xact_rollback as i64,
                    blks_read: counters.blks_read as i64,
                    blks_hit: counters.blks_hit as i64,
                    tup_returned: counters.tup_returned as i64,
                    tup_fetched: counters.tup_fetched as i64,
                    tup_inserted: counters.tup_inserted as i64,
                    tup_updated: counters.tup_updated as i64,
                    tup_deleted: counters.tup_deleted as i64,
                    conflicts: counters.conflicts as i64,
                    temp_files: counters.temp_files as i64,
                    temp_bytes: counters.temp_bytes as i64,
                    deadlocks: counters.deadlocks as i64,
                    blk_read_time: counters.blk_read_time,
                    blk_write_time: counters.blk_write_time,
                    sessions: counters.sessions as i64,
                    sessions_abandoned: counters.sessions_abandoned as i64,
                    sessions_fatal: counters.sessions_fatal as i64,
                    sessions_killed: counters.sessions_killed as i64,
                    stats_reset: stat_micros(counters.stats_reset),
                }
            })
            .collect();

        let mut relation_oids: BTreeSet<u32> = data.relations.keys().copied().collect();
        relation_oids.extend(data.tables.keys().copied());
        relation_oids.extend(data.indexes.keys().copied());
        let relations = relation_oids
            .into_iter()
            .map(|oid| {
                let is_index = data.relations.get(&oid).map_or_else(
                    || data.indexes.contains_key(&oid) && !data.tables.contains_key(&oid),
                    |relation| relation.is_index,
                );
                if is_index {
                    let counters = data.indexes.get(&oid).cloned().unwrap_or_default();
                    RelationStat {
                        oid,
                        numscans: counters.idx_scan as i64,
                        tuples_returned: counters.idx_tup_read as i64,
                        tuples_fetched: counters.idx_tup_fetch as i64,
                        tuples_inserted: 0,
                        tuples_updated: 0,
                        tuples_deleted: 0,
                        blocks_fetched: 0,
                        blocks_hit: 0,
                        lastscan: stat_micros(counters.last_idx_scan),
                        live_tuples: 0,
                        dead_tuples: 0,
                    }
                } else {
                    let counters = data.tables.get(&oid).cloned().unwrap_or_default();
                    let lastscan = match (counters.last_seq_scan, counters.last_idx_scan) {
                        (Some(seq), Some(idx)) => Some(seq.max(idx)),
                        (seq, idx) => seq.or(idx),
                    };
                    RelationStat {
                        oid,
                        numscans: (counters.seq_scan + counters.idx_scan) as i64,
                        tuples_returned: counters.seq_tup_read as i64,
                        tuples_fetched: counters.idx_tup_fetch as i64,
                        tuples_inserted: counters.n_tup_ins as i64,
                        tuples_updated: counters.n_tup_upd as i64,
                        tuples_deleted: counters.n_tup_del as i64,
                        blocks_fetched: (counters.blocks_read + counters.blocks_hit) as i64,
                        blocks_hit: counters.blocks_hit as i64,
                        lastscan: stat_micros(lastscan),
                        live_tuples: counters.live_tuples,
                        dead_tuples: counters.dead_tuples,
                    }
                }
            })
            .collect();

        let sessions = data
            .sessions
            .values()
            .map(|session| SessionStat {
                pid: session.pid,
                database_oid: session.datid,
                user_oid: session.usesysid,
                activity: session.query.clone(),
                state: session.state.to_owned(),
                backend_start: stat_micros(Some(session.backend_start)),
                xact_start: stat_micros(session.xact_start),
                query_start: stat_micros(session.query_start),
                state_change: stat_micros(Some(session.state_change)),
                client_addr: session.client_addr.map(|address| address.to_string()),
                client_port: session.client_port,
                wait_event_type: session.wait_event_type.map(str::to_owned),
                wait_event: session.wait_event.map(str::to_owned),
            })
            .collect();

        let function_calls = data
            .functions
            .iter()
            .map(|(name, entry)| {
                (
                    name.clone(),
                    entry.calls as i64,
                    millis(entry.total_time),
                    millis(entry.self_time),
                )
            })
            .collect();

        StatsSnapshot {
            started: stat_micros(Some(data.started)),
            databases,
            relations,
            sessions,
            function_calls,
        }
    }

    /// Produces the rows of a built-in statistics relation.
    pub(crate) fn rows_for(&self, kind: BuiltinKind) -> Vec<Vec<Datum>> {
        let data = self.lock();
        match kind {
            BuiltinKind::Activity => activity_rows(&data),
            BuiltinKind::Locks => lock_rows(&data),
            BuiltinKind::Database => database_rows(&data),
            BuiltinKind::AllTables => table_rows(&data, false),
            BuiltinKind::UserTables => table_rows(&data, true),
            BuiltinKind::AllIndexes => index_rows(&data),
            BuiltinKind::Sequences => Vec::new(),
            BuiltinKind::Replication => Vec::new(),
            BuiltinKind::Ssl => ssl_rows(&data),
            BuiltinKind::ProgressVacuum => Vec::new(),
            BuiltinKind::Statements => statement_rows(&data),
            BuiltinKind::Functions => function_rows(&data),
        }
    }
}

fn truncate_query(query: &str) -> String {
    let trimmed = query.trim();
    if trimmed.len() <= MAX_QUERY_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_QUERY_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

/// Normalizes a query into a fingerprint: literals become `?`, whitespace is
/// collapsed and identifiers keep their case.
pub(crate) fn fingerprint(query: &str) -> String {
    let mut out = String::new();
    let mut chars = query.chars().peekable();
    let mut pending_space = false;
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        match ch {
            '\'' => {
                while let Some(next) = chars.next() {
                    if next == '\'' {
                        if chars.peek() == Some(&'\'') {
                            chars.next();
                            continue;
                        }
                        break;
                    }
                }
                out.push('?');
            }
            '$' if chars.peek().is_some_and(|next| next.is_ascii_digit()) => {
                while chars.peek().is_some_and(|next| next.is_ascii_digit()) {
                    chars.next();
                }
                out.push('?');
            }
            '0'..='9' => {
                while chars
                    .peek()
                    .is_some_and(|next| next.is_ascii_digit() || *next == '.')
                {
                    chars.next();
                }
                out.push('?');
            }
            '"' => {
                out.push(ch);
                while let Some(next) = chars.next() {
                    out.push(next);
                    if next == '"' {
                        break;
                    }
                }
            }
            '-' if chars.peek() == Some(&'-') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
                pending_space = true;
            }
            _ => out.push(ch),
        }
    }
    out
}

// -- built-in relations ------------------------------------------------------

/// One column of a built-in statistics relation.
pub(crate) struct BuiltinColumn {
    pub(crate) name: &'static str,
    pub(crate) type_oid: u32,
}

/// A read-only built-in relation backed by live statistics.
pub(crate) struct BuiltinRelation {
    pub(crate) oid: u32,
    pub(crate) name: &'static str,
    pub(crate) columns: &'static [BuiltinColumn],
    pub(crate) kind: BuiltinKind,
}

/// Which statistics a built-in relation exposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuiltinKind {
    Activity,
    Locks,
    Database,
    AllTables,
    UserTables,
    AllIndexes,
    Sequences,
    Replication,
    Ssl,
    ProgressVacuum,
    Statements,
    Functions,
}

const fn column(name: &'static str, type_oid: u32) -> BuiltinColumn {
    BuiltinColumn { name, type_oid }
}

const ACTIVITY_COLUMNS: &[BuiltinColumn] = &[
    column("datid", oid::OID_OID),
    column("datname", oid::OID_NAME),
    column("pid", oid::OID_INT4),
    column("leader_pid", oid::OID_INT4),
    column("usesysid", oid::OID_OID),
    column("usename", oid::OID_NAME),
    column("application_name", oid::OID_TEXT),
    column("client_addr", oid::OID_INET),
    column("client_hostname", oid::OID_TEXT),
    column("client_port", oid::OID_INT4),
    column("backend_start", oid::OID_TIMESTAMPTZ),
    column("xact_start", oid::OID_TIMESTAMPTZ),
    column("query_start", oid::OID_TIMESTAMPTZ),
    column("state_change", oid::OID_TIMESTAMPTZ),
    column("wait_event_type", oid::OID_TEXT),
    column("wait_event", oid::OID_TEXT),
    column("state", oid::OID_TEXT),
    column("backend_xid", oid::OID_XID),
    column("backend_xmin", oid::OID_XID),
    column("query_id", oid::OID_INT8),
    column("query", oid::OID_TEXT),
    column("backend_type", oid::OID_TEXT),
];

const LOCKS_COLUMNS: &[BuiltinColumn] = &[
    column("locktype", oid::OID_TEXT),
    column("database", oid::OID_OID),
    column("relation", oid::OID_OID),
    column("page", oid::OID_INT4),
    column("tuple", oid::OID_INT2),
    column("virtualxid", oid::OID_TEXT),
    column("transactionid", oid::OID_XID),
    column("classid", oid::OID_OID),
    column("objid", oid::OID_OID),
    column("objsubid", oid::OID_INT2),
    column("virtualtransaction", oid::OID_TEXT),
    column("pid", oid::OID_INT4),
    column("mode", oid::OID_TEXT),
    column("granted", oid::OID_BOOL),
    column("fastpath", oid::OID_BOOL),
    column("waitstart", oid::OID_TIMESTAMPTZ),
];

const DATABASE_COLUMNS: &[BuiltinColumn] = &[
    column("datid", oid::OID_OID),
    column("datname", oid::OID_NAME),
    column("numbackends", oid::OID_INT4),
    column("xact_commit", oid::OID_INT8),
    column("xact_rollback", oid::OID_INT8),
    column("blks_read", oid::OID_INT8),
    column("blks_hit", oid::OID_INT8),
    column("tup_returned", oid::OID_INT8),
    column("tup_fetched", oid::OID_INT8),
    column("tup_inserted", oid::OID_INT8),
    column("tup_updated", oid::OID_INT8),
    column("tup_deleted", oid::OID_INT8),
    column("conflicts", oid::OID_INT8),
    column("temp_files", oid::OID_INT8),
    column("temp_bytes", oid::OID_INT8),
    column("deadlocks", oid::OID_INT8),
    column("checksum_failures", oid::OID_INT8),
    column("checksum_last_failure", oid::OID_TIMESTAMPTZ),
    column("blk_read_time", oid::OID_FLOAT8),
    column("blk_write_time", oid::OID_FLOAT8),
    column("session_time", oid::OID_FLOAT8),
    column("active_time", oid::OID_FLOAT8),
    column("idle_in_transaction_time", oid::OID_FLOAT8),
    column("sessions", oid::OID_INT8),
    column("sessions_abandoned", oid::OID_INT8),
    column("sessions_fatal", oid::OID_INT8),
    column("sessions_killed", oid::OID_INT8),
    column("parallel_workers_to_launch", oid::OID_INT8),
    column("parallel_workers_launched", oid::OID_INT8),
    column("stats_reset", oid::OID_TIMESTAMPTZ),
];

const TABLE_COLUMNS: &[BuiltinColumn] = &[
    column("relid", oid::OID_OID),
    column("schemaname", oid::OID_NAME),
    column("relname", oid::OID_NAME),
    column("seq_scan", oid::OID_INT8),
    column("last_seq_scan", oid::OID_TIMESTAMPTZ),
    column("seq_tup_read", oid::OID_INT8),
    column("idx_scan", oid::OID_INT8),
    column("last_idx_scan", oid::OID_TIMESTAMPTZ),
    column("idx_tup_fetch", oid::OID_INT8),
    column("n_tup_ins", oid::OID_INT8),
    column("n_tup_upd", oid::OID_INT8),
    column("n_tup_del", oid::OID_INT8),
    column("n_tup_hot_upd", oid::OID_INT8),
    column("n_tup_newpage_upd", oid::OID_INT8),
    column("n_live_tup", oid::OID_INT8),
    column("n_dead_tup", oid::OID_INT8),
    column("n_mod_since_analyze", oid::OID_INT8),
    column("n_ins_since_vacuum", oid::OID_INT8),
    column("last_vacuum", oid::OID_TIMESTAMPTZ),
    column("last_autovacuum", oid::OID_TIMESTAMPTZ),
    column("last_analyze", oid::OID_TIMESTAMPTZ),
    column("last_autoanalyze", oid::OID_TIMESTAMPTZ),
    column("vacuum_count", oid::OID_INT8),
    column("autovacuum_count", oid::OID_INT8),
    column("analyze_count", oid::OID_INT8),
    column("autoanalyze_count", oid::OID_INT8),
    column("total_vacuum_time", oid::OID_FLOAT8),
    column("total_autovacuum_time", oid::OID_FLOAT8),
    column("total_analyze_time", oid::OID_FLOAT8),
    column("total_autoanalyze_time", oid::OID_FLOAT8),
];

const INDEX_COLUMNS: &[BuiltinColumn] = &[
    column("relid", oid::OID_OID),
    column("indexrelid", oid::OID_OID),
    column("schemaname", oid::OID_NAME),
    column("relname", oid::OID_NAME),
    column("indexrelname", oid::OID_NAME),
    column("idx_scan", oid::OID_INT8),
    column("last_idx_scan", oid::OID_TIMESTAMPTZ),
    column("idx_tup_read", oid::OID_INT8),
    column("idx_tup_fetch", oid::OID_INT8),
];

const SEQUENCE_COLUMNS: &[BuiltinColumn] = &[
    column("schemaname", oid::OID_NAME),
    column("sequencename", oid::OID_NAME),
    column("start_value", oid::OID_INT8),
    column("min_value", oid::OID_INT8),
    column("max_value", oid::OID_INT8),
    column("increment_by", oid::OID_INT8),
    column("cycle", oid::OID_BOOL),
    column("cache_size", oid::OID_INT8),
    column("last_value", oid::OID_INT8),
];

const REPLICATION_COLUMNS: &[BuiltinColumn] = &[
    column("pid", oid::OID_INT4),
    column("usesysid", oid::OID_OID),
    column("usename", oid::OID_NAME),
    column("application_name", oid::OID_TEXT),
    column("client_addr", oid::OID_INET),
    column("client_hostname", oid::OID_TEXT),
    column("client_port", oid::OID_INT4),
    column("backend_start", oid::OID_TIMESTAMPTZ),
    column("backend_xmin", oid::OID_XID),
    column("state", oid::OID_TEXT),
    column("sent_lsn", oid::OID_PG_LSN),
    column("write_lsn", oid::OID_PG_LSN),
    column("flush_lsn", oid::OID_PG_LSN),
    column("replay_lsn", oid::OID_PG_LSN),
    column("write_lag", oid::OID_INTERVAL),
    column("flush_lag", oid::OID_INTERVAL),
    column("replay_lag", oid::OID_INTERVAL),
    column("sync_priority", oid::OID_INT4),
    column("sync_state", oid::OID_TEXT),
    column("reply_time", oid::OID_TIMESTAMPTZ),
];

const SSL_COLUMNS: &[BuiltinColumn] = &[
    column("pid", oid::OID_INT4),
    column("ssl", oid::OID_BOOL),
    column("version", oid::OID_TEXT),
    column("cipher", oid::OID_TEXT),
    column("bits", oid::OID_INT4),
    column("client_dn", oid::OID_TEXT),
    column("client_serial", oid::OID_NUMERIC),
    column("issuer_dn", oid::OID_TEXT),
];

const PROGRESS_VACUUM_COLUMNS: &[BuiltinColumn] = &[
    column("pid", oid::OID_INT4),
    column("datid", oid::OID_OID),
    column("datname", oid::OID_NAME),
    column("relid", oid::OID_OID),
    column("phase", oid::OID_TEXT),
    column("heap_blks_total", oid::OID_INT8),
    column("heap_blks_scanned", oid::OID_INT8),
    column("heap_blks_vacuumed", oid::OID_INT8),
    column("index_vacuum_count", oid::OID_INT8),
    column("max_dead_tuple_bytes", oid::OID_INT8),
    column("dead_tuple_bytes", oid::OID_INT8),
    column("num_dead_item_ids", oid::OID_INT8),
    column("indexes_total", oid::OID_INT8),
    column("indexes_processed", oid::OID_INT8),
    column("delay_time", oid::OID_FLOAT8),
];

const STATEMENT_COLUMNS: &[BuiltinColumn] = &[
    column("userid", oid::OID_OID),
    column("dbid", oid::OID_OID),
    column("queryid", oid::OID_INT8),
    column("query", oid::OID_TEXT),
    column("calls", oid::OID_INT8),
    column("total_exec_time", oid::OID_FLOAT8),
    column("min_exec_time", oid::OID_FLOAT8),
    column("max_exec_time", oid::OID_FLOAT8),
    column("mean_exec_time", oid::OID_FLOAT8),
    column("rows", oid::OID_INT8),
    column("shared_blks_hit", oid::OID_INT8),
    column("shared_blks_read", oid::OID_INT8),
    column("temp_blks_written", oid::OID_INT8),
    column("blk_read_time", oid::OID_FLOAT8),
    column("blk_write_time", oid::OID_FLOAT8),
    column("stats_since", oid::OID_TIMESTAMPTZ),
];

const FUNCTION_COLUMNS: &[BuiltinColumn] = &[
    column("funcid", oid::OID_OID),
    column("schemaname", oid::OID_NAME),
    column("funcname", oid::OID_NAME),
    column("calls", oid::OID_INT8),
    column("total_time", oid::OID_FLOAT8),
    column("self_time", oid::OID_FLOAT8),
];

/// Every built-in statistics relation installed into the catalog.
pub(crate) const BUILTIN_RELATIONS: &[BuiltinRelation] = &[
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 1,
        name: "pg_stat_activity",
        columns: ACTIVITY_COLUMNS,
        kind: BuiltinKind::Activity,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 2,
        name: "pg_locks",
        columns: LOCKS_COLUMNS,
        kind: BuiltinKind::Locks,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 3,
        name: "pg_stat_database",
        columns: DATABASE_COLUMNS,
        kind: BuiltinKind::Database,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 4,
        name: "pg_stat_all_tables",
        columns: TABLE_COLUMNS,
        kind: BuiltinKind::AllTables,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 5,
        name: "pg_stat_user_tables",
        columns: TABLE_COLUMNS,
        kind: BuiltinKind::UserTables,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 6,
        name: "pg_stat_all_indexes",
        columns: INDEX_COLUMNS,
        kind: BuiltinKind::AllIndexes,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 7,
        name: "pg_stat_sequences",
        columns: SEQUENCE_COLUMNS,
        kind: BuiltinKind::Sequences,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 8,
        name: "pg_stat_replication",
        columns: REPLICATION_COLUMNS,
        kind: BuiltinKind::Replication,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 9,
        name: "pg_stat_ssl",
        columns: SSL_COLUMNS,
        kind: BuiltinKind::Ssl,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 10,
        name: "pg_stat_progress_vacuum",
        columns: PROGRESS_VACUUM_COLUMNS,
        kind: BuiltinKind::ProgressVacuum,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 11,
        name: "pg_stat_statements",
        columns: STATEMENT_COLUMNS,
        kind: BuiltinKind::Statements,
    },
    BuiltinRelation {
        oid: BUILTIN_OID_BASE + 12,
        name: "pg_stat_user_functions",
        columns: FUNCTION_COLUMNS,
        kind: BuiltinKind::Functions,
    },
];

/// Looks up a built-in statistics relation by OID.
pub(crate) fn builtin_relation(oid: u32) -> Option<&'static BuiltinRelation> {
    BUILTIN_RELATIONS
        .iter()
        .find(|relation| relation.oid == oid)
}

/// Installs the built-in statistics relations into the catalog so they can be
/// queried by name. They are not written to `pg_class`; they exist for the
/// lifetime of the process.
pub(crate) fn install(catalog: &mut Catalog) -> Result<(), CatalogError> {
    let namespace = catalog.namespace("pg_catalog")?.oid;
    for definition in BUILTIN_RELATIONS {
        if catalog.relation_by_oid(Oid::new(definition.oid)).is_ok() {
            continue;
        }
        let mut relation = Relation::new(
            Oid::new(definition.oid),
            definition.name,
            namespace,
            RelKind::Table,
            rusty_catalog::BOOTSTRAP_SUPERUSER,
        )?;
        relation.options = RelationOptions::heap();
        for (index, column) in definition.columns.iter().enumerate() {
            let attnum = i16::try_from(index + 1).unwrap_or(i16::MAX);
            relation.add_attribute(Attribute::new(
                column.name,
                Oid::new(column.type_oid),
                attnum,
            )?)?;
        }
        catalog.add_relation(relation)?;
    }
    Ok(())
}

// -- row generation ----------------------------------------------------------

/// Encodes a client address as an `inet` datum, or `NULL`.
fn inet_datum(address: Option<IpAddr>) -> Datum {
    let Some(address) = address else {
        return Datum::Null;
    };
    let prefix = if address.is_ipv4() { 32 } else { 128 };
    match Inet::new(address, prefix) {
        Ok(inet) => Datum::Inet(inet),
        Err(_) => Datum::Null,
    }
}

fn activity_rows(data: &StatsData) -> Vec<Vec<Datum>> {
    data.sessions
        .values()
        .map(|session| {
            vec![
                Datum::Oid(session.datid),
                Datum::Text(session.datname.clone()),
                Datum::Int4(session.pid),
                Datum::Null,
                Datum::Oid(session.usesysid),
                Datum::Text(session.usename.clone()),
                Datum::Text(session.application_name.clone()),
                inet_datum(session.client_addr),
                Datum::Null,
                Datum::Int4(session.client_port),
                timestamp_datum(Some(session.backend_start)),
                timestamp_datum(session.xact_start),
                timestamp_datum(session.query_start),
                timestamp_datum(Some(session.state_change)),
                session
                    .wait_event_type
                    .map_or(Datum::Null, |value| Datum::Text(value.to_owned())),
                session
                    .wait_event
                    .map_or(Datum::Null, |value| Datum::Text(value.to_owned())),
                Datum::Text(session.state.to_owned()),
                session
                    .backend_xid
                    .map_or(Datum::Null, |xid| Datum::Xid(Xid(xid))),
                Datum::Null,
                Datum::Null,
                Datum::Text(session.query.clone()),
                Datum::Text("client backend".to_owned()),
            ]
        })
        .collect()
}

fn lock_rows(data: &StatsData) -> Vec<Vec<Datum>> {
    data.locks
        .iter()
        .map(|lock| {
            let datid = data
                .sessions
                .get(&lock.pid)
                .map_or(0, |session| session.datid);
            vec![
                Datum::Text("relation".to_owned()),
                Datum::Oid(datid),
                Datum::Oid(lock.relation),
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Text(format!("{}/{}", lock.pid & 0xffff, lock.pid)),
                Datum::Int4(lock.pid),
                Datum::Text(lock.mode.to_owned()),
                Datum::Bool(lock.granted),
                Datum::Bool(true),
                timestamp_datum(lock.waitstart),
            ]
        })
        .collect()
}

fn database_rows(data: &StatsData) -> Vec<Vec<Datum>> {
    data.databases
        .iter()
        .map(|(oid, entry)| {
            let counters = &entry.counters;
            let backends = data
                .sessions
                .values()
                .filter(|session| session.datid == *oid)
                .count();
            vec![
                Datum::Oid(*oid),
                Datum::Text(entry.name.clone()),
                Datum::Int4(i32::try_from(backends).unwrap_or(i32::MAX)),
                Datum::Int8(counters.xact_commit as i64),
                Datum::Int8(counters.xact_rollback as i64),
                Datum::Int8(counters.blks_read as i64),
                Datum::Int8(counters.blks_hit as i64),
                Datum::Int8(counters.tup_returned as i64),
                Datum::Int8(counters.tup_fetched as i64),
                Datum::Int8(counters.tup_inserted as i64),
                Datum::Int8(counters.tup_updated as i64),
                Datum::Int8(counters.tup_deleted as i64),
                Datum::Int8(counters.conflicts as i64),
                Datum::Int8(counters.temp_files as i64),
                Datum::Int8(counters.temp_bytes as i64),
                Datum::Int8(counters.deadlocks as i64),
                Datum::Int8(0),
                Datum::Null,
                Datum::Float8(counters.blk_read_time),
                Datum::Float8(counters.blk_write_time),
                Datum::Float8(0.0),
                Datum::Float8(0.0),
                Datum::Float8(0.0),
                Datum::Int8(counters.sessions as i64),
                Datum::Int8(counters.sessions_abandoned as i64),
                Datum::Int8(counters.sessions_fatal as i64),
                Datum::Int8(counters.sessions_killed as i64),
                Datum::Int8(0),
                Datum::Int8(0),
                timestamp_datum(counters.stats_reset),
            ]
        })
        .collect()
}

fn table_rows(data: &StatsData, user_only: bool) -> Vec<Vec<Datum>> {
    data.relations
        .iter()
        .filter(|(_, relation)| !relation.is_index)
        .filter(|(_, relation)| !user_only || !relation.is_system)
        .map(|(oid, relation)| {
            let counters = data.tables.get(oid).cloned().unwrap_or_default();
            let modifications = counters.n_tup_ins + counters.n_tup_upd + counters.n_tup_del;
            vec![
                Datum::Oid(*oid),
                Datum::Text(relation.schema.clone()),
                Datum::Text(relation.name.clone()),
                Datum::Int8(counters.seq_scan as i64),
                timestamp_datum(counters.last_seq_scan),
                Datum::Int8(counters.seq_tup_read as i64),
                Datum::Int8(counters.idx_scan as i64),
                timestamp_datum(counters.last_idx_scan),
                Datum::Int8(counters.idx_tup_fetch as i64),
                Datum::Int8(counters.n_tup_ins as i64),
                Datum::Int8(counters.n_tup_upd as i64),
                Datum::Int8(counters.n_tup_del as i64),
                Datum::Int8(0),
                Datum::Int8(0),
                Datum::Int8(counters.live_tuples),
                Datum::Int8(counters.dead_tuples),
                Datum::Int8(modifications as i64),
                Datum::Int8(counters.n_tup_ins as i64),
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Int8(0),
                Datum::Int8(0),
                Datum::Int8(0),
                Datum::Int8(0),
                Datum::Float8(0.0),
                Datum::Float8(0.0),
                Datum::Float8(0.0),
                Datum::Float8(0.0),
            ]
        })
        .collect()
}

fn index_rows(data: &StatsData) -> Vec<Vec<Datum>> {
    data.relations
        .iter()
        .filter(|(_, relation)| relation.is_index)
        .map(|(oid, relation)| {
            let counters = data.indexes.get(oid).cloned().unwrap_or_default();
            vec![
                Datum::Oid(0),
                Datum::Oid(*oid),
                Datum::Text(relation.schema.clone()),
                Datum::Text(String::new()),
                Datum::Text(relation.name.clone()),
                Datum::Int8(counters.idx_scan as i64),
                timestamp_datum(counters.last_idx_scan),
                Datum::Int8(counters.idx_tup_read as i64),
                Datum::Int8(counters.idx_tup_fetch as i64),
            ]
        })
        .collect()
}

fn ssl_rows(data: &StatsData) -> Vec<Vec<Datum>> {
    data.sessions
        .values()
        .map(|session| {
            vec![
                Datum::Int4(session.pid),
                Datum::Bool(session.ssl),
                if session.ssl {
                    Datum::Text("TLSv1.3".to_owned())
                } else {
                    Datum::Null
                },
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
            ]
        })
        .collect()
}

fn statement_rows(data: &StatsData) -> Vec<Vec<Datum>> {
    data.statements
        .values()
        .map(|entry| {
            let mean = if entry.calls == 0 {
                0.0
            } else {
                entry.total_exec_time / entry.calls as f64
            };
            let min = if entry.calls == 0 {
                0.0
            } else {
                entry.min_exec_time
            };
            vec![
                Datum::Oid(0),
                Datum::Oid(0),
                Datum::Int8(0),
                Datum::Text(entry.query.clone()),
                Datum::Int8(entry.calls as i64),
                Datum::Float8(entry.total_exec_time),
                Datum::Float8(min),
                Datum::Float8(entry.max_exec_time),
                Datum::Float8(mean),
                Datum::Int8(entry.rows as i64),
                Datum::Int8(entry.shared_blks_hit as i64),
                Datum::Int8(entry.shared_blks_read as i64),
                Datum::Int8(entry.temp_blks_written as i64),
                Datum::Float8(entry.blk_read_time),
                Datum::Float8(entry.blk_write_time),
                timestamp_datum(Some(entry.stats_since)),
            ]
        })
        .collect()
}

fn function_rows(data: &StatsData) -> Vec<Vec<Datum>> {
    data.functions
        .iter()
        .map(|(name, entry)| {
            vec![
                Datum::Oid(0),
                Datum::Text("pg_catalog".to_owned()),
                Datum::Text(name.clone()),
                Datum::Int8(entry.calls as i64),
                Datum::Float8(millis(entry.total_time)),
                Datum::Float8(millis(entry.self_time)),
            ]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{BuiltinKind, StatsShared, fingerprint};

    #[test]
    fn fingerprints_replace_literals_and_collapse_space() {
        assert_eq!(
            fingerprint("SELECT *  FROM t WHERE a = 10 AND b = 'x'"),
            "SELECT * FROM t WHERE a = ? AND b = ?"
        );
        assert_eq!(fingerprint("select 1;"), "select ?;");
    }

    #[test]
    fn counters_are_bounded_and_resettable() {
        let stats = StatsShared::new();
        stats.register_relation(42, "t", "public", false, false, None);
        stats.record_table_scan(42, 3, 1);
        stats.record_modification(42, 2, 1, 0);
        let rows = stats.rows_for(BuiltinKind::AllTables);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][3], rusty_types::datum::Datum::Int8(1));
        assert_eq!(rows[0][9], rusty_types::datum::Datum::Int8(2));
        stats.reset();
        let rows = stats.rows_for(BuiltinKind::AllTables);
        assert_eq!(rows[0][3], rusty_types::datum::Datum::Int8(0));
        assert_eq!(rows[0][9], rusty_types::datum::Datum::Int8(0));
    }

    #[test]
    fn sessions_appear_in_activity_and_leave_on_disconnect() {
        let stats = StatsShared::new();
        stats.register_database(5, "postgres");
        stats.register_role(10, "postgres");
        stats.session_connected(7, "postgres", "postgres", "psql", None, -1, false);
        stats.statement_started(7, "SELECT 1", None);
        let rows = stats.rows_for(BuiltinKind::Activity);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0][16],
            rusty_types::datum::Datum::Text("active".to_owned())
        );
        stats.statement_finished(7, false, false, "SELECT 1", None);
        let rows = stats.rows_for(BuiltinKind::Activity);
        assert_eq!(
            rows[0][16],
            rusty_types::datum::Datum::Text("idle".to_owned())
        );
        stats.session_disconnected(7);
        assert!(stats.rows_for(BuiltinKind::Activity).is_empty());
    }

    #[test]
    fn statements_aggregate_by_fingerprint() {
        let stats = StatsShared::new();
        stats.register_database(5, "postgres");
        let key = fingerprint("SELECT 1");
        stats.record_statement(
            5,
            &key,
            "SELECT 1",
            std::time::Duration::from_millis(2),
            1,
            true,
            false,
        );
        stats.record_statement(
            5,
            &key,
            "SELECT 1",
            std::time::Duration::from_millis(4),
            1,
            true,
            false,
        );
        let rows = stats.rows_for(BuiltinKind::Statements);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][4], rusty_types::datum::Datum::Int8(2));
    }
}
