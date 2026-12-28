//! Session and system information functions.
//!
//! These functions provide PostgreSQL-compatible shapes for common client and
//! psql introspection queries. Values that require server session context
//! return small static placeholders.

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_FLOAT8, OID_INET, OID_INT4, OID_NAME, OID_NAME_ARRAY, OID_TEXT, OID_XID8,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::Registry;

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
    Ok(())
}

/// `current_database()`: returns the current database name.
fn current_database(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("postgres".to_owned()))
}

/// `current_schema()`: returns the first schema on the search path.
fn current_schema(_: &[Datum]) -> Result<Datum, FuncError> {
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
        schemas.push(Datum::Text("pg_catalog".to_owned()));
    }
    schemas.push(Datum::Text("public".to_owned()));
    Ok(Datum::Array(schemas))
}

/// `current_user`: returns the current execution role.
fn current_user(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("postgres".to_owned()))
}

/// `session_user`: returns the session login role.
fn session_user(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("postgres".to_owned()))
}

/// `inet_server_addr()`: server address, unavailable without session context.
fn inet_server_addr(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `inet_server_port()`: server port, unavailable without session context.
fn inet_server_port(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `inet_client_addr()`: client address, unavailable without session context.
fn inet_client_addr(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `pg_listening_channels()`: set-returning function represented as an array.
fn pg_listening_channels(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Array(Vec::new()))
}

/// `pg_notification_queue_usage()`: fraction of the queue in use.
fn pg_notification_queue_usage(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(0.0))
}

/// `get_current_ts_config()`: the default text search configuration.
fn get_current_ts_config(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("english".to_owned()))
}

/// `pg_current_xact_id_if_assigned()`: transaction IDs are server-owned.
fn pg_current_xact_id_if_assigned(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `txid_current()`: transaction IDs are server-owned.
fn txid_current(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}

/// `pg_backend_pid()`: backend process id, placeholder without session context.
fn pg_backend_pid(_: &[Datum]) -> Result<Datum, FuncError> {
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
    match setting_value(name) {
        Some(value) => Ok(Datum::Text(value)),
        None if missing_ok => Ok(Datum::Null),
        None => Err(FuncError::InvalidArgument(format!(
            "unrecognized configuration parameter \"{}\"",
            name
        ))),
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
    Ok(Datum::Bool(false))
}

fn pg_postmaster_start_time(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("2026-01-01 00:00:00+00".to_owned()))
}

fn pg_conf_load_time(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text("2026-01-01 00:00:00+00".to_owned()))
}
