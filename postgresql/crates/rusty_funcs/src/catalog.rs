//! `pg_lsn` and `xid8` functions.

use rusty_types::catalog::{PgLsn, Xid8};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{OID_BOOL, OID_NUMERIC, OID_PG_LSN, OID_XID8};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, ScalarFn, Volatility};
use crate::registry::Registry;

/// Registers `pg_lsn` and `xid8` functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    registry.register_builtin(
        "+",
        &[OID_PG_LSN, OID_NUMERIC],
        OID_PG_LSN,
        FunctionKind::Scalar,
        Volatility::Immutable,
        true,
        Implementation::Scalar(lsn_add),
    )?;
    registry.register_builtin(
        "+",
        &[OID_NUMERIC, OID_PG_LSN],
        OID_PG_LSN,
        FunctionKind::Scalar,
        Volatility::Immutable,
        true,
        Implementation::Scalar(lsn_add_reverse),
    )?;
    registry.register_builtin(
        "-",
        &[OID_PG_LSN, OID_NUMERIC],
        OID_PG_LSN,
        FunctionKind::Scalar,
        Volatility::Immutable,
        true,
        Implementation::Scalar(lsn_sub_numeric),
    )?;
    registry.register_builtin(
        "-",
        &[OID_PG_LSN, OID_PG_LSN],
        OID_NUMERIC,
        FunctionKind::Scalar,
        Volatility::Immutable,
        true,
        Implementation::Scalar(lsn_sub_lsn),
    )?;
    for (name, function) in [
        ("=", lsn_eq as ScalarFn),
        ("<>", lsn_ne),
        ("<", lsn_lt),
        ("<=", lsn_le),
        (">", lsn_gt),
        (">=", lsn_ge),
    ] {
        registry.register_builtin(
            name,
            &[OID_PG_LSN, OID_PG_LSN],
            OID_BOOL,
            FunctionKind::Scalar,
            Volatility::Immutable,
            true,
            Implementation::Scalar(function),
        )?;
    }
    for (name, function) in [
        ("=", xid8_eq as ScalarFn),
        ("<>", xid8_ne),
        ("<", xid8_lt),
        ("<=", xid8_le),
        (">", xid8_gt),
        (">=", xid8_ge),
    ] {
        registry.register_builtin(
            name,
            &[OID_XID8, OID_XID8],
            OID_BOOL,
            FunctionKind::Scalar,
            Volatility::Immutable,
            true,
            Implementation::Scalar(function),
        )?;
    }
    registry.register_builtin(
        "pg_current_xact_id",
        &[],
        OID_XID8,
        FunctionKind::Scalar,
        Volatility::Volatile,
        true,
        Implementation::Scalar(pg_current_xact_id),
    )?;
    for (name, args, ret, function) in [
        (
            "pg_lsn_mi",
            &[OID_PG_LSN, OID_PG_LSN][..],
            OID_NUMERIC,
            lsn_sub_lsn as crate::function::ScalarFn,
        ),
        (
            "pg_lsn_pli",
            &[OID_PG_LSN, OID_NUMERIC],
            OID_PG_LSN,
            lsn_add,
        ),
        (
            "pg_lsn_mii",
            &[OID_PG_LSN, OID_NUMERIC],
            OID_PG_LSN,
            lsn_sub_numeric,
        ),
        (
            "numeric_pl_pg_lsn",
            &[OID_NUMERIC, OID_PG_LSN],
            OID_PG_LSN,
            lsn_add_reverse,
        ),
    ] {
        registry.register_builtin(
            name,
            args,
            ret,
            FunctionKind::Scalar,
            Volatility::Immutable,
            true,
            Implementation::Scalar(function),
        )?;
    }
    Ok(())
}

/// Extracts a `pg_lsn` argument.
fn lsn_arg(args: &[Datum], index: usize) -> Result<PgLsn, FuncError> {
    match args.get(index) {
        Some(Datum::PgLsn(value)) => Ok(*value),
        other => Err(wrong_type("pg_lsn", other)),
    }
}

/// Extracts a numeric argument.
fn numeric_arg(args: &[Datum], index: usize) -> Result<Numeric, FuncError> {
    match args.get(index) {
        Some(Datum::Numeric(value)) => Ok(value.clone()),
        other => Err(wrong_type("numeric", other)),
    }
}

/// Extracts an `xid8` argument.
fn xid8_arg(args: &[Datum], index: usize) -> Result<Xid8, FuncError> {
    match args.get(index) {
        Some(Datum::Xid8(value)) => Ok(*value),
        other => Err(wrong_type("xid8", other)),
    }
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

/// Converts a numeric offset to a signed byte count.
fn lsn_offset(value: &Numeric) -> Result<i128, FuncError> {
    let text = value.to_string();
    text.parse::<i128>()
        .map_err(|_| FuncError::InvalidArgument(format!("pg_lsn out of range: {text}")))
}

/// Adds a signed byte offset to an LSN, checking the result range.
fn shift_lsn(lsn: PgLsn, offset: i128) -> Result<Datum, FuncError> {
    let target = i128::from(lsn.0)
        .checked_add(offset)
        .ok_or(FuncError::Overflow)?;
    if !(0..=i128::from(u64::MAX)).contains(&target) {
        return Err(FuncError::Overflow);
    }
    Ok(Datum::PgLsn(PgLsn(target as u64)))
}

/// `pg_lsn + numeric`.
fn lsn_add(args: &[Datum]) -> Result<Datum, FuncError> {
    let lsn = lsn_arg(args, 0)?;
    let offset = lsn_offset(&numeric_arg(args, 1)?)?;
    shift_lsn(lsn, offset)
}

/// `numeric + pg_lsn`.
fn lsn_add_reverse(args: &[Datum]) -> Result<Datum, FuncError> {
    let offset = lsn_offset(&numeric_arg(args, 0)?)?;
    let lsn = lsn_arg(args, 1)?;
    shift_lsn(lsn, offset)
}

/// `pg_lsn - numeric`.
fn lsn_sub_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let lsn = lsn_arg(args, 0)?;
    let offset = lsn_offset(&numeric_arg(args, 1)?)?;
    let offset = offset.checked_neg().ok_or(FuncError::Overflow)?;
    shift_lsn(lsn, offset)
}

/// `pg_lsn - pg_lsn`.
fn lsn_sub_lsn(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = lsn_arg(args, 0)?;
    let right = lsn_arg(args, 1)?;
    let difference = left.difference(right).to_string();
    Numeric::parse(&difference)
        .map(Datum::Numeric)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// Defines one boolean comparison function.
macro_rules! comparison {
    ($name:ident, $extract:ident, $operator:tt) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            Ok(Datum::Bool(
                $extract(args, 0)? $operator $extract(args, 1)?,
            ))
        }
    };
}

comparison!(lsn_eq, lsn_arg, ==);
comparison!(lsn_ne, lsn_arg, !=);
comparison!(lsn_lt, lsn_arg, <);
comparison!(lsn_le, lsn_arg, <=);
comparison!(lsn_gt, lsn_arg, >);
comparison!(lsn_ge, lsn_arg, >=);
comparison!(xid8_eq, xid8_arg, ==);
comparison!(xid8_ne, xid8_arg, !=);
comparison!(xid8_lt, xid8_arg, <);
comparison!(xid8_le, xid8_arg, <=);
comparison!(xid8_gt, xid8_arg, >);
comparison!(xid8_ge, xid8_arg, >=);

/// `pg_current_xact_id()`: the transaction ID is owned by the server.
fn pg_current_xact_id(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Null)
}
