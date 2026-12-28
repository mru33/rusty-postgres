//! Arithmetic functions with PostgreSQL's overflow and division rules.

use rusty_types::TypeError;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_NUMERIC};

use crate::error::FuncError;
use crate::numeric_ops;
use crate::registry::{Registry, scalar};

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
    Ok(Datum::Float4(float4_arg(args, 0)? + float4_arg(args, 1)?))
}

/// `float4` subtraction.
fn float4mi(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float4(float4_arg(args, 0)? - float4_arg(args, 1)?))
}

/// `float4` multiplication.
fn float4mul(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float4(float4_arg(args, 0)? * float4_arg(args, 1)?))
}

/// `float4` division, rejecting a zero divisor.
fn float4div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float4_arg(args, 0)?;
    let right = float4_arg(args, 1)?;
    if right == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    Ok(Datum::Float4(left / right))
}

/// `float4` unary minus.
fn float4um(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float4(-float4_arg(args, 0)?))
}

/// `float8` addition.
fn float8pl(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)? + float8_arg(args, 1)?))
}

/// `float8` subtraction.
fn float8mi(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)? - float8_arg(args, 1)?))
}

/// `float8` multiplication.
fn float8mul(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)? * float8_arg(args, 1)?))
}

/// `float8` division, rejecting a zero divisor.
fn float8div(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = float8_arg(args, 0)?;
    let right = float8_arg(args, 1)?;
    if right == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    Ok(Datum::Float8(left / right))
}

/// `float8` unary minus.
fn float8um(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(-float8_arg(args, 0)?))
}
