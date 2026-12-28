//! `pg_stat_get_*` scalar statistics accessor functions.
//!
//! Values come from the snapshot provider installed by the server through
//! [`crate::stats::set_stats_provider`]. Without a provider, numeric getters
//! return `0`, timestamp/text/inet getters return `NULL`, and the backend id
//! array is empty. Counters that the server statistics do not track (such as
//! analyze/vacuum counters, checkpointer and bgwriter counters and
//! transaction-local counters) return PostgreSQL's zero/NULL defaults.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::OnceLock;

use rusty_types::datetime::TimestampTz;
use rusty_types::datum::Datum;
use rusty_types::network::Inet;
use rusty_types::oid::{
    OID_FLOAT8, OID_INET, OID_INT4, OID_INT4_ARRAY, OID_INT8, OID_OID, OID_REGCLASS, OID_TEXT,
    OID_TIMESTAMPTZ,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, ScalarFn, Volatility};
use crate::registry::Registry;
use crate::stats::{RelationStat, SessionStat, stats_snapshot};

const ARG_NONE: &[u32] = &[];
const ARG_OID: &[u32] = &[OID_OID];
const ARG_INT4: &[u32] = &[OID_INT4];
const ARG_INT8: &[u32] = &[OID_INT8];
const ARG_TEXT: &[u32] = &[OID_TEXT];
const ARG_REGCLASS: &[u32] = &[OID_REGCLASS];
// Catalog OID columns can surface as oid, int4, int8 or text depending on the
// relation scanned, so every OID getter accepts all of those forms.
const OID_ARGUMENTS: [&[u32]; 5] = [ARG_OID, ARG_INT4, ARG_INT8, ARG_TEXT, ARG_REGCLASS];
const BACKEND_ARGUMENTS: [&[u32]; 3] = [ARG_INT4, ARG_INT8, ARG_TEXT];

/// Registers every scalar `pg_stat_get_*` getter.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    // Relation getters: oid (with an int4 overload because catalog OID
    // columns are stored as int4 bit patterns) -> int8.
    for (name, function) in [
        ("pg_stat_get_numscans", pg_stat_get_numscans as ScalarFn),
        ("pg_stat_get_tuples_returned", pg_stat_get_tuples_returned),
        ("pg_stat_get_tuples_fetched", pg_stat_get_tuples_fetched),
        ("pg_stat_get_tuples_inserted", pg_stat_get_tuples_inserted),
        ("pg_stat_get_tuples_updated", pg_stat_get_tuples_updated),
        ("pg_stat_get_tuples_deleted", pg_stat_get_tuples_deleted),
        ("pg_stat_get_live_tuples", pg_stat_get_live_tuples),
        ("pg_stat_get_dead_tuples", pg_stat_get_dead_tuples),
        ("pg_stat_get_blocks_fetched", pg_stat_get_blocks_fetched),
        ("pg_stat_get_blocks_hit", pg_stat_get_blocks_hit),
    ] {
        register_oid_getter(registry, name, OID_INT8, Volatility::Stable, function)?;
    }

    // Relation counters not tracked by the server statistics.
    for (name, function) in [
        ("pg_stat_get_tuples_hot_updated", zero_i64 as ScalarFn),
        ("pg_stat_get_tuples_newpage_updated", zero_i64),
        ("pg_stat_get_mod_since_analyze", zero_i64),
        ("pg_stat_get_ins_since_vacuum", zero_i64),
        ("pg_stat_get_vacuum_count", zero_i64),
        ("pg_stat_get_autovacuum_count", zero_i64),
        ("pg_stat_get_analyze_count", zero_i64),
        ("pg_stat_get_autoanalyze_count", zero_i64),
    ] {
        register_oid_getter(registry, name, OID_INT8, Volatility::Stable, function)?;
    }

    // Transaction-local relation counters are not tracked.
    for (name, function) in [
        ("pg_stat_get_xact_numscans", zero_i64 as ScalarFn),
        ("pg_stat_get_xact_tuples_returned", zero_i64),
        ("pg_stat_get_xact_tuples_fetched", zero_i64),
        ("pg_stat_get_xact_tuples_inserted", zero_i64),
        ("pg_stat_get_xact_tuples_updated", zero_i64),
        ("pg_stat_get_xact_tuples_deleted", zero_i64),
        ("pg_stat_get_xact_tuples_hot_updated", zero_i64),
        ("pg_stat_get_xact_tuples_newpage_updated", zero_i64),
        ("pg_stat_get_xact_blocks_fetched", zero_i64),
        ("pg_stat_get_xact_blocks_hit", zero_i64),
    ] {
        register_oid_getter(registry, name, OID_INT8, Volatility::Volatile, function)?;
    }

    // Relation timestamps and maintenance times.
    register_oid_getter(
        registry,
        "pg_stat_get_lastscan",
        OID_TIMESTAMPTZ,
        Volatility::Stable,
        pg_stat_get_lastscan,
    )?;
    for (name, function) in [
        ("pg_stat_get_last_vacuum_time", null_value as ScalarFn),
        ("pg_stat_get_last_autovacuum_time", null_value),
        ("pg_stat_get_last_analyze_time", null_value),
        ("pg_stat_get_last_autoanalyze_time", null_value),
    ] {
        register_oid_getter(
            registry,
            name,
            OID_TIMESTAMPTZ,
            Volatility::Stable,
            function,
        )?;
    }
    for (name, function) in [
        ("pg_stat_get_total_vacuum_time", zero_float8 as ScalarFn),
        ("pg_stat_get_total_autovacuum_time", zero_float8),
        ("pg_stat_get_total_analyze_time", zero_float8),
        ("pg_stat_get_total_autoanalyze_time", zero_float8),
    ] {
        register_oid_getter(registry, name, OID_FLOAT8, Volatility::Stable, function)?;
    }

    // Database getters.
    for (name, function) in [
        (
            "pg_stat_get_db_xact_commit",
            pg_stat_get_db_xact_commit as ScalarFn,
        ),
        ("pg_stat_get_db_xact_rollback", pg_stat_get_db_xact_rollback),
        (
            "pg_stat_get_db_blocks_fetched",
            pg_stat_get_db_blocks_fetched,
        ),
        ("pg_stat_get_db_blocks_hit", pg_stat_get_db_blocks_hit),
        (
            "pg_stat_get_db_tuples_returned",
            pg_stat_get_db_tuples_returned,
        ),
        (
            "pg_stat_get_db_tuples_fetched",
            pg_stat_get_db_tuples_fetched,
        ),
        (
            "pg_stat_get_db_tuples_inserted",
            pg_stat_get_db_tuples_inserted,
        ),
        (
            "pg_stat_get_db_tuples_updated",
            pg_stat_get_db_tuples_updated,
        ),
        (
            "pg_stat_get_db_tuples_deleted",
            pg_stat_get_db_tuples_deleted,
        ),
        ("pg_stat_get_db_temp_files", pg_stat_get_db_temp_files),
        ("pg_stat_get_db_temp_bytes", pg_stat_get_db_temp_bytes),
        ("pg_stat_get_db_deadlocks", pg_stat_get_db_deadlocks),
        ("pg_stat_get_db_conflict_all", pg_stat_get_db_conflict_all),
        ("pg_stat_get_db_sessions", pg_stat_get_db_sessions),
        (
            "pg_stat_get_db_sessions_abandoned",
            pg_stat_get_db_sessions_abandoned,
        ),
        (
            "pg_stat_get_db_sessions_fatal",
            pg_stat_get_db_sessions_fatal,
        ),
        (
            "pg_stat_get_db_sessions_killed",
            pg_stat_get_db_sessions_killed,
        ),
    ] {
        register_oid_getter(registry, name, OID_INT8, Volatility::Stable, function)?;
    }
    for (name, function) in [
        ("pg_stat_get_db_conflict_bufferpin", zero_i64 as ScalarFn),
        ("pg_stat_get_db_conflict_lock", zero_i64),
        ("pg_stat_get_db_conflict_logicalslot", zero_i64),
        ("pg_stat_get_db_conflict_snapshot", zero_i64),
        ("pg_stat_get_db_conflict_startup_deadlock", zero_i64),
        ("pg_stat_get_db_conflict_tablespace", zero_i64),
        ("pg_stat_get_db_checksum_failures", zero_i64),
        ("pg_stat_get_db_parallel_workers_launched", zero_i64),
        ("pg_stat_get_db_parallel_workers_to_launch", zero_i64),
    ] {
        register_oid_getter(registry, name, OID_INT8, Volatility::Stable, function)?;
    }
    register_oid_getter(
        registry,
        "pg_stat_get_db_numbackends",
        OID_INT4,
        Volatility::Stable,
        pg_stat_get_db_numbackends,
    )?;
    for (name, function) in [
        (
            "pg_stat_get_db_blk_read_time",
            pg_stat_get_db_blk_read_time as ScalarFn,
        ),
        (
            "pg_stat_get_db_blk_write_time",
            pg_stat_get_db_blk_write_time,
        ),
        ("pg_stat_get_db_active_time", zero_float8),
        ("pg_stat_get_db_idle_in_transaction_time", zero_float8),
        ("pg_stat_get_db_session_time", zero_float8),
    ] {
        register_oid_getter(registry, name, OID_FLOAT8, Volatility::Stable, function)?;
    }
    register_oid_getter(
        registry,
        "pg_stat_get_db_stat_reset_time",
        OID_TIMESTAMPTZ,
        Volatility::Stable,
        pg_stat_get_db_stat_reset_time,
    )?;
    register_oid_getter(
        registry,
        "pg_stat_get_db_checksum_last_failure",
        OID_TIMESTAMPTZ,
        Volatility::Stable,
        null_value,
    )?;

    // Function statistics.
    for (name, function) in [
        (
            "pg_stat_get_function_calls",
            pg_stat_get_function_calls as ScalarFn,
        ),
        (
            "pg_stat_get_function_total_time",
            pg_stat_get_function_total_time,
        ),
        (
            "pg_stat_get_function_self_time",
            pg_stat_get_function_self_time,
        ),
    ] {
        register_oid_getter(
            registry,
            name,
            if name == "pg_stat_get_function_calls" {
                OID_INT8
            } else {
                OID_FLOAT8
            },
            Volatility::Stable,
            function,
        )?;
    }
    for (name, function) in [
        ("pg_stat_get_xact_function_calls", null_value as ScalarFn),
        ("pg_stat_get_xact_function_total_time", null_value),
        ("pg_stat_get_xact_function_self_time", null_value),
    ] {
        register_oid_getter(
            registry,
            name,
            if name == "pg_stat_get_xact_function_calls" {
                OID_INT8
            } else {
                OID_FLOAT8
            },
            Volatility::Volatile,
            function,
        )?;
    }

    // Backend/session getters: int4 pid argument.
    for (name, ret, function) in [
        (
            "pg_stat_get_backend_pid",
            OID_INT4,
            pg_stat_get_backend_pid as ScalarFn,
        ),
        (
            "pg_stat_get_backend_dbid",
            OID_OID,
            pg_stat_get_backend_dbid,
        ),
        (
            "pg_stat_get_backend_userid",
            OID_OID,
            pg_stat_get_backend_userid,
        ),
        (
            "pg_stat_get_backend_activity",
            OID_TEXT,
            pg_stat_get_backend_activity,
        ),
        (
            "pg_stat_get_backend_wait_event_type",
            OID_TEXT,
            pg_stat_get_backend_wait_event_type,
        ),
        (
            "pg_stat_get_backend_wait_event",
            OID_TEXT,
            pg_stat_get_backend_wait_event,
        ),
        (
            "pg_stat_get_backend_activity_start",
            OID_TIMESTAMPTZ,
            pg_stat_get_backend_activity_start,
        ),
        (
            "pg_stat_get_backend_xact_start",
            OID_TIMESTAMPTZ,
            pg_stat_get_backend_xact_start,
        ),
        (
            "pg_stat_get_backend_start",
            OID_TIMESTAMPTZ,
            pg_stat_get_backend_start,
        ),
        (
            "pg_stat_get_backend_client_addr",
            OID_INET,
            pg_stat_get_backend_client_addr,
        ),
        (
            "pg_stat_get_backend_client_port",
            OID_INT4,
            pg_stat_get_backend_client_port,
        ),
    ] {
        for args in BACKEND_ARGUMENTS {
            register_function(registry, name, args, ret, Volatility::Stable, function)?;
        }
    }
    register_function(
        registry,
        "pg_stat_get_backend_idset",
        ARG_NONE,
        OID_INT4_ARRAY,
        Volatility::Stable,
        pg_stat_get_backend_idset,
    )?;

    // Checkpointer and bgwriter counters are not tracked.
    for (name, function) in [
        ("pg_stat_get_checkpointer_num_timed", zero_i64 as ScalarFn),
        ("pg_stat_get_checkpointer_num_requested", zero_i64),
        ("pg_stat_get_checkpointer_num_performed", zero_i64),
        ("pg_stat_get_checkpointer_restartpoints_timed", zero_i64),
        ("pg_stat_get_checkpointer_restartpoints_requested", zero_i64),
        ("pg_stat_get_checkpointer_restartpoints_performed", zero_i64),
        ("pg_stat_get_checkpointer_buffers_written", zero_i64),
        ("pg_stat_get_checkpointer_slru_written", zero_i64),
        ("pg_stat_get_bgwriter_buf_written_clean", zero_i64),
        ("pg_stat_get_bgwriter_maxwritten_clean", zero_i64),
        ("pg_stat_get_buf_alloc", zero_i64),
    ] {
        register_function(
            registry,
            name,
            ARG_NONE,
            OID_INT8,
            Volatility::Stable,
            function,
        )?;
    }
    for (name, function) in [
        (
            "pg_stat_get_checkpointer_write_time",
            zero_float8 as ScalarFn,
        ),
        ("pg_stat_get_checkpointer_sync_time", zero_float8),
    ] {
        register_function(
            registry,
            name,
            ARG_NONE,
            OID_FLOAT8,
            Volatility::Stable,
            function,
        )?;
    }
    register_function(
        registry,
        "pg_stat_get_checkpointer_stat_reset_time",
        ARG_NONE,
        OID_TIMESTAMPTZ,
        Volatility::Stable,
        null_value,
    )?;
    register_function(
        registry,
        "pg_stat_get_bgwriter_stat_reset_time",
        ARG_NONE,
        OID_TIMESTAMPTZ,
        Volatility::Stable,
        null_value,
    )?;
    register_function(
        registry,
        "pg_stat_get_snapshot_timestamp",
        ARG_NONE,
        OID_TIMESTAMPTZ,
        Volatility::Stable,
        pg_stat_get_snapshot_timestamp,
    )?;

    Ok(())
}

/// Registers a function under one argument signature.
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

/// Registers an OID-argument getter under both `oid` and `int4` signatures.
fn register_oid_getter(
    registry: &mut Registry,
    name: &'static str,
    ret: u32,
    volatility: Volatility,
    function: ScalarFn,
) -> Result<(), FuncError> {
    for args in OID_ARGUMENTS {
        register_function(registry, name, args, ret, volatility, function)?;
    }
    Ok(())
}

/// Extracts an OID argument from an `oid`, integer, `regclass` or numeric
/// text datum.
fn oid_arg(args: &[Datum]) -> Option<u32> {
    match args.first()? {
        Datum::Oid(oid) => Some(*oid),
        Datum::Int4(value) => Some(*value as u32),
        Datum::Int8(value) if *value >= 0 && *value <= i64::from(u32::MAX) => Some(*value as u32),
        Datum::RegClass(value) => Some(value.0),
        Datum::Text(text) => text.trim().parse::<u32>().ok(),
        _ => None,
    }
}

/// Extracts an `int4` argument.
fn int4_arg(args: &[Datum]) -> Option<i32> {
    match args.first()? {
        Datum::Int4(value) => Some(*value),
        Datum::Int2(value) => Some(i32::from(*value)),
        Datum::Int8(value) if *value >= i64::from(i32::MIN) && *value <= i64::from(i32::MAX) => {
            Some(*value as i32)
        }
        Datum::Text(text) => text.trim().parse::<i32>().ok(),
        _ => None,
    }
}

/// Wraps optional microseconds since the PostgreSQL epoch as a timestamp
/// datum.
fn timestamp_datum(micros: Option<i64>) -> Datum {
    micros.map_or(Datum::Null, |micros| {
        Datum::TimestampTz(TimestampTz::from_micros(micros))
    })
}

/// `pg_stat_get_*` no-arg getter returning the constant zero.
fn zero_i64(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int8(0))
}

/// `pg_stat_get_*` no-arg getter returning the constant zero.
fn zero_float8(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(0.0))
}

/// `pg_stat_get_*` getter returning `NULL`.
fn null_value(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// Evaluates an integer field of the relation with the given OID.
fn relation_i64(
    args: &[Datum],
    field: impl FnOnce(&RelationStat) -> i64,
) -> Result<Datum, FuncError> {
    let Some(oid) = oid_arg(args) else {
        return Ok(Datum::Int8(0));
    };
    let value = stats_snapshot()
        .and_then(|snapshot| {
            snapshot
                .relations
                .iter()
                .find(|relation| relation.oid == oid)
                .map(field)
        })
        .unwrap_or(0);
    Ok(Datum::Int8(value))
}

/// Evaluates a timestamp field of the relation with the given OID.
fn relation_time(
    args: &[Datum],
    field: impl FnOnce(&RelationStat) -> Option<i64>,
) -> Result<Datum, FuncError> {
    let Some(oid) = oid_arg(args) else {
        return Ok(Datum::Null);
    };
    let micros = stats_snapshot().and_then(|snapshot| {
        snapshot
            .relations
            .iter()
            .find(|relation| relation.oid == oid)
            .and_then(field)
    });
    Ok(timestamp_datum(micros))
}

/// Evaluates an integer field of the database with the given OID.
fn database_i64(
    args: &[Datum],
    field: impl FnOnce(&crate::stats::DatabaseStat) -> i64,
) -> Result<Datum, FuncError> {
    let Some(oid) = oid_arg(args) else {
        return Ok(Datum::Int8(0));
    };
    let value = stats_snapshot()
        .and_then(|snapshot| {
            snapshot
                .databases
                .iter()
                .find(|database| database.oid == oid)
                .map(field)
        })
        .unwrap_or(0);
    Ok(Datum::Int8(value))
}

/// Evaluates a floating-point field of the database with the given OID.
fn database_f64(
    args: &[Datum],
    field: impl FnOnce(&crate::stats::DatabaseStat) -> f64,
) -> Result<Datum, FuncError> {
    let Some(oid) = oid_arg(args) else {
        return Ok(Datum::Float8(0.0));
    };
    let value = stats_snapshot()
        .and_then(|snapshot| {
            snapshot
                .databases
                .iter()
                .find(|database| database.oid == oid)
                .map(field)
        })
        .unwrap_or(0.0);
    Ok(Datum::Float8(value))
}

/// Evaluates a timestamp field of the database with the given OID.
fn database_time(
    args: &[Datum],
    field: impl FnOnce(&crate::stats::DatabaseStat) -> Option<i64>,
) -> Result<Datum, FuncError> {
    let Some(oid) = oid_arg(args) else {
        return Ok(Datum::Null);
    };
    let micros = stats_snapshot().and_then(|snapshot| {
        snapshot
            .databases
            .iter()
            .find(|database| database.oid == oid)
            .and_then(field)
    });
    Ok(timestamp_datum(micros))
}

/// Evaluates an expression against the session with the given pid.
fn with_session(
    args: &[Datum],
    field: impl FnOnce(&SessionStat) -> Datum,
) -> Result<Datum, FuncError> {
    let Some(pid) = int4_arg(args) else {
        return Ok(Datum::Null);
    };
    let value = stats_snapshot().and_then(|snapshot| {
        snapshot
            .sessions
            .iter()
            .find(|session| session.pid == pid)
            .map(field)
    });
    Ok(value.unwrap_or(Datum::Null))
}

// -- relation getters --------------------------------------------------------

fn pg_stat_get_numscans(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.numscans)
}

fn pg_stat_get_tuples_returned(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.tuples_returned)
}

fn pg_stat_get_tuples_fetched(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.tuples_fetched)
}

fn pg_stat_get_tuples_inserted(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.tuples_inserted)
}

fn pg_stat_get_tuples_updated(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.tuples_updated)
}

fn pg_stat_get_tuples_deleted(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.tuples_deleted)
}

fn pg_stat_get_live_tuples(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.live_tuples)
}

fn pg_stat_get_dead_tuples(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.dead_tuples)
}

fn pg_stat_get_blocks_fetched(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.blocks_fetched)
}

fn pg_stat_get_blocks_hit(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_i64(args, |relation| relation.blocks_hit)
}

fn pg_stat_get_lastscan(args: &[Datum]) -> Result<Datum, FuncError> {
    relation_time(args, |relation| relation.lastscan)
}

// -- database getters --------------------------------------------------------

fn pg_stat_get_db_xact_commit(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.xact_commit)
}

fn pg_stat_get_db_xact_rollback(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.xact_rollback)
}

fn pg_stat_get_db_blocks_fetched(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.blks_read + database.blks_hit)
}

fn pg_stat_get_db_blocks_hit(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.blks_hit)
}

fn pg_stat_get_db_tuples_returned(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.tup_returned)
}

fn pg_stat_get_db_tuples_fetched(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.tup_fetched)
}

fn pg_stat_get_db_tuples_inserted(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.tup_inserted)
}

fn pg_stat_get_db_tuples_updated(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.tup_updated)
}

fn pg_stat_get_db_tuples_deleted(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.tup_deleted)
}

fn pg_stat_get_db_temp_files(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.temp_files)
}

fn pg_stat_get_db_temp_bytes(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.temp_bytes)
}

fn pg_stat_get_db_deadlocks(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.deadlocks)
}

fn pg_stat_get_db_conflict_all(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.conflicts)
}

fn pg_stat_get_db_sessions(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.sessions)
}

fn pg_stat_get_db_sessions_abandoned(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.sessions_abandoned)
}

fn pg_stat_get_db_sessions_fatal(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.sessions_fatal)
}

fn pg_stat_get_db_sessions_killed(args: &[Datum]) -> Result<Datum, FuncError> {
    database_i64(args, |database| database.sessions_killed)
}

fn pg_stat_get_db_numbackends(args: &[Datum]) -> Result<Datum, FuncError> {
    let Some(oid) = oid_arg(args) else {
        return Ok(Datum::Int4(0));
    };
    let count = stats_snapshot().map_or(0, |snapshot| {
        snapshot
            .sessions
            .iter()
            .filter(|session| session.database_oid == oid)
            .count()
    });
    Ok(Datum::Int4(i32::try_from(count).unwrap_or(i32::MAX)))
}

fn pg_stat_get_db_blk_read_time(args: &[Datum]) -> Result<Datum, FuncError> {
    database_f64(args, |database| database.blk_read_time)
}

fn pg_stat_get_db_blk_write_time(args: &[Datum]) -> Result<Datum, FuncError> {
    database_f64(args, |database| database.blk_write_time)
}

fn pg_stat_get_db_stat_reset_time(args: &[Datum]) -> Result<Datum, FuncError> {
    database_time(args, |database| database.stats_reset)
}

// -- function getters --------------------------------------------------------

/// Resolves a built-in function OID to its name using the bootstrap registry.
fn function_name_by_oid(oid: u32) -> Option<String> {
    static NAMES: OnceLock<HashMap<u32, String>> = OnceLock::new();
    NAMES
        .get_or_init(|| {
            Registry::bootstrap()
                .iter()
                .map(|definition| (definition.oid, definition.name.to_owned()))
                .collect()
        })
        .get(&oid)
        .cloned()
}

/// Finds the function statistics entry matching an OID argument.
fn function_entry(args: &[Datum]) -> Option<(i64, f64, f64)> {
    let oid = oid_arg(args)?;
    let snapshot = stats_snapshot()?;
    let oid_text = oid.to_string();
    let name = function_name_by_oid(oid);
    snapshot
        .function_calls
        .iter()
        .find(|(key, _, _, _)| *key == oid_text || name.as_deref() == Some(key.as_str()))
        .map(|(_, calls, total_time, self_time)| (*calls, *total_time, *self_time))
}

fn pg_stat_get_function_calls(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(function_entry(args).map_or(Datum::Null, |(calls, _, _)| Datum::Int8(calls)))
}

fn pg_stat_get_function_total_time(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(function_entry(args).map_or(Datum::Null, |(_, total, _)| Datum::Float8(total)))
}

fn pg_stat_get_function_self_time(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(function_entry(args).map_or(Datum::Null, |(_, _, self_time)| Datum::Float8(self_time)))
}

// -- backend getters ---------------------------------------------------------

fn pg_stat_get_backend_pid(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| Datum::Int4(session.pid))
}

fn pg_stat_get_backend_dbid(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| Datum::Oid(session.database_oid))
}

fn pg_stat_get_backend_userid(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| Datum::Oid(session.user_oid))
}

fn pg_stat_get_backend_activity(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| Datum::Text(session.activity.clone()))
}

fn pg_stat_get_backend_wait_event_type(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| {
        session
            .wait_event_type
            .clone()
            .map_or(Datum::Null, Datum::Text)
    })
}

fn pg_stat_get_backend_wait_event(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| {
        session.wait_event.clone().map_or(Datum::Null, Datum::Text)
    })
}

fn pg_stat_get_backend_activity_start(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| timestamp_datum(session.query_start))
}

fn pg_stat_get_backend_xact_start(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| timestamp_datum(session.xact_start))
}

fn pg_stat_get_backend_start(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| timestamp_datum(session.backend_start))
}

fn pg_stat_get_backend_client_addr(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| {
        session
            .client_addr
            .as_deref()
            .and_then(|text| text.parse::<IpAddr>().ok())
            .and_then(|address| {
                let prefix = if address.is_ipv4() { 32 } else { 128 };
                Inet::new(address, prefix).ok()
            })
            .map_or(Datum::Null, Datum::Inet)
    })
}

fn pg_stat_get_backend_client_port(args: &[Datum]) -> Result<Datum, FuncError> {
    with_session(args, |session| Datum::Int4(session.client_port))
}

fn pg_stat_get_backend_idset(_args: &[Datum]) -> Result<Datum, FuncError> {
    let pids = stats_snapshot().map_or_else(Vec::new, |snapshot| {
        snapshot
            .sessions
            .iter()
            .map(|session| Datum::Int4(session.pid))
            .collect()
    });
    Ok(Datum::Array(pids))
}

// -- snapshot timestamp -------------------------------------------------------

fn pg_stat_get_snapshot_timestamp(_args: &[Datum]) -> Result<Datum, FuncError> {
    let started = stats_snapshot().and_then(|snapshot| snapshot.started);
    Ok(timestamp_datum(started))
}
