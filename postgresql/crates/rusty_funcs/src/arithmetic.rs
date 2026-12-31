//! Arithmetic functions with PostgreSQL's overflow and division rules.

use rusty_types::TypeError;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_NUMERIC,
};

use crate::error::FuncError;
use crate::math;
use crate::numeric_ops;
use crate::registry::{OID_ANY, Registry, scalar};

/// Registers the operator aliases `+ - * /` for one arithmetic family.
macro_rules! register_symbols {
    ($registry:expr, $oid:expr, $plus:ident, $minus:ident, $times:ident, $slash:ident) => {{
        scalar($registry, "+", &[$oid, $oid], $oid, true, $plus)?;
        scalar($registry, "-", &[$oid, $oid], $oid, true, $minus)?;
        scalar($registry, "*", &[$oid, $oid], $oid, true, $times)?;
        scalar($registry, "/", &[$oid, $oid], $oid, true, $slash)?;
    }};
}

/// Registers integer, numeric and floating-point arithmetic.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    for (oid, ops) in [
        (
            OID_INT2,
            IntOps {
                add: int2pl,
                sub: int2mi,
                mul: int2mul,
                div: int2div,
                rem: int2mod,
                neg: int2um,
            },
        ),
        (
            OID_INT4,
            IntOps {
                add: int4pl,
                sub: int4mi,
                mul: int4mul,
                div: int4div,
                rem: int4mod,
                neg: int4um,
            },
        ),
        (
            OID_INT8,
            IntOps {
                add: int8pl,
                sub: int8mi,
                mul: int8mul,
                div: int8div,
                rem: int8mod,
                neg: int8um,
            },
        ),
    ] {
        register_int(registry, oid, ops)?;
    }

    scalar(
        registry,
        "numeric_add",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        numeric_add,
    )?;
    scalar(
        registry,
        "numeric_sub",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        numeric_sub,
    )?;
    scalar(
        registry,
        "numeric_mul",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        numeric_mul,
    )?;
    scalar(
        registry,
        "numeric_div",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        numeric_div,
    )?;
    scalar(
        registry,
        "numeric_mod",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        numeric_mod,
    )?;
    scalar(
        registry,
        "%",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        numeric_mod,
    )?;
    scalar(
        registry,
        "numeric_uminus",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        numeric_uminus,
    )?;

    for (oid, ops) in [
        (
            OID_FLOAT4,
            FloatOps {
                add: float4pl,
                sub: float4mi,
                mul: float4mul,
                div: float4div,
                neg: float4um,
            },
        ),
        (
            OID_FLOAT8,
            FloatOps {
                add: float8pl,
                sub: float8mi,
                mul: float8mul,
                div: float8div,
                neg: float8um,
            },
        ),
    ] {
        register_float(registry, oid, ops)?;
    }

    register_symbols!(registry, OID_INT2, int2pl, int2mi, int2mul, int2div);
    register_symbols!(registry, OID_INT4, int4pl, int4mi, int4mul, int4div);
    register_symbols!(registry, OID_INT8, int8pl, int8mi, int8mul, int8div);
    register_symbols!(
        registry,
        OID_NUMERIC,
        numeric_add,
        numeric_sub,
        numeric_mul,
        numeric_div
    );
    register_symbols!(
        registry, OID_FLOAT4, float4pl, float4mi, float4mul, float4div
    );
    register_symbols!(
        registry, OID_FLOAT8, float8pl, float8mi, float8mul, float8div
    );

    register_mixed_int(registry)?;
    register_bitwise(registry)?;
    register_numeric_helpers(registry)?;
    register_float_helpers(registry)?;
    Ok(())
}

/// Registers the mixed-width integer arithmetic functions.
fn register_mixed_int(registry: &mut Registry) -> Result<(), FuncError> {
    let int24 = &[OID_INT2, OID_INT4];
    for (name, function) in [
        ("int24pl", int24pl as crate::function::ScalarFn),
        ("int24mi", int24mi),
        ("int24mul", int24mul),
        ("int24div", int24div),
    ] {
        scalar(registry, name, int24, OID_INT4, true, function)?;
    }
    let int42 = &[OID_INT4, OID_INT2];
    for (name, function) in [
        ("int42pl", int42pl as crate::function::ScalarFn),
        ("int42mi", int42mi),
        ("int42mul", int42mul),
        ("int42div", int42div),
    ] {
        scalar(registry, name, int42, OID_INT4, true, function)?;
    }
    let int28 = &[OID_INT2, OID_INT8];
    for (name, function) in [
        ("int28pl", int28pl as crate::function::ScalarFn),
        ("int28mi", int28mi),
        ("int28mul", int28mul),
        ("int28div", int28div),
    ] {
        scalar(registry, name, int28, OID_INT8, true, function)?;
    }
    let int82 = &[OID_INT8, OID_INT2];
    for (name, function) in [
        ("int82pl", int82pl as crate::function::ScalarFn),
        ("int82mi", int82mi),
        ("int82mul", int82mul),
        ("int82div", int82div),
    ] {
        scalar(registry, name, int82, OID_INT8, true, function)?;
    }
    let int48 = &[OID_INT4, OID_INT8];
    for (name, function) in [
        ("int48pl", int48pl as crate::function::ScalarFn),
        ("int48mi", int48mi),
        ("int48mul", int48mul),
        ("int48div", int48div),
    ] {
        scalar(registry, name, int48, OID_INT8, true, function)?;
    }
    let int84 = &[OID_INT8, OID_INT4];
    for (name, function) in [
        ("int84pl", int84pl as crate::function::ScalarFn),
        ("int84mi", int84mi),
        ("int84mul", int84mul),
        ("int84div", int84div),
    ] {
        scalar(registry, name, int84, OID_INT8, true, function)?;
    }
    Ok(())
}

/// Registers the integer bitwise and unary helper functions.
fn register_bitwise(registry: &mut Registry) -> Result<(), FuncError> {
    for (name, function) in [
        ("int2and", int2and as crate::function::ScalarFn),
        ("int2or", int2or),
        ("int2xor", int2xor),
    ] {
        scalar(registry, name, &[OID_INT2, OID_INT2], OID_INT2, true, function)?;
    }
    for (name, function) in [
        ("int2not", int2not as crate::function::ScalarFn),
        ("int2abs", int2abs),
    ] {
        scalar(registry, name, &[OID_INT2], OID_INT2, true, function)?;
    }
    for (name, function) in [
        ("int2shl", int2shl as crate::function::ScalarFn),
        ("int2shr", int2shr),
    ] {
        scalar(registry, name, &[OID_INT2, OID_INT4], OID_INT2, true, function)?;
    }
    for (name, function) in [
        ("int4and", int4and as crate::function::ScalarFn),
        ("int4or", int4or),
        ("int4xor", int4xor),
    ] {
        scalar(registry, name, &[OID_INT4, OID_INT4], OID_INT4, true, function)?;
    }
    for (name, function) in [
        ("int4not", int4not as crate::function::ScalarFn),
        ("int4abs", int4abs),
        ("int4inc", int4inc),
    ] {
        scalar(registry, name, &[OID_INT4], OID_INT4, true, function)?;
    }
    for (name, function) in [
        ("int4shl", int4shl as crate::function::ScalarFn),
        ("int4shr", int4shr),
    ] {
        scalar(registry, name, &[OID_INT4, OID_INT4], OID_INT4, true, function)?;
    }
    for (name, function) in [
        ("int8and", int8and as crate::function::ScalarFn),
        ("int8or", int8or),
        ("int8xor", int8xor),
    ] {
        scalar(registry, name, &[OID_INT8, OID_INT8], OID_INT8, true, function)?;
    }
    for (name, function) in [
        ("int8not", int8not as crate::function::ScalarFn),
        ("int8abs", int8abs),
        ("int8inc", int8inc),
        ("int8dec", int8dec),
    ] {
        scalar(registry, name, &[OID_INT8], OID_INT8, true, function)?;
    }
    for (name, function) in [
        ("int8shl", int8shl as crate::function::ScalarFn),
        ("int8shr", int8shr),
    ] {
        scalar(registry, name, &[OID_INT8, OID_INT4], OID_INT8, true, function)?;
    }
    for (name, function) in [
        ("int8inc_any", int8inc_any as crate::function::ScalarFn),
        ("int8dec_any", int8dec_any),
    ] {
        scalar(registry, name, &[OID_INT8, OID_ANY], OID_INT8, true, function)?;
    }

    // Operator aliases for the integer bitwise operations.
    scalar(registry, "&", &[OID_INT2, OID_INT2], OID_INT2, true, int2and)?;
    scalar(registry, "|", &[OID_INT2, OID_INT2], OID_INT2, true, int2or)?;
    scalar(registry, "#", &[OID_INT2, OID_INT2], OID_INT2, true, int2xor)?;
    scalar(registry, "~", &[OID_INT2], OID_INT2, true, int2not)?;
    scalar(registry, "&", &[OID_INT4, OID_INT4], OID_INT4, true, int4and)?;
    scalar(registry, "|", &[OID_INT4, OID_INT4], OID_INT4, true, int4or)?;
    scalar(registry, "#", &[OID_INT4, OID_INT4], OID_INT4, true, int4xor)?;
    scalar(registry, "~", &[OID_INT4], OID_INT4, true, int4not)?;
    scalar(registry, "&", &[OID_INT8, OID_INT8], OID_INT8, true, int8and)?;
    scalar(registry, "|", &[OID_INT8, OID_INT8], OID_INT8, true, int8or)?;
    scalar(registry, "#", &[OID_INT8, OID_INT8], OID_INT8, true, int8xor)?;
    scalar(registry, "~", &[OID_INT8], OID_INT8, true, int8not)?;
    scalar(registry, "<<", &[OID_INT2, OID_INT4], OID_INT2, true, int2shl)?;
    scalar(registry, ">>", &[OID_INT2, OID_INT4], OID_INT2, true, int2shr)?;
    scalar(registry, "<<", &[OID_INT4, OID_INT4], OID_INT4, true, int4shl)?;
    scalar(registry, ">>", &[OID_INT4, OID_INT4], OID_INT4, true, int4shr)?;
    scalar(registry, "<<", &[OID_INT8, OID_INT4], OID_INT8, true, int8shl)?;
    scalar(registry, ">>", &[OID_INT8, OID_INT4], OID_INT8, true, int8shr)?;
    Ok(())
}

/// Registers numeric helper functions that back PostgreSQL's arithmetic
/// operators.
fn register_numeric_helpers(registry: &mut Registry) -> Result<(), FuncError> {
    let numeric_unary = &[OID_NUMERIC];
    for (name, function) in [
        ("numeric_abs", math::abs_numeric as crate::function::ScalarFn),
        ("numeric_exp", math::exp_numeric),
        ("numeric_ln", math::ln_numeric),
        ("numeric_sqrt", math::sqrt_numeric),
        ("numeric_uplus", numeric_uplus),
        ("numeric_inc", numeric_inc),
    ] {
        scalar(registry, name, numeric_unary, OID_NUMERIC, true, function)?;
    }
    let numeric_pair = &[OID_NUMERIC, OID_NUMERIC];
    for (name, function) in [
        ("numeric_log", math::log_numeric_base as crate::function::ScalarFn),
        ("numeric_power", math::power_numeric),
        ("numeric_div_trunc", numeric_div_trunc),
        ("numeric_larger", numeric_larger),
        ("numeric_smaller", numeric_smaller),
    ] {
        scalar(registry, name, numeric_pair, OID_NUMERIC, true, function)?;
    }
    scalar(
        registry,
        "numeric_cmp",
        numeric_pair,
        OID_INT4,
        true,
        numeric_cmp,
    )?;
    for (name, function) in [
        ("numeric_eq", numeric_eq as crate::function::ScalarFn),
        ("numeric_ne", numeric_ne),
        ("numeric_lt", numeric_lt),
        ("numeric_le", numeric_le),
        ("numeric_gt", numeric_gt),
        ("numeric_ge", numeric_ge),
    ] {
        scalar(registry, name, numeric_pair, OID_BOOL, true, function)?;
    }
    Ok(())
}

/// Registers the mixed-width float arithmetic functions and the float and
/// integer helper functions.
fn register_float_helpers(registry: &mut Registry) -> Result<(), FuncError> {
    let float48 = &[OID_FLOAT4, OID_FLOAT8];
    for (name, function) in [
        ("float48pl", float48pl as crate::function::ScalarFn),
        ("float48mi", float48mi),
        ("float48mul", float48mul),
        ("float48div", float48div),
    ] {
        scalar(registry, name, float48, OID_FLOAT8, true, function)?;
    }
    let float84 = &[OID_FLOAT8, OID_FLOAT4];
    for (name, function) in [
        ("float84pl", float84pl as crate::function::ScalarFn),
        ("float84mi", float84mi),
        ("float84mul", float84mul),
        ("float84div", float84div),
    ] {
        scalar(registry, name, float84, OID_FLOAT8, true, function)?;
    }
    for (name, function) in [
        ("float4abs", float4abs as crate::function::ScalarFn),
        ("float4up", float4up),
    ] {
        scalar(registry, name, &[OID_FLOAT4], OID_FLOAT4, true, function)?;
    }
    for (name, function) in [
        ("float4larger", float4larger as crate::function::ScalarFn),
        ("float4smaller", float4smaller),
    ] {
        scalar(
            registry,
            name,
            &[OID_FLOAT4, OID_FLOAT4],
            OID_FLOAT4,
            true,
            function,
        )?;
    }
    for (name, function) in [
        ("float8abs", float8abs as crate::function::ScalarFn),
        ("float8up", float8up),
    ] {
        scalar(registry, name, &[OID_FLOAT8], OID_FLOAT8, true, function)?;
    }
    for (name, function) in [
        ("float8larger", float8larger as crate::function::ScalarFn),
        ("float8smaller", float8smaller),
    ] {
        scalar(
            registry,
            name,
            &[OID_FLOAT8, OID_FLOAT8],
            OID_FLOAT8,
            true,
            function,
        )?;
    }
    for (name, function) in [
        ("int2larger", int2larger as crate::function::ScalarFn),
        ("int2smaller", int2smaller),
    ] {
        scalar(registry, name, &[OID_INT2, OID_INT2], OID_INT2, true, function)?;
    }
    for (name, function) in [
        ("int4larger", int4larger as crate::function::ScalarFn),
        ("int4smaller", int4smaller),
    ] {
        scalar(registry, name, &[OID_INT4, OID_INT4], OID_INT4, true, function)?;
    }
    for (name, function) in [
        ("int8larger", int8larger as crate::function::ScalarFn),
        ("int8smaller", int8smaller),
    ] {
        scalar(registry, name, &[OID_INT8, OID_INT8], OID_INT8, true, function)?;
    }
    for (name, function) in [
        ("int2up", int2up as crate::function::ScalarFn),
        ("int4up", int4up),
        ("int8up", int8up),
    ] {
        let arg = match name {
            "int2up" => OID_INT2,
            "int4up" => OID_INT4,
            _ => OID_INT8,
        };
        let args: &'static [u32] = match arg {
            OID_INT2 => &[OID_INT2],
            OID_INT4 => &[OID_INT4],
            _ => &[OID_INT8],
        };
        scalar(registry, name, args, arg, true, function)?;
    }
    Ok(())
}

/// Registers `+ - * / %` and unary minus for one integer type.
fn register_int(registry: &mut Registry, oid: u32, ops: IntOps) -> Result<(), FuncError> {
    let (binary, unary, prefix): (&'static [u32], &'static [u32], &'static str) = match oid {
        OID_INT2 => (&[OID_INT2, OID_INT2], &[OID_INT2], "int2"),
        OID_INT4 => (&[OID_INT4, OID_INT4], &[OID_INT4], "int4"),
        _ => (&[OID_INT8, OID_INT8], &[OID_INT8], "int8"),
    };
    let names = match prefix {
        "int2" => [
            "int2pl", "int2mi", "int2mul", "int2div", "int2mod", "int2um",
        ],
        "int4" => [
            "int4pl", "int4mi", "int4mul", "int4div", "int4mod", "int4um",
        ],
        _ => [
            "int8pl", "int8mi", "int8mul", "int8div", "int8mod", "int8um",
        ],
    };
    scalar(registry, names[0], binary, oid, true, ops.add)?;
    scalar(registry, names[1], binary, oid, true, ops.sub)?;
    scalar(registry, names[2], binary, oid, true, ops.mul)?;
    scalar(registry, names[3], binary, oid, true, ops.div)?;
    scalar(registry, names[4], binary, oid, true, ops.rem)?;
    scalar(registry, "%", binary, oid, true, ops.rem)?;
    scalar(registry, names[5], unary, oid, true, ops.neg)?;
    Ok(())
}

/// The six integer function implementations for one width.
struct IntOps {
    add: crate::function::ScalarFn,
    sub: crate::function::ScalarFn,
    mul: crate::function::ScalarFn,
    div: crate::function::ScalarFn,
    rem: crate::function::ScalarFn,
    neg: crate::function::ScalarFn,
}

/// Extracts an `int2` argument.
fn int2_arg(args: &[Datum], index: usize) -> Result<i16, FuncError> {
    match args.get(index) {
        Some(Datum::Int2(value)) => Ok(*value),
        other => Err(wrong_type("smallint", other)),
    }
}

/// Extracts an `int4` argument.
fn int4_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

/// Extracts an `int8` argument.
fn int8_arg(args: &[Datum], index: usize) -> Result<i64, FuncError> {
    match args.get(index) {
        Some(Datum::Int8(value)) => Ok(*value),
        other => Err(wrong_type("bigint", other)),
    }
}

/// Extracts a `numeric` argument.
fn numeric_arg(args: &[Datum], index: usize) -> Result<&Numeric, FuncError> {
    match args.get(index) {
        Some(Datum::Numeric(value)) => Ok(value),
        other => Err(wrong_type("numeric", other)),
    }
}

/// Extracts a `float4` argument.
fn float4_arg(args: &[Datum], index: usize) -> Result<f32, FuncError> {
    match args.get(index) {
        Some(Datum::Float4(value)) => Ok(*value),
        other => Err(wrong_type("real", other)),
    }
}

/// Extracts a `float8` argument.
fn float8_arg(args: &[Datum], index: usize) -> Result<f64, FuncError> {
    match args.get(index) {
        Some(Datum::Float8(value)) => Ok(*value),
        other => Err(wrong_type("double precision", other)),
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

/// Maps a numeric error to a function error.
fn numeric_error(error: TypeError) -> FuncError {
    match error {
        TypeError::NumericOverflow => FuncError::Overflow,
        other => FuncError::InvalidArgument(other.to_string()),
    }
}

/// `int2` addition.
fn int2pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int2_arg(args, 0)?
        .checked_add(int2_arg(args, 1)?)
        .ok_or(FuncError::SmallintOverflow)?;
    Ok(Datum::Int2(result))
}

/// `int2` subtraction.
fn int2mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int2_arg(args, 0)?
        .checked_sub(int2_arg(args, 1)?)
        .ok_or(FuncError::SmallintOverflow)?;
    Ok(Datum::Int2(result))
}

/// `int2` multiplication.
fn int2mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int2_arg(args, 0)?
        .checked_mul(int2_arg(args, 1)?)
        .ok_or(FuncError::SmallintOverflow)?;
    Ok(Datum::Int2(result))
}

/// `int2` division.
fn int2div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int2_arg(args, 0)?;
    let right = int2_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_div(right).ok_or(FuncError::SmallintOverflow)?;
    Ok(Datum::Int2(result))
}

/// `int2` modulo.
fn int2mod(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int2_arg(args, 0)?;
    let right = int2_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_rem(right).ok_or(FuncError::SmallintOverflow)?;
    Ok(Datum::Int2(result))
}

/// `int2` unary minus.
fn int2um(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = int2_arg(args, 0)?
        .checked_neg()
        .ok_or(FuncError::SmallintOverflow)?;
    Ok(Datum::Int2(value))
}

/// `int4` addition.
fn int4pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int4_arg(args, 0)?
        .checked_add(int4_arg(args, 1)?)
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int4` subtraction.
fn int4mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int4_arg(args, 0)?
        .checked_sub(int4_arg(args, 1)?)
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int4` multiplication.
fn int4mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int4_arg(args, 0)?
        .checked_mul(int4_arg(args, 1)?)
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int4` division.
fn int4div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let right = int4_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_div(right).ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int4` modulo.
fn int4mod(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let right = int4_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_rem(right).ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int4` unary minus.
fn int4um(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = int4_arg(args, 0)?
        .checked_neg()
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(value))
}

/// `int8` addition.
fn int8pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int8_arg(args, 0)?
        .checked_add(int8_arg(args, 1)?)
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8` subtraction.
fn int8mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int8_arg(args, 0)?
        .checked_sub(int8_arg(args, 1)?)
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8` multiplication.
fn int8mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int8_arg(args, 0)?
        .checked_mul(int8_arg(args, 1)?)
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8` division.
fn int8div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = int8_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_div(right).ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8` modulo.
fn int8mod(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = int8_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_rem(right).ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8` unary minus.
fn int8um(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = int8_arg(args, 0)?
        .checked_neg()
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(value))
}

/// `numeric` addition.
fn numeric_add(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = numeric_arg(args, 0)?
        .checked_add(numeric_arg(args, 1)?)
        .map_err(numeric_error)?;
    Ok(Datum::Numeric(result))
}

/// `numeric` subtraction.
fn numeric_sub(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = numeric_arg(args, 0)?
        .checked_sub(numeric_arg(args, 1)?)
        .map_err(numeric_error)?;
    Ok(Datum::Numeric(result))
}

/// `numeric` multiplication.
fn numeric_mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = numeric_arg(args, 0)?
        .checked_mul(numeric_arg(args, 1)?)
        .map_err(numeric_error)?;
    Ok(Datum::Numeric(result))
}

/// `numeric` division.
fn numeric_div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = numeric_arg(args, 0)?;
    let right = numeric_arg(args, 1)?;
    let scale = numeric_ops::division_scale(left, right);
    let result = numeric_ops::divide(left, right, scale)?;
    Ok(Datum::Numeric(result))
}

/// `numeric` modulo.
fn numeric_mod(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = numeric_ops::modulo(numeric_arg(args, 0)?, numeric_arg(args, 1)?)?;
    Ok(Datum::Numeric(result))
}

/// `numeric` unary minus.
fn numeric_uminus(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = numeric_arg(args, 0)?.checked_neg().map_err(numeric_error)?;
    Ok(Datum::Numeric(result))
}

/// Registers `+ - * /` and unary minus for one floating-point type.
fn register_float(registry: &mut Registry, oid: u32, ops: FloatOps) -> Result<(), FuncError> {
    let (binary, unary, names): (&'static [u32], &'static [u32], [&'static str; 5]) = match oid {
        OID_FLOAT4 => (
            &[OID_FLOAT4, OID_FLOAT4],
            &[OID_FLOAT4],
            ["float4pl", "float4mi", "float4mul", "float4div", "float4um"],
        ),
        _ => (
            &[OID_FLOAT8, OID_FLOAT8],
            &[OID_FLOAT8],
            ["float8pl", "float8mi", "float8mul", "float8div", "float8um"],
        ),
    };
    scalar(registry, names[0], binary, oid, true, ops.add)?;
    scalar(registry, names[1], binary, oid, true, ops.sub)?;
    scalar(registry, names[2], binary, oid, true, ops.mul)?;
    scalar(registry, names[3], binary, oid, true, ops.div)?;
    scalar(registry, names[4], unary, oid, true, ops.neg)?;
    Ok(())
}

/// The five floating-point function implementations for one width.
struct FloatOps {
    add: crate::function::ScalarFn,
    sub: crate::function::ScalarFn,
    mul: crate::function::ScalarFn,
    div: crate::function::ScalarFn,
    neg: crate::function::ScalarFn,
}

/// `float4` addition.
fn float4pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float4_arg(args, 0)?;
    let right = float4_arg(args, 1)?;
    let result = left + right;
    if result.is_infinite() && left.is_finite() && right.is_finite() {
        return Err(FuncError::OutOfRange("value out of range: overflow".into()));
    }
    Ok(Datum::Float4(result))
}

/// `float4` subtraction.
fn float4mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float4_arg(args, 0)?;
    let right = float4_arg(args, 1)?;
    let result = left - right;
    if result.is_infinite() && left.is_finite() && right.is_finite() {
        return Err(FuncError::OutOfRange("value out of range: overflow".into()));
    }
    Ok(Datum::Float4(result))
}

/// `float4` multiplication.
fn float4mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float4_arg(args, 0)?;
    let right = float4_arg(args, 1)?;
    let result = left * right;
    if result.is_infinite() && left.is_finite() && right.is_finite() {
        return Err(FuncError::OutOfRange("value out of range: overflow".into()));
    }
    Ok(Datum::Float4(result))
}

/// `float4` division, rejecting a zero divisor.
fn float4div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float4_arg(args, 0)?;
    let right = float4_arg(args, 1)?;
    if right == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left / right;
    if result.is_infinite() && left.is_finite() && right.is_finite() {
        return Err(FuncError::OutOfRange("value out of range: overflow".into()));
    }
    Ok(Datum::Float4(result))
}

/// `float4` unary minus.
fn float4um(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float4(-float4_arg(args, 0)?))
}

/// `float8` addition.
fn float8pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float8_arg(args, 0)?;
    let right = float8_arg(args, 1)?;
    let result = left + right;
    if result.is_infinite() && left.is_finite() && right.is_finite() {
        return Err(FuncError::OutOfRange("value out of range: overflow".into()));
    }
    Ok(Datum::Float8(result))
}

/// `float8` subtraction.
fn float8mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float8_arg(args, 0)?;
    let right = float8_arg(args, 1)?;
    let result = left - right;
    if result.is_infinite() && left.is_finite() && right.is_finite() {
        return Err(FuncError::OutOfRange("value out of range: overflow".into()));
    }
    Ok(Datum::Float8(result))
}

/// `float8` multiplication.
fn float8mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float8_arg(args, 0)?;
    let right = float8_arg(args, 1)?;
    let result = left * right;
    if result.is_infinite() && left.is_finite() && right.is_finite() {
        return Err(FuncError::OutOfRange("value out of range: overflow".into()));
    }
    Ok(Datum::Float8(result))
}

/// `float8` division, rejecting a zero divisor.
fn float8div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float8_arg(args, 0)?;
    let right = float8_arg(args, 1)?;
    if right == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left / right;
    if result.is_infinite() && left.is_finite() && right.is_finite() {
        return Err(FuncError::OutOfRange("value out of range: overflow".into()));
    }
    Ok(Datum::Float8(result))
}

/// `float8` unary minus.
fn float8um(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(-float8_arg(args, 0)?))
}

/// `int2 + int4`.
fn int24pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = i32::from(int2_arg(args, 0)?)
        .checked_add(int4_arg(args, 1)?)
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int2 - int4`.
fn int24mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = i32::from(int2_arg(args, 0)?)
        .checked_sub(int4_arg(args, 1)?)
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int2 * int4`.
fn int24mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = i32::from(int2_arg(args, 0)?)
        .checked_mul(int4_arg(args, 1)?)
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int2 / int4`.
fn int24div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = i32::from(int2_arg(args, 0)?);
    let right = int4_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_div(right).ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int4 + int2`.
fn int42pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int4_arg(args, 0)?
        .checked_add(i32::from(int2_arg(args, 1)?))
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int4 - int2`.
fn int42mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int4_arg(args, 0)?
        .checked_sub(i32::from(int2_arg(args, 1)?))
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int4 * int2`.
fn int42mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int4_arg(args, 0)?
        .checked_mul(i32::from(int2_arg(args, 1)?))
        .ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int4 / int2`.
fn int42div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let right = i32::from(int2_arg(args, 1)?);
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_div(right).ok_or(FuncError::Overflow)?;
    Ok(Datum::Int4(result))
}

/// `int2 + int8`.
fn int28pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = i64::from(int2_arg(args, 0)?)
        .checked_add(int8_arg(args, 1)?)
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int2 - int8`.
fn int28mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = i64::from(int2_arg(args, 0)?)
        .checked_sub(int8_arg(args, 1)?)
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int2 * int8`.
fn int28mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = i64::from(int2_arg(args, 0)?)
        .checked_mul(int8_arg(args, 1)?)
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int2 / int8`.
fn int28div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = i64::from(int2_arg(args, 0)?);
    let right = int8_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_div(right).ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8 + int2`.
fn int82pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int8_arg(args, 0)?
        .checked_add(i64::from(int2_arg(args, 1)?))
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8 - int2`.
fn int82mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int8_arg(args, 0)?
        .checked_sub(i64::from(int2_arg(args, 1)?))
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8 * int2`.
fn int82mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int8_arg(args, 0)?
        .checked_mul(i64::from(int2_arg(args, 1)?))
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8 / int2`.
fn int82div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = i64::from(int2_arg(args, 1)?);
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_div(right).ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int4 + int8`.
fn int48pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = i64::from(int4_arg(args, 0)?)
        .checked_add(int8_arg(args, 1)?)
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int4 - int8`.
fn int48mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = i64::from(int4_arg(args, 0)?)
        .checked_sub(int8_arg(args, 1)?)
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int4 * int8`.
fn int48mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = i64::from(int4_arg(args, 0)?)
        .checked_mul(int8_arg(args, 1)?)
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int4 / int8`.
fn int48div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = i64::from(int4_arg(args, 0)?);
    let right = int8_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_div(right).ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8 + int4`.
fn int84pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int8_arg(args, 0)?
        .checked_add(i64::from(int4_arg(args, 1)?))
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8 - int4`.
fn int84mi(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int8_arg(args, 0)?
        .checked_sub(i64::from(int4_arg(args, 1)?))
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8 * int4`.
fn int84mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = int8_arg(args, 0)?
        .checked_mul(i64::from(int4_arg(args, 1)?))
        .ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `int8 / int4`.
fn int84div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = i64::from(int4_arg(args, 1)?);
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    let result = left.checked_div(right).ok_or(FuncError::BigintOverflow)?;
    Ok(Datum::Int8(result))
}

/// `float4 + float8`.
fn float48pl(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(
        f64::from(float4_arg(args, 0)?) + float8_arg(args, 1)?,
    ))
}

/// `float4 - float8`.
fn float48mi(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(
        f64::from(float4_arg(args, 0)?) - float8_arg(args, 1)?,
    ))
}

/// `float4 * float8`.
fn float48mul(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(
        f64::from(float4_arg(args, 0)?) * float8_arg(args, 1)?,
    ))
}

/// `float4 / float8`, rejecting a zero divisor.
fn float48div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = f64::from(float4_arg(args, 0)?);
    let right = float8_arg(args, 1)?;
    if right == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    Ok(Datum::Float8(left / right))
}

/// `float8 + float4`.
fn float84pl(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(
        float8_arg(args, 0)? + f64::from(float4_arg(args, 1)?),
    ))
}

/// `float8 - float4`.
fn float84mi(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(
        float8_arg(args, 0)? - f64::from(float4_arg(args, 1)?),
    ))
}

/// `float8 * float4`.
fn float84mul(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(
        float8_arg(args, 0)? * f64::from(float4_arg(args, 1)?),
    ))
}

/// `float8 / float4`, rejecting a zero divisor.
fn float84div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float8_arg(args, 0)?;
    let right = f64::from(float4_arg(args, 1)?);
    if right == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    Ok(Datum::Float8(left / right))
}

/// `int2 & int2`.
fn int2and(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int2(int2_arg(args, 0)? & int2_arg(args, 1)?))
}

/// `int2 | int2`.
fn int2or(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int2(int2_arg(args, 0)? | int2_arg(args, 1)?))
}

/// `int2 # int2` (exclusive or).
fn int2xor(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int2(int2_arg(args, 0)? ^ int2_arg(args, 1)?))
}

/// `~ int2`.
fn int2not(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int2(!int2_arg(args, 0)?))
}

/// `int2 << int4`, matching PostgreSQL's C promotion and hardware shift
/// masking.
fn int2shl(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = i32::from(int2_arg(args, 0)?);
    let shift = int4_arg(args, 1)? as u32;
    Ok(Datum::Int2(left.wrapping_shl(shift) as i16))
}

/// `int2 >> int4`, matching PostgreSQL's C promotion and hardware shift
/// masking.
fn int2shr(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = i32::from(int2_arg(args, 0)?);
    let shift = int4_arg(args, 1)? as u32;
    Ok(Datum::Int2(left.wrapping_shr(shift) as i16))
}

/// `int2abs(int2)`.
fn int2abs(args: &[Datum]) -> Result<Datum, FuncError> {
    int2_arg(args, 0)?
        .checked_abs()
        .map(Datum::Int2)
        .ok_or(FuncError::SmallintOverflow)
}

/// `int4 & int4`.
fn int4and(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(int4_arg(args, 0)? & int4_arg(args, 1)?))
}

/// `int4 | int4`.
fn int4or(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(int4_arg(args, 0)? | int4_arg(args, 1)?))
}

/// `int4 # int4` (exclusive or).
fn int4xor(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(int4_arg(args, 0)? ^ int4_arg(args, 1)?))
}

/// `~ int4`.
fn int4not(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(!int4_arg(args, 0)?))
}

/// `int4 << int4`, matching PostgreSQL's hardware shift masking.
fn int4shl(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let shift = int4_arg(args, 1)? as u32;
    Ok(Datum::Int4(left.wrapping_shl(shift)))
}

/// `int4 >> int4`, matching PostgreSQL's hardware shift masking.
fn int4shr(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let shift = int4_arg(args, 1)? as u32;
    Ok(Datum::Int4(left.wrapping_shr(shift)))
}

/// `int4abs(int4)`.
fn int4abs(args: &[Datum]) -> Result<Datum, FuncError> {
    int4_arg(args, 0)?
        .checked_abs()
        .map(Datum::Int4)
        .ok_or(FuncError::Overflow)
}

/// `int4inc(int4)`.
fn int4inc(args: &[Datum]) -> Result<Datum, FuncError> {
    int4_arg(args, 0)?
        .checked_add(1)
        .map(Datum::Int4)
        .ok_or(FuncError::Overflow)
}

/// `int8 & int8`.
fn int8and(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int8(int8_arg(args, 0)? & int8_arg(args, 1)?))
}

/// `int8 | int8`.
fn int8or(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int8(int8_arg(args, 0)? | int8_arg(args, 1)?))
}

/// `int8 # int8` (exclusive or).
fn int8xor(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int8(int8_arg(args, 0)? ^ int8_arg(args, 1)?))
}

/// `~ int8`.
fn int8not(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int8(!int8_arg(args, 0)?))
}

/// `int8 << int4`, matching PostgreSQL's hardware shift masking.
fn int8shl(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let shift = int4_arg(args, 1)? as u32;
    Ok(Datum::Int8(left.wrapping_shl(shift)))
}

/// `int8 >> int4`, matching PostgreSQL's hardware shift masking.
fn int8shr(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let shift = int4_arg(args, 1)? as u32;
    Ok(Datum::Int8(left.wrapping_shr(shift)))
}

/// `int8abs(int8)`.
fn int8abs(args: &[Datum]) -> Result<Datum, FuncError> {
    int8_arg(args, 0)?
        .checked_abs()
        .map(Datum::Int8)
        .ok_or(FuncError::BigintOverflow)
}

/// `int8inc(int8)`.
fn int8inc(args: &[Datum]) -> Result<Datum, FuncError> {
    int8_arg(args, 0)?
        .checked_add(1)
        .map(Datum::Int8)
        .ok_or(FuncError::BigintOverflow)
}

/// `int8dec(int8)`.
fn int8dec(args: &[Datum]) -> Result<Datum, FuncError> {
    int8_arg(args, 0)?
        .checked_sub(1)
        .map(Datum::Int8)
        .ok_or(FuncError::BigintOverflow)
}

/// `int8inc_any(int8, any)`, incrementing the first argument.
fn int8inc_any(args: &[Datum]) -> Result<Datum, FuncError> {
    int8inc(args)
}

/// `int8dec_any(int8, any)`, decrementing the first argument.
fn int8dec_any(args: &[Datum]) -> Result<Datum, FuncError> {
    int8dec(args)
}

/// `numeric_uplus(numeric)`.
fn numeric_uplus(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Numeric(numeric_arg(args, 0)?.clone()))
}

/// `numeric_inc(numeric)`.
fn numeric_inc(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = numeric_arg(args, 0)?
        .checked_add(&Numeric::from_i64(1))
        .map_err(numeric_error)?;
    Ok(Datum::Numeric(result))
}

/// `numeric_div_trunc(numeric, numeric)`, truncating the quotient to an
/// integer.
pub(crate) fn numeric_div_trunc(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = numeric_arg(args, 0)?;
    let right = numeric_arg(args, 1)?;
    if left.is_nan() || right.is_nan() {
        return Ok(Datum::Numeric(Numeric::nan()));
    }
    if left.is_infinite() {
        if right.is_infinite() {
            return Ok(Datum::Numeric(Numeric::nan()));
        }
        if right.is_zero() {
            return Err(FuncError::DivisionByZero);
        }
        let negative = left.sign().is_negative() != right.sign().is_negative();
        let result = if negative {
            Numeric::neg_infinity()
        } else {
            Numeric::infinity()
        };
        return Ok(Datum::Numeric(result));
    }
    if right.is_infinite() {
        return Ok(Datum::Numeric(Numeric::zero()));
    }
    let result = numeric_ops::divide_trunc(left, right)?;
    Ok(Datum::Numeric(result))
}

/// `numeric_cmp(numeric, numeric)`.
fn numeric_cmp(args: &[Datum]) -> Result<Datum, FuncError> {
    let ordering = numeric_arg(args, 0)?.cmp(numeric_arg(args, 1)?);
    let result = match ordering {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    Ok(Datum::Int4(result))
}

/// `numeric_eq(numeric, numeric)`.
fn numeric_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        numeric_arg(args, 0)? == numeric_arg(args, 1)?,
    ))
}

/// `numeric_ne(numeric, numeric)`.
fn numeric_ne(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        numeric_arg(args, 0)? != numeric_arg(args, 1)?,
    ))
}

/// `numeric_lt(numeric, numeric)`.
fn numeric_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        numeric_arg(args, 0)? < numeric_arg(args, 1)?,
    ))
}

/// `numeric_le(numeric, numeric)`.
fn numeric_le(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        numeric_arg(args, 0)? <= numeric_arg(args, 1)?,
    ))
}

/// `numeric_gt(numeric, numeric)`.
fn numeric_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        numeric_arg(args, 0)? > numeric_arg(args, 1)?,
    ))
}

/// `numeric_ge(numeric, numeric)`.
fn numeric_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Bool(
        numeric_arg(args, 0)? >= numeric_arg(args, 1)?,
    ))
}

/// `numeric_larger(numeric, numeric)`.
fn numeric_larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = numeric_arg(args, 0)?;
    let right = numeric_arg(args, 1)?;
    let result = if left.is_nan() || right.is_nan() {
        Numeric::nan()
    } else if left > right {
        left.clone()
    } else {
        right.clone()
    };
    Ok(Datum::Numeric(result))
}

/// `numeric_smaller(numeric, numeric)`.
fn numeric_smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = numeric_arg(args, 0)?;
    let right = numeric_arg(args, 1)?;
    let result = if left.is_nan() {
        right.clone()
    } else if right.is_nan() || left < right {
        left.clone()
    } else {
        right.clone()
    };
    Ok(Datum::Numeric(result))
}

/// `float4abs(float4)`.
fn float4abs(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float4(float4_arg(args, 0)?.abs()))
}

/// `float4larger(float4, float4)`.
fn float4larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float4_arg(args, 0)?;
    let right = float4_arg(args, 1)?;
    Ok(Datum::Float4(if left.is_nan() || right.is_nan() {
        f32::NAN
    } else if left > right {
        left
    } else {
        right
    }))
}

/// `float4smaller(float4, float4)`.
fn float4smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float4_arg(args, 0)?;
    let right = float4_arg(args, 1)?;
    Ok(Datum::Float4(if left.is_nan() {
        right
    } else if right.is_nan() || left < right {
        left
    } else {
        right
    }))
}

/// `float4up(float4)`.
fn float4up(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float4(float4_arg(args, 0)?))
}

/// `float8abs(float8)`.
fn float8abs(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?.abs()))
}

/// `float8larger(float8, float8)`.
fn float8larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float8_arg(args, 0)?;
    let right = float8_arg(args, 1)?;
    Ok(Datum::Float8(if left.is_nan() || right.is_nan() {
        f64::NAN
    } else if left > right {
        left
    } else {
        right
    }))
}

/// `float8smaller(float8, float8)`.
fn float8smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float8_arg(args, 0)?;
    let right = float8_arg(args, 1)?;
    Ok(Datum::Float8(if left.is_nan() {
        right
    } else if right.is_nan() || left < right {
        left
    } else {
        right
    }))
}

/// `float8up(float8)`.
fn float8up(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?))
}

/// `int2larger(int2, int2)`.
fn int2larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int2_arg(args, 0)?;
    let right = int2_arg(args, 1)?;
    Ok(Datum::Int2(if left > right { left } else { right }))
}

/// `int2smaller(int2, int2)`.
fn int2smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int2_arg(args, 0)?;
    let right = int2_arg(args, 1)?;
    Ok(Datum::Int2(if left < right { left } else { right }))
}

/// `int4larger(int4, int4)`.
fn int4larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let right = int4_arg(args, 1)?;
    Ok(Datum::Int4(if left > right { left } else { right }))
}

/// `int4smaller(int4, int4)`.
fn int4smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let right = int4_arg(args, 1)?;
    Ok(Datum::Int4(if left < right { left } else { right }))
}

/// `int8larger(int8, int8)`.
fn int8larger(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = int8_arg(args, 1)?;
    Ok(Datum::Int8(if left > right { left } else { right }))
}

/// `int8smaller(int8, int8)`.
fn int8smaller(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = int8_arg(args, 1)?;
    Ok(Datum::Int8(if left < right { left } else { right }))
}

/// `int2up(int2)`.
fn int2up(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int2(int2_arg(args, 0)?))
}

/// `int4up(int4)`.
fn int4up(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(int4_arg(args, 0)?))
}

/// `int8up(int8)`.
fn int8up(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int8(int8_arg(args, 0)?))
}
