//! Arbitrary-precision decimal numbers.
//!
//! [`Numeric`] follows PostgreSQL's on-disk model: a sign, base-10000 digit
//! limbs, a weight giving the exponent of the first limb, and a display scale
//! (`dscale`). The value of a finite number is
//! `sum(digits[i] * 10000^(weight - i))`.
//!
//! `NaN`, `Infinity`, and `-Infinity` are supported. `NaN` compares equal to
//! itself and greater than every other value.
//!
//! [`Numeric::new`] and [`Numeric::coefficient`] are compatibility fast paths
//! backed by `i128`; values outside that range use [`Numeric::to_i128`], which
//! returns `None` instead of losing information.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use crate::error::TypeError;

/// Base of the stored digit limbs.
const BASE: u32 = 10_000;

/// Decimal digits per limb.
const DEC_DIGITS: i32 = 4;

/// Maximum display scale stored in a value.
pub const MAX_DSCALE: u16 = 16_383;

/// Ceiling division for non-negative values.
fn ceil_div(value: i32, divisor: i32) -> i32 {
    (value + divisor - 1) / divisor
}

/// Sign and special-value state of a numeric.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NumericSign {
    /// A finite non-negative value.
    Positive,
    /// A finite negative value.
    Negative,
    /// Not a number.
    NaN,
    /// Positive infinity.
    PositiveInfinity,
    /// Negative infinity.
    NegativeInfinity,
}

impl NumericSign {
    /// Returns `true` for [`NumericSign::NaN`].
    pub const fn is_nan(self) -> bool {
        matches!(self, Self::NaN)
    }

    /// Returns `true` for an infinity.
    pub const fn is_infinite(self) -> bool {
        matches!(self, Self::PositiveInfinity | Self::NegativeInfinity)
    }

    /// Returns `true` for a special value (`NaN` or an infinity).
    pub const fn is_special(self) -> bool {
        self.is_nan() || self.is_infinite()
    }

    /// Returns the sign, treating negative infinity as negative.
    pub const fn is_negative(self) -> bool {
        matches!(self, Self::Negative | Self::NegativeInfinity)
    }
}

/// An arbitrary-precision decimal number.
#[derive(Clone, Debug)]
pub struct Numeric {
    sign: NumericSign,
    digits: Vec<u16>,
    weight: i16,
    dscale: u16,
}

impl Default for Numeric {
    fn default() -> Self {
        Self::zero()
    }
}

impl Numeric {
    /// Returns zero with scale zero.
    pub const fn zero() -> Self {
        Self {
            sign: NumericSign::Positive,
            digits: Vec::new(),
            weight: 0,
            dscale: 0,
        }
    }

    /// Returns `NaN`.
    pub const fn nan() -> Self {
        Self {
            sign: NumericSign::NaN,
            digits: Vec::new(),
            weight: 0,
            dscale: 0,
        }
    }

    /// Returns positive infinity.
    pub const fn infinity() -> Self {
        Self {
            sign: NumericSign::PositiveInfinity,
            digits: Vec::new(),
            weight: 0,
            dscale: 0,
        }
    }

    /// Returns negative infinity.
    pub const fn neg_infinity() -> Self {
        Self {
            sign: NumericSign::NegativeInfinity,
            digits: Vec::new(),
            weight: 0,
            dscale: 0,
        }
    }

    /// Creates a numeric from an `i128` coefficient and a scale.
    ///
    /// This is a compatibility fast path; arbitrary-length values use
    /// [`Numeric::parse`] or [`Numeric::from_digits`].
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::Scale`] when `scale` is negative or too large.
    pub fn new(coefficient: i128, scale: i16) -> Result<Self, TypeError> {
        if scale < 0 {
            return Err(TypeError::Scale(format!(
                "scale {scale} must not be negative"
            )));
        }
        let dscale = scale as u16;
        if dscale > MAX_DSCALE {
            return Err(TypeError::Scale(format!(
                "scale {dscale} exceeds {MAX_DSCALE}"
            )));
        }
        if coefficient == 0 {
            return Ok(Self::zero_with_dscale(dscale));
        }
        let sign = if coefficient < 0 {
            NumericSign::Negative
        } else {
            NumericSign::Positive
        };
        let absolute = coefficient.unsigned_abs().to_string();
        let point = absolute.len() as i64 - i64::from(scale);
        Self::from_decimal_point(sign, &absolute, point, dscale)
    }

    /// Creates an integer numeric from an `i64`.
    pub fn from_i64(value: i64) -> Self {
        Self::new(i128::from(value), 0).unwrap_or_else(|_| Self::zero())
    }

    /// Creates a numeric from base-10000 limbs and PostgreSQL metadata.
    ///
    /// Leading and trailing zero limbs are removed and `weight` is adjusted.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] when a limb exceeds 9999 and
    /// [`TypeError::Scale`] when `dscale` exceeds [`MAX_DSCALE`].
    pub fn from_digits(
        digits: Vec<u16>,
        weight: i16,
        dscale: u16,
        sign: NumericSign,
    ) -> Result<Self, TypeError> {
        if sign.is_special() {
            return Ok(Self {
                sign,
                digits: Vec::new(),
                weight: 0,
                dscale: 0,
            });
        }
        if dscale > MAX_DSCALE {
            return Err(TypeError::Scale(format!(
                "scale {dscale} exceeds {MAX_DSCALE}"
            )));
        }
        if digits.iter().any(|digit| *digit >= BASE as u16) {
            return Err(TypeError::InvalidInput(
                "numeric limb exceeds 9999".to_owned(),
            ));
        }
        let mut value = Self {
            sign,
            digits,
            weight,
            dscale,
        };
        value.normalize()?;
        if value.digits.is_empty() {
            value.sign = NumericSign::Positive;
            value.weight = 0;
        }
        Ok(value)
    }

    /// Returns the base-10000 limbs.
    pub fn digits(&self) -> &[u16] {
        &self.digits
    }

    /// Returns the exponent of the first limb.
    pub const fn weight(&self) -> i16 {
        self.weight
    }

    /// Returns the display scale.
    pub const fn dscale(&self) -> u16 {
        self.dscale
    }

    /// Returns the display scale as the legacy `i16` accessor.
    pub const fn scale(&self) -> i16 {
        self.dscale as i16
    }

    /// Returns the sign state.
    pub const fn sign(&self) -> NumericSign {
        self.sign
    }

    /// Returns the legacy unscaled `i128` coefficient, saturating when the
    /// value does not fit.
    pub fn coefficient(&self) -> i128 {
        self.to_i128().unwrap_or(if self.sign.is_negative() {
            i128::MIN
        } else {
            i128::MAX
        })
    }

    /// Returns the unscaled coefficient (`value * 10^dscale`) when it fits an
    /// `i128`.
    pub fn to_i128(&self) -> Option<i128> {
        if !self.is_finite() {
            return None;
        }
        let text = self.to_string();
        let compact: String = text.chars().filter(|character| *character != '.').collect();
        compact.parse().ok()
    }

    /// Returns `true` for `NaN`.
    pub const fn is_nan(&self) -> bool {
        self.sign.is_nan()
    }

    /// Returns `true` for either infinity.
    pub const fn is_infinite(&self) -> bool {
        self.sign.is_infinite()
    }

    /// Returns `true` for a finite value.
    pub const fn is_finite(&self) -> bool {
        !self.sign.is_special()
    }

    /// Returns `true` when the value is exactly zero.
    pub fn is_zero(&self) -> bool {
        self.is_finite() && self.digits.is_empty()
    }

    /// Returns `-1`, `0`, or `1`, with special values ordered like
    /// PostgreSQL (`-Infinity < finite < Infinity < NaN`).
    pub fn signum(&self) -> i8 {
        if self.is_nan() || self.sign == NumericSign::PositiveInfinity {
            1
        } else if self.sign == NumericSign::NegativeInfinity {
            -1
        } else if self.is_zero() {
            0
        } else if self.sign == NumericSign::Negative {
            -1
        } else {
            1
        }
    }

    /// Parses a decimal string.
    ///
    /// Accepted syntax is `[+-]digits[.digits][e[+-]digits]` plus the special
    /// values `NaN`, `Infinity`, and `-Infinity` (case-insensitive).
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for malformed text,
    /// [`TypeError::OutOfRange`] when the weight exceeds the `i16` range, and
    /// [`TypeError::Scale`] when the display scale exceeds [`MAX_DSCALE`].
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let text = input.trim();
        if text.is_empty() {
            return Err(invalid("empty numeric"));
        }
        let lower = text.to_ascii_lowercase();
        if lower == "nan" || lower == "+nan" || lower == "-nan" {
            return Ok(Self::nan());
        }
        if text.eq_ignore_ascii_case("infinity")
            || text.eq_ignore_ascii_case("inf")
            || text.eq_ignore_ascii_case("+infinity")
            || text.eq_ignore_ascii_case("+inf")
        {
            return Ok(Self::infinity());
        }
        if text.eq_ignore_ascii_case("-infinity") || text.eq_ignore_ascii_case("-inf") {
            return Ok(Self::neg_infinity());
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
        while index < bytes.len() {
            if bytes[index].is_ascii_digit() {
                digits.push(bytes[index] as char);
                index += 1;
                saw_digit = true;
            } else if bytes[index] == b'_'
                && index > 0
                && bytes[index - 1].is_ascii_digit()
                && bytes.get(index + 1).is_some_and(|b| b.is_ascii_digit())
            {
                index += 1;
            } else {
                break;
            }
        }
        let mut fractional_digits: i64 = 0;
        if index < bytes.len() && bytes[index] == b'.' {
            index += 1;
            let mut saw_frac_digit = false;
            while index < bytes.len() {
                if bytes[index].is_ascii_digit() {
                    digits.push(bytes[index] as char);
                    index += 1;
                    fractional_digits += 1;
                    saw_digit = true;
                    saw_frac_digit = true;
                } else if bytes[index] == b'_'
                    && saw_frac_digit
                    && bytes.get(index + 1).is_some_and(|b| b.is_ascii_digit())
                {
                    index += 1;
                } else {
                    break;
                }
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
            let mut exponent_digits = String::new();
            while index < bytes.len() {
                if bytes[index].is_ascii_digit() {
                    exponent_digits.push(bytes[index] as char);
                    index += 1;
                } else if bytes[index] == b'_'
                    && !exponent_digits.is_empty()
                    && bytes.get(index + 1).is_some_and(|b| b.is_ascii_digit())
                {
                    index += 1;
                } else {
                    break;
                }
            }
            if exponent_digits.is_empty() {
                return Err(invalid(input));
            }
            let magnitude: i64 = exponent_digits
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

        let scale = fractional_digits
            .checked_sub(exponent)
            .ok_or_else(|| TypeError::OutOfRange(format!("scale in {input:?}")))?;
        if scale > i64::from(MAX_DSCALE) {
            return Err(TypeError::Scale(format!(
                "scale {scale} exceeds {MAX_DSCALE}"
            )));
        }
        let dscale = if scale < 0 { 0 } else { scale as u16 };
        let point = i64::try_from(digits.len())
            .ok()
            .and_then(|length| length.checked_sub(scale))
            .ok_or_else(|| TypeError::OutOfRange(format!("value in {input:?}")))?;
        let sign = if negative {
            NumericSign::Negative
        } else {
            NumericSign::Positive
        };
        Self::from_decimal_point(sign, &digits, point, dscale)
    }

    /// Builds a value from decimal digits and a decimal-point position.
    ///
    /// `point` is the number of digits before the decimal point; it may be
    /// negative or larger than `digits.len()`.
    fn from_decimal_point(
        sign: NumericSign,
        digits: &str,
        point: i64,
        dscale: u16,
    ) -> Result<Self, TypeError> {
        if dscale > MAX_DSCALE {
            return Err(TypeError::Scale(format!(
                "scale {dscale} exceeds {MAX_DSCALE}"
            )));
        }
        if !digits.bytes().any(|byte| byte != b'0') {
            return Ok(Self::zero_with_dscale(dscale));
        }
        let weight = (point - 1).div_euclid(i64::from(DEC_DIGITS));
        let weight = i16::try_from(weight)
            .map_err(|_| TypeError::OutOfRange("numeric weight".to_owned()))?;
        let lowest_group = -ceil_div(i32::from(dscale), DEC_DIGITS);
        let mut limbs =
            Vec::with_capacity(usize::try_from(i32::from(weight) - lowest_group + 1).unwrap_or(0));
        let bytes = digits.as_bytes();
        let mut exponent = i32::from(weight);
        loop {
            let mut group = 0u16;
            for offset in 0..DEC_DIGITS {
                let position = i64::from(exponent) * i64::from(DEC_DIGITS)
                    + i64::from(DEC_DIGITS - 1 - offset);
                let index = point - 1 - position;
                let digit = usize::try_from(index)
                    .ok()
                    .and_then(|index| bytes.get(index))
                    .map_or(0, |byte| u16::from(byte - b'0'));
                group = group * 10 + digit;
            }
            limbs.push(group);
            if exponent == lowest_group {
                break;
            }
            exponent -= 1;
        }
        let mut value = Self {
            sign,
            digits: limbs,
            weight,
            dscale,
        };
        value.normalize()?;
        if value.digits.is_empty() {
            value.sign = NumericSign::Positive;
            value.weight = 0;
        }
        Ok(value)
    }

    /// Removes leading and trailing zero limbs, adjusting the weight.
    fn normalize(&mut self) -> Result<(), TypeError> {
        let Some(start) = self.digits.iter().position(|digit| *digit != 0) else {
            self.digits.clear();
            self.weight = 0;
            return Ok(());
        };
        if start > 0 {
            let weight = i32::from(self.weight) - start as i32;
            self.weight = i16::try_from(weight)
                .map_err(|_| TypeError::OutOfRange("numeric weight".to_owned()))?;
            self.digits.drain(..start);
        }
        while self.digits.last() == Some(&0) {
            self.digits.pop();
        }
        Ok(())
    }

    /// Returns zero with the given display scale.
    fn zero_with_dscale(dscale: u16) -> Self {
        Self {
            sign: NumericSign::Positive,
            digits: Vec::new(),
            weight: 0,
            dscale,
        }
    }

    /// Returns the limb for base-10000 exponent `exponent`, or zero.
    fn group(&self, exponent: i32) -> u16 {
        let index = i32::from(self.weight) - exponent;
        if index < 0 {
            0
        } else {
            self.digits.get(index as usize).copied().unwrap_or(0)
        }
    }

    /// Adds one unit at base-10000 exponent `exponent`.
    fn add_at_group(&mut self, exponent: i32, unit: u16) {
        while i32::from(self.weight) < exponent {
            self.digits.insert(0, 0);
            self.weight += 1;
        }
        let mut index = (i32::from(self.weight) - exponent) as usize;
        while self.digits.len() <= index {
            self.digits.push(0);
        }
        let mut carry = unit;
        loop {
            let sum = u32::from(self.digits[index]) + u32::from(carry);
            self.digits[index] = (sum % BASE) as u16;
            carry = (sum / BASE) as u16;
            if carry == 0 {
                break;
            }
            if index == 0 {
                self.digits.insert(0, carry);
                self.weight += 1;
                break;
            }
            index -= 1;
        }
    }

    /// Truncates to `scale` decimal places, keeping the display scale.
    fn truncate_to_scale(&mut self, scale: u16) {
        if !self.is_finite() {
            return;
        }
        let lowest_group = -ceil_div(i32::from(scale), DEC_DIGITS);
        let keep = i32::from(self.weight) - lowest_group + 1;
        if keep <= 0 {
            self.digits.clear();
            self.weight = 0;
            return;
        }
        self.digits.truncate(keep as usize);
        let remainder = i32::from(scale) % DEC_DIGITS;
        let kept_in_group = if remainder == 0 {
            DEC_DIGITS
        } else {
            remainder
        };
        let lowest_index = i32::from(self.weight) - lowest_group;
        if lowest_index >= 0 {
            if let Some(last) = self.digits.get_mut(lowest_index as usize) {
                let divisor = 10u16.pow((DEC_DIGITS - kept_in_group) as u32);
                *last = *last / divisor * divisor;
            }
        }
        while self.digits.last() == Some(&0) {
            self.digits.pop();
        }
    }

    /// Rounds to `scale` decimal places, half away from zero.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::Scale`] when `scale` exceeds [`MAX_DSCALE`].
    pub fn round(&self, scale: u16) -> Result<Self, TypeError> {
        if scale > MAX_DSCALE {
            return Err(TypeError::Scale(format!(
                "scale {scale} exceeds {MAX_DSCALE}"
            )));
        }
        if !self.is_finite() {
            return Ok(self.clone());
        }
        let mut rounded = self.clone();
        let discard_group = -(i32::from(scale).div_euclid(DEC_DIGITS) + 1);
        let group = rounded.group(discard_group);
        let offset = DEC_DIGITS * discard_group + i32::from(scale) + DEC_DIGITS;
        let digit = if (0..DEC_DIGITS).contains(&offset) {
            (group / 10u16.pow((DEC_DIGITS - 1 - offset) as u32)) % 10
        } else {
            0
        };
        rounded.truncate_to_scale(scale);
        if digit >= 5 {
            let round_group = -ceil_div(i32::from(scale), DEC_DIGITS);
            let remainder = i32::from(scale) % DEC_DIGITS;
            let unit = 10u16.pow(((DEC_DIGITS - remainder) % DEC_DIGITS) as u32);
            rounded.add_at_group(round_group, unit);
        }
        rounded.dscale = scale;
        if rounded.digits.is_empty() {
            rounded.sign = NumericSign::Positive;
        }
        Ok(rounded)
    }

    /// Truncates to `scale` decimal places.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::Scale`] when `scale` exceeds [`MAX_DSCALE`].
    pub fn trunc(&self, scale: u16) -> Result<Self, TypeError> {
        if scale > MAX_DSCALE {
            return Err(TypeError::Scale(format!(
                "scale {scale} exceeds {MAX_DSCALE}"
            )));
        }
        let mut value = self.clone();
        if value.is_finite() {
            value.truncate_to_scale(scale);
            value.dscale = scale;
            if value.digits.is_empty() {
                value.sign = NumericSign::Positive;
            }
        }
        Ok(value)
    }

    /// Returns the largest integer not greater than this value.
    ///
    /// # Errors
    ///
    /// Propagates arithmetic errors.
    pub fn floor(&self) -> Result<Self, TypeError> {
        let truncated = self.trunc(0)?;
        if self.sign == NumericSign::Negative && self.has_fraction() {
            truncated.checked_sub(&Self::from_i64(1))
        } else {
            Ok(truncated)
        }
    }

    /// Returns the smallest integer not less than this value.
    ///
    /// # Errors
    ///
    /// Propagates arithmetic errors.
    pub fn ceil(&self) -> Result<Self, TypeError> {
        let truncated = self.trunc(0)?;
        if self.sign == NumericSign::Positive && self.has_fraction() {
            truncated.checked_add(&Self::from_i64(1))
        } else {
            Ok(truncated)
        }
    }

    /// Returns `true` when a nonzero fractional limb exists.
    fn has_fraction(&self) -> bool {
        if !self.is_finite() || self.digits.is_empty() {
            return false;
        }
        let first_fractional = if self.weight >= 0 {
            self.weight as usize + 1
        } else {
            0
        };
        self.digits
            .get(first_fractional..)
            .is_some_and(|fraction| fraction.iter().any(|digit| *digit != 0))
    }

    /// Returns the absolute value.
    pub fn abs(&self) -> Self {
        let mut value = self.clone();
        value.sign = match value.sign {
            NumericSign::Negative => NumericSign::Positive,
            NumericSign::NegativeInfinity => NumericSign::PositiveInfinity,
            other => other,
        };
        value
    }

    /// Negates the value.
    ///
    /// # Errors
    ///
    /// Currently infallible; the result is returned in [`Result`] to match
    /// the other arithmetic methods.
    pub fn checked_neg(&self) -> Result<Self, TypeError> {
        let mut value = self.clone();
        value.sign = match value.sign {
            NumericSign::Positive if value.is_zero() => NumericSign::Positive,
            NumericSign::Positive => NumericSign::Negative,
            NumericSign::Negative => NumericSign::Positive,
            NumericSign::PositiveInfinity => NumericSign::NegativeInfinity,
            NumericSign::NegativeInfinity => NumericSign::PositiveInfinity,
            NumericSign::NaN => NumericSign::NaN,
        };
        Ok(value)
    }

    /// Adds two numerics.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when the result weight exceeds the
    /// representable range.
    pub fn checked_add(&self, other: &Self) -> Result<Self, TypeError> {
        if self.is_nan() || other.is_nan() {
            return Ok(Self::nan());
        }
        if !self.is_finite() || !other.is_finite() {
            return Ok(add_special(self.sign, other.sign));
        }
        let dscale = self.dscale.max(other.dscale);
        if self.sign == other.sign {
            let (digits, weight) = add_magnitudes(self, other)?;
            Self::from_digits(digits, weight, dscale, self.sign)
        } else {
            match compare_magnitudes(self, other) {
                Ordering::Equal => Ok(Self::zero_with_dscale(dscale)),
                Ordering::Greater => {
                    let (digits, weight) = sub_magnitudes(self, other);
                    Self::from_digits(digits, weight, dscale, self.sign)
                }
                Ordering::Less => {
                    let (digits, weight) = sub_magnitudes(other, self);
                    Self::from_digits(digits, weight, dscale, other.sign)
                }
            }
        }
    }

    /// Subtracts two numerics.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when the result weight exceeds the
    /// representable range.
    pub fn checked_sub(&self, other: &Self) -> Result<Self, TypeError> {
        self.checked_add(&other.checked_neg()?)
    }

    /// Multiplies two numerics.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::Scale`] when the combined display scale is too
    /// large, or [`TypeError::OutOfRange`] when the weight is too large.
    pub fn checked_mul(&self, other: &Self) -> Result<Self, TypeError> {
        if self.is_nan() || other.is_nan() {
            return Ok(Self::nan());
        }
        let dscale = i32::from(self.dscale) + i32::from(other.dscale);
        let dscale = u16::try_from(dscale).map_err(|_| TypeError::Scale("scale".to_owned()))?;
        if dscale > MAX_DSCALE {
            return Err(TypeError::Scale(format!(
                "scale {dscale} exceeds {MAX_DSCALE}"
            )));
        }
        if self.is_infinite() || other.is_infinite() {
            if self.is_zero() || other.is_zero() {
                return Ok(Self::nan());
            }
            let negative = self.sign.is_negative() != other.sign.is_negative();
            return Ok(if negative {
                Self::neg_infinity()
            } else {
                Self::infinity()
            });
        }
        if self.is_zero() || other.is_zero() {
            return Ok(Self::zero_with_dscale(dscale));
        }
        let mut accumulator = vec![0u64; self.digits.len() + other.digits.len() - 1];
        for (left_index, left) in self.digits.iter().enumerate() {
            for (right_index, right) in other.digits.iter().enumerate() {
                accumulator[left_index + right_index] += u64::from(*left) * u64::from(*right);
            }
        }
        let mut carry = 0u64;
        for value in accumulator.iter_mut().rev() {
            let total = *value + carry;
            *value = total % u64::from(BASE);
            carry = total / u64::from(BASE);
        }
        let mut digits: Vec<u16> = accumulator.iter().map(|value| *value as u16).collect();
        let mut weight = i32::from(self.weight) + i32::from(other.weight);
        if carry > 0 {
            digits.insert(0, carry as u16);
            weight += 1;
        }
        let weight = i16::try_from(weight)
            .map_err(|_| TypeError::OutOfRange("numeric weight".to_owned()))?;
        let negative = self.sign.is_negative() != other.sign.is_negative();
        Self::from_digits(
            digits,
            weight,
            dscale,
            if negative {
                NumericSign::Negative
            } else {
                NumericSign::Positive
            },
        )
    }

    /// Divides two numerics using PostgreSQL's weight-based result scale.
    ///
    /// The result scale is `max(16 - qweight * 4, dscale(left), dscale(right))`,
    /// where `qweight` is the estimated base-10000 quotient weight.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::DivisionByZero`] for a zero divisor and
    /// [`TypeError::OutOfRange`] when the result weight is too large.
    pub fn checked_div(&self, other: &Self) -> Result<Self, TypeError> {
        if self.is_nan() || other.is_nan() {
            return Ok(Self::nan());
        }
        if other.is_zero() && other.is_finite() {
            return Err(TypeError::DivisionByZero);
        }
        if self.is_infinite() && other.is_infinite() {
            return Ok(Self::nan());
        }
        if self.is_infinite() {
            let negative = self.sign.is_negative() != other.sign.is_negative();
            return Ok(if negative {
                Self::neg_infinity()
            } else {
                Self::infinity()
            });
        }
        if other.is_infinite() {
            return Ok(Self::zero_with_dscale(select_div_scale(self, other) as u16));
        }
        let rscale = select_div_scale(self, other);
        if self.is_zero() {
            return Ok(Self::zero_with_dscale(rscale as u16));
        }
        self.div_with_scale(other, rscale as u16)
    }

    /// Divides at an explicit result scale.
    fn div_with_scale(&self, other: &Self, rscale: u16) -> Result<Self, TypeError> {
        let left_scale = i32::from(self.weight) - (self.digits.len() as i32 - 1);
        let right_scale = i32::from(other.weight) - (other.digits.len() as i32 - 1);
        let exponent_shift = left_scale - right_scale;
        let lowest_group = -ceil_div(i32::from(rscale + 1), DEC_DIGITS);
        let shift = exponent_shift - lowest_group;

        let mut numerator = self.digits.clone();
        let mut denominator = other.digits.clone();
        if shift >= 0 {
            numerator.extend(std::iter::repeat_n(0u16, shift as usize));
        } else {
            denominator.extend(std::iter::repeat_n(0u16, (-shift) as usize));
        }
        let (quotient, _remainder) = big_div_rem(&numerator, &denominator);
        if quotient.is_empty() {
            return Ok(Self::zero_with_dscale(rscale));
        }
        let weight = lowest_group
            .checked_add(quotient.len() as i32 - 1)
            .ok_or_else(|| TypeError::OutOfRange("numeric weight".to_owned()))?;
        let weight = i16::try_from(weight)
            .map_err(|_| TypeError::OutOfRange("numeric weight".to_owned()))?;
        let negative = self.sign.is_negative() != other.sign.is_negative();
        let value = Self::from_digits(
            quotient,
            weight,
            rscale,
            if negative {
                NumericSign::Negative
            } else {
                NumericSign::Positive
            },
        )?;
        value.round(rscale)
    }

    /// Returns the remainder of division, with the sign of the dividend.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::DivisionByZero`] for a zero divisor.
    pub fn checked_rem(&self, other: &Self) -> Result<Self, TypeError> {
        if other.is_zero() && other.is_finite() {
            return Err(TypeError::DivisionByZero);
        }
        if self.is_nan() || other.is_nan() {
            return Ok(Self::nan());
        }
        if self.is_infinite() {
            return Ok(Self::nan());
        }
        if other.is_infinite() {
            return Ok(self.clone());
        }
        let quotient = self.checked_div(other)?.trunc(0)?;
        let product = quotient.checked_mul(other)?;
        self.checked_sub(&product)
    }

    /// Raises to an integer power.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::DivisionByZero`] for a negative power of zero and
    /// propagates arithmetic errors.
    pub fn power(&self, exponent: i32) -> Result<Self, TypeError> {
        if exponent == 0 {
            return Ok(Self::from_i64(1));
        }
        if self.is_nan() {
            return Ok(Self::nan());
        }
        let negative_exponent = exponent < 0;
        let mut remaining = exponent.unsigned_abs();
        let mut base = self.clone();
        let mut result = Self::from_i64(1);
        while remaining > 0 {
            if remaining & 1 == 1 {
                result = result.checked_mul(&base)?;
            }
            remaining >>= 1;
            if remaining > 0 {
                base = base.checked_mul(&base)?;
            }
        }
        if negative_exponent {
            Self::from_i64(1).checked_div(&result)
        } else {
            Ok(result)
        }
    }

    /// Returns the square root, with at least 16 significant digits or the
    /// input display scale.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for a negative value.
    pub fn sqrt(&self) -> Result<Self, TypeError> {
        if self.is_nan() {
            return Ok(Self::nan());
        }
        if self.sign == NumericSign::PositiveInfinity {
            return Ok(Self::infinity());
        }
        if self.sign == NumericSign::NegativeInfinity || self.sign == NumericSign::Negative {
            return Err(TypeError::InvalidInput(
                "cannot take square root of a negative number".to_owned(),
            ));
        }
        let significant_weight = i32::from(self.weight) * DEC_DIGITS / 2 + 1;
        let rscale = (16 - significant_weight)
            .max(i32::from(self.dscale))
            .clamp(0, i32::from(MAX_DSCALE)) as u16;
        if self.is_zero() {
            return Ok(Self::zero_with_dscale(rscale));
        }
        let work_scale = (i32::from(rscale) + 4).min(i32::from(MAX_DSCALE)) as u16;
        let decimal_exponent =
            i32::from(self.weight) * DEC_DIGITS + (self.digits[0].to_string().len() as i32 - 1);
        let guess_exponent = decimal_exponent.div_euclid(2);
        let guess = power_of_ten(guess_exponent).unwrap_or_else(|| Self::from_i64(1));
        let two = Self::from_i64(2);
        let mut current = guess;
        for _ in 0..100 {
            let quotient = self.div_with_scale(&current, work_scale)?;
            let sum = current.checked_add(&quotient)?;
            let next = sum.div_with_scale(&two, work_scale)?;
            if next == current {
                break;
            }
            current = next;
        }
        current.round(rscale)
    }
}

/// Returns `10^exponent` when representable.
fn power_of_ten(exponent: i32) -> Option<Numeric> {
    if exponent >= 0 {
        let group = exponent / DEC_DIGITS;
        let remainder = exponent % DEC_DIGITS;
        let digit = 10u16.pow(remainder as u32);
        Numeric::from_digits(
            vec![digit],
            i16::try_from(group).ok()?,
            0,
            NumericSign::Positive,
        )
        .ok()
    } else {
        Numeric::parse(&format!("1e{exponent}")).ok()
    }
}

/// Adds special values.
fn add_special(left: NumericSign, right: NumericSign) -> Numeric {
    match (left, right) {
        (NumericSign::PositiveInfinity, NumericSign::NegativeInfinity)
        | (NumericSign::NegativeInfinity, NumericSign::PositiveInfinity) => Numeric::nan(),
        (NumericSign::PositiveInfinity, _) | (_, NumericSign::PositiveInfinity) => {
            Numeric::infinity()
        }
        (NumericSign::NegativeInfinity, _) | (_, NumericSign::NegativeInfinity) => {
            Numeric::neg_infinity()
        }
        _ => Numeric::nan(),
    }
}

/// Compares magnitudes of finite values.
fn compare_magnitudes(left: &Numeric, right: &Numeric) -> Ordering {
    match left.weight.cmp(&right.weight) {
        Ordering::Equal => {}
        ordering => return ordering,
    }
    let length = left.digits.len().max(right.digits.len());
    for index in 0..length {
        let left = left.digits.get(index).copied().unwrap_or(0);
        let right = right.digits.get(index).copied().unwrap_or(0);
        match left.cmp(&right) {
            Ordering::Equal => {}
            ordering => return ordering,
        }
    }
    Ordering::Equal
}

/// Adds magnitudes, returning limbs and weight.
fn add_magnitudes(left: &Numeric, right: &Numeric) -> Result<(Vec<u16>, i16), TypeError> {
    let (left, right, weight) = align(left, right);
    let mut output = vec![0u16; left.len()];
    let mut carry = 0u32;
    for index in (0..left.len()).rev() {
        let total = u32::from(left[index]) + u32::from(right[index]) + carry;
        output[index] = (total % BASE) as u16;
        carry = total / BASE;
    }
    let mut weight = i32::from(weight);
    if carry > 0 {
        output.insert(0, carry as u16);
        weight += 1;
    }
    let weight =
        i16::try_from(weight).map_err(|_| TypeError::OutOfRange("numeric weight".to_owned()))?;
    Ok((output, weight))
}

/// Subtracts magnitudes, assuming `left >= right`.
fn sub_magnitudes(left: &Numeric, right: &Numeric) -> (Vec<u16>, i16) {
    let (left, right, weight) = align(left, right);
    let mut output = vec![0u16; left.len()];
    let mut borrow = 0i32;
    for index in (0..left.len()).rev() {
        let difference = i32::from(left[index]) - i32::from(right[index]) - borrow;
        if difference < 0 {
            output[index] = (difference + BASE as i32) as u16;
            borrow = 1;
        } else {
            output[index] = difference as u16;
            borrow = 0;
        }
    }
    (output, weight)
}

/// Aligns two values to a common weight.
fn align(left: &Numeric, right: &Numeric) -> (Vec<u16>, Vec<u16>, i16) {
    let maximum = left.weight.max(right.weight);
    let left_lowest = if left.digits.is_empty() {
        i32::from(left.weight)
    } else {
        i32::from(left.weight) - (left.digits.len() as i32 - 1)
    };
    let right_lowest = if right.digits.is_empty() {
        i32::from(right.weight)
    } else {
        i32::from(right.weight) - (right.digits.len() as i32 - 1)
    };
    let minimum = left_lowest.min(right_lowest);
    let length = (i32::from(maximum) - minimum + 1) as usize;
    let mut left_digits = vec![0u16; length];
    let mut right_digits = vec![0u16; length];
    let left_offset = (i32::from(maximum) - i32::from(left.weight)) as usize;
    let right_offset = (i32::from(maximum) - i32::from(right.weight)) as usize;
    left_digits[left_offset..left_offset + left.digits.len()].copy_from_slice(&left.digits);
    right_digits[right_offset..right_offset + right.digits.len()].copy_from_slice(&right.digits);
    (left_digits, right_digits, maximum)
}

/// Returns PostgreSQL's division result scale.
fn select_div_scale(left: &Numeric, right: &Numeric) -> i32 {
    let (left_weight, left_digit) = normalized_weight_digit(left);
    let (right_weight, right_digit) = normalized_weight_digit(right);
    let mut quotient_weight = i32::from(left_weight) - i32::from(right_weight);
    if left_digit <= right_digit {
        quotient_weight -= 1;
    }
    let mut rscale = 16 - quotient_weight * DEC_DIGITS;
    rscale = rscale.max(i32::from(left.dscale));
    rscale = rscale.max(i32::from(right.dscale));
    rscale.clamp(0, i32::from(MAX_DSCALE))
}

/// Returns the weight and first nonzero digit of a value.
fn normalized_weight_digit(value: &Numeric) -> (i16, u16) {
    if value.digits.is_empty() {
        (0, 0)
    } else {
        (value.weight, value.digits[0])
    }
}

impl fmt::Display for Numeric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.sign {
            NumericSign::NaN => return f.write_str("NaN"),
            NumericSign::PositiveInfinity => return f.write_str("Infinity"),
            NumericSign::NegativeInfinity => return f.write_str("-Infinity"),
            NumericSign::Positive | NumericSign::Negative => {}
        }
        if self.sign == NumericSign::Negative {
            f.write_str("-")?;
        }
        if self.digits.is_empty() {
            f.write_str("0")?;
        } else {
            let mut integer = String::new();
            let mut exponent = i32::from(self.weight);
            while exponent >= 0 {
                let digit = self.group(exponent);
                if integer.is_empty() {
                    integer.push_str(&digit.to_string());
                } else {
                    integer.push_str(&format!("{digit:04}"));
                }
                exponent -= 1;
            }
            let integer = integer.trim_start_matches('0');
            f.write_str(if integer.is_empty() { "0" } else { integer })?;
        }
        if self.dscale > 0 {
            f.write_str(".")?;
            let groups = ceil_div(i32::from(self.dscale), DEC_DIGITS);
            let mut fraction = String::new();
            for group in 1..=groups {
                fraction.push_str(&format!("{:04}", self.group(-group)));
            }
            f.write_str(&fraction[..usize::from(self.dscale)])?;
        }
        Ok(())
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
        let left_rank = special_rank(self.sign);
        let right_rank = special_rank(other.sign);
        if left_rank != right_rank {
            return left_rank.cmp(&right_rank);
        }
        match self.sign {
            NumericSign::NaN => Ordering::Equal,
            NumericSign::PositiveInfinity | NumericSign::NegativeInfinity => Ordering::Equal,
            NumericSign::Positive | NumericSign::Negative => {
                if self.sign != other.sign {
                    return if self.sign == NumericSign::Negative {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    };
                }
                let magnitude = compare_magnitudes(self, other);
                if self.sign == NumericSign::Negative {
                    magnitude.reverse()
                } else {
                    magnitude
                }
            }
        }
    }
}

/// Returns the ordering rank of a sign state.
fn special_rank(sign: NumericSign) -> i8 {
    match sign {
        NumericSign::NegativeInfinity => 0,
        NumericSign::Positive | NumericSign::Negative => 1,
        NumericSign::PositiveInfinity => 2,
        NumericSign::NaN => 3,
    }
}

impl FromStr for Numeric {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Builds an invalid numeric error.
fn invalid(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid numeric"))
}

/// Divides two non-negative base-10000 integers in most-significant order.
fn big_div_rem(numerator: &[u16], denominator: &[u16]) -> (Vec<u16>, Vec<u16>) {
    let numerator = trim_most_significant(numerator);
    let denominator = trim_most_significant(denominator);
    if denominator.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if compare_limbs(numerator, denominator) == Ordering::Less {
        return (Vec::new(), numerator.to_vec());
    }
    let numerator: Vec<u32> = numerator
        .iter()
        .rev()
        .map(|digit| u32::from(*digit))
        .collect();
    let denominator: Vec<u32> = denominator
        .iter()
        .rev()
        .map(|digit| u32::from(*digit))
        .collect();
    let (quotient, remainder) = div_least_significant(&numerator, &denominator);
    let quotient = trim_most_significant(
        &quotient
            .iter()
            .rev()
            .map(|digit| *digit as u16)
            .collect::<Vec<_>>(),
    )
    .to_vec();
    let remainder = trim_most_significant(
        &remainder
            .iter()
            .rev()
            .map(|digit| *digit as u16)
            .collect::<Vec<_>>(),
    )
    .to_vec();
    (quotient, remainder)
}

/// Trims leading zero limbs of a most-significant-first slice.
fn trim_most_significant(digits: &[u16]) -> &[u16] {
    let start = digits
        .iter()
        .position(|digit| *digit != 0)
        .unwrap_or(digits.len());
    &digits[start..]
}

/// Compares most-significant-first limb slices.
fn compare_limbs(left: &[u16], right: &[u16]) -> Ordering {
    let left = trim_most_significant(left);
    let right = trim_most_significant(right);
    match left.len().cmp(&right.len()) {
        Ordering::Equal => left.cmp(right),
        ordering => ordering,
    }
}

/// Multiplies a least-significant-first limb slice by a small factor.
fn mul_small_least_significant(values: &[u32], factor: u32) -> Vec<u32> {
    let mut output = Vec::with_capacity(values.len() + 1);
    let mut carry = 0u64;
    for value in values {
        let product = u64::from(*value) * u64::from(factor) + carry;
        output.push((product % u64::from(BASE)) as u32);
        carry = product / u64::from(BASE);
    }
    if carry > 0 {
        output.push(carry as u32);
    }
    output
}

/// Divides a least-significant-first limb slice by a small divisor.
fn div_small_least_significant(values: &[u32], divisor: u32) -> (Vec<u32>, u32) {
    let mut quotient = vec![0u32; values.len()];
    let mut remainder = 0u64;
    for index in (0..values.len()).rev() {
        let current = remainder * u64::from(BASE) + u64::from(values[index]);
        quotient[index] = (current / u64::from(divisor)) as u32;
        remainder = current % u64::from(divisor);
    }
    while quotient.last() == Some(&0) {
        quotient.pop();
    }
    (quotient, remainder as u32)
}

/// Divides least-significant-first limb slices.
fn div_least_significant(dividend: &[u32], divisor: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let length = divisor.len();
    if length == 1 {
        let (quotient, remainder) = div_small_least_significant(dividend, divisor[0]);
        return (
            quotient,
            if remainder == 0 {
                Vec::new()
            } else {
                vec![remainder]
            },
        );
    }
    let normalization = BASE / (divisor[length - 1] + 1);
    let normalized_divisor = mul_small_least_significant(divisor, normalization);
    let mut normalized_dividend = mul_small_least_significant(dividend, normalization);
    if normalized_dividend.len() == dividend.len() {
        normalized_dividend.push(0);
    }
    let quotient_length = dividend.len() - length;
    let mut quotient = vec![0u32; quotient_length + 1];
    for j in (0..=quotient_length).rev() {
        let numerator = u64::from(normalized_dividend[j + length]) * u64::from(BASE)
            + u64::from(normalized_dividend[j + length - 1]);
        let mut estimate = numerator / u64::from(normalized_divisor[length - 1]);
        let mut remainder = numerator % u64::from(normalized_divisor[length - 1]);
        while estimate >= u64::from(BASE)
            || (length > 1
                && estimate * u64::from(normalized_divisor[length - 2])
                    > remainder * u64::from(BASE) + u64::from(normalized_dividend[j + length - 2]))
        {
            estimate -= 1;
            remainder += u64::from(normalized_divisor[length - 1]);
            if remainder >= u64::from(BASE) {
                break;
            }
        }
        let mut borrow = 0i64;
        let mut carry = 0u64;
        for i in 0..length {
            let product = estimate * u64::from(normalized_divisor[i]) + carry;
            carry = product / u64::from(BASE);
            let current =
                i64::from(normalized_dividend[j + i]) - (product % u64::from(BASE)) as i64 - borrow;
            if current < 0 {
                normalized_dividend[j + i] = (current + i64::from(BASE)) as u32;
                borrow = 1;
            } else {
                normalized_dividend[j + i] = current as u32;
                borrow = 0;
            }
        }
        let current = i64::from(normalized_dividend[j + length]) - carry as i64 - borrow;
        if current < 0 {
            normalized_dividend[j + length] = (current + i64::from(BASE)) as u32;
            let mut carry = 0u64;
            for i in 0..length {
                let sum = u64::from(normalized_dividend[j + i])
                    + u64::from(normalized_divisor[i])
                    + carry;
                normalized_dividend[j + i] = (sum % u64::from(BASE)) as u32;
                carry = sum / u64::from(BASE);
            }
            normalized_dividend[j + length] =
                ((u64::from(normalized_dividend[j + length]) + carry) % u64::from(BASE)) as u32;
            estimate -= 1;
        } else {
            normalized_dividend[j + length] = current as u32;
        }
        quotient[j] = estimate as u32;
    }
    while quotient.last() == Some(&0) {
        quotient.pop();
    }
    let (_, remainder) = div_small_least_significant(&normalized_dividend[..length], normalization);
    let remainder = if remainder == 0 {
        Vec::new()
    } else {
        vec![remainder]
    };
    (quotient, remainder)
}
