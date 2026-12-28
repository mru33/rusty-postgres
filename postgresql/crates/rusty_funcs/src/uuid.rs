//! UUID functions.

use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT4, OID_TEXT, OID_UUID};
use rusty_types::uuid::Uuid;

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Registers UUID generators, comparisons and output.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    registry.register_builtin(
        "gen_random_uuid",
        &[],
        OID_UUID,
        crate::function::FunctionKind::Scalar,
        crate::function::Volatility::Volatile,
        true,
        crate::function::Implementation::Scalar(gen_random_uuid),
    )?;
    registry.register_builtin(
        "uuid_generate_v4",
        &[],
        OID_UUID,
        crate::function::FunctionKind::Scalar,
        crate::function::Volatility::Volatile,
        true,
        crate::function::Implementation::Scalar(gen_random_uuid),
    )?;
    scalar(
        registry,
        "uuid_send",
        &[OID_UUID],
        OID_TEXT,
        true,
        uuid_send,
    )?;
    scalar(
        registry,
        "uuid_cmp",
        &[OID_UUID, OID_UUID],
        OID_INT4,
        true,
        uuid_cmp,
    )?;
    scalar(
        registry,
        "uuid_eq",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_eq,
    )?;
    scalar(
        registry,
        "uuid_ne",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_ne,
    )?;
    scalar(
        registry,
        "uuid_lt",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_lt,
    )?;
    scalar(
        registry,
        "uuid_le",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_le,
    )?;
    scalar(
        registry,
        "uuid_gt",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_gt,
    )?;
    scalar(
        registry,
        "uuid_ge",
        &[OID_UUID, OID_UUID],
        OID_BOOL,
        true,
        uuid_ge,
    )?;
    Ok(())
}

/// Extracts a UUID argument.
fn uuid_arg(args: &[Datum], index: usize) -> Result<Uuid, FuncError> {
    match args.get(index) {
        Some(Datum::Uuid(value)) => Ok(*value),
        other => Err(FuncError::InvalidArgument(match other {
            Some(value) => format!("expected uuid, got {}", value.type_name()),
            None => "missing uuid argument".to_owned(),
        })),
    }
}

/// `gen_random_uuid()`.
fn gen_random_uuid(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Uuid(Uuid::new_v4()))
}

/// `uuid_send(uuid)`: the canonical text form.
fn uuid_send(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Text(uuid_arg(args, 0)?.to_string()))
}

/// `uuid_cmp(a, b)`.
fn uuid_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let ordering = uuid_arg(args, 0)?.cmp(&uuid_arg(args, 1)?);
    Ok(Datum::Int4(match ordering {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

/// Defines one boolean UUID comparison.
macro_rules! uuid_compare {
    ($name:ident, $body:expr) => {
        fn $name(args: &[Datum]) -> Result<Datum, FuncError> {
            let left = uuid_arg(args, 0)?;
            let right = uuid_arg(args, 1)?;
            let predicate: fn(&Uuid, &Uuid) -> bool = $body;
            Ok(Datum::Bool(predicate(&left, &right)))
        }
    };
}

uuid_compare!(uuid_eq, |left, right| left == right);
uuid_compare!(uuid_ne, |left, right| left != right);
uuid_compare!(uuid_lt, |left, right| left < right);
uuid_compare!(uuid_le, |left, right| left <= right);
uuid_compare!(uuid_gt, |left, right| left > right);
uuid_compare!(uuid_ge, |left, right| left >= right);
