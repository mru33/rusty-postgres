//! Sequence function signatures.
//!
//! Sequence state lives in the server's storage engine. The engine evaluates
//! `nextval`, `currval`, `setval` and `lastval` against its DDL metadata and
//! rewrites calls into literal values before planning. The registry entries
//! here only provide the signatures for type analysis, `Describe` and direct
//! calls to [`crate::Registry`].

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT8, OID_OID, OID_REGCLASS, OID_TEXT};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::registry::Registry;

const ARG_TEXT: &[u32] = &[OID_TEXT];
const ARG_OID: &[u32] = &[OID_OID];
const ARG_REGCLASS: &[u32] = &[OID_REGCLASS];
const ARG_TEXT_INT8: &[u32] = &[OID_TEXT, OID_INT8];
const ARG_OID_INT8: &[u32] = &[OID_OID, OID_INT8];
const ARG_REGCLASS_INT8: &[u32] = &[OID_REGCLASS, OID_INT8];
const ARG_TEXT_INT8_BOOL: &[u32] = &[OID_TEXT, OID_INT8, OID_BOOL];
const ARG_OID_INT8_BOOL: &[u32] = &[OID_OID, OID_INT8, OID_BOOL];
const ARG_REGCLASS_INT8_BOOL: &[u32] = &[OID_REGCLASS, OID_INT8, OID_BOOL];

/// Registers the sequence function signatures.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for args in [ARG_TEXT, ARG_OID, ARG_REGCLASS] {
        registry.register_builtin(
            "nextval",
            args,
            OID_INT8,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(sequence_function),
        )?;
        registry.register_builtin(
            "currval",
            args,
            OID_INT8,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(sequence_function),
        )?;
    }
    for args in [
        ARG_TEXT_INT8,
        ARG_OID_INT8,
        ARG_REGCLASS_INT8,
        ARG_TEXT_INT8_BOOL,
        ARG_OID_INT8_BOOL,
        ARG_REGCLASS_INT8_BOOL,
    ] {
        registry.register_builtin(
            "setval",
            args,
            OID_INT8,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(sequence_function),
        )?;
    }
    registry.register_builtin(
        "lastval",
        &[],
        OID_INT8,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(sequence_function),
    )?;
    Ok(())
}

/// Reports that sequence functions need the server's sequence state.
fn sequence_function(_: &[Datum]) -> Result<Datum, FuncError> {
    Err(FuncError::Unsupported(
        "sequence functions require the server storage engine".to_owned(),
    ))
}
