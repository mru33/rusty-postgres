//! Session and system information functions.
//!
//! These functions provide PostgreSQL-compatible shapes for common client and
//! psql introspection queries. Values that require server session context
//! return small static placeholders.

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_INET, OID_INT4, OID_NAME, OID_NAME_ARRAY, OID_TEXT,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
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
