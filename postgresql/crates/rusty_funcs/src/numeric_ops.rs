//! Numeric helpers that `rusty_types::Numeric` does not provide.
//!
//! The upstream type implements addition, subtraction, multiplication and
//! negation. Division and modulo live here because `rusty_types` does not
//! expose them.

use rusty_types::numeric::Numeric;

use crate::error::FuncError;

/// Returns `10^exp`, or an overflow error when it does not fit an `i128`.
fn pow10(exp: u32) -> Result<i128, FuncError> {
    10i128.checked_pow(exp).ok_or(FuncError::Overflow)
}

/// Rescales a numeric's coefficient to `scale`, which must be larger than the
/// current scale.
fn rescaled(value: &Numeric, scale: i16) -> Result<i128, FuncError> {
    let shift = u32::from((scale - value.scale()) as u16);
    value
        .coefficient()
        .checked_mul(pow10(shift)?)
        .ok_or(FuncError::Overflow)
}

/// Divides `dividend` by `divisor`, rounding half away from zero to exactly
/// `rscale` fractional digits.
///
/// # Errors
///
/// Returns [`FuncError::DivisionByZero`] when `divisor` is zero and
/// [`FuncError::Overflow`] when the intermediate value does not fit.
pub(crate) fn divide(
    dividend: &Numeric,
    divisor: &Numeric,
    rscale: i16,
) -> Result<Numeric, FuncError> {
    if divisor.is_zero() {
        return Err(FuncError::DivisionByZero);
    }
    if rscale < 0 {
        return Err(FuncError::InvalidArgument(
            "numeric result scale must not be negative".into(),
        ));
    }
    let shift = i32::from(divisor.scale()) - i32::from(dividend.scale()) + i32::from(rscale);
    let mut numerator = dividend.coefficient();
    let mut denominator = divisor.coefficient();
    if shift >= 0 {
        numerator = numerator
            .checked_mul(pow10(shift as u32)?)
            .ok_or(FuncError::Overflow)?;
    } else {
        denominator = denominator
            .checked_mul(pow10((-shift) as u32)?)
            .ok_or(FuncError::Overflow)?;
    }
    let mut quotient = numerator / denominator;
    let remainder = numerator % denominator;
    let twice_remainder = remainder
        .unsigned_abs()
        .checked_mul(2)
        .ok_or(FuncError::Overflow)?;
    if twice_remainder >= denominator.unsigned_abs() {
        quotient += numerator.signum() * denominator.signum();
    }
    Numeric::new(quotient, rscale).map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// Divides `dividend` by `divisor`, truncating toward zero to an integer.
///
/// This matches PostgreSQL's `numeric_div_trunc`, which calls `div_var` with
/// zero result scale and no rounding.
///
/// # Errors
///
/// Returns [`FuncError::DivisionByZero`] when `divisor` is zero and
/// [`FuncError::Overflow`] when the intermediate value does not fit.
pub(crate) fn divide_trunc(dividend: &Numeric, divisor: &Numeric) -> Result<Numeric, FuncError> {
    if divisor.is_zero() {
        return Err(FuncError::DivisionByZero);
    }
    let shift = i32::from(divisor.scale()) - i32::from(dividend.scale());
    let mut numerator = dividend.coefficient();
    let mut denominator = divisor.coefficient();
    if shift >= 0 {
        numerator = numerator
            .checked_mul(pow10(shift as u32)?)
            .ok_or(FuncError::Overflow)?;
    } else {
        denominator = denominator
            .checked_mul(pow10((-shift) as u32)?)
            .ok_or(FuncError::Overflow)?;
    }
    let quotient = numerator / denominator;
    Numeric::new(quotient, 0).map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// Computes `dividend % divisor` with PostgreSQL's truncated semantics (the
/// result has the sign of the dividend).
///
/// # Errors
///
/// Returns [`FuncError::DivisionByZero`] when `divisor` is zero and
/// [`FuncError::Overflow`] when rescaling overflows.
pub(crate) fn modulo(dividend: &Numeric, divisor: &Numeric) -> Result<Numeric, FuncError> {
    if divisor.is_zero() {
        return Err(FuncError::DivisionByZero);
    }
    let scale = dividend.scale().max(divisor.scale());
    let left = rescaled(dividend, scale)?;
    let right = rescaled(divisor, scale)?;
    Numeric::new(left % right, scale).map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

/// The result scale PostgreSQL uses for `numeric` division.
///
/// This mirrors `select_div_scale` in PostgreSQL's `numeric.c`: the result
/// keeps at least 16 significant digits, never less than either operand's
/// display scale, and is clamped to `0..=1000`.
pub(crate) fn division_scale(left: &Numeric, right: &Numeric) -> i16 {
    let (weight1, first1) = weight_and_first_digit(left);
    let (weight2, first2) = weight_and_first_digit(right);
    let mut qweight = weight1 - weight2;
    if first1 <= first2 {
        qweight -= 1;
    }
    let mut rscale = 16 - qweight * 4;
    rscale = rscale.max(i32::from(left.scale()));
    rscale = rscale.max(i32::from(right.scale()));
    rscale = rscale.max(0);
    rscale = rscale.min(1000);
    rscale as i16
}

/// The base-10000 weight and first digit of a numeric, as PostgreSQL computes
/// them for division-scale selection.
fn weight_and_first_digit(value: &Numeric) -> (i32, i32) {
    if value.is_zero() {
        return (0, 0);
    }
    let digits = value.coefficient().unsigned_abs().to_string();
    let ndigits = digits.len() as i64;
    let exponent = ndigits - 1 - i64::from(value.scale());
    let weight = exponent.div_euclid(4);
    let mut first = 0_i64;
    for (index, byte) in digits.bytes().enumerate() {
        let position = exponent - index as i64;
        if position < weight * 4 {
            break;
        }
        let digit = i64::from(byte - b'0');
        first += digit * 10_i64.pow((position - weight * 4) as u32);
    }
    (weight as i32, first as i32)
}
