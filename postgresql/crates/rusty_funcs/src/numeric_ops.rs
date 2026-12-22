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

/// The result scale PostgreSQL uses for `numeric` division of two values
/// with the given scales.
pub(crate) const fn division_scale(left: i16, right: i16) -> i16 {
    let scale = if left > right { left } else { right };
    if scale < 16 { 16 } else { scale }
}
