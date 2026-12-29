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

use rusty_replication::error::ReplicationError;
use rusty_replication::introspection::{
    ReplicationSlotRow, SlotType, WalRetention, replication_slot_row, replication_slot_rows,
};
use rusty_replication::logical_decoder::LogicalRecord;
use rusty_replication::slot::{
    MAX_SLOT_NAME_LEN, ReplicationSlot, SlotKind, SlotStore, is_valid_slot_name,
};
use rusty_types::catalog::PgLsn;
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_BYTEA, OID_PG_LSN, OID_TEXT, OID_VOID};
use rusty_wal::{Lsn, WalConfig, WalWriter};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::Registry;
use crate::session_context::{data_directory, session_context};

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
fn current_wal_lsn() -> Result<Lsn, FuncError> {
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

/// Appends one logical decoding message record and returns its end LSN.
fn emit_message(prefix: &str, content: Vec<u8>) -> Result<Lsn, FuncError> {
    let _guard = lock_wal();
    let mut writer = open_wal_writer()?;
    let record = LogicalRecord::Message {
        xid: 0,
        prefix: prefix.to_owned(),
        content,
    }
    .to_wal_record()
    .map_err(|error| pg_error("22023", error.to_string()))?;
    writer.append_record(&record).map_err(wal_error)?;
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
    Ok(())
}
