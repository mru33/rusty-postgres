//! Monetary values.
//!
//! [`Money`] stores a signed number of cents. Text input accepts an optional
//! `$`, signs, thousands separators, a decimal fraction, and accounting
//! parentheses. Display is locale-independent: `$` followed by grouped
//! dollars and exactly two fractional digits.

use std::fmt;
use std::str::FromStr;

use crate::error::TypeError;
use crate::numeric::Numeric;

/// A monetary amount in cents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Money(i64);

impl Money {
    /// Zero dollars.
    pub const ZERO: Self = Self(0);

    /// Creates a value from cents.
    pub const fn from_cents(cents: i64) -> Self {
        Self(cents)
    }

    /// Returns the value in cents.
    pub const fn cents(self) -> i64 {
        self.0
    }

    /// Parses PostgreSQL-style money text.
    ///
    /// Accepted forms include `$1,234.56`, `1234.56`, `-$1,234.56`,
    /// `$-1,234.56`, and `($1,234.56)`. Fractional digits beyond two are
    /// rounded half away from zero.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for malformed text and
    /// [`TypeError::NumericOverflow`] when the value does not fit in cents.
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let text = input.trim();
        if text.is_empty() {
            return Err(invalid_money(input));
        }
        let (parenthesized_negative, text) = if let Some(inner) = text.strip_prefix('(') {
            let inner = inner
                .strip_suffix(')')
                .ok_or_else(|| invalid_money(input))?;
            (true, inner.trim())
        } else {
            (false, text)
        };
        let mut negative = parenthesized_negative;
        let mut rest = text;
        loop {
            if let Some(next) = rest.strip_prefix('$') {
                rest = next.trim_start();
            } else if let Some(next) = rest.strip_prefix('-') {
                negative = !negative;
                rest = next.trim_start();
            } else if let Some(next) = rest.strip_prefix('+') {
                rest = next.trim_start();
            } else {
                break;
            }
        }
        if rest.is_empty() {
            return Err(invalid_money(input));
        }
        let cleaned: String = rest.chars().filter(|character| *character != ',').collect();
        let (dollars_text, fraction_text) = match cleaned.split_once('.') {
            Some((dollars, fraction)) => (dollars, Some(fraction)),
            None => (cleaned.as_str(), None),
        };
        if dollars_text.is_empty() && fraction_text.is_none() {
            return Err(invalid_money(input));
        }
        if !dollars_text.bytes().all(|byte| byte.is_ascii_digit())
            || fraction_text
                .is_some_and(|fraction| !fraction.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(invalid_money(input));
        }
        let dollars: i128 = if dollars_text.is_empty() {
            0
        } else {
            dollars_text
                .parse()
                .map_err(|_| TypeError::NumericOverflow)?
        };
        let fraction = fraction_text.unwrap_or("");
        let mut cents: i128 = dollars.checked_mul(100).ok_or(TypeError::NumericOverflow)?;
        let first = fraction.as_bytes().first().copied().unwrap_or(b'0');
        let second = fraction.as_bytes().get(1).copied().unwrap_or(b'0');
        cents += i128::from(first - b'0') * 10 + i128::from(second - b'0');
        if fraction
            .as_bytes()
            .get(2)
            .is_some_and(|digit| *digit >= b'5')
        {
            cents += 1;
        }
        if negative {
            cents = -cents;
        }
        i64::try_from(cents)
            .map(Self)
            .map_err(|_| TypeError::NumericOverflow)
    }

    /// Adds two amounts, checking overflow.
    pub fn checked_add(self, other: Self) -> Result<Self, TypeError> {
        self.0
            .checked_add(other.0)
            .map(Self)
            .ok_or(TypeError::NumericOverflow)
    }

    /// Subtracts two amounts, checking overflow.
    pub fn checked_sub(self, other: Self) -> Result<Self, TypeError> {
        self.0
            .checked_sub(other.0)
            .map(Self)
            .ok_or(TypeError::NumericOverflow)
    }

    /// Multiplies by an integer factor, checking overflow.
    pub fn checked_mul(self, factor: i64) -> Result<Self, TypeError> {
        self.0
            .checked_mul(factor)
            .map(Self)
            .ok_or(TypeError::NumericOverflow)
    }

    /// Negates the amount, checking overflow.
    pub fn checked_neg(self) -> Result<Self, TypeError> {
        self.0
            .checked_neg()
            .map(Self)
            .ok_or(TypeError::NumericOverflow)
    }

    /// Converts to a numeric with scale 2.
    pub fn to_numeric(self) -> Numeric {
        Numeric::new(i128::from(self.0), 2).unwrap_or_default()
    }

    /// Converts from a numeric, rounding to cents.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::NumericOverflow`] when the value does not fit.
    pub fn from_numeric(value: &Numeric) -> Result<Self, TypeError> {
        Self::parse(&value.to_string())
    }

    /// Returns the locale-independent text representation.
    pub fn to_text(self) -> String {
        self.to_string()
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let negative = self.0 < 0;
        let absolute = self.0.unsigned_abs();
        let dollars = absolute / 100;
        let cents = absolute % 100;
        let dollars = dollars.to_string();
        let mut grouped = String::new();
        for (index, digit) in dollars.chars().enumerate() {
            if index != 0 && (dollars.len() - index) % 3 == 0 {
                grouped.push(',');
            }
            grouped.push(digit);
        }
        write!(
            f,
            "{}${grouped}.{cents:02}",
            if negative { "-" } else { "" }
        )
    }
}

impl FromStr for Money {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Builds an invalid money error.
fn invalid_money(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid money value"))
}
