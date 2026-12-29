//! Session and system information functions.
//!
//! These functions provide PostgreSQL-compatible shapes for common client and
//! psql introspection queries. Values that require server session context
//! return small static placeholders.

use std::sync::atomic::{AtomicBool, Ordering};

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_FLOAT8, OID_INET, OID_INT2, OID_INT4, OID_INT4_ARRAY, OID_INT8, OID_NAME,
    OID_NAME_ARRAY, OID_OID, OID_REGCLASS, OID_REGCLASS_ARRAY, OID_REGNAMESPACE, OID_REGPROC, OID_REGPROCEDURE, OID_TEXT,
    OID_TID, OID_VOID, OID_XID, OID_XID8,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::introspect::catalog_introspect;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{OID_ANY, Registry};
use crate::session_context::session_context;
use crate::typeinfo::resolve_relation_name;

/// Relation argument signatures accepted by relation-oriented helpers.
const RELATION_SIGNATURES: [&[u32]; 5] = [
    &[OID_REGCLASS],
    &[OID_OID],
    &[OID_INT4],
    &[OID_INT8],
    &[OID_TEXT],
];

/// In-process WAL replay pause flag shared by the replay control functions.
static WAL_REPLAY_PAUSED: AtomicBool = AtomicBool::new(false);

/// `(relation, include_triggers)` signatures.
const RELATION_BOOL_SIGNATURES: [&[u32]; 5] = [
    &[OID_REGCLASS, OID_BOOL],
    &[OID_OID, OID_BOOL],
    &[OID_INT4, OID_BOOL],
    &[OID_INT8, OID_BOOL],
    &[OID_TEXT, OID_BOOL],
];

/// `(relation, attnum, include_triggers)` signatures.
const RELATION_ATT_BOOL_SIGNATURES: [&[u32]; 10] = [
    &[OID_REGCLASS, OID_INT2, OID_BOOL],
    &[OID_REGCLASS, OID_INT4, OID_BOOL],
    &[OID_OID, OID_INT2, OID_BOOL],
    &[OID_OID, OID_INT4, OID_BOOL],
    &[OID_INT4, OID_INT2, OID_BOOL],
    &[OID_INT4, OID_INT4, OID_BOOL],
    &[OID_INT8, OID_INT2, OID_BOOL],
    &[OID_INT8, OID_INT4, OID_BOOL],
    &[OID_TEXT, OID_INT2, OID_BOOL],
    &[OID_TEXT, OID_INT4, OID_BOOL],
];

/// Registers session and system information functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    registry.register_builtin(
        "current_database",
        &[],
        OID_NAME,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(current_database),
    )?;
    registry.register_builtin(
        "current_schema",
        &[],
        OID_NAME,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(current_schema),
    )?;
    registry.register_builtin(
        "current_schemas",
        &[OID_BOOL],
        OID_NAME_ARRAY,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(current_schemas),
    )?;
    registry.register_builtin(
        "current_user",
        &[],
        OID_NAME,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(current_user),
    )?;
    registry.register_builtin(
        "session_user",
        &[],
        OID_NAME,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(session_user),
    )?;
    registry.register_builtin(
        "system_user",
        &[],
        OID_NAME,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(system_user),
    )?;
    registry.register_builtin(
        "inet_server_addr",
        &[],
        OID_INET,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(inet_server_addr),
    )?;
    registry.register_builtin(
        "inet_server_port",
        &[],
        OID_INT4,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(inet_server_port),
    )?;
    registry.register_builtin(
        "inet_client_port",
        &[],
        OID_INT4,
        FunctionKind::Scalar,
        Volatility::Stable,
        false,
        Implementation::Scalar(inet_client_port),
    )?;
    registry.register_builtin(
        "inet_client_addr",
        &[],
        OID_INET,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(inet_client_addr),
    )?;
    registry.register_builtin(
        "pg_listening_channels",
        &[],
        OID_TEXT_ARRAY,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(pg_listening_channels),
    )?;
    registry.register_builtin(
        "pg_notification_queue_usage",
        &[],
        OID_FLOAT8,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(pg_notification_queue_usage),
    )?;
    registry.register_builtin(
        "get_current_ts_config",
        &[],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(get_current_ts_config),
    )?;
    registry.register_builtin(
        "pg_current_xact_id_if_assigned",
        &[],
        OID_XID8,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_current_xact_id_if_assigned),
    )?;
    registry.register_builtin(
        "txid_current",
        &[],
        rusty_types::oid::OID_INT8,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(txid_current),
    )?;
    registry.register_builtin(
        "txid_current_if_assigned",
        &[],
        rusty_types::oid::OID_INT8,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(txid_current_if_assigned),
    )?;
    registry.register_builtin(
        "pg_export_snapshot",
        &[],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_export_snapshot),
    )?;
    registry.register_builtin(
        "pg_backend_pid",
        &[],
        OID_INT4,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(pg_backend_pid),
    )?;
    registry.register_builtin(
        "version",
        &[],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(version),
    )?;
    registry.register_builtin(
        "current_setting",
        &[OID_TEXT],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(current_setting),
    )?;
    registry.register_builtin(
        "current_setting",
        &[OID_TEXT, OID_BOOL],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(current_setting),
    )?;
    registry.register_builtin(
        "set_config",
        &[OID_TEXT, OID_TEXT, OID_BOOL],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(set_config),
    )?;
    registry.register_builtin("pg_is_in_recovery", &[], OID_BOOL, FunctionKind::Scalar, Volatility::Stable, true, Implementation::Scalar(pg_is_in_recovery))?;
    registry.register_builtin("pg_is_in_backup", &[], OID_BOOL, FunctionKind::Scalar, Volatility::Stable, true, Implementation::Scalar(pg_is_in_backup))?;
    registry.register_builtin("pg_postmaster_start_time", &[], OID_TEXT, FunctionKind::Scalar, Volatility::Stable, true, Implementation::Scalar(pg_postmaster_start_time))?;
    registry.register_builtin("pg_conf_load_time", &[], OID_TEXT, FunctionKind::Scalar, Volatility::Stable, true, Implementation::Scalar(pg_conf_load_time))?;

    // Session query/username helpers.
    registry.register_builtin(
        "current_query",
        &[],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Stable,
        false,
        Implementation::Scalar(current_query),
    )?;
    registry.register_builtin(
        "getpgusername",
        &[],
        OID_NAME,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(getpgusername),
    )?;

    // Notification and configuration-control stubs.
    registry.register_builtin(
        "pg_notify",
        &[OID_TEXT, OID_TEXT],
        OID_VOID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        false,
        Implementation::Scalar(pg_notify),
    )?;
    for (name, function) in [
        ("pg_reload_conf", pg_reload_conf as crate::function::ScalarFn),
        ("pg_rotate_logfile", pg_rotate_logfile),
        ("pg_is_wal_replay_paused", pg_is_wal_replay_paused),
    ] {
        registry.register_builtin(
            name,
            &[],
            OID_BOOL,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(function),
        )?;
    }
    for (name, function) in [
        ("pg_jit_available", pg_jit_available as crate::function::ScalarFn),
        ("pg_numa_available", pg_numa_available),
    ] {
        registry.register_builtin(
            name,
            &[],
            OID_BOOL,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(function),
        )?;
    }
    for (name, function) in [
        (
            "pg_wal_replay_pause",
            pg_wal_replay_pause as crate::function::ScalarFn,
        ),
        ("pg_wal_replay_resume", pg_wal_replay_resume),
        ("pg_stop_making_pinned_objects", pg_stop_making_pinned_objects),
        ("pg_sync_replication_slots", pg_sync_replication_slots),
    ] {
        registry.register_builtin(
            name,
            &[],
            OID_VOID,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(function),
        )?;
    }
    registry.register_builtin(
        "pg_get_wal_replay_pause_state",
        &[],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_get_wal_replay_pause_state),
    )?;
    registry.register_builtin(
        "pg_stat_clear_snapshot",
        &[],
        OID_VOID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        false,
        Implementation::Scalar(pg_stat_clear_snapshot),
    )?;
    for (name, function) in [
        (
            "pg_collation_actual_version",
            pg_collation_actual_version as crate::function::ScalarFn,
        ),
        (
            "pg_database_collation_actual_version",
            pg_database_collation_actual_version,
        ),
    ] {
        registry.register_builtin(
            name,
            &[OID_OID],
            OID_TEXT,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(function),
        )?;
    }
    for args in [&[OID_OID][..], &[OID_INT4], &[OID_INT8], &[OID_REGPROC], &[OID_REGPROCEDURE], &[OID_TEXT]] {
        registry.register_builtin(
            "pg_get_function_sqlbody",
            args,
            OID_TEXT,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(pg_get_function_sqlbody),
        )?;
    }
    for args in RELATION_SIGNATURES {
        registry.register_builtin(
            "pg_get_partition_constraintdef",
            args,
            OID_TEXT,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(pg_get_partition_constraintdef),
        )?;
    }

    // Row security and relation/column updatability.
    for args in [
        &[OID_TEXT][..],
        &[OID_OID],
        &[OID_INT4],
        &[OID_INT8],
        &[OID_REGCLASS],
    ] {
        registry.register_builtin(
            "row_security_active",
            args,
            OID_BOOL,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(row_security_active),
        )?;
    }
    for args in RELATION_BOOL_SIGNATURES {
        registry.register_builtin(
            "pg_relation_is_updatable",
            args,
            OID_INT4,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(pg_relation_is_updatable),
        )?;
    }
    for args in RELATION_ATT_BOOL_SIGNATURES {
        registry.register_builtin(
            "pg_column_is_updatable",
            args,
            OID_BOOL,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(pg_column_is_updatable),
        )?;
    }

    for args in RELATION_SIGNATURES {
        registry.register_builtin(
            "pg_relation_is_publishable",
            args,
            OID_BOOL,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(pg_relation_is_publishable),
        )?;
        registry.register_builtin(
            "brin_summarize_new_values",
            args,
            OID_INT4,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(brin_summarize_new_values),
        )?;
        registry.register_builtin(
            "gin_clean_pending_list",
            args,
            OID_INT8,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(gin_clean_pending_list),
        )?;
    }
    for args in [
        &[OID_REGCLASS, OID_INT8][..],
        &[OID_OID, OID_INT8],
        &[OID_INT4, OID_INT8],
        &[OID_INT8, OID_INT8],
        &[OID_TEXT, OID_INT8],
    ] {
        registry.register_builtin(
            "brin_summarize_range",
            args,
            OID_INT8,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(brin_summarize_range),
        )?;
        registry.register_builtin(
            "brin_desummarize_range",
            args,
            OID_BOOL,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(brin_desummarize_range),
        )?;
    }

    // Partition helpers.
    for args in RELATION_SIGNATURES {
        registry.register_builtin(
            "pg_partition_root",
            args,
            OID_REGCLASS,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(pg_partition_root),
        )?;
        registry.register_builtin(
            "pg_partition_ancestors",
            args,
            OID_REGCLASS_ARRAY,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(pg_partition_ancestors),
        )?;
    }

    // currtid2(text, tid) -> tid
    registry.register_builtin(
        "currtid2",
        &[OID_TEXT, OID_TID],
        OID_TID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(currtid2),
    )?;
    // Accept text second arg for convenience where tid literal cast is unavailable.
    registry.register_builtin(
        "currtid2",
        &[OID_TEXT, OID_TEXT],
        OID_TID,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(currtid2),
    )?;

    // pg_get_multixact_members(xid) -> setof record (empty when no multixact subsystem)
    registry.register_builtin(
        "pg_get_multixact_members",
        &[OID_XID],
        OID_TEXT_ARRAY,
        FunctionKind::Scalar,
        Volatility::Volatile,
        false,
        Implementation::Scalar(pg_get_multixact_members),
    )?;


    // Sequence/relation/default helpers without catalog or storage access.
    for args in RELATION_SIGNATURES {
        registry.register_builtin(
            "pg_sequence_last_value",
            args,
            OID_INT8,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(missing_value),
        )?;
    }
    for args in [
        &[OID_OID, OID_OID][..],
        &[OID_INT4, OID_INT4],
        &[OID_OID, OID_INT4],
        &[OID_INT4, OID_OID],
    ] {
        registry.register_builtin(
            "pg_filenode_relation",
            args,
            OID_REGCLASS,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(missing_value),
        )?;
    }
    for args in [
        &[OID_OID, OID_INT4][..],
        &[OID_INT4, OID_INT4],
    ] {
        registry.register_builtin(
            "pg_get_function_arg_default",
            args,
            OID_TEXT,
            FunctionKind::Scalar,
            Volatility::Stable,
            true,
            Implementation::Scalar(missing_value),
        )?;
    }
    registry.register_builtin(
        "pg_column_compression",
        &[OID_ANY],
        OID_TEXT,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(missing_value),
    )?;
    registry.register_builtin(
        "pg_column_toast_chunk_id",
        &[OID_ANY],
        OID_OID,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(missing_value),
    )?;

    // Backend control and administration functions.
    for (name, function) in [
        (
            "pg_terminate_backend",
            Implementation::Scalar(pg_terminate_backend),
        ),
        ("pg_cancel_backend", Implementation::Scalar(pg_cancel_backend)),
    ] {
        for args in [&[OID_INT4][..], &[OID_INT8][..]] {
            registry.register_builtin(
                name,
                args,
                OID_BOOL,
                FunctionKind::Scalar,
                Volatility::Volatile,
                true,
                function,
            )?;
        }
    }
    registry.register_builtin(
        "pg_terminate_backend",
        &[OID_INT4, OID_INT8],
        OID_BOOL,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_terminate_backend),
    )?;
    registry.register_builtin(
        "pg_blocking_pids",
        &[OID_INT4],
        OID_INT4_ARRAY,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_blocking_pids),
    )?;
    registry.register_builtin(
        "pg_trigger_depth",
        &[],
        OID_INT4,
        FunctionKind::Scalar,
        Volatility::Stable,
        true,
        Implementation::Scalar(pg_trigger_depth),
    )?;
    let stat_reset_functions: [(&str, &[u32], bool); 1] = [
        ("pg_stat_force_next_flush", &[], false),
    ];
    for (name, args, strict) in stat_reset_functions {
        registry.register_builtin(
            name,
            args,
            OID_VOID,
            FunctionKind::Scalar,
            Volatility::Volatile,
            strict,
            Implementation::Scalar(missing_value),
        )?;
    }
    for args in [
        &[OID_TEXT, OID_OID, OID_INT8][..],
        &[OID_TEXT, OID_OID, OID_OID],
    ] {
        registry.register_builtin(
            "pg_stat_have_stats",
            args,
            OID_BOOL,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(pg_stat_have_stats),
        )?;
    }
    registry.register_builtin(
        "pg_isolation_test_session_is_blocked",
        &[OID_INT4, OID_INT4_ARRAY],
        OID_BOOL,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_isolation_test_session_is_blocked),
    )?;
    registry.register_builtin(
        "pg_import_system_collations",
        &[OID_REGNAMESPACE],
        OID_INT4,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_import_system_collations),
    )?;
    registry.register_builtin(
        "pg_log_backend_memory_contexts",
        &[OID_INT4],
        OID_BOOL,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_log_backend_memory_contexts),
    )?;
    Ok(())
}

/// `current_database()`: returns the current database name.
fn current_database(_: &[Datum]) -> Result<Datum, FuncError> {
    if let Some(context) = session_context() {
        return Ok(Datum::Text(context.database));
    }
    Ok(Datum::Text("postgres".to_owned()))
}

/// `current_schema()`: returns the first schema on the search path.
fn current_schema(_: &[Datum]) -> Result<Datum, FuncError> {
    if let Some(context) = session_context() {
        return Ok(Datum::Text(context.current_schema));
    }
    Ok(Datum::Text("public".to_owned()))
}

/// `current_schemas(include_implicit)`: returns schemas on the search path.
fn current_schemas(args: &[Datum]) -> Result<Datum, FuncError> {
    let include_implicit = match args.first() {
        Some(Datum::Bool(value)) => *value,
        Some(other) => {
            return Err(FuncError::InvalidArgument(format!(
                "expected boolean, got {}",
                other.type_name()
            )));
        }
        None => {
            return Err(FuncError::InvalidArgument(
                "missing boolean argument".into(),
            ));
        }
    };
    let mut schemas = Vec::new();
    if include_implicit {
        schemas.push("pg_catalog".to_owned());
    }
    match session_context() {
        Some(context) => {
            if let Some(search_path) = context.setting("search_path") {
                for schema in search_path_schemas(search_path) {
                    if !schemas.contains(&schema) {
                        schemas.push(schema);
                    }
                }
            } else if !schemas.contains(&"public".to_owned()) {
                schemas.push("public".to_owned());
            }
        }
        None => schemas.push("public".to_owned()),
    }
    Ok(Datum::Array(
        schemas.into_iter().map(Datum::Text).collect(),
    ))
}

/// `current_user`: returns the current execution role.
fn current_user(_: &[Datum]) -> Result<Datum, FuncError> {
    if let Some(context) = session_context() {
        return Ok(Datum::Text(context.user));
    }
    Ok(Datum::Text("postgres".to_owned()))
}

/// `session_user`: returns the session login role.
fn session_user(_: &[Datum]) -> Result<Datum, FuncError> {
    if let Some(context) = session_context() {
        if !context.session_user.is_empty() {
            return Ok(Datum::Text(context.session_user));
        }
        return Ok(Datum::Text(context.user));
    }
    Ok(Datum::Text("postgres".to_owned()))
}

/// `system_user`: returns the authentication user (same as `session_user`).
fn system_user(args: &[Datum]) -> Result<Datum, FuncError> {
    session_user(args)
}

/// Extracts schema names from a `search_path` value, ignoring `$user`.
fn search_path_schemas(search_path: &str) -> Vec<String> {
    let mut schemas = Vec::new();
    for raw in search_path.split(',') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let unquoted = if trimmed.len() >= 2
            && trimmed.starts_with('"')
            && trimmed.ends_with('"')
        {
            trimmed[1..trimmed.len() - 1].replace("\"\"", "\"")
        } else {
            trimmed.to_owned()
        };
        if unquoted.is_empty() || unquoted == "$user" {
            continue;
        }
        if !schemas.contains(&unquoted) {
            schemas.push(unquoted);
        }
    }
    schemas
}

/// `inet_server_addr()`: server IP address of the current connection.
fn inet_server_addr(_: &[Datum]) -> Result<Datum, FuncError> {
    let Some(context) = session_context() else {
        return Ok(Datum::Null);
    };
    match context.server_addr.as_deref() {
        Some(addr) => Ok(Datum::Inet(
            addr.parse().map_err(|e: rusty_types::TypeError| {
                FuncError::InvalidArgument(e.to_string())
            })?,
        )),
        None => Ok(Datum::Null),
    }
}

/// `inet_server_port()`: server port of the current connection.
fn inet_server_port(_: &[Datum]) -> Result<Datum, FuncError> {
    let Some(context) = session_context() else {
        return Ok(Datum::Null);
    };
    Ok(context.server_port.map(Datum::Int4).unwrap_or(Datum::Null))
}

/// `inet_client_port()`: client port of the current connection.
fn inet_client_port(_: &[Datum]) -> Result<Datum, FuncError> {
    let Some(context) = session_context() else {
        return Ok(Datum::Null);
    };
    Ok(context.client_port.map(Datum::Int4).unwrap_or(Datum::Null))
}

/// `inet_client_addr()`: client IP address of the current connection.
fn inet_client_addr(_: &[Datum]) -> Result<Datum, FuncError> {
    let Some(context) = session_context() else {
        return Ok(Datum::Null);
    };
    match context.client_addr.as_deref() {
        Some(addr) => Ok(Datum::Inet(
            addr.parse().map_err(|e: rusty_types::TypeError| {
                FuncError::InvalidArgument(e.to_string())
            })?,
        )),
        None => Ok(Datum::Null),
    }
}

/// `pg_listening_channels()`: set-returning function represented as an array.
fn pg_listening_channels(_: &[Datum]) -> Result<Datum, FuncError> {
    let channels = session_context()
        .map(|context| {
            context
                .listening_channels
                .into_iter()
                .map(Datum::Text)
                .collect()
        })
        .unwrap_or_default();
    Ok(Datum::Array(channels))
}

/// `pg_notification_queue_usage()`: fraction of the queue in use.
fn pg_notification_queue_usage(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(0.0))
}

/// `get_current_ts_config()`: the default text search configuration.
fn get_current_ts_config(_: &[Datum]) -> Result<Datum, FuncError> {
    let configured = session_context()
        .and_then(|context| {
            context
                .setting("default_text_search_config")
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "english".to_owned());
    Ok(Datum::Text(configured))
}

/// `pg_current_xact_id_if_assigned()`: transaction IDs are server-owned.
fn pg_current_xact_id_if_assigned(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `txid_current()`: transaction IDs are server-owned.
fn txid_current(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `txid_current_if_assigned()`: transaction IDs are server-owned.
fn txid_current_if_assigned(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `pg_export_snapshot()`: constant exported snapshot identifier.
fn pg_export_snapshot(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("00000001-00000001-1".to_owned()))
}

/// `pg_backend_pid()`: backend process id.
fn pg_backend_pid(_: &[Datum]) -> Result<Datum, FuncError> {
    if let Some(context) = session_context() {
        return Ok(Datum::Int4(context.backend_pid));
    }
    Ok(Datum::Int4(0))
}

/// `version()`: returns a PostgreSQL-compatible version string.
fn version(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(
        "PostgreSQL 16.0 (Rusty PostgreSQL) on unknown, compiled by rustc".to_owned(),
    ))
}

/// `current_setting(name [, missing_ok])`: returns a configuration value.
fn current_setting(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    let missing_ok = match args.get(1) {
        None => false,
        Some(Datum::Bool(value)) => *value,
        Some(other) => return Err(wrong_type("boolean", Some(other))),
    };
    let value = match session_context() {
        Some(context) => context.setting(name).map(str::to_owned),
        None => setting_value(name),
    };
    match value {
        Some(value) => Ok(Datum::Text(value)),
        None if missing_ok => Ok(Datum::Null),
        None => Err(FuncError::Runtime {
            sqlstate: "42704",
            message: format!("unrecognized configuration parameter \"{name}\""),
        }),
    }
}

/// `set_config(name, value, is_local)`: minimal stub that echoes the value.
fn set_config(args: &[Datum]) -> Result<Datum, FuncError> {
    let _name = text_arg(args, 0)?;
    let value = text_arg(args, 1)?;
    let _is_local = bool_arg(args, 2)?;
    // Minimal stub: accept the request and return the requested value.
    Ok(Datum::Text(value.to_owned()))
}

fn setting_value(name: &str) -> Option<String> {
    match name.to_ascii_lowercase().as_str() {
        "server_version" => Some("16.0".to_owned()),
        "server_version_num" => Some("160000".to_owned()),
        "search_path" => Some("\"$user\", public".to_owned()),
        "server_encoding" => Some("UTF8".to_owned()),
        "client_encoding" => Some("UTF8".to_owned()),
        "timezone" | "time zone" => Some("UTC".to_owned()),
        "datestyle" | "date style" => Some("ISO, MDY".to_owned()),
        "integer_datetimes" => Some("on".to_owned()),
        "standard_conforming_strings" => Some("on".to_owned()),
        "application_name" => Some(String::new()),
        "is_superuser" => Some("on".to_owned()),
        "session_authorization" => Some("postgres".to_owned()),
        _ => None,
    }
}

fn text_arg(args: &[Datum], index: usize) -> Result<&str, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value),
        other => Err(wrong_type("text", other)),
    }
}

fn bool_arg(args: &[Datum], index: usize) -> Result<bool, FuncError> {
    match args.get(index) {
        Some(Datum::Bool(value)) => Ok(*value),
        other => Err(wrong_type("boolean", other)),
    }
}

fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => FuncError::InvalidArgument(format!(
            "expected {expected}, got {}",
            value.type_name()
        )),
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}


fn pg_is_in_recovery(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(false))
}

fn pg_is_in_backup(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(crate::catalog_extras::backup_in_progress()))
}

fn pg_postmaster_start_time(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("2026-01-01 00:00:00+00".to_owned()))
}

fn pg_conf_load_time(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("2026-01-01 00:00:00+00".to_owned()))
}

/// Extracts a relation reference, resolving well-known relation names and
/// numeric OIDs.
fn relation_oid_arg(args: &[Datum], index: usize) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(*value),
        Some(Datum::RegClass(value)) => Ok(value.0),
        Some(Datum::RegType(value)) => Ok(value.0),
        Some(Datum::RegRole(value)) => Ok(value.0),
        Some(Datum::RegNamespace(value)) => Ok(value.0),
        Some(Datum::RegProc(value)) => Ok(value.0),
        Some(Datum::Int4(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Text(value)) => Ok(resolve_relation_name(value).unwrap_or(0)),
        other => Err(wrong_type("regclass", other)),
    }
}

/// Extracts an integer attribute number.
fn int2_like_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int2(value)) => Ok(i32::from(*value)),
        Some(Datum::Int4(value)) => Ok(*value),
        Some(Datum::Int8(value)) => i32::try_from(*value).map_err(|_| FuncError::Overflow),
        other => Err(wrong_type("smallint", other)),
    }
}

/// Extracts a `bigint` argument.
fn int8_arg(args: &[Datum], index: usize) -> Result<i64, FuncError> {
    match args.get(index) {
        Some(Datum::Int2(value)) => Ok(i64::from(*value)),
        Some(Datum::Int4(value)) => Ok(i64::from(*value)),
        Some(Datum::Int8(value)) => Ok(*value),
        other => Err(wrong_type("bigint", other)),
    }
}

/// Returns whether `oid` is known to be a view from the installed catalog
/// introspection snapshot.
fn relation_is_view(oid: u32) -> bool {
    catalog_introspect().is_some_and(|data| data.viewdefs.contains_key(&oid))
}

/// A constant `void`/`NULL` result used by stub functions.
fn missing_value(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// Extracts a backend process id from an integer argument.
fn backend_pid_arg(args: &[Datum]) -> Result<i32, FuncError> {
    match args.first() {
        Some(Datum::Int2(value)) => Ok(i32::from(*value)),
        Some(Datum::Int4(value)) => Ok(*value),
        Some(Datum::Int8(value)) => {
            i32::try_from(*value).map_err(|_| FuncError::Overflow)
        }
        other => Err(wrong_type("integer", other)),
    }
}

/// `pg_cancel_backend(pid)`: cancels the statement running in another
/// backend through the session's backend-control provider.
///
/// Returns `false` when the process id does not belong to a live backend.
/// Without an installed provider (for example a bare registry call) the
/// request is reported as accepted.
fn pg_cancel_backend(args: &[Datum]) -> Result<Datum, FuncError> {
    let pid = backend_pid_arg(args)?;
    let cancelled = session_context()
        .and_then(|context| context.cancel_backend)
        .map_or(true, |cancel| cancel(pid));
    Ok(Datum::Bool(cancelled))
}

/// `pg_terminate_backend(pid)`: terminates another backend's connection
/// through the session's backend-control provider.
///
/// Returns `false` when the process id does not belong to a live backend.
/// Without an installed provider (for example a bare registry call) the
/// request is reported as accepted.
fn pg_terminate_backend(args: &[Datum]) -> Result<Datum, FuncError> {
    let pid = backend_pid_arg(args)?;
    let terminated = session_context()
        .and_then(|context| context.terminate_backend)
        .map_or(true, |terminate| terminate(pid));
    Ok(Datum::Bool(terminated))
}

/// `pg_blocking_pids(pid)`: no lock manager is tracked, so no backend blocks
/// the requested PID.
fn pg_blocking_pids(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Array(Vec::new()))
}

/// `pg_trigger_depth()`: no trigger is executing.
fn pg_trigger_depth(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(0))
}

/// `pg_stat_have_stats(kind, dboid, objoid)`: no statistics entries exist.
fn pg_stat_have_stats(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(false))
}

/// `pg_isolation_test_session_is_blocked(pid, blocked_pids)`: no sessions are
/// tracked as blocked.
fn pg_isolation_test_session_is_blocked(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(false))
}

/// `pg_import_system_collations(schema)`: no collations are imported.
fn pg_import_system_collations(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(0))
}

/// `pg_log_backend_memory_contexts(pid)`: reported as queued.
fn pg_log_backend_memory_contexts(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(true))
}

/// `current_query()`: the text of the current query.
///
/// The registry has no active portal, so this returns the empty string.
fn current_query(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(String::new()))
}

/// `getpgusername()`: the current user name.
fn getpgusername(_: &[Datum]) -> Result<Datum, FuncError> {
    if let Some(context) = session_context() {
        return Ok(Datum::Text(context.user));
    }
    Ok(Datum::Text("postgres".to_owned()))
}

/// `pg_notify(channel, payload)`: queues an asynchronous notification through
/// the session's notify provider and returns `void`.
///
/// Without a session provider (for example a bare registry call) the
/// arguments are validated and the notification is dropped.
fn pg_notify(args: &[Datum]) -> Result<Datum, FuncError> {
    match (args.first(), args.get(1)) {
        (Some(Datum::Null), _) | (_, Some(Datum::Null)) => {}
        _ => {
            let channel = text_arg(args, 0)?;
            let payload = text_arg(args, 1)?;
            if let Some(context) = session_context()
                && let Some(notify) = &context.notify
            {
                notify(channel.to_owned(), payload.to_owned());
            }
        }
    }
    Ok(Datum::Null)
}

/// `pg_reload_conf()`: signal the postmaster to reload configuration.
fn pg_reload_conf(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(true))
}

/// `pg_rotate_logfile()`: no logging collector is running.
fn pg_rotate_logfile(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(false))
}

/// `pg_is_wal_replay_paused()`: whether WAL replay is paused.
fn pg_is_wal_replay_paused(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(WAL_REPLAY_PAUSED.load(Ordering::SeqCst)))
}

/// `pg_wal_replay_pause()`: pauses WAL replay.
fn pg_wal_replay_pause(_: &[Datum]) -> Result<Datum, FuncError> {
    WAL_REPLAY_PAUSED.store(true, Ordering::SeqCst);
    Ok(Datum::Null)
}

/// `pg_wal_replay_resume()`: resumes WAL replay.
fn pg_wal_replay_resume(_: &[Datum]) -> Result<Datum, FuncError> {
    WAL_REPLAY_PAUSED.store(false, Ordering::SeqCst);
    Ok(Datum::Null)
}

/// `pg_stop_making_pinned_objects()`: initdb bootstrap hook.
///
/// This engine has no pinned-object bootstrap mode, so this is a safe no-op.
fn pg_stop_making_pinned_objects(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `pg_sync_replication_slots()`: sync slots from primary to standby.
///
/// No replication slot subsystem is wired into this engine, so this is a
/// safe no-op.
fn pg_sync_replication_slots(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `pg_get_wal_replay_pause_state()`: current WAL replay pause state.
fn pg_get_wal_replay_pause_state(_: &[Datum]) -> Result<Datum, FuncError> {
    let state = if WAL_REPLAY_PAUSED.load(Ordering::SeqCst) {
        "paused"
    } else {
        "not paused"
    };
    Ok(Datum::Text(state.to_owned()))
}

/// `pg_jit_available()`: JIT compilation is not available.
fn pg_jit_available(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(false))
}

/// `pg_numa_available()`: NUMA support is not available.
fn pg_numa_available(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(false))
}

/// `pg_stat_clear_snapshot()`: discards the statistics snapshot.
fn pg_stat_clear_snapshot(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `pg_collation_actual_version(oid)`: unavailable without catalog state.
fn pg_collation_actual_version(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `pg_database_collation_actual_version(oid)`: unavailable without state.
fn pg_database_collation_actual_version(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `pg_get_function_sqlbody(oid)`: return SQL body when available.
fn pg_get_function_sqlbody(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    if oid == 0 {
        return Ok(Datum::Null);
    }
    crate::catalog_extras::pg_get_function_sqlbody_oid(oid)
}

/// `pg_get_partition_constraintdef(oid)`: return partition constraint.
fn pg_get_partition_constraintdef(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    if oid == 0 {
        return Ok(Datum::Null);
    }
    crate::catalog_extras::pg_get_partition_constraintdef_oid(oid)
}

/// `pg_relation_is_publishable(relation)`: every relation is publishable.
fn pg_relation_is_publishable(args: &[Datum]) -> Result<Datum, FuncError> {
    let _oid = relation_oid_arg(args, 0)?;
    Ok(Datum::Bool(true))
}

/// `brin_summarize_new_values(relation)`: summarize unsummarized BRIN ranges.
fn brin_summarize_new_values(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    if oid == 0 {
        return Ok(Datum::Int4(0));
    }
    crate::catalog_extras::brin_summarize_new_values_relation(oid)
}

/// `brin_summarize_range(relation, block)`.
fn brin_summarize_range(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    let block = int8_arg(args, 1)?;
    if oid == 0 || block < 0 {
        return Ok(Datum::Int8(0));
    }
    crate::catalog_extras::brin_summarize_range_relation(oid, block)
}

/// `brin_desummarize_range(relation, block)`.
fn brin_desummarize_range(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    let block = int8_arg(args, 1)?;
    if oid == 0 || block < 0 {
        return Ok(Datum::Bool(false));
    }
    crate::catalog_extras::brin_desummarize_range_relation(oid, block)
}

/// `gin_clean_pending_list(index)`: clean GIN pending list and return count.
fn gin_clean_pending_list(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    if oid == 0 {
        return Ok(Datum::Int8(0));
    }
    crate::catalog_extras::gin_clean_pending_list_relation(oid)
}

/// `row_security_active(relation)`: whether RLS applies for current role.
fn row_security_active(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    if oid == 0 {
        return Ok(Datum::Bool(false));
    }
    if let Some(ctx) = session_context() {
        if matches!(
            ctx.setting("row_security").map(|v| v.trim().to_ascii_lowercase()).as_deref(),
            Some("off" | "false" | "0")
        ) {
            // PostgreSQL errors when row_security is off and RLS would apply;
            // reporting inactive here keeps the function deterministic.
            return Ok(Datum::Bool(false));
        }
    }
    crate::catalog_extras::row_security_active_relation(oid)
}

/// `pg_relation_is_updatable(relation, include_triggers)`.
///
/// The event bitmask is 4 (INSERT) | 8 (UPDATE) | 16 (DELETE) = 28 for an
/// ordinary table. Relations known to be views through the catalog snapshot
/// are not updatable (0), as are the invalid OID 0.
fn pg_relation_is_updatable(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    match args.get(1) {
        Some(Datum::Bool(_)) => {}
        other => return Err(wrong_type("boolean", other)),
    }
    if oid == 0 || relation_is_view(oid) {
        Ok(Datum::Int4(0))
    } else {
        Ok(Datum::Int4(28))
    }
}

/// `pg_column_is_updatable(relation, attnum, include_triggers)`.
///
/// Positive columns of ordinary tables are updatable; system columns
/// (`attnum <= 0`), invalid relations and views are not.
fn pg_column_is_updatable(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    let attnum = int2_like_arg(args, 1)?;
    match args.get(2) {
        Some(Datum::Bool(_)) => {}
        other => return Err(wrong_type("boolean", other)),
    }
    let updatable = oid != 0 && attnum > 0 && !relation_is_view(oid);
    Ok(Datum::Bool(updatable))
}

/// `pg_partition_root(relation)`: the top-most parent of a partition tree.
///
/// The registry has no partition catalog, so the input relation is treated as
/// its own root and returned unchanged.
fn pg_partition_root(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Oid(relation_oid_arg(args, 0)?))
}

/// `pg_partition_ancestors(relation)`: ancestors including the relation itself.
///
/// Returned as a `regclass[]` array (this crate's set-returning convention);
/// without partition catalog state it contains only the input relation.
fn pg_partition_ancestors(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = relation_oid_arg(args, 0)?;
    Ok(Datum::Array(vec![Datum::Oid(oid)]))
}

/// `currtid2(relation text, tid tid) -> tid`.
///
/// Returns the latest version's TID for a tuple. This engine has no HOT
/// chain / heap-version visibility in the function layer, so we return the
/// input TID unchanged when the relation argument is present. This matches
/// PostgreSQL's behavior when the tuple has no newer version.
fn currtid2(args: &[Datum]) -> Result<Datum, FuncError> {
    // relation name argument (text) - accept but no catalog lookup available here.
    match args.first() {
        Some(Datum::Text(_)) => {}
        Some(other) => return Err(wrong_type("text", Some(other))),
        None => return Err(wrong_type("text", None)),
    }
    match args.get(1) {
        Some(Datum::Tid(tid)) => Ok(Datum::Tid(*tid)),
        Some(Datum::Text(text)) => {
            let tid = rusty_types::catalog::Tid::parse(text)
                .map_err(|e| FuncError::InvalidArgument(e.to_string()))?;
            Ok(Datum::Tid(tid))
        }
        other => Err(wrong_type("tid", other)),
    }
}

/// `pg_get_multixact_members(multixid xid) -> setof record`.
///
/// No multixact subsystem exists in this engine, so this returns an empty set.
fn pg_get_multixact_members(args: &[Datum]) -> Result<Datum, FuncError> {
    // validate argument type
    match args.first() {
        Some(Datum::Xid(_)) | Some(Datum::Int4(_)) | Some(Datum::Int8(_)) => {}
        Some(Datum::Null) => return Ok(Datum::Null),
        Some(other) => return Err(wrong_type("xid", Some(other))),
        None => return Err(wrong_type("xid", None)),
    }
    Ok(Datum::Array(Vec::new()))
}
