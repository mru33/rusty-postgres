//! WAL/LSN, relation-location and object metadata functions.
//!
//! The registry is a static function table with no access to the WAL writer
//! or the server's catalog state, so positions and locations are derived
//! deterministically rather than read from live server state. The WAL
//! position functions all report the same fixed LSN
//! ([`CURRENT_LSN`]), which keeps insert/flush/current/switch results mutually
//! consistent.

use rusty_types::catalog::PgLsn;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_INT4, OID_INT8, OID_OID, OID_PG_LSN, OID_REGCLASS, OID_TEXT, OID_TIMESTAMPTZ,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, ScalarFn, Volatility};
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::Registry;

/// The fixed log sequence number reported by the WAL functions.
///
/// The registry cannot observe the WAL writer's live insert, flush or replay
/// positions, so every position function returns this same non-zero,
/// deterministic LSN (`0/16B6C50`, the example used in `rusty_wal`'s `Lsn`
/// documentation). Because they all share one value, ordering invariants such
/// as `flush_lsn <= current_wal_lsn <= insert_lsn` hold.
const CURRENT_LSN: PgLsn = PgLsn(0x016B_6C50);

/// Default WAL segment size in bytes (16 MiB), matching PostgreSQL.
pub(crate) const WAL_SEGMENT_SIZE: u64 = 16 * 1024 * 1024;

/// Number of WAL segments in a 4 GiB logical log.
const XLOG_SEGMENTS_PER_LOG: u64 = 0x1_0000_0000 / WAL_SEGMENT_SIZE;

/// Timeline used when formatting a WAL file name.
const DEFAULT_TIMELINE: u32 = 1;

const ARG_NONE: &[u32] = &[];
const ARG_TEXT: &[u32] = &[OID_TEXT];
const ARG_OID: &[u32] = &[OID_OID];
const ARG_INT4: &[u32] = &[OID_INT4];
const ARG_INT8: &[u32] = &[OID_INT8];
const ARG_REGCLASS: &[u32] = &[OID_REGCLASS];
const ARG_PG_LSN: &[u32] = &[OID_PG_LSN];
const ARG_TWO_PG_LSN: &[u32] = &[OID_PG_LSN, OID_PG_LSN];

/// Registers WAL/LSN, relation-location and metadata functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    // WAL positions and pointers.
    for (name, function) in [
        ("pg_current_wal_lsn", pg_current_wal_lsn as ScalarFn),
        ("pg_current_wal_insert_lsn", pg_current_wal_insert_lsn),
        ("pg_current_wal_flush_lsn", pg_current_wal_flush_lsn),
        ("pg_last_wal_receive_lsn", pg_last_wal_receive_lsn),
        ("pg_last_wal_replay_lsn", pg_last_wal_replay_lsn),
        ("pg_switch_wal", pg_switch_wal),
        ("pg_log_standby_snapshot", pg_log_standby_snapshot),
    ] {
        register_function(
            registry,
            name,
            ARG_NONE,
            OID_PG_LSN,
            Volatility::Volatile,
            function,
        )?;
    }
    register_function(
        registry,
        "pg_wal_lsn_diff",
        ARG_TWO_PG_LSN,
        rusty_types::oid::OID_NUMERIC,
        Volatility::Immutable,
        pg_wal_lsn_diff,
    )?;
    register_function(
        registry,
        "pg_last_xact_replay_timestamp",
        ARG_NONE,
        OID_TIMESTAMPTZ,
        Volatility::Volatile,
        pg_last_xact_replay_timestamp,
    )?;
    register_function(
        registry,
        "pg_current_logfile",
        ARG_NONE,
        OID_TEXT,
        Volatility::Volatile,
        pg_current_logfile,
    )?;
    register_function(
        registry,
        "pg_current_logfile",
        ARG_TEXT,
        OID_TEXT,
        Volatility::Volatile,
        pg_current_logfile,
    )?;
    register_function(
        registry,
        "pg_walfile_name",
        ARG_PG_LSN,
        OID_TEXT,
        Volatility::Immutable,
        pg_walfile_name,
    )?;
    register_function(
        registry,
        "pg_create_restore_point",
        ARG_TEXT,
        OID_PG_LSN,
        Volatility::Volatile,
        pg_create_restore_point,
    )?;

    // Relation location: accept oid, regclass, text and integer forms.
    for args in [ARG_OID, ARG_TEXT, ARG_REGCLASS, ARG_INT4, ARG_INT8] {
        register_function(
            registry,
            "pg_relation_filepath",
            args,
            OID_TEXT,
            Volatility::Stable,
            pg_relation_filepath,
        )?;
        register_function(
            registry,
            "pg_relation_filenode",
            args,
            OID_OID,
            Volatility::Stable,
            pg_relation_filenode,
        )?;
    }
    for args in [ARG_OID, ARG_INT4, ARG_INT8, ARG_TEXT] {
        register_function(
            registry,
            "pg_tablespace_location",
            args,
            OID_TEXT,
            Volatility::Stable,
            pg_tablespace_location,
        )?;
    }

    // Object metadata.
    register_function(
        registry,
        "pg_describe_object",
        &[OID_OID, OID_OID, OID_INT4],
        OID_TEXT,
        Volatility::Stable,
        pg_describe_object,
    )?;
    register_function(
        registry,
        "pg_describe_object",
        &[OID_INT4, OID_INT4, OID_INT4],
        OID_TEXT,
        Volatility::Stable,
        pg_describe_object,
    )?;
    for args in [ARG_OID, ARG_INT4, ARG_INT8] {
        register_function(
            registry,
            "pg_get_statisticsobjdef",
            args,
            OID_TEXT,
            Volatility::Stable,
            pg_get_statisticsobjdef,
        )?;
        register_function(
            registry,
            "pg_get_statisticsobjdef_columns",
            args,
            OID_TEXT,
            Volatility::Stable,
            pg_get_statisticsobjdef_columns,
        )?;
        register_function(
            registry,
            "pg_get_statisticsobjdef_expressions",
            args,
            OID_TEXT_ARRAY,
            Volatility::Stable,
            pg_get_statisticsobjdef_expressions,
        )?;
    }
    register_function(
        registry,
        "pg_settings_get_flags",
        ARG_TEXT,
        OID_TEXT_ARRAY,
        Volatility::Stable,
        pg_settings_get_flags,
    )?;
    Ok(())
}

/// Registers one strict scalar function with an explicit volatility.
fn register_function(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    volatility: Volatility,
    function: ScalarFn,
) -> Result<(), FuncError> {
    registry.register_builtin(
        name,
        args,
        ret,
        FunctionKind::Scalar,
        volatility,
        true,
        Implementation::Scalar(function),
    )?;
    Ok(())
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// Extracts a `pg_lsn` argument.
fn lsn_arg(args: &[Datum], index: usize) -> Result<PgLsn, FuncError> {
    match args.get(index) {
        Some(Datum::PgLsn(value)) => Ok(*value),
        Some(Datum::Text(value)) => PgLsn::parse(value).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type pg_lsn: \"{value}\""
            ))
        }),
        other => Err(wrong_type("pg_lsn", other)),
    }
}

/// Resolves an oid/regclass/integer/text argument to an OID.
///
/// Numeric text is parsed as an unsigned OID. Because the registry has no
/// catalog access, a non-numeric relation name cannot be resolved and falls
/// back to OID `0` (matching PostgreSQL's invalid/unknown OID sentinel).
fn oid_like_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(Datum::RegClass(value)) => Ok(value.0),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Text(value)) => Ok(value.trim().parse::<u32>().unwrap_or(0)),
        other => Err(wrong_type("oid", other)),
    }
}

/// The current WAL write position used by WAL position and backup functions.
pub(crate) const fn current_wal_lsn() -> PgLsn {
    CURRENT_LSN
}

/// `pg_current_wal_lsn()`: current WAL write position.
fn pg_current_wal_lsn(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::PgLsn(current_wal_lsn()))
}

/// `pg_current_wal_insert_lsn()`: current WAL insertion position.
fn pg_current_wal_insert_lsn(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::PgLsn(CURRENT_LSN))
}

/// `pg_current_wal_flush_lsn()`: current WAL flush position.
fn pg_current_wal_flush_lsn(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::PgLsn(CURRENT_LSN))
}

/// Computes the signed byte difference between two LSNs as `numeric`.
fn lsn_difference(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = lsn_arg(args, 0)?;
    let right = lsn_arg(args, 1)?;
    let difference = left.difference(right).to_string();
    Numeric::parse(&difference)
        .map(Datum::Numeric)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// `pg_wal_lsn_diff(pg_lsn, pg_lsn)`: byte distance between two WAL positions.
fn pg_wal_lsn_diff(args: &[Datum]) -> Result<Datum, FuncError> {
    lsn_difference(args)
}

/// `pg_last_wal_receive_lsn()`: last WAL position received from the primary.
///
/// Returns the synthetic current LSN because the static registry has no
/// streaming-replication state.
fn pg_last_wal_receive_lsn(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::PgLsn(CURRENT_LSN))
}

/// `pg_last_wal_replay_lsn()`: last WAL position replayed during recovery.
fn pg_last_wal_replay_lsn(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::PgLsn(CURRENT_LSN))
}

/// `pg_last_xact_replay_timestamp()`: timestamp of the last replayed commit.
///
/// Returns `NULL`, which PostgreSQL also returns when no transaction has been
/// replayed (for example when the server is not in recovery).
fn pg_last_xact_replay_timestamp(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `pg_current_logfile([text])`: current log file name.
///
/// Returns `NULL`, as PostgreSQL does when the logging collector is not
/// active.
fn pg_current_logfile(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// Formats a WAL segment name as `TTTTTTTTLLLLLLLLSSSSSSSS` (24 hex digits).
fn wal_file_name(lsn: PgLsn) -> String {
    let segment = lsn.0 / WAL_SEGMENT_SIZE;
    let log = segment / XLOG_SEGMENTS_PER_LOG;
    let seg = segment % XLOG_SEGMENTS_PER_LOG;
    format!("{DEFAULT_TIMELINE:08X}{log:08X}{seg:08X}")
}

/// `pg_walfile_name(pg_lsn)`: the WAL segment file holding an LSN.
fn pg_walfile_name(args: &[Datum]) -> Result<Datum, FuncError> {
    let lsn = lsn_arg(args, 0)?;
    Ok(Datum::Text(wal_file_name(lsn)))
}

/// `pg_switch_wal()`: forces a switch to a new WAL file.
///
/// Returns the synthetic current LSN because the registry has no WAL writer.
fn pg_switch_wal(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::PgLsn(CURRENT_LSN))
}

/// `pg_create_restore_point(text)`: creates a named restore point.
///
/// Returns the synthetic current LSN because the registry has no WAL writer.
fn pg_create_restore_point(args: &[Datum]) -> Result<Datum, FuncError> {
    if let Some(value) = args.first() {
        if !matches!(value, Datum::Text(_)) {
            return Err(wrong_type("text", Some(value)));
        }
    }
    Ok(Datum::PgLsn(CURRENT_LSN))
}

/// `pg_log_standby_snapshot()`: logs a standby snapshot record.
///
/// This engine has no WAL/recovery subsystem wired into the function
/// registry, so this is a safe no-op that returns the deterministic current
/// LSN (consistent with the other WAL position stubs).
fn pg_log_standby_snapshot(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::PgLsn(CURRENT_LSN))
}

/// `pg_relation_filepath(regclass)`: relative path of a relation's main fork.
///
/// The registry has no catalog to map relation names to OIDs; numeric inputs
/// and numeric text resolve directly, while unknown non-numeric names render
/// as `base/0`.
fn pg_relation_filepath(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = oid_like_arg(args, 0)?;
    Ok(Datum::Text(format!("base/{oid}")))
}

/// `pg_relation_filenode(regclass)`: file node of a relation.
///
/// File nodes match relation OIDs in this storage layout, so this returns the
/// same OID as [`pg_relation_filepath`].
fn pg_relation_filenode(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Oid(oid_like_arg(args, 0)?))
}

/// `pg_tablespace_location(oid)`: filesystem location of a tablespace.
///
/// The built-in tablespaces (`pg_default` 1663 and `pg_global` 1664) have no
/// separate location and return the empty string, matching PostgreSQL. Since
/// the registry has no tablespace catalog, other OIDs also return the empty
/// string.
fn pg_tablespace_location(args: &[Datum]) -> Result<Datum, FuncError> {
    let _oid = oid_like_arg(args, 0)?;
    Ok(Datum::Text(String::new()))
}

/// `pg_describe_object(classid oid, objid oid, objsubid int4)`.
///
/// Without catalog names, returns a generic description of the object OID.
fn pg_describe_object(args: &[Datum]) -> Result<Datum, FuncError> {
    let classid = oid_like_arg(args, 0)?;
    let objid = oid_like_arg(args, 1)?;
    let objsubid = match args.get(2) {
        Some(Datum::Int4(value)) => *value,
        Some(Datum::Int8(value)) => i32::try_from(*value).map_err(|_| FuncError::Overflow)?,
        Some(Datum::Oid(value)) => i32::try_from(*value).map_err(|_| FuncError::Overflow)?,
        Some(Datum::Text(value)) => value
            .trim()
            .parse::<i32>()
            .map_err(|_| FuncError::InvalidArgument(format!("expected integer, got {value:?}")))?,
        other => return Err(wrong_type("integer", other)),
    };
    let _ = (classid, objsubid);
    Ok(Datum::Text(format!("object {objid}")))
}

/// `pg_get_statisticsobjdef(oid)`: definition of an extended statistics
/// object.
///
/// Returns `NULL` because the catalog introspection snapshot has no extended
/// statistics definitions.
fn pg_get_statisticsobjdef(args: &[Datum]) -> Result<Datum, FuncError> {
    let _ = oid_like_arg(args, 0)?;
    Ok(Datum::Null)
}

/// `pg_get_statisticsobjdef_columns(oid)`: column list for an extended
/// statistics object.
///
/// No extended statistics catalog exists, so this returns `NULL`.
fn pg_get_statisticsobjdef_columns(args: &[Datum]) -> Result<Datum, FuncError> {
    let _ = oid_like_arg(args, 0)?;
    Ok(Datum::Null)
}

/// `pg_get_statisticsobjdef_expressions(oid)`: expression list for an
/// extended statistics object.
///
/// No extended statistics catalog exists, so this returns `NULL`.
fn pg_get_statisticsobjdef_expressions(args: &[Datum]) -> Result<Datum, FuncError> {
    let _ = oid_like_arg(args, 0)?;
    Ok(Datum::Null)
}

/// `pg_settings_get_flags(text)`: flags associated with a configuration
/// parameter.
///
/// The registry has no configuration catalog, so an empty `text[]` is
/// returned for every known-shaped input.
fn pg_settings_get_flags(args: &[Datum]) -> Result<Datum, FuncError> {
    match args.first() {
        Some(Datum::Text(_)) => Ok(Datum::Array(Vec::new())),
        other => Err(wrong_type("text", other)),
    }
}
