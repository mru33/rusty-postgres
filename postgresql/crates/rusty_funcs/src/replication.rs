//! Replication slot and publication SQL functions.
//!
//! Slots are backed by [`rusty_replication::SlotStore`] in the cluster's
//! `pg_replslot` directory. Temporary slots live in process memory for the
//! creating session and are discarded when the session ends.
//!
//! Logical messages are appended to the cluster's `pg_wal` directory through
//! [`rusty_wal::WalWriter`], using the logical decoding message record layout
//! from `rusty_replication`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_heap::{HEAP_RMID, HeapRecord, encode_tuple};
use rusty_mvcc::{CommandId, HeapTupleHeader, TransactionId};
use rusty_replication::error::ReplicationError;
use rusty_replication::introspection::{
    ReplicationSlotRow, SlotType, WalRetention, replication_slot_row, replication_slot_rows,
};
use rusty_replication::logical_decoder::{
    Change, ColumnInfo, ColumnValue, LogicalDecoder, LogicalRecord, RelationInfo,
};
use rusty_replication::slot::{
    MAX_SLOT_NAME_LEN, ReplicationSlot, SlotKind, SlotStore, is_valid_slot_name,
};
use rusty_types::catalog::{PgLsn, Xid};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_BYTEA, OID_INT4, OID_PG_LSN, OID_TEXT, OID_VOID};
use rusty_wal::{Lsn, TimelineId, WalConfig, WalReader, WalRecord, WalWriter};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::oid_names::{OID_TEXT_ARRAY, type_name};
use crate::registry::{OID_ANY, Registry};
use crate::session_context::{data_directory, session_context};
use crate::wal::WAL_SEGMENT_SIZE;

/// The directory, inside the data directory, that holds persisted slots.
pub const SLOT_DIR_NAME: &str = "pg_replslot";

/// Default WAL size limit used when rendering slot retention information.
const DEFAULT_MAX_WAL_SIZE: u64 = 1024 * 1024 * 1024;

/// Synthetic current WAL LSN used when no data directory is installed.
const FALLBACK_WAL_LSN: u64 = 0x016B_6C50;

/// Resource-manager id of the bootstrap record written to an empty WAL log.
const WAL_BOOTSTRAP_RMID: u8 = 0;
/// Info tag of the bootstrap record.
const WAL_BOOTSTRAP_INFO: u8 = 0;

const ARG_TEXT: &[u32] = &[OID_TEXT];
const ARG_NAME_BOOL: &[u32] = &[OID_TEXT, OID_BOOL];
const ARG_NAME_BOOL_BOOL: &[u32] = &[OID_TEXT, OID_BOOL, OID_BOOL];
const ARG_TEXT_TEXT: &[u32] = &[OID_TEXT, OID_TEXT];
const ARG_TEXT_TEXT_BOOL: &[u32] = &[OID_TEXT, OID_TEXT, OID_BOOL];
const ARG_TEXT_TEXT_BOOL_TEXT: &[u32] = &[OID_TEXT, OID_TEXT, OID_BOOL, OID_TEXT];
const ARG_TEXT_TEXT_BOOL_BOOL: &[u32] = &[OID_TEXT, OID_TEXT, OID_BOOL, OID_BOOL];
const ARG_TEXT_PG_LSN: &[u32] = &[OID_TEXT, OID_PG_LSN];
const ARG_BOOL_TEXT_TEXT: &[u32] = &[OID_BOOL, OID_TEXT, OID_TEXT];
const ARG_BOOL_TEXT_BYTEA: &[u32] = &[OID_BOOL, OID_TEXT, OID_BYTEA];

/// One row of publication membership produced by the server catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicationTableRow {
    /// Publication name.
    pub pubname: String,
    /// Schema of the published relation.
    pub schemaname: String,
    /// Name of the published relation.
    pub tablename: String,
    /// OID of the published relation.
    pub relid: u32,
}

/// Callback returning the tables of a publication, or `None` when the
/// publication does not exist.
pub type PublicationTablesProvider =
    Arc<dyn Fn(&str) -> Option<Vec<PublicationTableRow>> + Send + Sync>;

thread_local! {
    /// Per-thread publication membership provider installed by the engine.
    static PUBLICATION_TABLES_PROVIDER: RefCell<Option<PublicationTablesProvider>> =
        const { RefCell::new(None) };
}

/// Serializes mutations of the slot directory and temporary slot table.
static SLOT_LOCK: Mutex<()> = Mutex::new(());
/// Serializes appends to the cluster WAL.
static WAL_LOCK: Mutex<()> = Mutex::new(());
/// Session-scoped temporary slots keyed by `(data directory, backend pid)`.
static TEMP_SLOTS: OnceLock<Mutex<BTreeMap<(String, i32), BTreeMap<String, ReplicationSlot>>>> =
    OnceLock::new();

fn lock_slots() -> MutexGuard<'static, ()> {
    SLOT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_wal() -> MutexGuard<'static, ()> {
    WAL_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

type TemporarySlotTable = BTreeMap<(String, i32), BTreeMap<String, ReplicationSlot>>;

fn temp_slots() -> &'static Mutex<TemporarySlotTable> {
    TEMP_SLOTS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn current_backend_pid() -> i32 {
    session_context()
        .map(|context| context.backend_pid)
        .unwrap_or(0)
}

fn current_session_key() -> (String, i32) {
    (data_directory().unwrap_or_default(), current_backend_pid())
}

/// Removes every temporary replication slot owned by a session.
pub fn cleanup_temporary_slots(backend_pid: i32) {
    let _guard = lock_slots();
    let mut table = temp_slots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (data_directory().unwrap_or_default(), backend_pid);
    table.remove(&key);
}

/// Installs the publication membership provider for the current thread.
pub fn set_publication_tables_provider(provider: Option<PublicationTablesProvider>) {
    PUBLICATION_TABLES_PROVIDER.with(|slot| *slot.borrow_mut() = provider);
}

fn publication_tables_provider() -> Option<PublicationTablesProvider> {
    PUBLICATION_TABLES_PROVIDER.with(|slot| slot.borrow().clone())
}

fn slot_store() -> SlotStore {
    let directory = data_directory().unwrap_or_else(|| ".".to_owned());
    SlotStore::new(Path::new(&directory).join(SLOT_DIR_NAME))
}

fn pg_error(sqlstate: &'static str, message: impl Into<String>) -> FuncError {
    FuncError::Runtime {
        sqlstate,
        message: message.into(),
    }
}

fn validate_slot_name(name: &str) -> Result<(), FuncError> {
    if name.is_empty() {
        return Err(pg_error(
            "42602",
            format!("replication slot name \"{name}\" is too short"),
        ));
    }
    if name.len() > MAX_SLOT_NAME_LEN {
        return Err(pg_error(
            "42602",
            format!("replication slot name \"{name}\" is too long"),
        ));
    }
    if !is_valid_slot_name(name) {
        return Err(pg_error(
            "42602",
            format!("replication slot name \"{name}\" contains invalid character"),
        ));
    }
    Ok(())
}

fn duplicate_slot_error(name: &str) -> FuncError {
    pg_error(
        "42710",
        format!("replication slot \"{name}\" already exists"),
    )
}

fn missing_slot_error(name: &str) -> FuncError {
    pg_error(
        "42704",
        format!("replication slot \"{name}\" does not exist"),
    )
}

fn active_slot_error(name: &str, pid: u32) -> FuncError {
    pg_error(
        "55006",
        format!("replication slot \"{name}\" is active for PID {pid}"),
    )
}

fn slot_error(error: ReplicationError) -> FuncError {
    match error {
        ReplicationError::InvalidName(name) => validate_slot_name(&name)
            .err()
            .unwrap_or_else(|| pg_error("42602", "invalid replication slot name")),
        ReplicationError::SlotExists(name) => duplicate_slot_error(&name),
        ReplicationError::SlotNotFound(name) => missing_slot_error(&name),
        ReplicationError::SlotActive { name, pid } => active_slot_error(&name, pid),
        ReplicationError::InvalidLsn(lsn) => {
            pg_error("55000", format!("cannot advance replication slot to {lsn}"))
        }
        ReplicationError::Config(reason) => pg_error("22023", reason),
        other => pg_error("XX000", other.to_string()),
    }
}

fn wal_error(error: rusty_wal::WalError) -> FuncError {
    pg_error("XX000", format!("WAL error: {error}"))
}

fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        Some(Datum::Null) | None => Err(pg_error("22023", "null argument is not allowed")),
        other => Err(pg_error(
            "22023",
            format!(
                "expected text, got {}",
                other.map(Datum::type_name).unwrap_or("missing")
            ),
        )),
    }
}

fn bool_arg(args: &[Datum], index: usize, default: bool) -> Result<bool, FuncError> {
    match args.get(index) {
        Some(Datum::Bool(value)) => Ok(*value),
        None => Ok(default),
        Some(Datum::Null) => Ok(default),
        other => Err(pg_error(
            "22023",
            format!(
                "expected boolean, got {}",
                other.map(Datum::type_name).unwrap_or("missing")
            ),
        )),
    }
}

fn lsn_arg(args: &[Datum], index: usize) -> Result<Lsn, FuncError> {
    match args.get(index) {
        Some(Datum::PgLsn(value)) => Ok(Lsn::new(value.0)),
        Some(Datum::Text(value)) => PgLsn::parse(value).map(|lsn| Lsn::new(lsn.0)).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type pg_lsn: \"{value}\""
            ))
        }),
        _ => Err(pg_error("22023", "expected pg_lsn argument")),
    }
}

fn bytea_arg(args: &[Datum], index: usize) -> Result<Vec<u8>, FuncError> {
    match args.get(index) {
        Some(Datum::Bytea(value)) => Ok(value.clone()),
        other => Err(pg_error(
            "22023",
            format!(
                "expected bytea, got {}",
                other.map(Datum::type_name).unwrap_or("missing")
            ),
        )),
    }
}

fn temporary_slot_table() -> MutexGuard<'static, TemporarySlotTable> {
    temp_slots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Returns a slot from the current session's temporary slots.
fn find_temporary_slot(name: &str) -> Option<ReplicationSlot> {
    let key = current_session_key();
    let table = temporary_slot_table();
    table.get(&key).and_then(|slots| slots.get(name)).cloned()
}

/// Returns a slot by name, checking temporary slots before persisted ones.
fn find_slot(name: &str) -> Result<Option<(ReplicationSlot, bool)>, FuncError> {
    if let Some(slot) = find_temporary_slot(name) {
        return Ok(Some((slot, true)));
    }
    if !is_valid_slot_name(name) {
        return Ok(None);
    }
    match slot_store().load(name) {
        Ok(slot) => Ok(Some((slot, false))),
        Err(ReplicationError::SlotNotFound(_)) => Ok(None),
        Err(error) => Err(slot_error(error)),
    }
}

fn slot_name_exists(name: &str) -> bool {
    if find_temporary_slot(name).is_some() {
        return true;
    }
    is_valid_slot_name(name) && slot_store().path(name).exists()
}

fn insert_temporary_slot(slot: ReplicationSlot) {
    let key = current_session_key();
    let mut table = temporary_slot_table();
    table
        .entry(key)
        .or_default()
        .insert(slot.name.clone(), slot);
}

fn remove_temporary_slot(name: &str) -> bool {
    let key = current_session_key();
    let mut table = temporary_slot_table();
    let Some(slots) = table.get_mut(&key) else {
        return false;
    };
    let removed = slots.remove(name).is_some();
    if slots.is_empty() {
        table.remove(&key);
    }
    removed
}

// -- WAL position and logical messages --------------------------------------

fn wal_directory() -> Option<PathBuf> {
    data_directory().map(|directory| Path::new(&directory).join("pg_wal"))
}

fn open_wal_writer() -> Result<WalWriter, FuncError> {
    let directory =
        wal_directory().ok_or_else(|| pg_error("55000", "data directory is not available"))?;
    fs::create_dir_all(&directory)
        .map_err(|error| pg_error("58P01", format!("could not create WAL directory: {error}")))?;
    let (writer, _) = WalWriter::open(&directory, WalConfig::default()).map_err(wal_error)?;
    Ok(writer)
}

/// Returns the current WAL write position, initializing an empty log with a
/// small bootstrap record so reserved slot positions are never zero.
pub(crate) fn current_wal_lsn() -> Result<Lsn, FuncError> {
    if data_directory().is_none() {
        return Ok(Lsn::new(FALLBACK_WAL_LSN));
    }
    let _guard = lock_wal();
    let mut writer = open_wal_writer()?;
    if writer.write_lsn() == Lsn::ZERO {
        writer
            .append(0, WAL_BOOTSTRAP_RMID, WAL_BOOTSTRAP_INFO, &[])
            .map_err(wal_error)?;
        writer.flush().map_err(wal_error)?;
    }
    Ok(writer.write_lsn())
}

/// Returns the current WAL write position without modifying the log.
fn peek_wal_lsn() -> Lsn {
    let Some(directory) = wal_directory() else {
        return Lsn::new(FALLBACK_WAL_LSN);
    };
    if !directory.is_dir() {
        return Lsn::ZERO;
    }
    let _guard = lock_wal();
    match open_wal_writer() {
        Ok(writer) => writer.write_lsn(),
        Err(_) => Lsn::ZERO,
    }
}

/// Returns the current time in microseconds since PostgreSQL's epoch.
fn now_pg_micros() -> i64 {
    const POSTGRES_EPOCH_UNIX_SECONDS: i64 = 946_684_800;
    let unix_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_micros() as i128);
    let micros = unix_micros - i128::from(POSTGRES_EPOCH_UNIX_SECONDS) * 1_000_000;
    i64::try_from(micros).unwrap_or(0)
}

/// Appends one logical decoding message transaction and returns its end LSN.
fn emit_message(prefix: &str, content: Vec<u8>) -> Result<Lsn, FuncError> {
    let _guard = lock_wal();
    let mut writer = open_wal_writer()?;
    let commit_time = now_pg_micros();
    let begin = LogicalRecord::Begin {
        xid: 0,
        commit_time,
    }
    .to_wal_record()
    .map_err(|error| pg_error("22023", error.to_string()))?;
    writer.append_record(&begin).map_err(wal_error)?;
    let message = LogicalRecord::Message {
        xid: 0,
        prefix: prefix.to_owned(),
        content,
    }
    .to_wal_record()
    .map_err(|error| pg_error("22023", error.to_string()))?;
    writer.append_record(&message).map_err(wal_error)?;
    let commit_lsn = writer.write_lsn();
    let placeholder = LogicalRecord::Commit {
        xid: 0,
        commit_lsn,
        end_lsn: Lsn::ZERO,
        commit_time,
    }
    .to_wal_record()
    .map_err(|error| pg_error("22023", error.to_string()))?;
    let end_lsn = Lsn::new(commit_lsn.as_u64() + placeholder.total_len() as u64);
    let commit = LogicalRecord::Commit {
        xid: 0,
        commit_lsn,
        end_lsn,
        commit_time,
    }
    .to_wal_record()
    .map_err(|error| pg_error("22023", error.to_string()))?;
    writer.append_record(&commit).map_err(wal_error)?;
    writer.flush().map_err(wal_error)?;
    Ok(writer.write_lsn())
}

// -- Result builders --------------------------------------------------------

fn optional_text(value: &Option<String>) -> Datum {
    value
        .as_ref()
        .map_or(Datum::Null, |text| Datum::Text(text.clone()))
}

fn optional_lsn(lsn: Lsn) -> Datum {
    if lsn == Lsn::ZERO {
        Datum::Null
    } else {
        Datum::PgLsn(PgLsn(lsn.as_u64()))
    }
}

fn slot_result(slot_name: &str, lsn: Option<Lsn>) -> Datum {
    Datum::Array(vec![composite_slot_row(slot_name, lsn)])
}

fn composite_slot_row(slot_name: &str, lsn: Option<Lsn>) -> Datum {
    crate::introspection::composite_row(&[
        Datum::Text(slot_name.to_owned()),
        lsn.filter(|lsn| *lsn != Lsn::ZERO)
            .map_or(Datum::Null, |lsn| Datum::PgLsn(PgLsn(lsn.as_u64()))),
    ])
}

/// Builds the 16-column row for `pg_replication_slots` and
/// `pg_get_replication_slots()`.
fn slot_view_row(row: &ReplicationSlotRow, temporary: bool) -> Vec<Datum> {
    let reserved = row.restart_lsn != Lsn::ZERO;
    let datoid = match row.slot_type {
        SlotType::Physical => Datum::Null,
        SlotType::Logical => Datum::Oid(0),
    };
    let conflicting = match row.slot_type {
        SlotType::Physical => Datum::Null,
        SlotType::Logical => Datum::Bool(false),
    };
    vec![
        Datum::Text(row.slot_name.clone()),
        optional_text(&row.plugin),
        Datum::Text(row.slot_type.as_str().to_owned()),
        datoid,
        optional_text(&row.database),
        Datum::Bool(temporary),
        Datum::Bool(row.active_pid.is_some()),
        row.active_pid
            .and_then(|pid| i32::try_from(pid).ok())
            .map_or(Datum::Null, Datum::Int4),
        row.xmin.map_or(Datum::Null, |xmin| {
            Datum::Xid(rusty_types::catalog::Xid(xmin))
        }),
        row.catalog_xmin.map_or(Datum::Null, |xmin| {
            Datum::Xid(rusty_types::catalog::Xid(xmin))
        }),
        optional_lsn(row.restart_lsn),
        row.confirmed_flush_lsn.map_or(Datum::Null, optional_lsn),
        if reserved {
            Datum::Text(row.wal_status.as_str().to_owned())
        } else {
            Datum::Null
        },
        if reserved {
            Datum::Int8(i64::try_from(row.safe_wal_size).unwrap_or(i64::MAX))
        } else {
            Datum::Null
        },
        Datum::Bool(row.two_phase),
        conflicting,
    ]
}

fn slot_retention() -> WalRetention {
    let current = peek_wal_lsn();
    let max_wal_size = session_context()
        .and_then(|context| {
            context
                .setting("max_wal_size")
                .and_then(|value| value.parse::<u64>().ok())
        })
        .map(|megabytes| megabytes.saturating_mul(1024 * 1024))
        .unwrap_or(DEFAULT_MAX_WAL_SIZE);
    WalRetention::new(Lsn::ZERO, current, max_wal_size)
}

/// Returns the rows of `pg_replication_slots` and `pg_get_replication_slots()`.
pub fn replication_slot_view_rows() -> Result<Vec<Vec<Datum>>, FuncError> {
    let store = slot_store();
    let persistent = store.list().map_err(slot_error)?;
    let key = current_session_key();
    let temporary: Vec<ReplicationSlot> = {
        let table = temporary_slot_table();
        table
            .get(&key)
            .map(|slots| slots.values().cloned().collect())
            .unwrap_or_default()
    };
    if persistent.is_empty() && temporary.is_empty() {
        return Ok(Vec::new());
    }
    let retention = slot_retention();
    let mut rows: Vec<(String, ReplicationSlotRow, bool)> = Vec::new();
    for row in replication_slot_rows(&store, &retention).map_err(slot_error)? {
        rows.push((row.slot_name.clone(), row, false));
    }
    for slot in &temporary {
        let row = replication_slot_row(slot, &retention);
        rows.push((row.slot_name.clone(), row, true));
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(rows
        .into_iter()
        .map(|(_, row, temporary)| slot_view_row(&row, temporary))
        .collect())
}

// -- Slot functions --------------------------------------------------------

/// `pg_create_physical_replication_slot(slot_name, immediately_reserve,
/// temporary)`.
fn pg_create_physical_replication_slot(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?.to_owned();
    let immediately_reserve = bool_arg(args, 1, false)?;
    let temporary = bool_arg(args, 2, false)?;
    validate_slot_name(&name)?;
    let _guard = lock_slots();
    if slot_name_exists(&name) {
        return Err(duplicate_slot_error(&name));
    }
    let restart_lsn = if immediately_reserve {
        current_wal_lsn()?
    } else {
        Lsn::ZERO
    };
    let slot = ReplicationSlot::new(&name, restart_lsn);
    if temporary {
        insert_temporary_slot(slot);
    } else {
        slot_store().save(&slot).map_err(slot_error)?;
    }
    let returned = immediately_reserve.then_some(restart_lsn);
    Ok(slot_result(&name, returned))
}

/// `pg_create_logical_replication_slot(slot_name, plugin, temporary,
/// twophase)`.
fn pg_create_logical_replication_slot(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?.to_owned();
    let plugin = text_arg(args, 1)?.to_owned();
    let temporary = bool_arg(args, 2, false)?;
    let two_phase = bool_arg(args, 3, false)?;
    validate_slot_name(&name)?;
    if plugin.is_empty() {
        return Err(pg_error("22023", "output plugin name cannot be empty"));
    }
    let _guard = lock_slots();
    if slot_name_exists(&name) {
        return Err(duplicate_slot_error(&name));
    }
    let restart_lsn = current_wal_lsn()?;
    let database = session_context()
        .map(|context| context.database)
        .filter(|database| !database.is_empty())
        .unwrap_or_else(|| "postgres".to_owned());
    let slot = ReplicationSlot::logical(&name, &plugin, restart_lsn)
        .with_database(database)
        .with_two_phase(two_phase);
    if temporary {
        insert_temporary_slot(slot);
    } else {
        slot_store().save(&slot).map_err(slot_error)?;
    }
    Ok(slot_result(&name, Some(restart_lsn)))
}

/// Copies a slot, optionally overriding the output plugin and temporality.
fn copy_slot(
    src_name: &str,
    dst_name: &str,
    temporary: bool,
    logical: bool,
    plugin_override: Option<Option<&str>>,
) -> Result<Datum, FuncError> {
    validate_slot_name(dst_name)?;
    if src_name == dst_name {
        return Err(pg_error(
            "22023",
            format!("cannot copy replication slot \"{src_name}\" to itself"),
        ));
    }
    let _guard = lock_slots();
    let Some((source, _)) = find_slot(src_name)? else {
        return Err(missing_slot_error(src_name));
    };
    let source_is_logical = source.kind == SlotKind::Logical;
    if source_is_logical != logical {
        return Err(pg_error(
            "0A000",
            if source_is_logical {
                format!(
                    "cannot copy logical replication slot \"{src_name}\" as a physical replication slot"
                )
            } else {
                format!(
                    "cannot copy physical replication slot \"{src_name}\" as a logical replication slot"
                )
            },
        ));
    }
    if source.restart_lsn == Lsn::ZERO {
        return Err(pg_error(
            "55000",
            "cannot copy a replication slot that doesn't reserve WAL",
        ));
    }
    if slot_name_exists(dst_name) {
        return Err(duplicate_slot_error(dst_name));
    }
    let plugin = if logical {
        match plugin_override {
            Some(Some(plugin)) => {
                if plugin.is_empty() {
                    return Err(pg_error("22023", "output plugin name cannot be empty"));
                }
                Some(plugin.to_owned())
            }
            Some(None) | None => source.plugin.clone(),
        }
    } else {
        None
    };
    if logical && plugin.as_deref().is_none_or(str::is_empty) {
        return Err(pg_error("22023", "output plugin name cannot be empty"));
    }
    let mut destination = source.clone();
    destination.name = dst_name.to_owned();
    destination.plugin = plugin;
    destination.active_pid = None;
    if temporary {
        insert_temporary_slot(destination.clone());
    } else {
        slot_store().save(&destination).map_err(slot_error)?;
    }
    let lsn = if logical {
        Some(destination.confirmed_flush_lsn)
    } else {
        Some(destination.restart_lsn)
    };
    Ok(slot_result(dst_name, lsn))
}

/// `pg_copy_physical_replication_slot(src, dst, temporary)`.
fn pg_copy_physical_replication_slot(args: &[Datum]) -> Result<Datum, FuncError> {
    let src = text_arg(args, 0)?.to_owned();
    let dst = text_arg(args, 1)?.to_owned();
    let temporary = bool_arg(args, 2, false)?;
    copy_slot(&src, &dst, temporary, false, None)
}

/// `pg_copy_logical_replication_slot(src, dst, temporary, plugin)`.
fn pg_copy_logical_replication_slot(args: &[Datum]) -> Result<Datum, FuncError> {
    let src = text_arg(args, 0)?.to_owned();
    let dst = text_arg(args, 1)?.to_owned();
    let temporary = bool_arg(args, 2, false)?;
    let plugin = match args.get(3) {
        Some(Datum::Text(value)) => Some(Some(value.as_str())),
        Some(Datum::Null) => Some(None),
        None => None,
        other => {
            return Err(pg_error(
                "22023",
                format!(
                    "expected text, got {}",
                    other.map(Datum::type_name).unwrap_or("missing")
                ),
            ));
        }
    };
    copy_slot(&src, &dst, temporary, true, plugin)
}

/// `pg_drop_replication_slot(name)`.
fn pg_drop_replication_slot(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?.to_owned();
    let _guard = lock_slots();
    if let Some(slot) = find_temporary_slot(&name) {
        if let Some(pid) = slot.active_pid {
            return Err(active_slot_error(&name, pid));
        }
        remove_temporary_slot(&name);
        return Ok(Datum::Null);
    }
    if !is_valid_slot_name(&name) {
        return Err(missing_slot_error(&name));
    }
    slot_store().drop_slot(&name).map_err(slot_error)?;
    Ok(Datum::Null)
}

/// `pg_replication_slot_advance(slot_name, upto_lsn)`.
fn pg_replication_slot_advance(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?.to_owned();
    let target = lsn_arg(args, 1)?;
    if target == Lsn::ZERO {
        return Err(pg_error("22023", "invalid target WAL LSN"));
    }
    let _guard = lock_slots();
    let Some((slot, temporary)) = find_slot(&name)? else {
        return Err(missing_slot_error(&name));
    };
    if let Some(pid) = slot.active_pid {
        return Err(active_slot_error(&name, pid));
    }
    if slot.restart_lsn == Lsn::ZERO {
        return Err(pg_error(
            "55000",
            format!("replication slot \"{name}\" cannot be advanced"),
        ));
    }
    let minimum = if slot.kind == SlotKind::Logical {
        slot.confirmed_flush_lsn
    } else {
        slot.restart_lsn
    };
    let minimum = minimum.max(slot.restart_lsn);
    if target < minimum {
        return Err(pg_error(
            "55000",
            format!("cannot advance replication slot to {target}, minimum is {minimum}"),
        ));
    }
    let reached = if temporary {
        let key = current_session_key();
        let mut table = temporary_slot_table();
        let entry = table
            .get_mut(&key)
            .and_then(|slots| slots.get_mut(&name))
            .ok_or_else(|| missing_slot_error(&name))?;
        entry.restart_lsn = target;
        entry.confirmed_flush_lsn = entry.confirmed_flush_lsn.max(target);
        entry.restart_lsn
    } else {
        let updated = slot_store()
            .advance_restart(&name, target)
            .map_err(slot_error)?;
        updated.restart_lsn
    };
    Ok(slot_result(&name, Some(reached)))
}

/// `pg_get_replication_slots()`.
fn pg_get_replication_slots(_: &[Datum]) -> Result<Datum, FuncError> {
    let rows = replication_slot_view_rows()?
        .into_iter()
        .map(|fields| crate::introspection::composite_row(&fields))
        .collect();
    Ok(Datum::Array(rows))
}

/// `pg_logical_emit_message(transactional, prefix, content)`.
fn pg_logical_emit_message(
    transactional: bool,
    prefix: &str,
    content: Vec<u8>,
) -> Result<Datum, FuncError> {
    let _ = transactional;
    let lsn = emit_message(prefix, content)?;
    Ok(Datum::PgLsn(PgLsn(lsn.as_u64())))
}

fn pg_logical_emit_message_text(args: &[Datum]) -> Result<Datum, FuncError> {
    let transactional = bool_arg(args, 0, false)?;
    let prefix = text_arg(args, 1)?.to_owned();
    let content = text_arg(args, 2)?.as_bytes().to_vec();
    pg_logical_emit_message(transactional, &prefix, content)
}

fn pg_logical_emit_message_bytea(args: &[Datum]) -> Result<Datum, FuncError> {
    let transactional = bool_arg(args, 0, false)?;
    let prefix = text_arg(args, 1)?.to_owned();
    let content = bytea_arg(args, 2)?;
    pg_logical_emit_message(transactional, &prefix, content)
}

// -- Logical decoding WAL producer -----------------------------------------

/// One column of a relation carried by a logical WAL change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalColumn {
    /// Column name.
    pub name: String,
    /// PostgreSQL type OID.
    pub type_oid: u32,
}

/// The row operation of a logical WAL change.
#[derive(Clone, Debug, PartialEq)]
pub enum LogicalChangeKind {
    /// A new row.
    Insert {
        /// Stored tuple values.
        tuple: Vec<Datum>,
    },
    /// An updated row.
    Update {
        /// Previous tuple values, when known.
        old: Option<Vec<Datum>>,
        /// New tuple values.
        new: Vec<Datum>,
    },
    /// A deleted row.
    Delete {
        /// Deleted tuple values.
        tuple: Vec<Datum>,
    },
}

/// One row change written to the cluster WAL for logical decoding.
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalChangeRecord {
    /// Relation OID.
    pub relation_id: u32,
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub relation: String,
    /// Relation columns.
    pub columns: Vec<LogicalColumn>,
    /// Block of the old tuple version.
    pub old_block: Option<u32>,
    /// Line pointer of the old tuple version.
    pub old_offset: Option<u16>,
    /// Block of the new (or deleted) tuple version.
    pub block: u32,
    /// Line pointer of the new (or deleted) tuple version.
    pub offset: u16,
    /// Row operation.
    pub kind: LogicalChangeKind,
}

fn logical_wal_record(record: &LogicalRecord) -> Result<WalRecord, FuncError> {
    record
        .to_wal_record()
        .map_err(|error| pg_error("22023", error.to_string()))
}

/// Writes one committed transaction with its row changes to the cluster WAL.
///
/// Returns the end LSN of the transaction's commit record, or `None` when
/// there are no changes.
///
/// # Errors
///
/// Propagates WAL, tuple encoding and logical record encoding errors.
pub fn append_logical_transaction(
    xid: u32,
    commit_time: i64,
    changes: &[LogicalChangeRecord],
) -> Result<Option<Lsn>, FuncError> {
    if changes.is_empty() {
        return Ok(None);
    }
    let _guard = lock_wal();
    let mut writer = open_wal_writer()?;
    let begin = logical_wal_record(&LogicalRecord::Begin { xid, commit_time })?;
    writer.append_record(&begin).map_err(wal_error)?;
    let mut current_relation: Option<u32> = None;
    for change in changes {
        if current_relation != Some(change.relation_id) {
            let relation = RelationInfo {
                relation_id: change.relation_id,
                namespace: change.schema.clone(),
                name: change.relation.clone(),
                replica_identity: b'd',
                columns: change
                    .columns
                    .iter()
                    .map(|column| ColumnInfo {
                        name: column.name.clone(),
                        type_oid: column.type_oid,
                        type_modifier: -1,
                        flags: 0,
                    })
                    .collect(),
            };
            let record = logical_wal_record(&LogicalRecord::Relation(relation))?;
            writer.append_record(&record).map_err(wal_error)?;
            current_relation = Some(change.relation_id);
        }
        let header = HeapTupleHeader::new(TransactionId::from_u32(xid), CommandId::from_u32(0));
        let heap_record = match &change.kind {
            LogicalChangeKind::Insert { tuple } => {
                let encoded = encode_tuple(&header, tuple).map_err(|error| {
                    pg_error("XX000", format!("logical tuple encoding error: {error}"))
                })?;
                HeapRecord::insert(change.block, change.offset, xid, encoded)
            }
            LogicalChangeKind::Update { new, .. } => {
                let encoded = encode_tuple(&header, new).map_err(|error| {
                    pg_error("XX000", format!("logical tuple encoding error: {error}"))
                })?;
                let mut record = HeapRecord::update_hot(
                    change.old_block.unwrap_or(change.block),
                    change.old_offset.unwrap_or(change.offset),
                    change.offset,
                    u16::MAX,
                    xid,
                    0,
                    encoded,
                );
                record.new_block = change.block;
                record.new_offset = change.offset;
                record
            }
            LogicalChangeKind::Delete { .. } => HeapRecord::mark_deleted(
                change.old_block.unwrap_or(change.block),
                change.old_offset.unwrap_or(change.offset),
                xid,
                xid,
                0,
            ),
        };
        let payload = heap_record
            .encode()
            .map_err(|error| pg_error("XX000", format!("logical tuple encoding error: {error}")))?;
        let record = WalRecord::new(Lsn::ZERO, xid, HEAP_RMID, heap_record.info(), payload);
        writer.append_record(&record).map_err(wal_error)?;
    }
    let commit_lsn = writer.write_lsn();
    let placeholder = logical_wal_record(&LogicalRecord::Commit {
        xid,
        commit_lsn,
        end_lsn: Lsn::ZERO,
        commit_time,
    })?;
    let end_lsn = Lsn::new(commit_lsn.as_u64() + placeholder.total_len() as u64);
    let commit = logical_wal_record(&LogicalRecord::Commit {
        xid,
        commit_lsn,
        end_lsn,
        commit_time,
    })?;
    writer.append_record(&commit).map_err(wal_error)?;
    writer.flush().map_err(wal_error)?;
    Ok(Some(end_lsn))
}

// -- Logical decoding slot functions ---------------------------------------

/// Output options accepted by the logical slot functions.
#[derive(Clone, Copy, Debug)]
struct SlotDecodeOptions {
    include_xids: bool,
    include_timestamp: bool,
    skip_empty_xacts: bool,
}

impl Default for SlotDecodeOptions {
    fn default() -> Self {
        Self {
            include_xids: true,
            include_timestamp: false,
            skip_empty_xacts: false,
        }
    }
}

fn parse_bool_option(name: &str, value: &str) -> Result<bool, FuncError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "y" | "on" | "1" => Ok(true),
        "false" | "f" | "no" | "n" | "off" | "0" => Ok(false),
        _ => Err(pg_error(
            "22023",
            format!("could not parse value \"{value}\" for parameter \"{name}\""),
        )),
    }
}

fn parse_slot_options(args: &[Datum]) -> Result<SlotDecodeOptions, FuncError> {
    if args.len() == 1 && matches!(args[0], Datum::Null) {
        return Err(pg_error("22004", "options array must not be null"));
    }
    let mut items: Vec<String> = Vec::new();
    for arg in args {
        match arg {
            Datum::Null => {
                return Err(pg_error("0A000", "array must not contain nulls"));
            }
            Datum::Text(value) => items.push(value.clone()),
            Datum::Array(values) => {
                for value in values {
                    match value {
                        Datum::Text(text) => items.push(text.clone()),
                        Datum::Null => {
                            return Err(pg_error("0A000", "array must not contain nulls"));
                        }
                        other => items.push(other.to_string()),
                    }
                }
            }
            other => items.push(other.to_string()),
        }
    }
    if items.len() % 2 != 0 {
        return Err(pg_error("0A000", "array must have even number of elements"));
    }
    let mut options = SlotDecodeOptions::default();
    for pair in items.chunks_exact(2) {
        match pair[0].as_str() {
            "include-xids" => {
                options.include_xids = parse_bool_option(&pair[0], &pair[1])?;
            }
            "include-timestamp" => {
                options.include_timestamp = parse_bool_option(&pair[0], &pair[1])?;
            }
            "skip-empty-xacts" => {
                options.skip_empty_xacts = parse_bool_option(&pair[0], &pair[1])?;
            }
            _ => {}
        }
    }
    Ok(options)
}

fn quote_identifier(name: &str) -> String {
    let mut chars = name.chars();
    let simple_start = chars
        .next()
        .is_some_and(|character| character.is_ascii_lowercase() || character == '_');
    let simple = simple_start
        && chars.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '_'
                || character == '$'
        });
    if simple {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn relation_display_name(relation: Option<&RelationInfo>, relation_id: u32) -> (String, String) {
    match relation {
        Some(relation) => (relation.namespace.clone(), relation.name.clone()),
        None => ("public".to_owned(), format!("relation_{relation_id}")),
    }
}

fn column_type_oid(relation: Option<&RelationInfo>, index: usize, name: &str) -> u32 {
    let Some(relation) = relation else {
        return OID_TEXT;
    };
    relation
        .columns
        .get(index)
        .map(|column| column.type_oid)
        .or_else(|| {
            relation
                .column_index(name)
                .and_then(|index| relation.columns.get(index))
                .map(|column| column.type_oid)
        })
        .unwrap_or(OID_TEXT)
}

fn format_literal(value: Option<&str>, type_oid: u32) -> String {
    let Some(value) = value else {
        return "null".to_owned();
    };
    match type_oid {
        OID_BOOL => {
            if value == "t" || value.eq_ignore_ascii_case("true") {
                "true".to_owned()
            } else {
                "false".to_owned()
            }
        }
        rusty_types::oid::OID_INT2
        | OID_INT4
        | rusty_types::oid::OID_INT8
        | rusty_types::oid::OID_OID
        | rusty_types::oid::OID_FLOAT4
        | rusty_types::oid::OID_FLOAT8
        | rusty_types::oid::OID_NUMERIC => value.to_owned(),
        rusty_types::oid::OID_BIT | rusty_types::oid::OID_VARBIT => format!("B'{value}'"),
        _ => format!("'{}'", value.replace('\'', "''")),
    }
}

fn format_tuple(
    relation: Option<&RelationInfo>,
    tuple: &[ColumnValue],
    skip_nulls: bool,
) -> String {
    let mut out = String::new();
    for (index, column) in tuple.iter().enumerate() {
        if skip_nulls && column.value.is_none() {
            continue;
        }
        let type_oid = column_type_oid(relation, index, &column.name);
        out.push(' ');
        out.push_str(&quote_identifier(&column.name));
        out.push('[');
        out.push_str(type_name(type_oid));
        out.push_str("]:");
        out.push_str(&format_literal(column.value.as_deref(), type_oid));
    }
    out
}

fn format_change(
    relations: &rusty_replication::logical_decoder::RelationCache,
    change: &Change,
    transactional: bool,
) -> String {
    match change {
        Change::Insert { relation_id, tuple } => {
            let relation = relations.get(*relation_id);
            let (schema, name) = relation_display_name(relation, *relation_id);
            format!(
                "table {}.{}: INSERT:{}",
                quote_identifier(&schema),
                quote_identifier(&name),
                format_tuple(relation, tuple, false)
            )
        }
        Change::Update {
            relation_id,
            old,
            new,
        } => {
            let relation = relations.get(*relation_id);
            let (schema, name) = relation_display_name(relation, *relation_id);
            let prefix = format!(
                "table {}.{}: UPDATE:",
                quote_identifier(&schema),
                quote_identifier(&name)
            );
            match old {
                Some(old) => format!(
                    "{prefix} old-key:{} new-tuple:{}",
                    format_tuple(relation, old, true),
                    format_tuple(relation, new, false)
                ),
                None => format!("{prefix}{}", format_tuple(relation, new, false)),
            }
        }
        Change::Delete { relation_id, old } => {
            let relation = relations.get(*relation_id);
            let (schema, name) = relation_display_name(relation, *relation_id);
            let prefix = format!(
                "table {}.{}: DELETE:",
                quote_identifier(&schema),
                quote_identifier(&name)
            );
            if old.is_empty() {
                format!("{prefix} (no-tuple-data)")
            } else {
                format!("{prefix}{}", format_tuple(relation, old, true))
            }
        }
        Change::Truncate { relation_ids } => {
            let names: Vec<String> = relation_ids
                .iter()
                .map(|relation_id| {
                    let relation = relations.get(*relation_id);
                    let (schema, name) = relation_display_name(relation, *relation_id);
                    format!("{}.{}", quote_identifier(&schema), quote_identifier(&name))
                })
                .collect();
            format!("table {}: TRUNCATE: (no-flags)", names.join(", "))
        }
        Change::Message { prefix, content } => format!(
            "message: transactional: {} prefix: {prefix}, sz: {} content:{}",
            u8::from(transactional),
            content.len(),
            String::from_utf8_lossy(content)
        ),
    }
}

fn logical_change_row(lsn: Lsn, xid: u32, data: &str, binary: bool) -> Datum {
    let data = if binary {
        Datum::Bytea(data.as_bytes().to_vec())
    } else {
        Datum::Text(data.to_owned())
    };
    crate::introspection::composite_row(&[
        Datum::PgLsn(PgLsn(lsn.as_u64())),
        Datum::Xid(Xid(xid)),
        data,
    ])
}

fn append_transaction_rows(
    decoder: &LogicalDecoder,
    transaction: &rusty_replication::logical_decoder::Transaction,
    options: &SlotDecodeOptions,
    binary: bool,
    rows: &mut Vec<Datum>,
) {
    let xid = transaction.xid;
    let lsn = if transaction.commit_lsn != Lsn::ZERO {
        transaction.commit_lsn
    } else {
        transaction.end_lsn
    };
    if xid == 0 {
        for change in &transaction.changes {
            let data = format_change(decoder.relations(), change, false);
            rows.push(logical_change_row(lsn, xid, &data, binary));
        }
        return;
    }
    if options.skip_empty_xacts && transaction.changes.is_empty() {
        return;
    }
    let begin_lsn = if transaction.begin_lsn != Lsn::ZERO {
        transaction.begin_lsn
    } else {
        lsn
    };
    let begin = if options.include_xids {
        format!("BEGIN {xid}")
    } else {
        "BEGIN".to_owned()
    };
    rows.push(logical_change_row(begin_lsn, xid, &begin, binary));
    for change in &transaction.changes {
        let data = format_change(decoder.relations(), change, true);
        rows.push(logical_change_row(lsn, xid, &data, binary));
    }
    let mut commit = if options.include_xids {
        format!("COMMIT {xid}")
    } else {
        "COMMIT".to_owned()
    };
    if options.include_timestamp && transaction.commit_time != 0 {
        let timestamp = rusty_types::datetime::TimestampTz::from_micros(transaction.commit_time);
        commit.push_str(&format!(" (at {timestamp})"));
    }
    rows.push(logical_change_row(lsn, xid, &commit, binary));
}

fn advance_logical_confirmed_flush(name: &str, temporary: bool, lsn: Lsn) -> Result<(), FuncError> {
    if temporary {
        let key = current_session_key();
        let mut table = temporary_slot_table();
        if let Some(slot) = table.get_mut(&key).and_then(|slots| slots.get_mut(name))
            && lsn > slot.confirmed_flush_lsn
        {
            slot.confirmed_flush_lsn = lsn;
        }
        return Ok(());
    }
    slot_store()
        .advance_confirmed_flush(name, lsn)
        .map_err(slot_error)?;
    Ok(())
}

fn optional_lsn_arg(args: &[Datum], index: usize) -> Result<Option<Lsn>, FuncError> {
    match args.get(index) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::PgLsn(value)) => Ok((value.0 != 0).then(|| Lsn::new(value.0))),
        Some(Datum::Text(value)) => {
            let lsn = PgLsn::parse(value).map_err(|_| {
                FuncError::InvalidTextRepresentation(format!(
                    "invalid input syntax for type pg_lsn: \"{value}\""
                ))
            })?;
            Ok((lsn.0 != 0).then(|| Lsn::new(lsn.0)))
        }
        other => Err(pg_error(
            "22023",
            format!(
                "expected pg_lsn, got {}",
                other.map(Datum::type_name).unwrap_or("missing")
            ),
        )),
    }
}

fn optional_limit_arg(args: &[Datum], index: usize) -> Result<Option<i32>, FuncError> {
    match args.get(index) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::Int4(0)) => Ok(None),
        Some(Datum::Int4(value)) => Ok(Some(*value)),
        other => Err(pg_error(
            "22023",
            format!(
                "expected integer, got {}",
                other.map(Datum::type_name).unwrap_or("missing")
            ),
        )),
    }
}

fn decoder_error(error: ReplicationError) -> FuncError {
    match error {
        ReplicationError::InvalidLsn(lsn) => {
            pg_error("55000", format!("invalid log sequence number {lsn}"))
        }
        ReplicationError::Config(reason) => pg_error("22023", reason),
        other => pg_error("XX000", format!("logical decoding error: {other}")),
    }
}

/// Shared implementation of `pg_logical_slot_{get,peek}{,_binary}_changes`.
fn logical_slot_changes(args: &[Datum], confirm: bool, binary: bool) -> Result<Datum, FuncError> {
    let slot_name = match args.first() {
        Some(Datum::Text(value)) => value.clone(),
        Some(Datum::Null) | None => {
            return Err(pg_error("22004", "slot name must not be null"));
        }
        other => {
            return Err(pg_error(
                "22023",
                format!(
                    "expected name, got {}",
                    other.map(Datum::type_name).unwrap_or("missing")
                ),
            ));
        }
    };
    let upto_lsn = optional_lsn_arg(args, 1)?;
    let upto_nchanges = optional_limit_arg(args, 2)?;
    let options = parse_slot_options(args.get(3..).unwrap_or(&[]))?;

    let _guard = lock_slots();
    let Some((slot, temporary)) = find_slot(&slot_name)? else {
        return Err(missing_slot_error(&slot_name));
    };
    if slot.kind != SlotKind::Logical {
        return Err(pg_error(
            "55000",
            format!("replication slot \"{slot_name}\" is not a logical slot"),
        ));
    }
    if let Some(slot_database) = &slot.database
        && !slot_database.is_empty()
        && let Some(context) = session_context()
        && !context.database.is_empty()
        && *slot_database != context.database
    {
        return Err(pg_error(
            "55000",
            format!("replication slot \"{slot_name}\" was not created in this database"),
        ));
    }

    let end_of_wal = current_wal_lsn()?;
    let start_lsn = if slot.restart_lsn != Lsn::ZERO {
        slot.restart_lsn
    } else {
        slot.confirmed_flush_lsn
    };
    if start_lsn >= end_of_wal {
        return Ok(Datum::Array(Vec::new()));
    }
    let Some(wal_dir) = wal_directory() else {
        return Err(pg_error("55000", "data directory is not available"));
    };
    let mut reader = match WalReader::open(&wal_dir, TimelineId::FIRST, WAL_SEGMENT_SIZE, start_lsn)
    {
        Ok(reader) => reader,
        Err(rusty_wal::WalError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Datum::Array(Vec::new()));
        }
        Err(error) => return Err(wal_error(error)),
    };

    let mut decoder = LogicalDecoder::new();
    let mut rows: Vec<Datum> = Vec::new();
    let mut last_decoded = Lsn::ZERO;
    loop {
        let position = reader.position();
        if position >= end_of_wal {
            break;
        }
        if let Some(limit) = upto_lsn
            && position >= limit
        {
            break;
        }
        let Some(record) = reader.next_record().map_err(wal_error)? else {
            break;
        };
        decoder.process(&record).map_err(decoder_error)?;
        last_decoded = reader.position();
        for transaction in decoder.take_completed() {
            if transaction.end_lsn <= slot.confirmed_flush_lsn {
                continue;
            }
            append_transaction_rows(&decoder, &transaction, &options, binary, &mut rows);
        }
        if let Some(limit) = upto_nchanges
            && rows.len() as i64 >= i64::from(limit)
        {
            break;
        }
        if let Some(limit) = upto_lsn
            && reader.position() >= limit
        {
            break;
        }
    }

    if confirm && last_decoded > slot.confirmed_flush_lsn {
        advance_logical_confirmed_flush(&slot_name, temporary, last_decoded)?;
    }
    Ok(Datum::Array(rows))
}

/// `pg_logical_slot_get_changes(slot_name, upto_lsn, upto_nchanges, options...)`.
fn pg_logical_slot_get_changes(args: &[Datum]) -> Result<Datum, FuncError> {
    logical_slot_changes(args, true, false)
}

/// `pg_logical_slot_peek_changes(slot_name, upto_lsn, upto_nchanges, options...)`.
fn pg_logical_slot_peek_changes(args: &[Datum]) -> Result<Datum, FuncError> {
    logical_slot_changes(args, false, false)
}

/// `pg_logical_slot_get_binary_changes(slot_name, upto_lsn, upto_nchanges,
/// options...)`.
fn pg_logical_slot_get_binary_changes(args: &[Datum]) -> Result<Datum, FuncError> {
    logical_slot_changes(args, true, true)
}

/// `pg_logical_slot_peek_binary_changes(slot_name, upto_lsn, upto_nchanges,
/// options...)`.
fn pg_logical_slot_peek_binary_changes(args: &[Datum]) -> Result<Datum, FuncError> {
    logical_slot_changes(args, false, true)
}

/// `pg_get_publication_tables(pubname)`.
fn pg_get_publication_tables(args: &[Datum]) -> Result<Datum, FuncError> {
    let pubname = text_arg(args, 0)?;
    let Some(provider) = publication_tables_provider() else {
        return Ok(Datum::Array(Vec::new()));
    };
    let Some(rows) = provider(pubname) else {
        return Err(pg_error(
            "42704",
            format!("publication \"{pubname}\" does not exist"),
        ));
    };
    let rows = rows
        .into_iter()
        .map(|row| {
            crate::introspection::composite_row(&[
                Datum::Text(row.pubname),
                Datum::Text(row.schemaname),
                Datum::Text(row.tablename),
            ])
        })
        .collect();
    Ok(Datum::Array(rows))
}

/// Registers one scalar function with an explicit volatility and strictness.
fn register_function(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    volatility: Volatility,
    strict: bool,
    function: crate::function::ScalarFn,
) -> Result<(), FuncError> {
    registry.register_builtin(
        name,
        args,
        ret,
        FunctionKind::Scalar,
        volatility,
        strict,
        Implementation::Scalar(function),
    )?;
    Ok(())
}

/// Registers the replication slot and publication functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for args in [ARG_TEXT, ARG_NAME_BOOL, ARG_NAME_BOOL_BOOL] {
        register_function(
            registry,
            "pg_create_physical_replication_slot",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            true,
            pg_create_physical_replication_slot,
        )?;
    }
    for args in [ARG_TEXT_TEXT, ARG_TEXT_TEXT_BOOL, ARG_TEXT_TEXT_BOOL_BOOL] {
        register_function(
            registry,
            "pg_create_logical_replication_slot",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            true,
            pg_create_logical_replication_slot,
        )?;
    }
    for args in [ARG_TEXT_TEXT, ARG_TEXT_TEXT_BOOL] {
        register_function(
            registry,
            "pg_copy_physical_replication_slot",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            true,
            pg_copy_physical_replication_slot,
        )?;
    }
    for args in [ARG_TEXT_TEXT, ARG_TEXT_TEXT_BOOL] {
        register_function(
            registry,
            "pg_copy_logical_replication_slot",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            true,
            pg_copy_logical_replication_slot,
        )?;
    }
    register_function(
        registry,
        "pg_copy_logical_replication_slot",
        ARG_TEXT_TEXT_BOOL_TEXT,
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_copy_logical_replication_slot,
    )?;
    register_function(
        registry,
        "pg_drop_replication_slot",
        ARG_TEXT,
        OID_VOID,
        Volatility::Volatile,
        true,
        pg_drop_replication_slot,
    )?;
    register_function(
        registry,
        "pg_replication_slot_advance",
        ARG_TEXT_PG_LSN,
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_replication_slot_advance,
    )?;
    register_function(
        registry,
        "pg_logical_emit_message",
        ARG_BOOL_TEXT_TEXT,
        OID_PG_LSN,
        Volatility::Volatile,
        true,
        pg_logical_emit_message_text,
    )?;
    register_function(
        registry,
        "pg_logical_emit_message",
        ARG_BOOL_TEXT_BYTEA,
        OID_PG_LSN,
        Volatility::Volatile,
        true,
        pg_logical_emit_message_bytea,
    )?;
    register_function(
        registry,
        "pg_get_replication_slots",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Stable,
        true,
        pg_get_replication_slots,
    )?;
    register_function(
        registry,
        "pg_get_publication_tables",
        ARG_TEXT,
        OID_TEXT_ARRAY,
        Volatility::Stable,
        true,
        pg_get_publication_tables,
    )?;
    const SLOT_CHANGE_ARGS: [&[u32]; 4] = [
        &[OID_TEXT],
        &[OID_TEXT, OID_PG_LSN],
        &[OID_TEXT, OID_PG_LSN, OID_INT4],
        &[OID_TEXT, OID_PG_LSN, OID_INT4, OID_ANY],
    ];
    for (name, function) in [
        (
            "pg_logical_slot_get_changes",
            pg_logical_slot_get_changes as crate::function::ScalarFn,
        ),
        ("pg_logical_slot_peek_changes", pg_logical_slot_peek_changes),
        (
            "pg_logical_slot_get_binary_changes",
            pg_logical_slot_get_binary_changes,
        ),
        (
            "pg_logical_slot_peek_binary_changes",
            pg_logical_slot_peek_binary_changes,
        ),
    ] {
        for args in SLOT_CHANGE_ARGS {
            register_function(
                registry,
                name,
                args,
                OID_TEXT_ARRAY,
                Volatility::Volatile,
                false,
                function,
            )?;
        }
    }
    Ok(())
}
