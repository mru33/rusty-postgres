//! Built-in trigger function placeholders.
//!
//! PostgreSQL provides `tsvector_update_trigger`,
//! `tsvector_update_trigger_column` and
//! `suppress_redundant_updates_trigger` as built-in C functions returning the
//! `trigger` pseudo-type. The server executes them in its trigger firing path;
//! registering them here gives them stable `pg_proc` rows and OIDs. Calling
//! one directly as an ordinary scalar function is not supported.

use rusty_types::datum::Datum;
use rusty_types::oid::OID_TRIGGER;

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::Registry;

/// Registers the built-in trigger functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for name in [
        "tsvector_update_trigger",
        "tsvector_update_trigger_column",
        "suppress_redundant_updates_trigger",
    ] {
        registry.register_builtin(
            name,
            &[],
            OID_TRIGGER,
            FunctionKind::Scalar,
            Volatility::Immutable,
            false,
            Implementation::Scalar(trigger_function_stub),
        )?;
    }
    Ok(())
}

/// Placeholder called when a trigger function is evaluated as a scalar
/// expression.
fn trigger_function_stub(_args: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported(
        "built-in trigger function".to_owned(),
    ))
}
