//! Mathematical functions.

use std::f64::consts::PI;

use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{OID_FLOAT8, OID_INT4, OID_INT8, OID_NUMERIC};

use crate::error::FuncError;
use crate::numeric_ops;
use crate::registry::{Registry, scalar};

/// Registers mathematical functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "gcd",
        &[OID_INT4, OID_INT4],
        OID_INT4,
        true,
        gcd_int4,
    )?;
    scalar(
        registry,
        "gcd",
        &[OID_INT8, OID_INT8],
        OID_INT8,
        true,
        gcd_int8,
    )?;
    scalar(
        registry,
        "lcm",
        &[OID_INT4, OID_INT4],
        OID_INT4,
        true,
        lcm_int4,
    )?;
    scalar(
        registry,
        "lcm",
        &[OID_INT8, OID_INT8],
        OID_INT8,
        true,
        lcm_int8,
    )?;
    scalar(
        registry,
        "factorial",
        &[OID_INT4],
        OID_NUMERIC,
        true,
        factorial_int4,
    )?;
    scalar(
        registry,
        "factorial",
        &[OID_INT8],
        OID_NUMERIC,
        true,
        factorial_int8,
    )?;
    scalar(
        registry,
        "div",
        &[OID_INT4, OID_INT4],
        OID_INT4,
        true,
        div_int4,
    )?;
    scalar(
        registry,
        "div",
        &[OID_INT8, OID_INT8],
        OID_INT8,
        true,
        div_int8,
    )?;
    scalar(
        registry,
        "div",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        div_numeric,
    )?;
    scalar(
        registry,
        "mod",
        &[OID_INT4, OID_INT4],
        OID_INT4,
        true,
        mod_int4,
    )?;
    scalar(
        registry,
        "mod",
        &[OID_INT8, OID_INT8],
        OID_INT8,
        true,
        mod_int8,
    )?;
    scalar(
        registry,
        "mod",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        mod_numeric,
    )?;
    scalar(
        registry,
        "width_bucket",
        &[OID_FLOAT8, OID_FLOAT8, OID_FLOAT8, OID_INT4],
        OID_INT4,
        true,
        width_bucket_float8,
    )?;
    scalar(
        registry,
        "width_bucket",
        &[OID_NUMERIC, OID_NUMERIC, OID_NUMERIC, OID_INT4],
        OID_INT4,
        true,
        width_bucket_numeric,
    )?;
    scalar(
        registry,
        "width_bucket",
        &[OID_INT4, OID_INT4, OID_INT4, OID_INT4],
        OID_INT4,
        true,
        width_bucket_int4,
    )?;
    scalar(
        registry,
        "degrees",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        degrees,
    )?;
    scalar(
        registry,
        "radians",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        radians,
    )?;
    Ok(())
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

/// Extracts a numeric argument.
fn numeric_arg(args: &[Datum], index: usize) -> Result<Numeric, FuncError> {
    match args.get(index) {
        Some(Datum::Numeric(value)) => Ok(value.clone()),
        other => Err(wrong_type("numeric", other)),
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

/// Greatest common divisor of two integers.
fn gcd_u64(left: u64, right: u64) -> u64 {
    let (mut left, mut right) = (left, right);
    while right != 0 {
        let remainder = left % right;
        left = right;
        right = remainder;
    }
    left
}

/// `gcd(int4, int4)`.
fn gcd_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let right = int4_arg(args, 1)?;
    let result = gcd_u64(left.unsigned_abs().into(), right.unsigned_abs().into());
    i32::try_from(result)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `gcd(int8, int8)`.
fn gcd_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = int8_arg(args, 1)?;
    let result = gcd_u64(left.unsigned_abs(), right.unsigned_abs());
    i64::try_from(result)
        .map(Datum::Int8)
        .map_err(|_| FuncError::Overflow)
}

/// `lcm(int4, int4)`.
fn lcm_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = i64::from(int4_arg(args, 0)?);
    let right = i64::from(int4_arg(args, 1)?);
    let result = lcm_i64(left, right)?;
    i32::try_from(result)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `lcm(int8, int8)`.
fn lcm_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = int8_arg(args, 1)?;
    lcm_i64(left, right).map(Datum::Int8)
}

/// Least common multiple, checking overflow.
fn lcm_i64(left: i64, right: i64) -> Result<i64, FuncError> {
    if left == 0 || right == 0 {
        return Ok(0);
    }
    let gcd = gcd_u64(left.unsigned_abs(), right.unsigned_abs());
    let gcd = i64::try_from(gcd).map_err(|_| FuncError::Overflow)?;
    (left / gcd)
        .checked_mul(right)
        .map(i64::abs)
        .ok_or(FuncError::Overflow)
}

/// `factorial(int4)`.
fn factorial_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    factorial(i64::from(int4_arg(args, 0)?))
}

/// `factorial(int8)`.
fn factorial_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    factorial(int8_arg(args, 0)?)
}

/// Computes `n!` as an arbitrary-precision numeric.
fn factorial(value: i64) -> Result<Datum, FuncError> {
    if value < 0 {
        return Err(FuncError::InvalidArgument(
            "factorial of a negative number is undefined".into(),
        ));
    }
    let mut result = Numeric::from_i64(1);
    for factor in 2..=value {
        let factor = Numeric::from_i64(factor);
        result = result
            .checked_mul(&factor)
            .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    }
    Ok(Datum::Numeric(result))
}

/// `div(int4, int4)`.
fn div_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let right = int4_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    left.checked_div(right)
        .map(Datum::Int4)
        .ok_or(FuncError::Overflow)
}

/// `div(int8, int8)`.
fn div_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = int8_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    left.checked_div(right)
        .map(Datum::Int8)
        .ok_or(FuncError::Overflow)
}

/// `div(numeric, numeric)`, truncating toward zero.
fn div_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = numeric_arg(args, 0)?;
    let right = numeric_arg(args, 1)?;
    if right.is_zero() {
        return Err(FuncError::DivisionByZero);
    }
    let quotient = numeric_ops::divide(&left, &right, 0)?;
    Ok(Datum::Numeric(quotient))
}

/// `mod(int4, int4)`.
fn mod_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int4_arg(args, 0)?;
    let right = int4_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    Ok(Datum::Int4(if right == -1 { 0 } else { left % right }))
}

/// `mod(int8, int8)`.
fn mod_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int8_arg(args, 0)?;
    let right = int8_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    Ok(Datum::Int8(if right == -1 { 0 } else { left % right }))
}

/// `mod(numeric, numeric)`.
fn mod_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    numeric_ops::modulo(&numeric_arg(args, 0)?, &numeric_arg(args, 1)?).map(Datum::Numeric)
}

/// Shared `width_bucket` computation.
fn bucket(operand: f64, low: f64, high: f64, count: i32) -> Result<Datum, FuncError> {
    if count <= 0 {
        return Err(FuncError::InvalidArgument(
            "count must be greater than zero".into(),
        ));
    }
    if low == high {
        return Err(FuncError::InvalidArgument(
            "lower bound cannot equal upper bound".into(),
        ));
    }
    let bucket = if operand < low {
        0
    } else if operand >= high {
        i64::from(count) + 1
    } else {
        let fraction = (operand - low) / (high - low);
        (fraction * f64::from(count)).floor() as i64 + 1
    };
    i32::try_from(bucket)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

/// `width_bucket(float8, float8, float8, int4)`.
fn width_bucket_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    bucket(
        float8_arg(args, 0)?,
        float8_arg(args, 1)?,
        float8_arg(args, 2)?,
        int4_arg(args, 3)?,
    )
}

/// `width_bucket(numeric, numeric, numeric, int4)`.
fn width_bucket_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let as_f64 = |value: Numeric| value.to_string().parse::<f64>().unwrap_or(f64::NAN);
    bucket(
        as_f64(numeric_arg(args, 0)?),
        as_f64(numeric_arg(args, 1)?),
        as_f64(numeric_arg(args, 2)?),
        int4_arg(args, 3)?,
    )
}

/// `width_bucket(int4, int4, int4, int4)`.
fn width_bucket_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    bucket(
        f64::from(int4_arg(args, 0)?),
        f64::from(int4_arg(args, 1)?),
        f64::from(int4_arg(args, 2)?),
        int4_arg(args, 3)?,
    )
}

/// `degrees(float8)`.
fn degrees(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)? * 180.0 / PI))
}

/// `radians(float8)`.
fn radians(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)? * PI / 180.0))
}
