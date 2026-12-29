//! Replication origin SQL functions and view rows.
//!
//! Origins are persisted with [`OriginCatalog`] in the cluster's
//! `pg_replication_origin` directory. Session setup state is kept per
//! `(data directory, backend pid)` so concurrent connections are isolated,
//! and is discarded when a session ends.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};

use rusty_replication::error::ReplicationError;
use rusty_replication::origin::{MAX_ORIGIN_NAME_LEN, OriginCatalog, ReplicationOrigin};
use rusty_types::catalog::PgLsn;
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_OID, OID_PG_LSN, OID_TEXT, OID_TEXT_ARRAY, OID_TIMESTAMPTZ, OID_VOID,
};
use rusty_wal::Lsn;

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, ScalarFn, Volatility};
use crate::registry::Registry;
use crate::session_context::{data_directory, session_context};

/// Directory, inside the data directory, that holds persisted origins.
pub const ORIGIN_DIR_NAME: &str = "pg_replication_origin";

/// Largest origin identifier PostgreSQL allocates (`PG_UINT16_MAX - 1`).
const MAX_ORIGIN_ID: u32 = 65_534;

/// Serializes reads and mutations of the origin catalog.
static ORIGIN_LOCK: Mutex<()> = Mutex::new(());

/// Per-session replication origin state keyed by `(data directory, backend pid)`.
static ORIGIN_SESSIONS: OnceLock<Mutex<BTreeMap<(String, i32), OriginSessionState>>> =
    OnceLock::new();

type OriginSessionTable = BTreeMap<(String, i32), OriginSessionState>;

#[derive(Clone, Debug, Default)]
struct OriginSessionState {
    active: Option<String>,
    xact_lsn: Option<Lsn>,
    xact_timestamp: Option<i64>,
}

fn lock_origins() -> MutexGuard<'static, ()> {
    ORIGIN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn sessions() -> &'static Mutex<OriginSessionTable> {
    ORIGIN_SESSIONS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn lock_sessions() -> MutexGuard<'static, OriginSessionTable> {
    sessions()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn current_session_key() -> (String, i32) {
    (
        data_directory().unwrap_or_default(),
        session_context()
            .map(|context| context.backend_pid)
            .unwrap_or(0),
    )
}

fn origin_catalog() -> OriginCatalog {
    let directory = data_directory().unwrap_or_else(|| ".".to_owned());
    OriginCatalog::new(Path::new(&directory).join(ORIGIN_DIR_NAME))
}

fn pg_error(sqlstate: &'static str, message: impl Into<String>) -> FuncError {
    FuncError::Runtime {
        sqlstate,
        message: message.into(),
    }
}

fn missing_origin_error(name: &str) -> FuncError {
    pg_error(
        "42704",
        format!("replication origin \"{name}\" does not exist"),
    )
}

fn duplicate_origin_error(name: &str) -> FuncError {
    pg_error(
        "42710",
        format!("replication origin with name \"{name}\" already exists"),
    )
}

fn origin_error(error: ReplicationError) -> FuncError {
    match error {
        ReplicationError::OriginNotFound(name) => missing_origin_error(&name),
        ReplicationError::OriginExists(name) => duplicate_origin_error(&name),
        ReplicationError::InvalidName(name) => pg_error(
            "54000",
            format!("replication origin name \"{name}\" is invalid"),
        ),
        ReplicationError::InvalidLsn(lsn) => {
            pg_error("55000", format!("invalid replication origin LSN {lsn}"))
        }
        ReplicationError::Config(reason) => pg_error("22023", reason),
        other => pg_error("XX000", other.to_string()),
    }
}

fn text_arg(args: &[Datum], index: usize) -> Result<String, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value.clone()),
        Some(Datum::Null) | None => Err(pg_error("22004", "null argument is not allowed")),
        other => Err(pg_error(
            "22023",
            format!(
                "expected text, got {}",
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
        Some(Datum::Null) | None => Err(pg_error("22004", "null argument is not allowed")),
        other => Err(pg_error(
            "22023",
            format!(
                "expected pg_lsn, got {}",
                other.map(Datum::type_name).unwrap_or("missing")
            ),
        )),
    }
}

fn bool_arg(args: &[Datum], index: usize) -> Result<bool, FuncError> {
    match args.get(index) {
        Some(Datum::Bool(value)) => Ok(*value),
        Some(Datum::Null) | None => Err(pg_error("22004", "null argument is not allowed")),
        other => Err(pg_error(
            "22023",
            format!(
                "expected boolean, got {}",
                other.map(Datum::type_name).unwrap_or("missing")
            ),
        )),
    }
}

fn check_origin_name(name: &str) -> Result<(), FuncError> {
    if name.is_empty() {
        return Err(pg_error("22023", "replication origin name cannot be empty"));
    }
    if name.len() > MAX_ORIGIN_NAME_LEN {
        return Err(pg_error("54000", "replication origin name is too long"));
    }
    let lowered = name.to_ascii_lowercase();
    if lowered == "any" || lowered == "none" || name.starts_with("pg_") {
        return Err(pg_error(
            "42939",
            format!("replication origin name \"{name}\" is reserved"),
        ));
    }
    Ok(())
}

fn find_origin(origins: &[ReplicationOrigin], name: &str) -> Result<ReplicationOrigin, FuncError> {
    origins
        .iter()
        .find(|origin| origin.name == name)
        .cloned()
        .ok_or_else(|| missing_origin_error(name))
}

fn load_origins() -> Result<Vec<ReplicationOrigin>, FuncError> {
    origin_catalog().list().map_err(origin_error)
}

// -- Catalog mutations -----------------------------------------------------

/// `pg_replication_origin_create(node_name)`.
fn pg_replication_origin_create(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    check_origin_name(&name)?;
    let _guard = lock_origins();
    let catalog = origin_catalog();
    let origins = catalog.list().map_err(origin_error)?;
    if origins.iter().any(|origin| origin.name == name) {
        return Err(duplicate_origin_error(&name));
    }
    let oid = (1..=MAX_ORIGIN_ID)
        .find(|candidate| !origins.iter().any(|origin| origin.oid == *candidate))
        .ok_or_else(|| pg_error("54000", "could not find free replication origin ID"))?;
    let created = catalog.create(&name, oid).map_err(origin_error)?;
    Ok(Datum::Oid(created.oid))
}

/// `pg_replication_origin_drop(node_name)`.
fn pg_replication_origin_drop(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let _guard = lock_origins();
    let origins = load_origins()?;
    let origin = find_origin(&origins, &name)?;
    {
        let sessions = lock_sessions();
        let data_dir = data_directory().unwrap_or_default();
        if let Some(((_, pid), _)) = sessions.iter().find(|((dir, _), state)| {
            *dir == data_dir && state.active.as_deref() == Some(name.as_str())
        }) {
            return Err(pg_error(
                "55006",
                format!(
                    "could not drop replication origin with ID {}, in use by PID {}",
                    origin.oid, pid
                ),
            ));
        }
    }
    origin_catalog().drop_origin(&name).map_err(origin_error)?;
    Ok(Datum::Null)
}

/// `pg_replication_origin_oid(node_name)`.
fn pg_replication_origin_oid(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let _guard = lock_origins();
    let origins = load_origins()?;
    Ok(origins
        .iter()
        .find(|origin| origin.name == name)
        .map_or(Datum::Null, |origin| Datum::Oid(origin.oid)))
}

/// `pg_replication_origin_advance(node_name, pos)`.
fn pg_replication_origin_advance(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let position = lsn_arg(args, 1)?;
    let _guard = lock_origins();
    let catalog = origin_catalog();
    let mut origins = catalog.list().map_err(origin_error)?;
    let origin = origins
        .iter_mut()
        .find(|origin| origin.name == name)
        .ok_or_else(|| missing_origin_error(&name))?;
    origin.remote_lsn = position;
    catalog.save_all(&origins).map_err(origin_error)?;
    Ok(Datum::Null)
}

/// `pg_replication_origin_progress(node_name, flush)`.
fn pg_replication_origin_progress(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let _flush = bool_arg(args, 1)?;
    let _guard = lock_origins();
    let origins = load_origins()?;
    let origin = find_origin(&origins, &name)?;
    if origin.remote_lsn == Lsn::ZERO {
        return Ok(Datum::Null);
    }
    Ok(Datum::PgLsn(PgLsn(origin.remote_lsn.as_u64())))
}

// -- Session functions -----------------------------------------------------

/// `pg_replication_origin_session_setup(node_name)`.
fn pg_replication_origin_session_setup(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let _guard = lock_origins();
    let origins = load_origins()?;
    let origin = find_origin(&origins, &name)?;
    let key = current_session_key();
    let mut table = lock_sessions();
    if table
        .get(&key)
        .and_then(|state| state.active.as_ref())
        .is_some()
    {
        return Err(pg_error(
            "55000",
            "cannot setup replication origin when one is already setup",
        ));
    }
    if let Some(((_, pid), _)) = table
        .iter()
        .find(|((dir, _), state)| *dir == key.0 && state.active.as_deref() == Some(name.as_str()))
    {
        return Err(pg_error(
            "55006",
            format!(
                "replication origin with ID {} is already active for PID {}",
                origin.oid, pid
            ),
        ));
    }
    table.insert(
        key,
        OriginSessionState {
            active: Some(name),
            xact_lsn: None,
            xact_timestamp: None,
        },
    );
    Ok(Datum::Null)
}

/// `pg_replication_origin_session_reset()`.
fn pg_replication_origin_session_reset(_: &[Datum]) -> Result<Datum, FuncError> {
    let key = current_session_key();
    let mut table = lock_sessions();
    let has_active = table
        .get(&key)
        .and_then(|state| state.active.as_ref())
        .is_some();
    if !has_active {
        return Err(pg_error("55000", "no replication origin is configured"));
    }
    table.remove(&key);
    Ok(Datum::Null)
}

/// `pg_replication_origin_session_is_setup()`.
fn pg_replication_origin_session_is_setup(_: &[Datum]) -> Result<Datum, FuncError> {
    let key = current_session_key();
    let table = lock_sessions();
    Ok(Datum::Bool(
        table
            .get(&key)
            .and_then(|state| state.active.as_ref())
            .is_some(),
    ))
}

/// `pg_replication_origin_session_progress(flush)`.
fn pg_replication_origin_session_progress(args: &[Datum]) -> Result<Datum, FuncError> {
    let _flush = bool_arg(args, 0)?;
    let key = current_session_key();
    let active = {
        let table = lock_sessions();
        table
            .get(&key)
            .and_then(|state| state.active.clone())
            .ok_or_else(|| pg_error("55000", "no replication origin is configured"))?
    };
    let _guard = lock_origins();
    let origins = load_origins()?;
    let origin = find_origin(&origins, &active)?;
    if origin.remote_lsn == Lsn::ZERO {
        return Ok(Datum::Null);
    }
    Ok(Datum::PgLsn(PgLsn(origin.remote_lsn.as_u64())))
}

/// `pg_replication_origin_xact_setup(origin_lsn, origin_timestamp)`.
fn pg_replication_origin_xact_setup(args: &[Datum]) -> Result<Datum, FuncError> {
    let origin_lsn = lsn_arg(args, 0)?;
    match args.get(1) {
        Some(Datum::TimestampTz(timestamp)) => {
            let key = current_session_key();
            let mut table = lock_sessions();
            let state = table
                .get_mut(&key)
                .filter(|state| state.active.is_some())
                .ok_or_else(|| pg_error("55000", "no replication origin is configured"))?;
            state.xact_lsn = Some(origin_lsn);
            state.xact_timestamp = Some(timestamp.micros());
            Ok(Datum::Null)
        }
        Some(Datum::Null) | None => Err(pg_error("22004", "null argument is not allowed")),
        other => Err(pg_error(
            "22023",
            format!(
                "expected timestamp with time zone, got {}",
                other.map(Datum::type_name).unwrap_or("missing")
            ),
        )),
    }
}

/// `pg_replication_origin_xact_reset()`.
fn pg_replication_origin_xact_reset(_: &[Datum]) -> Result<Datum, FuncError> {
    let key = current_session_key();
    let mut table = lock_sessions();
    if let Some(state) = table.get_mut(&key) {
        state.xact_lsn = None;
        state.xact_timestamp = None;
        if state.active.is_none() {
            table.remove(&key);
        }
    }
    Ok(Datum::Null)
}

// -- Status rows -----------------------------------------------------------

/// Rows of `pg_replication_origin` as `(roident, roname)`.
///
/// # Errors
///
/// Propagates origin catalog I/O and corruption errors.
pub fn origin_view_rows() -> Result<Vec<Vec<Datum>>, FuncError> {
    let _guard = lock_origins();
    let mut origins = load_origins()?;
    origins.sort_by_key(|origin| origin.oid);
    Ok(origins
        .into_iter()
        .map(|origin| vec![Datum::Oid(origin.oid), Datum::Text(origin.name)])
        .collect())
}

/// Rows of `pg_replication_origin_status` as
/// `(local_id, external_id, remote_lsn, local_lsn)`.
///
/// # Errors
///
/// Propagates origin catalog I/O and corruption errors.
pub fn origin_status_rows() -> Result<Vec<Vec<Datum>>, FuncError> {
    let _guard = lock_origins();
    let mut origins = load_origins()?;
    origins.sort_by_key(|origin| origin.oid);
    Ok(origins
        .into_iter()
        .map(|origin| {
            vec![
                Datum::Oid(origin.oid),
                Datum::Text(origin.name),
                Datum::PgLsn(PgLsn(origin.remote_lsn.as_u64())),
                Datum::PgLsn(PgLsn(origin.local_lsn.as_u64())),
            ]
        })
        .collect())
}

/// `pg_show_replication_origin_status()`.
fn pg_show_replication_origin_status(_: &[Datum]) -> Result<Datum, FuncError> {
    let rows = origin_status_rows()?
        .into_iter()
        .map(|row| crate::introspection::composite_row(&row))
        .collect();
    Ok(Datum::Array(rows))
}

/// Clears all replication origin session state for a disconnecting backend.
pub fn cleanup_origin_session(backend_pid: i32) {
    let directory = data_directory();
    let mut table = lock_sessions();
    match directory {
        Some(directory) => {
            table.retain(|(entry_dir, pid), _| *pid != backend_pid || *entry_dir != directory);
        }
        None => {
            table.retain(|(_, pid), _| *pid != backend_pid);
        }
    }
}

/// Applies a pending `pg_replication_origin_xact_setup()` progress update when
/// a transaction commits.
///
/// `local_lsn` is the commit's WAL position when one was produced; otherwise
/// the current cluster WAL position is used.
pub fn commit_origin_session(backend_pid: i32, _commit_time: i64, local_lsn: Option<Lsn>) {
    let key = (data_directory().unwrap_or_default(), backend_pid);
    let pending = {
        let mut table = lock_sessions();
        let Some(state) = table.get_mut(&key) else {
            return;
        };
        let Some(remote_lsn) = state.xact_lsn.take() else {
            return;
        };
        state.xact_timestamp = None;
        state.active.clone().map(|name| (name, remote_lsn))
    };
    let Some((name, remote_lsn)) = pending else {
        return;
    };
    let _guard = lock_origins();
    let catalog = origin_catalog();
    let mut origins = match catalog.list() {
        Ok(origins) => origins,
        Err(_) => return,
    };
    let Some(origin) = origins.iter_mut().find(|origin| origin.name == name) else {
        return;
    };
    let local = local_lsn
        .unwrap_or_else(|| crate::replication::current_wal_lsn().unwrap_or(origin.local_lsn));
    let changed = remote_lsn > origin.remote_lsn || local > origin.local_lsn;
    if remote_lsn > origin.remote_lsn {
        origin.remote_lsn = remote_lsn;
    }
    if local > origin.local_lsn {
        origin.local_lsn = local;
    }
    if changed {
        let _ = catalog.save_all(&origins);
    }
}

/// Discards a pending `pg_replication_origin_xact_setup()` update when a
/// transaction aborts.
pub fn abort_origin_session(backend_pid: i32) {
    let key = (data_directory().unwrap_or_default(), backend_pid);
    let mut table = lock_sessions();
    if let Some(state) = table.get_mut(&key) {
        state.xact_lsn = None;
        state.xact_timestamp = None;
    }
}

// -- Registration ----------------------------------------------------------

const ARG_TEXT: &[u32] = &[OID_TEXT];
const ARG_BOOL: &[u32] = &[OID_BOOL];
const ARG_NONE: &[u32] = &[];
const ARG_TEXT_PG_LSN: &[u32] = &[OID_TEXT, OID_PG_LSN];
const ARG_TEXT_BOOL: &[u32] = &[OID_TEXT, OID_BOOL];
const ARG_PG_LSN_TIMESTAMPTZ: &[u32] = &[OID_PG_LSN, OID_TIMESTAMPTZ];

fn register_function(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    function: ScalarFn,
) -> Result<(), FuncError> {
    registry.register_builtin(
        name,
        args,
        ret,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(function),
    )?;
    Ok(())
}

/// Registers the replication origin SQL functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    register_function(
        registry,
        "pg_replication_origin_create",
        ARG_TEXT,
        OID_OID,
        pg_replication_origin_create,
    )?;
    register_function(
        registry,
        "pg_replication_origin_drop",
        ARG_TEXT,
        OID_VOID,
        pg_replication_origin_drop,
    )?;
    register_function(
        registry,
        "pg_replication_origin_oid",
        ARG_TEXT,
        OID_OID,
        pg_replication_origin_oid,
    )?;
    register_function(
        registry,
        "pg_replication_origin_advance",
        ARG_TEXT_PG_LSN,
        OID_VOID,
        pg_replication_origin_advance,
    )?;
    register_function(
        registry,
        "pg_replication_origin_session_setup",
        ARG_TEXT,
        OID_VOID,
        pg_replication_origin_session_setup,
    )?;
    register_function(
        registry,
        "pg_replication_origin_session_reset",
        ARG_NONE,
        OID_VOID,
        pg_replication_origin_session_reset,
    )?;
    register_function(
        registry,
        "pg_replication_origin_session_is_setup",
        ARG_NONE,
        OID_BOOL,
        pg_replication_origin_session_is_setup,
    )?;
    register_function(
        registry,
        "pg_replication_origin_session_progress",
        ARG_BOOL,
        OID_PG_LSN,
        pg_replication_origin_session_progress,
    )?;
    register_function(
        registry,
        "pg_replication_origin_xact_setup",
        ARG_PG_LSN_TIMESTAMPTZ,
        OID_VOID,
        pg_replication_origin_xact_setup,
    )?;
    register_function(
        registry,
        "pg_replication_origin_xact_reset",
        ARG_NONE,
        OID_VOID,
        pg_replication_origin_xact_reset,
    )?;
    register_function(
        registry,
        "pg_replication_origin_progress",
        ARG_TEXT_BOOL,
        OID_PG_LSN,
        pg_replication_origin_progress,
    )?;
    register_function(
        registry,
        "pg_show_replication_origin_status",
        ARG_NONE,
        OID_TEXT_ARRAY,
        pg_show_replication_origin_status,
    )?;
    Ok(())
}
