//! Mathematical functions.

use std::f64::consts::PI;
use std::sync::OnceLock;

use rusty_types::TypeError;
use rusty_types::datum::Datum;
use rusty_types::numeric::{Numeric, NumericSign};
use rusty_types::oid::{OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_NUMERIC};

use crate::error::FuncError;
use crate::numeric_ops;
use crate::registry::{Registry, scalar};

/// PostgreSQL's minimum significant digits for `numeric` results.
const NUMERIC_MIN_SIG_DIGITS: i32 = 16;
/// PostgreSQL's maximum display scale for `numeric` results.
const NUMERIC_MAX_DISPLAY_SCALE: i32 = 1000;
/// Maximum scale accepted by the numeric scale helpers.
const NUMERIC_MAX_SCALE: i32 = rusty_types::numeric::MAX_DSCALE as i32;
/// Enough digits of `ln(10)` for every supported numeric scale.
const LN_TEN: &str = "2.302585092994045684017991454684364207601101488628772976033327900967572609677352480235997205089598298";
/// `log10(e)`, used for decimal-weight estimates.
const LOG10_E: f64 = 0.434_294_481_903_252;

/// Registers mathematical functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    scalar(
        registry,
        "gcd",
        &[OID_INT2, OID_INT2],
        OID_INT2,
        true,
        gcd_int2,
    )?;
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
        &[OID_INT2, OID_INT2],
        OID_INT2,
        true,
        lcm_int2,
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
        &[OID_INT2, OID_INT2],
        OID_INT2,
        true,
        div_int2,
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
        &[OID_INT2, OID_INT2],
        OID_INT2,
        true,
        mod_int2,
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

    // Absolute value, including PostgreSQL's prefix `@` operator.
    for (name, arg, ret, function) in [
        (
            "abs",
            OID_INT2,
            OID_INT2,
            abs_int2 as crate::function::ScalarFn,
        ),
        ("abs", OID_INT4, OID_INT4, abs_int4),
        ("abs", OID_INT8, OID_INT8, abs_int8),
        ("abs", OID_NUMERIC, OID_NUMERIC, abs_numeric),
        ("abs", OID_FLOAT4, OID_FLOAT4, abs_float4),
        ("abs", OID_FLOAT8, OID_FLOAT8, abs_float8),
        ("@", OID_INT2, OID_INT2, abs_int2),
        ("@", OID_INT4, OID_INT4, abs_int4),
        ("@", OID_INT8, OID_INT8, abs_int8),
        ("@", OID_NUMERIC, OID_NUMERIC, abs_numeric),
        ("@", OID_FLOAT4, OID_FLOAT4, abs_float4),
        ("@", OID_FLOAT8, OID_FLOAT8, abs_float8),
    ] {
        let args: &'static [u32] = match arg {
            OID_INT2 => &[OID_INT2],
            OID_INT4 => &[OID_INT4],
            OID_INT8 => &[OID_INT8],
            OID_NUMERIC => &[OID_NUMERIC],
            OID_FLOAT4 => &[OID_FLOAT4],
            _ => &[OID_FLOAT8],
        };
        scalar(registry, name, args, ret, true, function)?;
    }

    for name in ["ceil", "ceiling"] {
        scalar(registry, name, &[OID_FLOAT8], OID_FLOAT8, true, ceil_float8)?;
        scalar(
            registry,
            name,
            &[OID_NUMERIC],
            OID_NUMERIC,
            true,
            ceil_numeric,
        )?;
    }
    scalar(
        registry,
        "floor",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        floor_float8,
    )?;
    scalar(
        registry,
        "floor",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        floor_numeric,
    )?;
    scalar(
        registry,
        "round",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        round_float8,
    )?;
    scalar(
        registry,
        "round",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        round_numeric,
    )?;
    scalar(
        registry,
        "round",
        &[OID_NUMERIC, OID_INT4],
        OID_NUMERIC,
        true,
        round_numeric_scale,
    )?;
    scalar(
        registry,
        "trunc",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        trunc_float8,
    )?;
    scalar(
        registry,
        "trunc",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        trunc_numeric,
    )?;
    scalar(
        registry,
        "trunc",
        &[OID_NUMERIC, OID_INT4],
        OID_NUMERIC,
        true,
        trunc_numeric_scale,
    )?;
    scalar(
        registry,
        "sqrt",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        sqrt_float8,
    )?;
    scalar(
        registry,
        "sqrt",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        sqrt_numeric,
    )?;
    scalar(
        registry,
        "cbrt",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        cbrt_float8,
    )?;
    scalar(registry, "exp", &[OID_FLOAT8], OID_FLOAT8, true, exp_float8)?;
    scalar(
        registry,
        "exp",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        exp_numeric,
    )?;
    scalar(registry, "ln", &[OID_FLOAT8], OID_FLOAT8, true, ln_float8)?;
    scalar(
        registry,
        "ln",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        ln_numeric,
    )?;
    scalar(registry, "log", &[OID_FLOAT8], OID_FLOAT8, true, log_float8)?;
    scalar(
        registry,
        "log",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        log_numeric,
    )?;
    scalar(
        registry,
        "log",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        log_numeric_base,
    )?;
    scalar(
        registry,
        "log10",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        log_float8,
    )?;
    scalar(
        registry,
        "log10",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        log_numeric,
    )?;
    scalar(registry, "pi", &[], OID_FLOAT8, true, pi)?;
    scalar(
        registry,
        "power",
        &[OID_FLOAT8, OID_FLOAT8],
        OID_FLOAT8,
        true,
        power_float8,
    )?;
    scalar(
        registry,
        "power",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        power_numeric,
    )?;
    scalar(
        registry,
        "pow",
        &[OID_FLOAT8, OID_FLOAT8],
        OID_FLOAT8,
        true,
        power_float8,
    )?;
    scalar(
        registry,
        "pow",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        power_numeric,
    )?;
    scalar(
        registry,
        "scale",
        &[OID_NUMERIC],
        OID_INT4,
        true,
        scale_numeric,
    )?;
    scalar(
        registry,
        "min_scale",
        &[OID_NUMERIC],
        OID_INT4,
        true,
        min_scale_numeric,
    )?;
    scalar(
        registry,
        "trim_scale",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        trim_scale_numeric,
    )?;
    scalar(
        registry,
        "sign",
        &[OID_INT2],
        OID_INT2,
        true,
        sign_int2,
    )?;
    scalar(
        registry,
        "sign",
        &[OID_INT4],
        OID_INT4,
        true,
        sign_int4,
    )?;
    scalar(
        registry,
        "sign",
        &[OID_INT8],
        OID_INT8,
        true,
        sign_int8,
    )?;
    scalar(
        registry,
        "sign",
        &[OID_FLOAT4],
        OID_FLOAT4,
        true,
        sign_float4,
    )?;
    scalar(
        registry,
        "sign",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        sign_float8,
    )?;
    scalar(
        registry,
        "sign",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        sign_numeric,
    )?;

    // Trigonometric and hyperbolic functions.
    for (name, function) in [
        ("sin", sin_float8 as crate::function::ScalarFn),
        ("cos", cos_float8),
        ("tan", tan_float8),
        ("asin", asin_float8),
        ("acos", acos_float8),
        ("atan", atan_float8),
        ("sinh", sinh_float8),
        ("cosh", cosh_float8),
        ("tanh", tanh_float8),
        ("asinh", asinh_float8),
        ("acosh", acosh_float8),
        ("atanh", atanh_float8),
    ] {
        scalar(registry, name, &[OID_FLOAT8], OID_FLOAT8, true, function)?;
    }
    scalar(
        registry,
        "atan2",
        &[OID_FLOAT8, OID_FLOAT8],
        OID_FLOAT8,
        true,
        atan2_float8,
    )?;

    // Degree-based trigonometric functions.
    for (name, function) in [
        ("sind", sind_float8 as crate::function::ScalarFn),
        ("cosd", cosd_float8),
        ("tand", tand_float8),
        ("cotd", cotd_float8),
        ("cot", cot_float8),
        ("asind", asind_float8),
        ("acosd", acosd_float8),
        ("atand", atand_float8),
    ] {
        scalar(registry, name, &[OID_FLOAT8], OID_FLOAT8, true, function)?;
    }
    scalar(
        registry,
        "atan2d",
        &[OID_FLOAT8, OID_FLOAT8],
        OID_FLOAT8,
        true,
        atan2d_float8,
    )?;

    // Error function and gamma family.
    for (name, function) in [
        ("erf", erf_float8 as crate::function::ScalarFn),
        ("erfc", erfc_float8),
        ("gamma", gamma_float8),
        ("lgamma", lgamma_float8),
    ] {
        scalar(registry, name, &[OID_FLOAT8], OID_FLOAT8, true, function)?;
    }

    // Deprecated aliases kept by PostgreSQL for compatibility.
    for (name, function) in [
        ("dcbrt", cbrt_float8 as crate::function::ScalarFn),
        ("dexp", exp_float8),
        ("dlog1", ln_float8),
        ("dlog10", log_float8),
        ("dround", round_float8),
        ("dsqrt", sqrt_float8),
        ("dtrunc", trunc_float8),
    ] {
        scalar(registry, name, &[OID_FLOAT8], OID_FLOAT8, true, function)?;
    }
    scalar(
        registry,
        "dpow",
        &[OID_FLOAT8, OID_FLOAT8],
        OID_FLOAT8,
        true,
        power_float8,
    )?;

    // Operator aliases for the functions that PostgreSQL exposes as operators.
    scalar(registry, "|/", &[OID_FLOAT8], OID_FLOAT8, true, sqrt_float8)?;
    scalar(
        registry,
        "||/",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        cbrt_float8,
    )?;
    scalar(
        registry,
        "^",
        &[OID_FLOAT8, OID_FLOAT8],
        OID_FLOAT8,
        true,
        power_float8,
    )?;
    scalar(
        registry,
        "^",
        &[OID_NUMERIC, OID_NUMERIC],
        OID_NUMERIC,
        true,
        power_numeric,
    )?;
    Ok(())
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

/// Extracts a numeric argument.
fn numeric_arg(args: &[Datum], index: usize) -> Result<Numeric, FuncError> {
    match args.get(index) {
        Some(Datum::Numeric(value)) => Ok(value.clone()),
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

/// Builds a `2201F` power-function domain error.
fn power_domain(message: &str) -> FuncError {
    FuncError::InvalidArgumentForPowerFunction(message.to_owned())
}

/// Builds a `2201E` logarithm domain error.
fn log_domain(message: &str) -> FuncError {
    FuncError::InvalidArgumentForLogarithm(message.to_owned())
}

/// Builds a `22003` floating-point range error.
fn float_range(message: &str) -> FuncError {
    FuncError::OutOfRange(message.to_owned())
}

/// Maps a `rusty_types` numeric error to a function error.
fn numeric_error(error: TypeError) -> FuncError {
    match error {
        TypeError::DivisionByZero => FuncError::DivisionByZero,
        TypeError::NumericOverflow | TypeError::OutOfRange(_) => {
            FuncError::OutOfRange("value overflows numeric format".into())
        }
        other => FuncError::InvalidArgument(other.to_string()),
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

/// `gcd(int2, int2)`.
fn gcd_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int2_arg(args, 0)?;
    let right = int2_arg(args, 1)?;
    let result = gcd_u64(left.unsigned_abs().into(), right.unsigned_abs().into());
    i16::try_from(result)
        .map(Datum::Int2)
        .map_err(|_| FuncError::SmallintOverflow)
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
        .map_err(|_| FuncError::BigintOverflow)
}

/// `lcm(int2, int2)`.
fn lcm_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = i64::from(int2_arg(args, 0)?);
    let right = i64::from(int2_arg(args, 1)?);
    let result = lcm_i64(left, right)?;
    i16::try_from(result)
        .map(Datum::Int2)
        .map_err(|_| FuncError::SmallintOverflow)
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
    let gcd = i64::try_from(gcd).map_err(|_| FuncError::BigintOverflow)?;
    (left / gcd)
        .checked_mul(right)
        .ok_or(FuncError::BigintOverflow)?
        .checked_abs()
        .ok_or(FuncError::BigintOverflow)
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
        return Err(FuncError::OutOfRange(
            "factorial of a negative number is undefined".into(),
        ));
    }
    let mut result = Numeric::from_i64(1);
    for factor in 2..=value {
        let factor = Numeric::from_i64(factor);
        result = result.checked_mul(&factor).map_err(numeric_error)?;
    }
    Ok(Datum::Numeric(result))
}

/// `div(int2, int2)`.
fn div_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int2_arg(args, 0)?;
    let right = int2_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    left.checked_div(right)
        .map(Datum::Int2)
        .ok_or(FuncError::SmallintOverflow)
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
///
/// PostgreSQL backs the SQL `div` function with `numeric_div_trunc`, so this
/// delegates to the same implementation as the internal operator helper; the
/// rounding numeric division path belongs to the `/` operator instead.
fn div_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    crate::arithmetic::numeric_div_trunc(args)
}

/// `mod(int2, int2)`.
fn mod_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = int2_arg(args, 0)?;
    let right = int2_arg(args, 1)?;
    if right == 0 {
        return Err(FuncError::DivisionByZero);
    }
    Ok(Datum::Int2(if right == -1 { 0 } else { left % right }))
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

/// Shared `width_bucket` computation after argument validation.
fn bucket_value(operand: f64, low: f64, high: f64, count: i32) -> Result<Datum, FuncError> {
    let bucket = if low < high {
        if operand < low {
            0
        } else if operand >= high {
            i64::from(count) + 1
        } else {
            let fraction = (operand - low) / (high - low);
            (fraction * f64::from(count)).floor() as i64 + 1
        }
    } else if operand > low {
        0
    } else if operand <= high {
        i64::from(count) + 1
    } else {
        let fraction = (low - operand) / (low - high);
        (fraction * f64::from(count)).floor() as i64 + 1
    };
    i32::try_from(bucket)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

fn width_bucket_f64(operand: f64, low: f64, high: f64, count: i32) -> Result<Datum, FuncError> {
    if count <= 0 {
        return Err(FuncError::InvalidArgumentForWidthBucket(
            "count must be greater than zero".into(),
        ));
    }
    if operand.is_nan() || low.is_nan() || high.is_nan() {
        return Err(FuncError::InvalidArgumentForWidthBucket(
            "operand, lower bound, and upper bound cannot be NaN".into(),
        ));
    }
    if low.is_infinite() || high.is_infinite() {
        return Err(FuncError::InvalidArgumentForWidthBucket(
            "lower and upper bounds must be finite".into(),
        ));
    }
    if low == high {
        return Err(FuncError::InvalidArgumentForWidthBucket(
            "lower bound cannot equal upper bound".into(),
        ));
    }
    bucket_value(operand, low, high, count)
}

/// `width_bucket(float8, float8, float8, int4)`.
fn width_bucket_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    width_bucket_f64(
        float8_arg(args, 0)?,
        float8_arg(args, 1)?,
        float8_arg(args, 2)?,
        int4_arg(args, 3)?,
    )
}

/// `width_bucket(numeric, numeric, numeric, int4)`.
fn width_bucket_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let operand = numeric_arg(args, 0)?;
    let low = numeric_arg(args, 1)?;
    let high = numeric_arg(args, 2)?;
    let count = int4_arg(args, 3)?;
    if count <= 0 {
        return Err(FuncError::InvalidArgumentForWidthBucket(
            "count must be greater than zero".into(),
        ));
    }
    if operand.is_nan() || low.is_nan() || high.is_nan() {
        return Err(FuncError::InvalidArgumentForWidthBucket(
            "operand, lower bound, and upper bound cannot be NaN".into(),
        ));
    }
    if low.is_infinite() || high.is_infinite() {
        return Err(FuncError::InvalidArgumentForWidthBucket(
            "lower and upper bounds must be finite".into(),
        ));
    }
    if low == high {
        return Err(FuncError::InvalidArgumentForWidthBucket(
            "lower bound cannot equal upper bound".into(),
        ));
    }
    let count_numeric = Numeric::from_i64(i64::from(count));
    let bucket = if low < high {
        if operand < low {
            0i64
        } else if operand >= high {
            i64::from(count) + 1
        } else {
            width_bucket_numeric_inner(&operand, &low, &high, &count_numeric, false)?
        }
    } else if operand > low {
        0i64
    } else if operand <= high {
        i64::from(count) + 1
    } else {
        width_bucket_numeric_inner(&operand, &low, &high, &count_numeric, true)?
    };
    i32::try_from(bucket)
        .map(Datum::Int4)
        .map_err(|_| FuncError::Overflow)
}

fn width_bucket_numeric_inner(
    operand: &Numeric,
    low: &Numeric,
    high: &Numeric,
    count: &Numeric,
    reversed: bool,
) -> Result<i64, FuncError> {
    let (numerator_base, denominator) = if reversed {
        (low.checked_sub(operand), low.checked_sub(high))
    } else {
        (operand.checked_sub(low), high.checked_sub(low))
    };
    let numerator = numerator_base
        .and_then(|value| value.checked_mul(count))
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    let denominator = denominator.map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    let quotient = numerator
        .checked_div(&denominator)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    let floored = quotient
        .floor()
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))?;
    let bucket = floored
        .to_i128()
        .and_then(|value| i64::try_from(value).ok())
        .ok_or(FuncError::Overflow)?;
    Ok(bucket + 1)
}

/// `width_bucket(int4, int4, int4, int4)`.
fn width_bucket_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    width_bucket_f64(
        f64::from(int4_arg(args, 0)?),
        f64::from(int4_arg(args, 1)?),
        f64::from(int4_arg(args, 2)?),
        int4_arg(args, 3)?,
    )
}

/// `degrees(float8)`.
fn degrees(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    let result = value * 180.0 / PI;
    if result.is_infinite() && !value.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    if result == 0.0 && value != 0.0 {
        return Err(float_range("value out of range: underflow"));
    }
    Ok(Datum::Float8(result))
}

/// `radians(float8)`.
fn radians(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    let result = value * PI / 180.0;
    if result.is_infinite() && !value.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    if result == 0.0 && value != 0.0 {
        return Err(float_range("value out of range: underflow"));
    }
    Ok(Datum::Float8(result))
}

/// `abs(int2)` and `@ int2`.
fn abs_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    int2_arg(args, 0)?
        .checked_abs()
        .map(Datum::Int2)
        .ok_or(FuncError::SmallintOverflow)
}

/// `abs(int4)` and `@ int4`.
fn abs_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    int4_arg(args, 0)?
        .checked_abs()
        .map(Datum::Int4)
        .ok_or(FuncError::Overflow)
}

/// `abs(int8)` and `@ int8`.
fn abs_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    int8_arg(args, 0)?
        .checked_abs()
        .map(Datum::Int8)
        .ok_or(FuncError::BigintOverflow)
}

/// `abs(numeric)` and `@ numeric`.
pub(crate) fn abs_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Numeric(numeric_arg(args, 0)?.abs()))
}

/// `abs(float4)` and `@ float4`.
fn abs_float4(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float4(float4_arg(args, 0)?.abs()))
}

/// `abs(float8)` and `@ float8`.
fn abs_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?.abs()))
}

/// `ceil(float8)` and `ceiling(float8)`.
fn ceil_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?.ceil()))
}

/// `ceil(numeric)` and `ceiling(numeric)`.
fn ceil_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    numeric_arg(args, 0)?
        .ceil()
        .map(Datum::Numeric)
        .map_err(numeric_error)
}

/// `floor(float8)`.
fn floor_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?.floor()))
}

/// `floor(numeric)`.
fn floor_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    numeric_arg(args, 0)?
        .floor()
        .map(Datum::Numeric)
        .map_err(numeric_error)
}

/// `round(float8)`, rounding half to even like PostgreSQL's `rint`.
fn round_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?.round_ties_even()))
}

/// `round(numeric)`.
fn round_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    if !value.is_finite() {
        return Ok(Datum::Numeric(value));
    }
    value.round(0).map(Datum::Numeric).map_err(numeric_error)
}

/// `round(numeric, int4)`.
fn round_numeric_scale(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    let scale = int4_arg(args, 1)?;
    round_numeric_to(&value, scale).map(Datum::Numeric)
}

/// `trunc(float8)`.
fn trunc_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?.trunc()))
}

/// `trunc(numeric)`.
fn trunc_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    if !value.is_finite() {
        return Ok(Datum::Numeric(value));
    }
    value.trunc(0).map(Datum::Numeric).map_err(numeric_error)
}

/// `trunc(numeric, int4)`.
fn trunc_numeric_scale(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    let scale = int4_arg(args, 1)?;
    trunc_numeric_to(&value, scale).map(Datum::Numeric)
}

/// Rounds a numeric to `scale` decimal places, allowing negative scales.
fn round_numeric_to(value: &Numeric, scale: i32) -> Result<Numeric, FuncError> {
    if !value.is_finite() {
        return Ok(value.clone());
    }
    if scale >= 0 {
        let scale = scale.min(NUMERIC_MAX_SCALE) as u16;
        return value.round(scale).map_err(numeric_error);
    }
    round_or_trunc_negative(value, scale, true)
}

/// Truncates a numeric to `scale` decimal places, allowing negative scales.
fn trunc_numeric_to(value: &Numeric, scale: i32) -> Result<Numeric, FuncError> {
    if !value.is_finite() {
        return Ok(value.clone());
    }
    if scale >= 0 {
        let scale = scale.min(NUMERIC_MAX_SCALE) as u16;
        return value.trunc(scale).map_err(numeric_error);
    }
    round_or_trunc_negative(value, scale, false)
}

/// Applies rounding or truncation at a negative decimal scale.
fn round_or_trunc_negative(
    value: &Numeric,
    scale: i32,
    rounding: bool,
) -> Result<Numeric, FuncError> {
    if value.is_zero() {
        return Ok(Numeric::zero());
    }
    let text = value.to_string();
    let negative = text.starts_with('-');
    let body = text.strip_prefix('-').unwrap_or(&text);
    let int_part = body.split('.').next().unwrap_or("0");
    let drop = usize::try_from(scale.unsigned_abs()).unwrap_or(usize::MAX);
    if int_part == "0" || int_part.len() <= drop {
        if rounding
            && int_part.len() == drop
            && int_part
                .as_bytes()
                .first()
                .is_some_and(|digit| *digit >= b'5')
        {
            let mut result = String::from("1");
            result.push_str(&"0".repeat(drop));
            if negative {
                result.insert(0, '-');
            }
            return Numeric::parse(&result).map_err(numeric_error);
        }
        return Ok(Numeric::zero());
    }
    let keep_len = int_part.len() - drop;
    let mut keep: Vec<u8> = int_part.as_bytes()[..keep_len].to_vec();
    if rounding
        && int_part
            .as_bytes()
            .get(keep_len)
            .is_some_and(|digit| *digit >= b'5')
    {
        let mut index = keep.len();
        loop {
            if index == 0 {
                keep.insert(0, b'1');
                break;
            }
            index -= 1;
            if keep[index] == b'9' {
                keep[index] = b'0';
            } else {
                keep[index] += 1;
                break;
            }
        }
    }
    let mut result = String::from_utf8_lossy(&keep).into_owned();
    result.push_str(&"0".repeat(drop));
    if negative && result.bytes().any(|digit| digit != b'0') {
        result.insert(0, '-');
    }
    Numeric::parse(&result).map_err(numeric_error)
}

/// `scale(numeric)`.
fn scale_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    if !value.is_finite() {
        return Ok(Datum::Null);
    }
    Ok(Datum::Int4(i32::from(value.dscale())))
}

/// Computes the minimum display scale needed to represent a finite numeric,
/// matching PostgreSQL's `get_min_scale`.
fn numeric_min_scale(value: &Numeric) -> i32 {
    let digits = value.digits();
    let mut last = digits.len();
    while last > 0 && digits[last - 1] == 0 {
        last -= 1;
    }
    if last == 0 {
        return 0;
    }
    let last_index = i32::try_from(last - 1).unwrap_or(i32::MAX);
    let mut min_scale = (last_index - i32::from(value.weight())).saturating_mul(4);
    if min_scale > 0 {
        let mut last_digit = digits[last - 1];
        while last_digit % 10 == 0 {
            min_scale -= 1;
            last_digit /= 10;
        }
    } else {
        min_scale = 0;
    }
    min_scale
}

/// `min_scale(numeric)`.
fn min_scale_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    if !value.is_finite() {
        return Ok(Datum::Null);
    }
    Ok(Datum::Int4(numeric_min_scale(&value)))
}

/// `trim_scale(numeric)`.
fn trim_scale_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    if !value.is_finite() {
        return Ok(Datum::Numeric(value));
    }
    let scale = numeric_min_scale(&value).clamp(0, NUMERIC_MAX_SCALE) as u16;
    value
        .trunc(scale)
        .map(Datum::Numeric)
        .map_err(numeric_error)
}

/// `sign(int2)`.
fn sign_int2(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int2(int2_arg(args, 0)?.signum()))
}

/// `sign(int4)`.
fn sign_int4(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(int4_arg(args, 0)?.signum()))
}

/// `sign(int8)`.
fn sign_int8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int8(int8_arg(args, 0)?.signum()))
}

/// `sign(float4)`.
///
/// PostgreSQL compares the value against zero, so `NaN` (and negative zero)
/// fall through to zero instead of producing `NaN`.
fn sign_float4(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float4_arg(args, 0)?;
    let result = if value > 0.0 {
        1.0
    } else if value < 0.0 {
        -1.0
    } else {
        0.0
    };
    Ok(Datum::Float4(result))
}

/// `sign(float8)`.
///
/// As with the float4 overload, `NaN` compares neither greater nor less than
/// zero and therefore returns zero, matching PostgreSQL's `dsign`.
fn sign_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    let result = if value > 0.0 {
        1.0
    } else if value < 0.0 {
        -1.0
    } else {
        0.0
    };
    Ok(Datum::Float8(result))
}

/// `sign(numeric)`.
fn sign_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    if value.is_nan() {
        return Ok(Datum::Numeric(Numeric::nan()));
    }
    Ok(Datum::Numeric(Numeric::from_i64(i64::from(value.signum()))))
}

/// `sqrt(float8)` and `|/ float8`.
fn sqrt_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value < 0.0 {
        return Err(power_domain("cannot take square root of a negative number"));
    }
    let result = value.sqrt();
    if result.is_infinite() && !value.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    if result == 0.0 && value != 0.0 {
        return Err(float_range("value out of range: underflow"));
    }
    Ok(Datum::Float8(result))
}

/// `sqrt(numeric)`.
pub(crate) fn sqrt_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    match value.sqrt() {
        Ok(result) => Ok(Datum::Numeric(result)),
        Err(TypeError::InvalidInput(_)) => {
            Err(power_domain("cannot take square root of a negative number"))
        }
        Err(error) => Err(numeric_error(error)),
    }
}

/// `cbrt(float8)` and `||/ float8`.
fn cbrt_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    let result = value.cbrt();
    if result.is_infinite() && !value.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    if result == 0.0 && value != 0.0 {
        return Err(float_range("value out of range: underflow"));
    }
    Ok(Datum::Float8(result))
}

/// `exp(float8)`.
fn exp_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    if value == f64::INFINITY {
        return Ok(Datum::Float8(value));
    }
    if value == f64::NEG_INFINITY {
        return Ok(Datum::Float8(0.0));
    }
    let result = value.exp();
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    if result == 0.0 {
        return Err(float_range("value out of range: underflow"));
    }
    Ok(Datum::Float8(result))
}

/// `exp(numeric)`.
pub(crate) fn exp_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    match value.sign() {
        NumericSign::NaN => return Ok(Datum::Numeric(Numeric::nan())),
        NumericSign::PositiveInfinity => return Ok(Datum::Numeric(Numeric::infinity())),
        NumericSign::NegativeInfinity => return Ok(Datum::Numeric(Numeric::zero())),
        NumericSign::Positive | NumericSign::Negative => {}
    }
    let estimate = numeric_to_f64(&value) * LOG10_E;
    let clamped = estimate.clamp(-2000.0, 2000.0);
    let rscale = (NUMERIC_MIN_SIG_DIGITS - clamped as i32)
        .max(i32::from(value.dscale()))
        .max(0)
        .min(NUMERIC_MAX_DISPLAY_SCALE);
    exp_numeric_at_scale(&value, rscale).map(Datum::Numeric)
}

/// `ln(float8)`.
fn ln_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value == 0.0 {
        return Err(log_domain("cannot take logarithm of zero"));
    }
    if value < 0.0 {
        return Err(log_domain("cannot take logarithm of a negative number"));
    }
    let result = value.ln();
    if result.is_infinite() && !value.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    if result == 0.0 && value != 1.0 {
        return Err(float_range("value out of range: underflow"));
    }
    Ok(Datum::Float8(result))
}

/// `ln(numeric)`.
pub(crate) fn ln_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    match value.sign() {
        NumericSign::NaN => return Ok(Datum::Numeric(Numeric::nan())),
        NumericSign::PositiveInfinity => return Ok(Datum::Numeric(Numeric::infinity())),
        NumericSign::NegativeInfinity | NumericSign::Negative => {
            return Err(log_domain("cannot take logarithm of a negative number"));
        }
        NumericSign::Positive => {}
    }
    if value.is_zero() {
        return Err(log_domain("cannot take logarithm of zero"));
    }
    let ln_dweight = estimate_ln_dweight(&value);
    let rscale = (NUMERIC_MIN_SIG_DIGITS - ln_dweight)
        .max(i32::from(value.dscale()))
        .max(0)
        .min(NUMERIC_MAX_DISPLAY_SCALE);
    ln_numeric_at_scale(&value, rscale).map(Datum::Numeric)
}

/// `log(float8)` and `log10(float8)`, the base-10 logarithm.
fn log_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value == 0.0 {
        return Err(log_domain("cannot take logarithm of zero"));
    }
    if value < 0.0 {
        return Err(log_domain("cannot take logarithm of a negative number"));
    }
    let result = value.log10();
    if result.is_infinite() && !value.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    if result == 0.0 && value != 1.0 {
        return Err(float_range("value out of range: underflow"));
    }
    Ok(Datum::Float8(result))
}

/// `log(numeric)` and `log10(numeric)`, the base-10 logarithm.
fn log_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = numeric_arg(args, 0)?;
    numeric_log_value(&Numeric::from_i64(10), &value).map(Datum::Numeric)
}

/// `log(numeric, numeric)`, the logarithm of the second argument to the
/// base given by the first.
pub(crate) fn log_numeric_base(args: &[Datum]) -> Result<Datum, FuncError> {
    let base = numeric_arg(args, 0)?;
    let value = numeric_arg(args, 1)?;
    numeric_log_value(&base, &value).map(Datum::Numeric)
}

/// `pi()`.
fn pi(_args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(PI))
}

/// `power(float8, float8)` and `pow(float8, float8)`.
fn power_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let base = float8_arg(args, 0)?;
    let exponent = float8_arg(args, 1)?;
    power_f64(base, exponent).map(Datum::Float8)
}

/// `power(numeric, numeric)` and `pow(numeric, numeric)`.
pub(crate) fn power_numeric(args: &[Datum]) -> Result<Datum, FuncError> {
    let base = numeric_arg(args, 0)?;
    let exponent = numeric_arg(args, 1)?;
    numeric_power_value(&base, &exponent).map(Datum::Numeric)
}

/// PostgreSQL `dpow` semantics on `float8`.
fn power_f64(base: f64, exponent: f64) -> Result<f64, FuncError> {
    if base.is_nan() {
        if exponent.is_nan() || exponent != 0.0 {
            return Ok(f64::NAN);
        }
        return Ok(1.0);
    }
    if exponent.is_nan() {
        if base != 1.0 {
            return Ok(f64::NAN);
        }
        return Ok(1.0);
    }
    if base == 0.0 && exponent < 0.0 {
        return Err(power_domain("zero raised to a negative power is undefined"));
    }
    if base < 0.0 && exponent.floor() != exponent {
        return Err(power_domain(
            "a negative number raised to a non-integer power yields a complex result",
        ));
    }
    if exponent.is_infinite() {
        let abs_base = base.abs();
        return Ok(if abs_base == 1.0 {
            1.0
        } else if exponent > 0.0 {
            if abs_base > 1.0 { exponent } else { 0.0 }
        } else if abs_base > 1.0 {
            0.0
        } else {
            -exponent
        });
    }
    if base.is_infinite() {
        if exponent == 0.0 {
            return Ok(1.0);
        }
        if base > 0.0 {
            return Ok(if exponent > 0.0 { base } else { 0.0 });
        }
        let half = exponent / 2.0;
        let odd = half.floor() != half;
        if exponent > 0.0 {
            return Ok(if odd { base } else { -base });
        }
        return Ok(if odd { -0.0 } else { 0.0 });
    }
    let result = base.powf(exponent);
    if result.is_nan() {
        let abs_base = base.abs();
        if base == 0.0 {
            return Ok(0.0);
        }
        if abs_base == 1.0 {
            return Ok(1.0);
        }
        if if exponent >= 0.0 {
            abs_base > 1.0
        } else {
            abs_base < 1.0
        } {
            return Err(float_range("value out of range: overflow"));
        }
        return Err(float_range("value out of range: underflow"));
    }
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    if result == 0.0 && base != 0.0 {
        return Err(float_range("value out of range: underflow"));
    }
    Ok(result)
}

/// `sin(float8)`.
fn sin_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = trig_input(args)?;
    Ok(Datum::Float8(value.sin()))
}

/// `cos(float8)`.
fn cos_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = trig_input(args)?;
    Ok(Datum::Float8(value.cos()))
}

/// `tan(float8)`.
fn tan_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = trig_input(args)?;
    Ok(Datum::Float8(value.tan()))
}

/// Validates an argument to `sin`, `cos` or `tan`: NaN stays NaN and
/// infinities are rejected like PostgreSQL does.
fn trig_input(args: &[Datum]) -> Result<f64, FuncError> {
    let value = float8_arg(args, 0)?;
    if value.is_nan() {
        return Ok(value);
    }
    if value.is_infinite() {
        return Err(float_range("input is out of range"));
    }
    Ok(value)
}

/// `asin(float8)`.
fn asin_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    if value < -1.0 || value > 1.0 {
        return Err(float_range("input is out of range"));
    }
    Ok(Datum::Float8(value.asin()))
}

/// `acos(float8)`.
fn acos_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    if value < -1.0 || value > 1.0 {
        return Err(float_range("input is out of range"));
    }
    Ok(Datum::Float8(value.acos()))
}

/// `atan(float8)`.
fn atan_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?.atan()))
}

/// `atan2(float8, float8)`.
fn atan2_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let y = float8_arg(args, 0)?;
    let x = float8_arg(args, 1)?;
    if y.is_nan() || x.is_nan() {
        return Ok(Datum::Float8(f64::NAN));
    }
    Ok(Datum::Float8(y.atan2(x)))
}

/// `sinh(float8)`.
fn sinh_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    let result = value.sinh();
    if result.is_infinite() && !value.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// `cosh(float8)`.
fn cosh_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    let result = value.cosh();
    if result.is_infinite() && !value.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// `tanh(float8)`.
fn tanh_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?.tanh()))
}

/// `asinh(float8)`.
fn asinh_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Float8(float8_arg(args, 0)?.asinh()))
}

/// `acosh(float8)`.
fn acosh_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value < 1.0 {
        return Err(float_range("input is out of range"));
    }
    Ok(Datum::Float8(value.acosh()))
}

/// `atanh(float8)`.
fn atanh_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value < -1.0 || value > 1.0 {
        return Err(float_range("input is out of range"));
    }
    Ok(Datum::Float8(value.atanh()))
}

/// Radians per degree, matching PostgreSQL's `RADIANS_PER_DEGREE`.
const RADIANS_PER_DEGREE: f64 = 0.017_453_292_519_943_296;

/// Scaling constants for the degree-based trigonometric functions.
struct DegreeConstants {
    sin_30: f64,
    one_minus_cos_60: f64,
    asin_0_5: f64,
    acos_0_5: f64,
    atan_1_0: f64,
    tan_45: f64,
    cot_45: f64,
}

impl DegreeConstants {
    /// Computes the scaling constants at runtime so exact endpoint checks
    /// use the same floating-point operations as the functions themselves.
    fn compute() -> Self {
        let sin_30 = (30.0 * RADIANS_PER_DEGREE).sin();
        let one_minus_cos_60 = 1.0 - (60.0 * RADIANS_PER_DEGREE).cos();
        let asin_0_5 = 0.5_f64.asin();
        let acos_0_5 = 0.5_f64.acos();
        let atan_1_0 = 1.0_f64.atan();
        let mut constants = Self {
            sin_30,
            one_minus_cos_60,
            asin_0_5,
            acos_0_5,
            atan_1_0,
            tan_45: 1.0,
            cot_45: 1.0,
        };
        constants.tan_45 = constants.sind_q1(45.0) / constants.cosd_q1(45.0);
        constants.cot_45 = constants.cosd_q1(45.0) / constants.sind_q1(45.0);
        constants
    }

    /// Returns the sine of an angle in `[0, 30]` degrees.
    fn sind_0_to_30(&self, x: f64) -> f64 {
        let sin_x = (x * RADIANS_PER_DEGREE).sin();
        (sin_x / self.sin_30) / 2.0
    }

    /// Returns the cosine of an angle in `[0, 60]` degrees.
    fn cosd_0_to_60(&self, x: f64) -> f64 {
        let one_minus_cos_x = 1.0 - (x * RADIANS_PER_DEGREE).cos();
        1.0 - (one_minus_cos_x / self.one_minus_cos_60) / 2.0
    }

    /// Returns the sine of an angle in `[0, 90]` degrees.
    fn sind_q1(&self, x: f64) -> f64 {
        if x <= 30.0 {
            self.sind_0_to_30(x)
        } else {
            self.cosd_0_to_60(90.0 - x)
        }
    }

    /// Returns the cosine of an angle in `[0, 90]` degrees.
    fn cosd_q1(&self, x: f64) -> f64 {
        if x <= 60.0 {
            self.cosd_0_to_60(x)
        } else {
            self.sind_0_to_30(90.0 - x)
        }
    }

    /// Returns the inverse sine in degrees for an input in `[0, 1]`.
    fn asind_q1(&self, x: f64) -> f64 {
        if x <= 0.5 {
            (x.asin() / self.asin_0_5) * 30.0
        } else {
            90.0 - (x.acos() / self.acos_0_5) * 60.0
        }
    }

    /// Returns the inverse cosine in degrees for an input in `[0, 1]`.
    fn acosd_q1(&self, x: f64) -> f64 {
        if x <= 0.5 {
            90.0 - (x.asin() / self.asin_0_5) * 30.0
        } else {
            (x.acos() / self.acos_0_5) * 60.0
        }
    }
}

/// Returns the cached degree trig constants.
fn degree_constants() -> &'static DegreeConstants {
    static CONSTANTS: OnceLock<DegreeConstants> = OnceLock::new();
    CONSTANTS.get_or_init(DegreeConstants::compute)
}

/// Validates an argument to a trigonometric function, returning NaN as-is
/// and rejecting infinities with PostgreSQL's `22003` error.
fn trig_argument(args: &[Datum]) -> Result<f64, FuncError> {
    let value = float8_arg(args, 0)?;
    if value.is_nan() {
        return Ok(value);
    }
    if value.is_infinite() {
        return Err(float_range("input is out of range"));
    }
    Ok(value)
}

/// `sind(float8)`.
fn sind_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut value = trig_argument(args)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    let constants = degree_constants();
    let mut sign = 1.0;
    value %= 360.0;
    if value < 0.0 {
        value = -value;
        sign = -sign;
    }
    if value > 180.0 {
        value = 360.0 - value;
        sign = -sign;
    }
    if value > 90.0 {
        value = 180.0 - value;
    }
    let result = sign * constants.sind_q1(value);
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// `cosd(float8)`.
fn cosd_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut value = trig_argument(args)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    let constants = degree_constants();
    let mut sign = 1.0;
    value %= 360.0;
    if value < 0.0 {
        value = -value;
    }
    if value > 180.0 {
        value = 360.0 - value;
    }
    if value > 90.0 {
        value = 180.0 - value;
        sign = -sign;
    }
    let result = sign * constants.cosd_q1(value);
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// `tand(float8)`.
fn tand_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut value = trig_argument(args)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    let constants = degree_constants();
    let mut sign = 1.0;
    value %= 360.0;
    if value < 0.0 {
        value = -value;
        sign = -sign;
    }
    if value > 180.0 {
        value = 360.0 - value;
        sign = -sign;
    }
    if value > 90.0 {
        value = 180.0 - value;
        sign = -sign;
    }
    let tangent = constants.sind_q1(value) / constants.cosd_q1(value);
    let mut result = sign * (tangent / constants.tan_45);
    if result == 0.0 {
        result = 0.0;
    }
    Ok(Datum::Float8(result))
}

/// `cotd(float8)`.
fn cotd_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut value = trig_argument(args)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    let constants = degree_constants();
    let mut sign = 1.0;
    value %= 360.0;
    if value < 0.0 {
        value = -value;
        sign = -sign;
    }
    if value > 180.0 {
        value = 360.0 - value;
        sign = -sign;
    }
    if value > 90.0 {
        value = 180.0 - value;
        sign = -sign;
    }
    let cotangent = constants.cosd_q1(value) / constants.sind_q1(value);
    let mut result = sign * (cotangent / constants.cot_45);
    if result == 0.0 {
        result = 0.0;
    }
    Ok(Datum::Float8(result))
}

/// `cot(float8)`.
fn cot_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = trig_argument(args)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    Ok(Datum::Float8(1.0 / value.tan()))
}

/// `asind(float8)`.
fn asind_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    if !(-1.0..=1.0).contains(&value) {
        return Err(float_range("input is out of range"));
    }
    let constants = degree_constants();
    let result = if value >= 0.0 {
        constants.asind_q1(value)
    } else {
        -constants.asind_q1(-value)
    };
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// `acosd(float8)`.
fn acosd_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    if !(-1.0..=1.0).contains(&value) {
        return Err(float_range("input is out of range"));
    }
    let constants = degree_constants();
    let result = if value >= 0.0 {
        constants.acosd_q1(value)
    } else {
        90.0 + constants.asind_q1(-value)
    };
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// `atand(float8)`.
fn atand_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    let constants = degree_constants();
    let result = (value.atan() / constants.atan_1_0) * 45.0;
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// `atan2d(float8, float8)`.
fn atan2d_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let y = float8_arg(args, 0)?;
    let x = float8_arg(args, 1)?;
    if y.is_nan() || x.is_nan() {
        return Ok(Datum::Float8(f64::NAN));
    }
    let constants = degree_constants();
    let result = (y.atan2(x) / constants.atan_1_0) * 45.0;
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// `2 / sqrt(pi)`.
const TWO_OVER_SQRT_PI: f64 = 1.128_379_167_095_512_6;
/// `sqrt(pi)`.
const SQRT_PI: f64 = 1.772_453_850_905_516;

/// Evaluates `erf(x)` with the Maclaurin series for `|x| < 1`.
fn erf_series(x: f64) -> f64 {
    let mut term = x;
    let mut sum = x;
    for n in 1..=200 {
        term *= -x * x / n as f64;
        let add = term / (2 * n + 1) as f64;
        sum += add;
        if add.abs() <= 1e-20 * sum.abs() {
            break;
        }
    }
    TWO_OVER_SQRT_PI * sum
}

/// Evaluates `erfc(x)` for `x >= 0` using a continued fraction for `x >= 1`.
fn erfc_positive(x: f64) -> f64 {
    if x < 1.0 {
        return 1.0 - erf_series(x);
    }
    let tiny = 1e-300;
    let mut f = x;
    let mut c = f;
    let mut d = 0.0;
    for n in 1..=1000 {
        let a = n as f64 / 2.0;
        d = x + a * d;
        if d.abs() < tiny {
            d = tiny;
        }
        d = 1.0 / d;
        c = x + a / c;
        if c.abs() < tiny {
            c = tiny;
        }
        let delta = c * d;
        f *= delta;
        if (delta - 1.0).abs() < 1e-17 {
            break;
        }
    }
    (-x * x).exp() / SQRT_PI / f
}

/// Computes the error function without external math libraries.
fn erf_value(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x.is_infinite() {
        return if x > 0.0 { 1.0 } else { -1.0 };
    }
    let magnitude = x.abs();
    let magnitude_erf = if magnitude < 1.0 {
        erf_series(magnitude)
    } else {
        1.0 - erfc_positive(magnitude)
    };
    if x < 0.0 {
        -magnitude_erf
    } else {
        magnitude_erf
    }
}

/// Computes the complementary error function without external math libraries.
fn erfc_value(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x.is_infinite() {
        return if x > 0.0 { 0.0 } else { 2.0 };
    }
    if x < 0.0 {
        2.0 - erfc_positive(-x)
    } else {
        erfc_positive(x)
    }
}

/// `erf(float8)`.
fn erf_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = erf_value(float8_arg(args, 0)?);
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// `erfc(float8)`.
fn erfc_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let result = erfc_value(float8_arg(args, 0)?);
    if result.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// Evaluates `ln|gamma(x)|` for `x > 0` using the Lanczos approximation.
fn lanczos_lgamma(x: f64) -> f64 {
    const COEFFICIENTS: [f64; 9] = [
        0.99999999999980993,
        676.5203681218851,
        -1259.1392167224028,
        771.32342877765313,
        -176.61502916214059,
        12.507343278686905,
        -0.13857109526572012,
        9.9843695780195716e-6,
        1.5056327351493116e-7,
    ];
    const G: f64 = 7.0;

    let z = x - 1.0;
    let mut series = COEFFICIENTS[0];
    for (index, coefficient) in COEFFICIENTS.iter().enumerate().skip(1) {
        series += coefficient / (z + index as f64);
    }
    let t = z + G + 0.5;
    0.5 * (2.0 * PI).ln() + (z + 0.5) * t.ln() - t + series.ln()
}

/// Computes `lgamma(x)` matching the C library behavior PostgreSQL uses.
fn lgamma_value(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x == f64::INFINITY || x == f64::NEG_INFINITY {
        return f64::INFINITY;
    }
    if x == 0.0 || (x < 0.0 && x == x.trunc()) {
        return f64::INFINITY;
    }
    if x == 1.0 || x == 2.0 {
        return 0.0;
    }
    if x > 0.0 {
        return lanczos_lgamma(x);
    }
    (PI / (PI * x).sin()).abs().ln() - lanczos_lgamma(1.0 - x)
}

/// Computes `gamma(x)` matching the C library behavior PostgreSQL uses.
fn gamma_value(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x == f64::INFINITY {
        return x;
    }
    if x == f64::NEG_INFINITY || (x < 0.0 && x == x.trunc()) {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::INFINITY;
    }
    if x == 1.0 || x == 2.0 {
        return 1.0;
    }
    if x > 0.0 {
        return lanczos_lgamma(x).exp();
    }
    PI / ((PI * x).sin() * gamma_value(1.0 - x))
}

/// `gamma(float8)`.
fn gamma_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    if value.is_nan() {
        return Ok(Datum::Float8(value));
    }
    if value.is_infinite() {
        if value < 0.0 {
            return Err(float_range("value out of range: overflow"));
        }
        return Ok(Datum::Float8(value));
    }
    let result = gamma_value(value);
    if result.is_infinite() || result.is_nan() {
        if result != 0.0 {
            return Err(float_range("value out of range: overflow"));
        }
        return Err(float_range("value out of range: underflow"));
    }
    if result == 0.0 {
        return Err(float_range("value out of range: underflow"));
    }
    Ok(Datum::Float8(result))
}

/// `lgamma(float8)`.
fn lgamma_float8(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = float8_arg(args, 0)?;
    let result = lgamma_value(value);
    if result.is_infinite() && !value.is_infinite() {
        return Err(float_range("value out of range: overflow"));
    }
    Ok(Datum::Float8(result))
}

/// Converts a numeric to `f64` without failing on special values.
fn numeric_to_f64(value: &Numeric) -> f64 {
    value.to_string().parse::<f64>().unwrap_or(f64::NAN)
}

/// Returns `floor(log10(value))` for a positive finite numeric.
fn decimal_exponent(value: &Numeric) -> i32 {
    let Some(first) = value.digits().first() else {
        return 0;
    };
    let first_digits = first.to_string().len() as i32;
    i32::from(value.weight()) * 4 + first_digits - 1
}

/// Returns `true` when the numeric is an integer (infinities are integral,
/// NaN is not, matching PostgreSQL's `numeric_is_integral`).
fn numeric_is_integral(value: &Numeric) -> bool {
    if value.is_nan() {
        return false;
    }
    if value.is_infinite() {
        return true;
    }
    value.trunc(0).is_ok_and(|truncated| truncated == *value)
}

/// Returns the integer value of an integral numeric when it fits an `i32`.
fn numeric_integral_i32(value: &Numeric) -> Option<i32> {
    if !value.is_finite() || !numeric_is_integral(value) {
        return None;
    }
    value.trunc(0).ok()?.to_string().parse::<i32>().ok()
}

/// Returns `true` when an integral numeric is odd.
fn numeric_is_odd_integer(value: &Numeric) -> bool {
    if !numeric_is_integral(value) || !value.is_finite() {
        return false;
    }
    let text = value.trunc(0).map(|v| v.to_string()).unwrap_or_default();
    text.trim_start_matches('-')
        .bytes()
        .rev()
        .find(|digit| *digit != b'.')
        .is_some_and(|digit| (digit - b'0') % 2 == 1)
}

/// Estimates the decimal weight of `ln(value)` like PostgreSQL's
/// `estimate_ln_dweight`.
fn estimate_ln_dweight(value: &Numeric) -> i32 {
    if value.sign() != NumericSign::Positive {
        return 0;
    }
    let zero_point_nine = Numeric::parse("0.9").unwrap_or_else(|_| Numeric::zero());
    let one_point_one = Numeric::parse("1.1").unwrap_or_else(|_| Numeric::zero());
    if &zero_point_nine <= value && value <= &one_point_one {
        let one = Numeric::from_i64(1);
        if let Ok(delta) = value.checked_sub(&one) {
            if let Some(first) = delta.digits().first() {
                return i32::from(delta.weight()) * 4 + (*first as f64).log10() as i32;
            }
        }
        return 0;
    }
    let Some(first) = value.digits().first() else {
        return 0;
    };
    let mut digits = f64::from(*first);
    let mut dweight = i32::from(value.weight()) * 4;
    if value.digits().len() > 1 {
        digits = digits * 10_000.0 + f64::from(value.digits()[1]);
        dweight -= 4;
    }
    let ln_value = digits.ln() + f64::from(dweight) * 2.302_585_092_994_046;
    ln_value.abs().log10() as i32
}

/// Pads a finite numeric's display scale to at least `scale` without
/// changing its value.
fn pad_numeric_scale(value: &Numeric, scale: u16) -> Result<Numeric, FuncError> {
    if value.is_finite() && value.dscale() < scale {
        value.trunc(scale).map_err(numeric_error)
    } else {
        Ok(value.clone())
    }
}

/// Divides two numerics and rounds the result to `rscale` decimal places.
fn divide_numeric(
    dividend: &Numeric,
    divisor: &Numeric,
    rscale: i32,
) -> Result<Numeric, FuncError> {
    if divisor.is_zero() {
        return Err(FuncError::DivisionByZero);
    }
    let scale = rscale.clamp(0, NUMERIC_MAX_DISPLAY_SCALE) as u16;
    let padded = scale.saturating_add(4);
    let dividend = pad_numeric_scale(dividend, padded)?;
    let divisor = pad_numeric_scale(divisor, padded)?;
    let quotient = dividend.checked_div(&divisor).map_err(numeric_error)?;
    if quotient.is_finite() && quotient.dscale() > scale {
        quotient.round(scale).map_err(numeric_error)
    } else {
        Ok(quotient)
    }
}

/// Computes `ln(value)` for a positive finite numeric at `rscale` decimal
/// places.
fn ln_numeric_at_scale(value: &Numeric, rscale: i32) -> Result<Numeric, FuncError> {
    let rscale = rscale.clamp(0, NUMERIC_MAX_DISPLAY_SCALE);
    if value.is_nan() {
        return Ok(Numeric::nan());
    }
    if value.is_infinite() {
        return Ok(if value.sign() == NumericSign::PositiveInfinity {
            Numeric::infinity()
        } else {
            Numeric::nan()
        });
    }
    let one = Numeric::from_i64(1);
    if *value == one {
        return Numeric::zero().round(rscale as u16).map_err(numeric_error);
    }
    let exponent = decimal_exponent(value);
    let normalizer = Numeric::parse(&format!("1e{}", -exponent)).map_err(numeric_error)?;
    let mantissa = value.checked_mul(&normalizer).map_err(numeric_error)?;
    let work_rscale = (rscale + 16).clamp(0, NUMERIC_MAX_DISPLAY_SCALE);
    let numerator = mantissa.checked_sub(&one).map_err(numeric_error)?;
    let denominator = mantissa.checked_add(&one).map_err(numeric_error)?;
    let z = divide_numeric(&numerator, &denominator, work_rscale)?;
    let z2 = z.checked_mul(&z).map_err(numeric_error)?;
    let threshold = Numeric::parse(&format!("1e-{}", work_rscale + 2)).map_err(numeric_error)?;
    let mut sum = z.clone();
    let mut term = z;
    let mut ni: i64 = 1;
    let mut guard = 0;
    loop {
        ni += 2;
        let next = term.checked_mul(&z2).map_err(numeric_error)?;
        term = next.round(work_rscale as u16).map_err(numeric_error)?;
        let quotient = divide_numeric(&term, &Numeric::from_i64(ni), work_rscale)?;
        if quotient.is_zero() {
            break;
        }
        sum = sum.checked_add(&quotient).map_err(numeric_error)?;
        if quotient.abs() <= threshold {
            break;
        }
        guard += 1;
        if guard > 100_000 {
            break;
        }
    }
    let mut result = sum
        .checked_mul(&Numeric::from_i64(2))
        .map_err(numeric_error)?;
    if exponent != 0 {
        let ln_ten = Numeric::parse(LN_TEN).map_err(numeric_error)?;
        let exponent_term = ln_ten
            .checked_mul(&Numeric::from_i64(i64::from(exponent)))
            .map_err(numeric_error)?;
        result = result.checked_add(&exponent_term).map_err(numeric_error)?;
    }
    result.round(rscale as u16).map_err(numeric_error)
}

/// Computes `log(base, value)` for positive finite numerics, matching
/// PostgreSQL's scale selection and domain errors.
fn numeric_log_value(base: &Numeric, value: &Numeric) -> Result<Numeric, FuncError> {
    if base.is_nan() || value.is_nan() {
        return Ok(Numeric::nan());
    }
    if base.is_infinite() || value.is_infinite() {
        if base.sign() == NumericSign::NegativeInfinity
            || value.sign() == NumericSign::NegativeInfinity
        {
            return Err(log_domain("cannot take logarithm of a negative number"));
        }
        if base.sign() == NumericSign::PositiveInfinity {
            if value.sign() == NumericSign::PositiveInfinity {
                return Ok(Numeric::nan());
            }
            return Ok(Numeric::zero());
        }
        return Ok(Numeric::infinity());
    }
    if base.is_zero() || base.sign() == NumericSign::Negative {
        if base.is_zero() {
            return Err(log_domain("cannot take logarithm of zero"));
        }
        return Err(log_domain("cannot take logarithm of a negative number"));
    }
    if value.is_zero() || value.sign() == NumericSign::Negative {
        if value.is_zero() {
            return Err(log_domain("cannot take logarithm of zero"));
        }
        return Err(log_domain("cannot take logarithm of a negative number"));
    }
    let ln_base_dweight = estimate_ln_dweight(base);
    let ln_value_dweight = estimate_ln_dweight(value);
    let result_dweight = ln_value_dweight - ln_base_dweight;
    let rscale = (NUMERIC_MIN_SIG_DIGITS - result_dweight)
        .max(i32::from(base.dscale()))
        .max(i32::from(value.dscale()))
        .max(0)
        .min(NUMERIC_MAX_DISPLAY_SCALE);
    let ln_base_rscale = (rscale + result_dweight - ln_base_dweight + 8)
        .max(0)
        .min(NUMERIC_MAX_DISPLAY_SCALE);
    let ln_value_rscale = (rscale + result_dweight - ln_value_dweight + 8)
        .max(0)
        .min(NUMERIC_MAX_DISPLAY_SCALE);
    let ln_base = ln_numeric_at_scale(base, ln_base_rscale)?;
    let ln_value = ln_numeric_at_scale(value, ln_value_rscale)?;
    if ln_base.is_zero() {
        return Err(FuncError::DivisionByZero);
    }
    divide_numeric(&ln_value, &ln_base, rscale)
}

/// Computes `exp(value)` for a finite numeric at `rscale` decimal places.
fn exp_numeric_at_scale(value: &Numeric, rscale: i32) -> Result<Numeric, FuncError> {
    let rscale = rscale.clamp(0, NUMERIC_MAX_DISPLAY_SCALE);
    if value.is_nan() {
        return Ok(Numeric::nan());
    }
    match value.sign() {
        NumericSign::PositiveInfinity => return Ok(Numeric::infinity()),
        NumericSign::NegativeInfinity => return Ok(Numeric::zero()),
        NumericSign::Positive | NumericSign::Negative => {}
        NumericSign::NaN => return Ok(Numeric::nan()),
    }
    let estimate = numeric_to_f64(value);
    if estimate.abs() >= 6000.0 {
        if estimate > 0.0 {
            return Err(FuncError::OutOfRange(
                "value overflows numeric format".into(),
            ));
        }
        return Numeric::zero().round(rscale as u16).map_err(numeric_error);
    }
    let mut ndiv2 = 0u32;
    let mut reduced_estimate = estimate;
    while reduced_estimate.abs() > 0.01 {
        reduced_estimate /= 2.0;
        ndiv2 += 1;
    }
    let mut x = value.clone();
    if ndiv2 > 0 {
        let divisor = Numeric::from_i64(1_i64 << ndiv2);
        x = divide_numeric(&x, &divisor, i32::from(value.dscale()) + ndiv2 as i32)?;
    }
    let dweight = (estimate * LOG10_E) as i32;
    let sig_digits =
        (1 + dweight + rscale + (f64::from(ndiv2) * std::f64::consts::LOG10_2) as i32).max(0) + 8;
    let local_rscale = (sig_digits - 1).clamp(0, NUMERIC_MAX_DISPLAY_SCALE);
    let mut result = Numeric::from_i64(1)
        .checked_add(&x)
        .map_err(numeric_error)?;
    let x2 = x.checked_mul(&x).map_err(numeric_error)?;
    let mut elem = divide_numeric(&x2, &Numeric::from_i64(2), local_rscale)?;
    let mut ni: i64 = 2;
    let mut guard = 0;
    while !elem.is_zero() {
        result = result.checked_add(&elem).map_err(numeric_error)?;
        ni += 1;
        let next = elem.checked_mul(&x).map_err(numeric_error)?;
        elem = divide_numeric(&next, &Numeric::from_i64(ni), local_rscale)?;
        guard += 1;
        if guard > 100_000 {
            break;
        }
    }
    for _ in 0..ndiv2 {
        result = result.checked_mul(&result).map_err(numeric_error)?;
        let scale =
            (sig_digits - i32::from(result.weight()) * 8).clamp(0, NUMERIC_MAX_DISPLAY_SCALE);
        result = result.round(scale as u16).map_err(numeric_error)?;
    }
    result.round(rscale as u16).map_err(numeric_error)
}

/// Computes `power(base, exponent)` for numerics following PostgreSQL's
/// domain checks and scale selection.
fn numeric_power_value(base: &Numeric, exponent: &Numeric) -> Result<Numeric, FuncError> {
    let one = Numeric::from_i64(1);
    if base.is_nan() {
        if exponent.is_finite() && exponent.is_zero() {
            return Ok(one);
        }
        return Ok(Numeric::nan());
    }
    if exponent.is_nan() {
        if base.is_finite() && *base == one {
            return Ok(one);
        }
        return Ok(Numeric::nan());
    }
    if base.is_infinite() || exponent.is_infinite() {
        let exponent_negative = exponent.sign().is_negative();
        if base.is_zero() && exponent_negative {
            return Err(power_domain("zero raised to a negative power is undefined"));
        }
        if base.sign() == NumericSign::Negative && !numeric_is_integral(exponent) {
            return Err(power_domain(
                "a negative number raised to a non-integer power yields a complex result",
            ));
        }
        if *base == one {
            return Ok(one);
        }
        if exponent.is_zero() {
            return Ok(one);
        }
        if base.is_zero() && !exponent_negative {
            return Ok(Numeric::zero());
        }
        if exponent.is_infinite() {
            let abs_base = base.abs();
            if abs_base == one {
                return Ok(one);
            }
            if (abs_base > one) == !exponent_negative {
                return Ok(Numeric::infinity());
            }
            return Ok(Numeric::zero());
        }
        if base.sign() == NumericSign::PositiveInfinity {
            return Ok(if exponent_negative {
                Numeric::zero()
            } else {
                Numeric::infinity()
            });
        }
        if exponent_negative {
            return Ok(Numeric::zero());
        }
        if numeric_is_odd_integer(exponent) {
            return Ok(Numeric::neg_infinity());
        }
        return Ok(Numeric::infinity());
    }
    if base.is_zero() && exponent.sign().is_negative() {
        return Err(power_domain("zero raised to a negative power is undefined"));
    }
    if base.sign() == NumericSign::Negative && !numeric_is_integral(exponent) {
        return Err(power_domain(
            "a negative number raised to a non-integer power yields a complex result",
        ));
    }
    let weight_estimate = if base.is_zero() {
        0.0
    } else {
        numeric_to_f64(exponent) * numeric_to_f64(&base.abs()).log10()
    };
    if weight_estimate > 131_072.0 {
        return Err(FuncError::OutOfRange(
            "value overflows numeric format".into(),
        ));
    }
    let rscale = (NUMERIC_MIN_SIG_DIGITS - weight_estimate as i32)
        .max(i32::from(base.dscale()))
        .max(i32::from(exponent.dscale()))
        .max(0)
        .min(NUMERIC_MAX_DISPLAY_SCALE);
    if numeric_is_integral(exponent) {
        if let Some(exp_i32) = numeric_integral_i32(exponent) {
            let result = match base.power(exp_i32) {
                Ok(result) => result,
                Err(TypeError::NumericOverflow | TypeError::OutOfRange(_)) => {
                    return Err(FuncError::OutOfRange(
                        "value overflows numeric format".into(),
                    ));
                }
                Err(error) => return Err(numeric_error(error)),
            };
            return result.round(rscale as u16).map_err(numeric_error);
        }
    }
    if base.is_zero() {
        return Numeric::zero().round(rscale as u16).map_err(numeric_error);
    }
    let work_rscale = (rscale + 20).min(NUMERIC_MAX_DISPLAY_SCALE);
    if base.sign() == NumericSign::Negative {
        let ln_base = ln_numeric_at_scale(&base.abs(), work_rscale)?;
        let ln_product = ln_base.checked_mul(exponent).map_err(numeric_error)?;
        let magnitude = exp_numeric_at_scale(&ln_product, rscale)?;
        if numeric_is_odd_integer(exponent) {
            return magnitude.checked_neg().map_err(numeric_error);
        }
        return Ok(magnitude);
    }
    let ln_base = ln_numeric_at_scale(base, work_rscale)?;
    let ln_product = ln_base.checked_mul(exponent).map_err(numeric_error)?;
    exp_numeric_at_scale(&ln_product, rscale)
}

#[cfg(test)]
mod tests {
    use rusty_types::datum::Datum;

    use super::{atanh_float8, cosh_float8, degrees, factorial, radians, sinh_float8};

    #[test]
    fn atanh_one_returns_infinity() {
        let result = atanh_float8(&[Datum::Float8(1.0)]).expect("atanh(1)");
        assert!(matches!(result, Datum::Float8(v) if v.is_infinite() && v.is_sign_positive()));
    }

    #[test]
    fn atanh_minus_one_returns_negative_infinity() {
        let result = atanh_float8(&[Datum::Float8(-1.0)]).expect("atanh(-1)");
        assert!(matches!(result, Datum::Float8(v) if v.is_infinite() && v.is_sign_negative()));
    }

    #[test]
    fn atanh_outside_unit_interval_is_out_of_range() {
        let err = atanh_float8(&[Datum::Float8(1.0000000000000002)]).expect_err("atanh(>1)");
        assert_eq!(err.sqlstate(), "22003");
        assert_eq!(err.to_string(), "input is out of range");
    }

    #[test]
    fn sinh_overflow_reports_out_of_range() {
        let err = sinh_float8(&[Datum::Float8(1000.0)]).expect_err("sinh overflow");
        assert_eq!(err.sqlstate(), "22003");
        assert_eq!(err.to_string(), "value out of range: overflow");
    }

    #[test]
    fn cosh_overflow_reports_out_of_range() {
        let err = cosh_float8(&[Datum::Float8(1000.0)]).expect_err("cosh overflow");
        assert_eq!(err.sqlstate(), "22003");
        assert_eq!(err.to_string(), "value out of range: overflow");
    }

    #[test]
    fn factorial_negative_reports_out_of_range() {
        let err = factorial(-1).expect_err("factorial(-1)");
        assert_eq!(err.sqlstate(), "22003");
        assert_eq!(err.to_string(), "factorial of a negative number is undefined");
    }

    #[test]
    fn degrees_overflow_reports_out_of_range() {
        let err = degrees(&[Datum::Float8(1e308)]).expect_err("degrees overflow");
        assert_eq!(err.sqlstate(), "22003");
        assert_eq!(err.to_string(), "value out of range: overflow");
    }

    #[test]
    fn radians_overflow_reports_out_of_range() {
        let err = radians(&[Datum::Float8(1e308)]).expect_err("radians overflow");
        assert_eq!(err.sqlstate(), "22003");
        assert_eq!(err.to_string(), "value out of range: overflow");
    }

    #[test]
    fn radians_underflow_reports_out_of_range() {
        let err = radians(&[Datum::Float8(5e-324)]).expect_err("radians underflow");
        assert_eq!(err.sqlstate(), "22003");
        assert_eq!(err.to_string(), "value out of range: underflow");
    }

    #[test]
    fn gcd_int8_min_overflow_reports_bigint_out_of_range() {
        let err = super::gcd_int8(&[Datum::Int8(i64::MIN), Datum::Int8(0)]).expect_err("gcd overflow");
        assert_eq!(err.sqlstate(), "22003");
        assert_eq!(err.to_string(), "bigint out of range");
    }

    #[test]
    fn lcm_int8_min_overflow_reports_bigint_out_of_range() {
        let err = super::lcm_int8(&[Datum::Int8(i64::MIN), Datum::Int8(1)]).expect_err("lcm overflow");
        assert_eq!(err.sqlstate(), "22003");
        assert_eq!(err.to_string(), "bigint out of range");
    }
}
