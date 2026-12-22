//! Arbitrary-precision decimal numbers.
//!
//! [`Numeric`] currently stores a decimal as an `i128` coefficient and an
//! `i16` scale: the represented value is `coefficient * 10^-scale`. This is a
//! placeholder representation: the coefficient will later grow into a
//! variable-length sequence of limbs (as PostgreSQL's `numeric` does) without
//! changing the public API. The scale is always non-negative, so values such
//! as `1.500` keep their trailing zeros and display as `1.500`.
//!
//! Parsing accepts an optional sign, integer and fractional digits, and an
//! optional decimal exponent (`1.5e3`). Arithmetic aligns scales for addition
//! and subtraction, sums scales for multiplication, and reports overflow as
//! [`TypeError::NumericOverflow`]. Division is not implemented yet.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use crate::error::TypeError;

/// An arbitrary-precision decimal number.
///
/// The value is `coefficient * 10^-scale`, with `scale >= 0`. Equality and
/// ordering are numeric, so `1.0` and `1.00` compare equal even though their
/// scales differ.
#[derive(Clone, Debug)]
pub struct Numeric {
    coefficient: i128,
    scale: i16,
}

impl Numeric {
    /// Creates a numeric from a coefficient and a non-negative scale.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::Scale`] when `scale` is negative.
    pub fn new(coefficient: i128, scale: i16) -> Result<Self, TypeError> {
        if scale < 0 {
            return Err(TypeError::Scale(format!(
                "scale {scale} must not be negative"
            )));
        }
        Ok(Self { coefficient, scale })
    }

    /// Returns zero with scale zero.
    pub const fn zero() -> Self {
        Self {
            coefficient: 0,
            scale: 0,
        }
    }

    /// Returns an integer numeric with scale zero.
    pub const fn from_i64(value: i64) -> Self {
        Self {
            coefficient: value as i128,
            scale: 0,
        }
    }

    /// Returns the unscaled coefficient.
    pub const fn coefficient(&self) -> i128 {
        self.coefficient
    }

    /// Returns the scale (number of fractional decimal digits).
    pub const fn scale(&self) -> i16 {
        self.scale
    }

    /// Returns `true` when the value is exactly zero.
    pub const fn is_zero(&self) -> bool {
        self.coefficient == 0
    }

    /// Returns the sign of the value: `-1`, `0`, or `1`.
    pub fn signum(&self) -> i8 {
        match self.coefficient.cmp(&0) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }
    }

    /// Parses a decimal string.
    ///
    /// Accepted syntax is `[+-]digits[.digits][e[+-]digits]`, with at least
    /// one digit overall. Surrounding whitespace is ignored.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for malformed text,
    /// [`TypeError::NumericOverflow`] when the value does not fit the current
    /// representation, and [`TypeError::Scale`] when the resulting scale is
    /// too large.
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let text = input.trim();
        if text.is_empty() {
            return Err(invalid("empty numeric"));
        }
        let bytes = text.as_bytes();
        let mut index = 0;
        let mut negative = false;
        match bytes[index] {
            b'+' => index += 1,
            b'-' => {
                negative = true;
                index += 1;
            }
            _ => {}
        }

        let mut digits = String::new();
        let mut saw_digit = false;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            digits.push(bytes[index] as char);
            index += 1;
            saw_digit = true;
        }

        let mut fractional_digits: i64 = 0;
        if index < bytes.len() && bytes[index] == b'.' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                digits.push(bytes[index] as char);
                index += 1;
                fractional_digits += 1;
                saw_digit = true;
            }
        }
        if !saw_digit {
            return Err(invalid(input));
        }

        let mut exponent: i64 = 0;
        if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
            index += 1;
            let mut exponent_negative = false;
            if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
                exponent_negative = bytes[index] == b'-';
                index += 1;
            }
            let start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            if start == index {
                return Err(invalid(input));
            }
            let magnitude: i64 = text[start..index]
                .parse()
                .map_err(|_| TypeError::OutOfRange(format!("exponent in {input:?}")))?;
            exponent = if exponent_negative {
                -magnitude
            } else {
                magnitude
            };
        }
        if index != bytes.len() {
            return Err(invalid(input));
        }

        let mut coefficient = digits.bytes().try_fold(0i128, |acc, digit| {
            acc.checked_mul(10)
                .and_then(|value| value.checked_add(i128::from(digit - b'0')))
                .ok_or(TypeError::NumericOverflow)
        })?;

        let mut scale = fractional_digits
            .checked_sub(exponent)
            .ok_or_else(|| TypeError::OutOfRange(format!("scale in {input:?}")))?;
        if scale < 0 {
            let shift =
                u32::try_from(scale.unsigned_abs()).map_err(|_| TypeError::NumericOverflow)?;
            coefficient = coefficient
                .checked_mul(pow10(shift)?)
                .ok_or(TypeError::NumericOverflow)?;
            scale = 0;
        }
        if scale > i64::from(i16::MAX) {
            return Err(TypeError::Scale(format!(
                "scale {scale} exceeds {}",
                i16::MAX
            )));
        }
        if negative {
            coefficient = coefficient
                .checked_neg()
                .ok_or(TypeError::NumericOverflow)?;
        }
        Ok(Self {
            coefficient,
            scale: scale as i16,
        })
    }

    /// Adds two numerics, aligning their scales.
    ///
    /// The result has the larger of the two scales.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::NumericOverflow`] when the aligned value or the
    /// sum is not representable.
    pub fn checked_add(&self, other: &Self) -> Result<Self, TypeError> {
        let scale = self.scale.max(other.scale);
        let left = self.rescaled_coefficient(scale)?;
        let right = other.rescaled_coefficient(scale)?;
        let coefficient = left.checked_add(right).ok_or(TypeError::NumericOverflow)?;
        Ok(Self { coefficient, scale })
    }

    /// Subtracts `other` from `self`, aligning their scales.
    ///
    /// The result has the larger of the two scales.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::NumericOverflow`] when the aligned value or the
    /// difference is not representable.
    pub fn checked_sub(&self, other: &Self) -> Result<Self, TypeError> {
        let scale = self.scale.max(other.scale);
        let left = self.rescaled_coefficient(scale)?;
        let right = other.rescaled_coefficient(scale)?;
        let coefficient = left.checked_sub(right).ok_or(TypeError::NumericOverflow)?;
        Ok(Self { coefficient, scale })
    }

    /// Multiplies two numerics.
    ///
    /// The result scale is the sum of the operand scales.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::NumericOverflow`] when the coefficients or the
    /// combined scale are not representable.
    pub fn checked_mul(&self, other: &Self) -> Result<Self, TypeError> {
        let coefficient = self
            .coefficient
            .checked_mul(other.coefficient)
            .ok_or(TypeError::NumericOverflow)?;
        let scale = i32::from(self.scale) + i32::from(other.scale);
        let scale = i16::try_from(scale)
            .map_err(|_| TypeError::Scale(format!("product scale {scale} exceeds {}", i16::MAX)))?;
        Ok(Self { coefficient, scale })
    }

    /// Negates the value.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::NumericOverflow`] for the minimum coefficient,
    /// whose negation is not representable.
    pub fn checked_neg(&self) -> Result<Self, TypeError> {
        Ok(Self {
            coefficient: self
                .coefficient
                .checked_neg()
                .ok_or(TypeError::NumericOverflow)?,
            scale: self.scale,
        })
    }

    /// Rescales the coefficient to `scale`, which must be at least the
    /// current scale.
    fn rescaled_coefficient(&self, scale: i16) -> Result<i128, TypeError> {
        debug_assert!(scale >= self.scale);
        let shift = u32::from((scale - self.scale) as u16);
        self.coefficient
            .checked_mul(pow10(shift)?)
            .ok_or(TypeError::NumericOverflow)
    }

    /// Compares the absolute values.
    fn cmp_abs(&self, other: &Self) -> Ordering {
        let left = self.coefficient.unsigned_abs();
        let right = other.coefficient.unsigned_abs();
        if left == 0 || right == 0 {
            return left.cmp(&right);
        }
        let left = left.to_string();
        let right = right.to_string();
        let left_bytes = left.as_bytes();
        let right_bytes = right.as_bytes();
        let left_exponent = left_bytes.len() as i64 - i64::from(self.scale);
        let right_exponent = right_bytes.len() as i64 - i64::from(other.scale);
        match left_exponent.cmp(&right_exponent) {
            Ordering::Equal => {
                let len = left_bytes.len().max(right_bytes.len());
                let left_padding = std::iter::repeat_n(b'0', len - left_bytes.len());
                let right_padding = std::iter::repeat_n(b'0', len - right_bytes.len());
                for (a, b) in left_bytes
                    .iter()
                    .copied()
                    .chain(left_padding)
                    .zip(right_bytes.iter().copied().chain(right_padding))
                {
                    match a.cmp(&b) {
                        Ordering::Equal => {}
                        ordering => return ordering,
                    }
                }
                Ordering::Equal
            }
            ordering => ordering,
        }
    }
}

impl fmt::Display for Numeric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.scale == 0 {
            return write!(f, "{}", self.coefficient);
        }
        let sign = if self.coefficient < 0 { "-" } else { "" };
        let digits = self.coefficient.unsigned_abs().to_string();
        let scale = usize::from(self.scale as u16);
        if digits.len() <= scale {
            write!(f, "{sign}0.{}{}", "0".repeat(scale - digits.len()), digits)
        } else {
            let split = digits.len() - scale;
            write!(f, "{sign}{}.{}", &digits[..split], &digits[split..])
        }
    }
}

impl PartialEq for Numeric {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Numeric {}

impl PartialOrd for Numeric {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Numeric {
    fn cmp(&self, other: &Self) -> Ordering {
        let left_sign = self.coefficient.signum();
        let right_sign = other.coefficient.signum();
        if left_sign != right_sign {
            return left_sign.cmp(&right_sign);
        }
        match left_sign {
            0 => Ordering::Equal,
            1.. => self.cmp_abs(other),
            _ => other.cmp_abs(self),
        }
    }
}

impl FromStr for Numeric {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Returns `10^exp`, or [`TypeError::NumericOverflow`] if it does not fit an
/// `i128`.
fn pow10(exp: u32) -> Result<i128, TypeError> {
    10i128.checked_pow(exp).ok_or(TypeError::NumericOverflow)
}

/// Builds an invalid-input error for `input`.
fn invalid(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid numeric"))
}
