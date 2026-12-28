//! Sequence function signatures.
//!
//! Sequence state lives in the server's storage engine. The embedding server
//! installs a runtime provider through [`set_sequence_provider`] so
//! `nextval`, `currval`, `setval` and `lastval` are evaluated when the
//! expression runs, once per row. Without a provider the functions report that
//! they need the server storage engine.

use std::cell::RefCell;
use std::sync::Arc;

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

/// Callback evaluating a sequence function against server-owned state.
///
/// The name is one of `nextval`, `currval`, `setval` or `lastval`.
pub type SequenceProvider =
    Arc<dyn Fn(&str, &[Datum]) -> Result<Datum, FuncError> + Send + Sync>;

thread_local! {
    /// Per-thread sequence provider used by the built-in sequence functions.
    static SEQUENCE_PROVIDER: RefCell<Option<SequenceProvider>> = const { RefCell::new(None) };
}

/// Installs the sequence provider for the current thread.
///
/// Passing `None` clears the provider and restores the unsupported error.
pub fn set_sequence_provider(provider: Option<SequenceProvider>) {
    SEQUENCE_PROVIDER.with(|slot| *slot.borrow_mut() = provider);
}

/// Invokes the installed sequence provider.
fn sequence_function(name: &str, args: &[Datum]) -> Result<Datum, FuncError> {
    let provider = SEQUENCE_PROVIDER.with(|slot| slot.borrow().clone());
    match provider {
        Some(provider) => provider(name, args),
        None => Err(FuncError::Unsupported(
            "sequence functions require the server storage engine".to_owned(),
        )),
    }
}

/// `nextval(...)`.
fn nextval_function(args: &[Datum]) -> Result<Datum, FuncError> {
    sequence_function("nextval", args)
}

/// `currval(...)`.
fn currval_function(args: &[Datum]) -> Result<Datum, FuncError> {
    sequence_function("currval", args)
}

/// `setval(...)`.
fn setval_function(args: &[Datum]) -> Result<Datum, FuncError> {
    sequence_function("setval", args)
}

/// `lastval()`.
fn lastval_function(args: &[Datum]) -> Result<Datum, FuncError> {
    sequence_function("lastval", args)
}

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
            Implementation::Scalar(nextval_function),
        )?;
        registry.register_builtin(
            "currval",
            args,
            OID_INT8,
            FunctionKind::Scalar,
            Volatility::Volatile,
            true,
            Implementation::Scalar(currval_function),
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
            Implementation::Scalar(setval_function),
        )?;
    }
    registry.register_builtin(
        "lastval",
        &[],
        OID_INT8,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(lastval_function),
    )?;
    Ok(())
}
