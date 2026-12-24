//! Bit strings for `bit(n)` and `varbit(n)`.
//!
//! [`BitString`] stores a bit length and packed bytes in most-significant-bit
//! order. Unused low bits of the final byte are kept zero.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use crate::error::TypeError;

/// A sequence of bits.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct BitString {
    length: usize,
    bytes: Vec<u8>,
}

impl BitString {
    /// Creates an empty bit string.
    pub const fn new() -> Self {
        Self {
            length: 0,
            bytes: Vec::new(),
        }
    }

    /// Creates a bit string from a bit length and packed bytes.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] when the byte count does not match
    /// the bit length.
    pub fn from_parts(length: usize, mut bytes: Vec<u8>) -> Result<Self, TypeError> {
        let expected = length.div_ceil(8);
        if bytes.len() != expected {
            return Err(TypeError::InvalidInput(format!(
                "bit length {length} requires {expected} bytes, got {}",
                bytes.len()
            )));
        }
        if length % 8 != 0 {
            if let Some(last) = bytes.last_mut() {
                *last &= 0xff << (8 - length % 8);
            }
        }
        Ok(Self { length, bytes })
    }

    /// Creates a bit string from booleans.
    pub fn from_bits(bits: &[bool]) -> Self {
        let mut bytes = vec![0u8; bits.len().div_ceil(8)];
        for (index, bit) in bits.iter().enumerate() {
            if *bit {
                bytes[index / 8] |= 0x80 >> (index % 8);
            }
        }
        Self {
            length: bits.len(),
            bytes,
        }
    }

    /// Parses PostgreSQL bit-string text.
    ///
    /// Accepted forms are binary digits (`1010`), `B'1010'`, and hexadecimal
    /// `X'1af'`. The `B` and `X` prefixes are case-insensitive.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for malformed text or non-binary
    /// digits.
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let text = input.trim();
        if text.is_empty() {
            return Ok(Self::new());
        }
        let bytes = text.as_bytes();
        if matches!(bytes.first(), Some(b'B' | b'b' | b'X' | b'x')) && bytes.get(1) == Some(&b'\'')
        {
            let hexadecimal = matches!(bytes[0], b'X' | b'x');
            let inner = text
                .get(2..)
                .and_then(|rest| rest.strip_suffix('\''))
                .ok_or_else(|| invalid_bit(input))?;
            if hexadecimal {
                let mut bits = Vec::with_capacity(inner.len() * 4);
                for character in inner.chars() {
                    let value = character.to_digit(16).ok_or_else(|| invalid_bit(input))?;
                    for shift in (0..4).rev() {
                        bits.push((value >> shift) & 1 == 1);
                    }
                }
                Ok(Self::from_bits(&bits))
            } else {
                if !inner.bytes().all(|byte| matches!(byte, b'0' | b'1')) {
                    return Err(invalid_bit(input));
                }
                Ok(Self::from_bits(
                    &inner.bytes().map(|byte| byte == b'1').collect::<Vec<_>>(),
                ))
            }
        } else {
            if !text.bytes().all(|byte| matches!(byte, b'0' | b'1')) {
                return Err(invalid_bit(input));
            }
            Ok(Self::from_bits(
                &text.bytes().map(|byte| byte == b'1').collect::<Vec<_>>(),
            ))
        }
    }

    /// Returns the number of bits.
    pub const fn length(&self) -> usize {
        self.length
    }

    /// Returns `true` when there are no bits.
    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Returns the packed bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns one bit by zero-based index.
    pub fn bit(&self, index: usize) -> Option<bool> {
        if index >= self.length {
            return None;
        }
        Some(self.bytes[index / 8] & (0x80 >> (index % 8)) != 0)
    }

    /// Returns one bit by index, or an error when out of range.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when `index` is outside the string.
    pub fn get_bit(&self, index: i32) -> Result<bool, TypeError> {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.bit(index))
            .ok_or_else(|| TypeError::OutOfRange(format!("bit index {index}")))
    }

    /// Sets one bit by zero-based index.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when `index` is outside the string.
    pub fn set_bit(&mut self, index: i32, value: bool) -> Result<(), TypeError> {
        let position = usize::try_from(index)
            .ok()
            .filter(|index| *index < self.length)
            .ok_or_else(|| TypeError::OutOfRange(format!("bit index {index}")))?;
        let mask = 0x80 >> (position % 8);
        if value {
            self.bytes[position / 8] |= mask;
        } else {
            self.bytes[position / 8] &= !mask;
        }
        Ok(())
    }

    /// Returns the number of one bits.
    pub fn bit_count(&self) -> usize {
        self.bytes
            .iter()
            .map(|byte| byte.count_ones() as usize)
            .sum()
    }

    /// Returns the bitwise AND, requiring equal lengths.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for differing lengths.
    pub fn and(&self, other: &Self) -> Result<Self, TypeError> {
        self.combine(other, |left, right| left & right)
    }

    /// Returns the bitwise OR, requiring equal lengths.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for differing lengths.
    pub fn or(&self, other: &Self) -> Result<Self, TypeError> {
        self.combine(other, |left, right| left | right)
    }

    /// Returns the bitwise XOR (`#`), requiring equal lengths.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for differing lengths.
    pub fn xor(&self, other: &Self) -> Result<Self, TypeError> {
        self.combine(other, |left, right| left ^ right)
    }

    /// Returns the bitwise NOT (`~`).
    pub fn not(&self) -> Self {
        let mut bytes: Vec<u8> = self.bytes.iter().map(|byte| !byte).collect();
        if self.length % 8 != 0 {
            if let Some(last) = bytes.last_mut() {
                *last &= 0xff << (8 - self.length % 8);
            }
        }
        Self {
            length: self.length,
            bytes,
        }
    }

    /// Shifts left, filling with zeros and preserving length.
    ///
    /// A negative count shifts right.
    pub fn shift_left(&self, count: i32) -> Self {
        if count < 0 {
            return self.shift_right(count.saturating_neg());
        }
        let count = count as usize;
        let bits: Vec<bool> = (0..self.length)
            .map(|index| self.bit(index + count).unwrap_or(false))
            .collect();
        Self::from_bits(&bits)
    }

    /// Shifts right, filling with zeros and preserving length.
    ///
    /// A negative count shifts left.
    pub fn shift_right(&self, count: i32) -> Self {
        if count < 0 {
            return self.shift_left(count.saturating_neg());
        }
        let count = count as usize;
        let bits: Vec<bool> = (0..self.length)
            .map(|index| {
                if index < count {
                    false
                } else {
                    self.bit(index - count).unwrap_or(false)
                }
            })
            .collect();
        Self::from_bits(&bits)
    }

    /// Resizes by truncating or zero-padding to `length`.
    pub fn resize(&self, length: usize) -> Self {
        let bits: Vec<bool> = (0..length)
            .map(|index| self.bit(index).unwrap_or(false))
            .collect();
        Self::from_bits(&bits)
    }

    /// Concatenates two bit strings (`||`).
    pub fn concat(&self, other: &Self) -> Self {
        let mut bits = Vec::with_capacity(self.length + other.length);
        bits.extend((0..self.length).map(|index| self.bit(index).unwrap_or(false)));
        bits.extend((0..other.length).map(|index| other.bit(index).unwrap_or(false)));
        Self::from_bits(&bits)
    }

    /// Returns a substring using PostgreSQL's one-based semantics.
    ///
    /// `start` is one-based and `length` is optional. A start below one is
    /// clamped while preserving the requested end position.
    pub fn substring(&self, start: i32, length: Option<i32>) -> Self {
        let total = self.length as i32;
        let mut start = start;
        let mut length = length.unwrap_or(total - start + 1);
        if start < 1 {
            length += start - 1;
            start = 1;
        }
        if start > total || length <= 0 {
            return Self::new();
        }
        let length = length.min(total - start + 1);
        let bits: Vec<bool> = (0..length)
            .map(|offset| self.bit((start - 1 + offset) as usize).unwrap_or(false))
            .collect();
        Self::from_bits(&bits)
    }

    /// Returns the one-based position of `needle`, or zero if absent.
    pub fn position(&self, needle: &Self) -> usize {
        if needle.length == 0 {
            return 1;
        }
        if needle.length > self.length {
            return 0;
        }
        for start in 0..=self.length - needle.length {
            if (0..needle.length).all(|offset| self.bit(start + offset) == needle.bit(offset)) {
                return start + 1;
            }
        }
        0
    }

    /// Converts to `i64` when the string has at most 64 bits.
    pub fn to_i64(&self) -> Option<i64> {
        if self.length > 64 {
            return None;
        }
        let mut value = 0u64;
        for index in 0..self.length {
            value = (value << 1) | u64::from(self.bit(index).unwrap_or(false));
        }
        Some(value as i64)
    }

    /// Converts to `i32` when the string has at most 32 bits.
    pub fn to_i32(&self) -> Option<i32> {
        if self.length > 32 {
            return None;
        }
        self.to_i64().map(|value| value as i32)
    }

    /// Creates the low `length` bits of an `i64` in two's-complement order.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when `length` exceeds 64.
    pub fn from_i64(value: i64, length: u32) -> Result<Self, TypeError> {
        if length > 64 {
            return Err(TypeError::OutOfRange(format!("bit length {length}")));
        }
        let bits: Vec<bool> = (0..length)
            .map(|index| (value as u64 >> (length - 1 - index)) & 1 == 1)
            .collect();
        Ok(Self::from_bits(&bits))
    }

    /// Creates the low `length` bits of an `i32` in two's-complement order.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] when `length` exceeds 32.
    pub fn from_i32(value: i32, length: u32) -> Result<Self, TypeError> {
        if length > 32 {
            return Err(TypeError::OutOfRange(format!("bit length {length}")));
        }
        Self::from_i64(i64::from(value), length)
    }

    /// Converts to bytea using the packed bytes.
    pub fn to_bytea(&self) -> Vec<u8> {
        self.bytes.clone()
    }

    /// Creates a bit string from bytea bytes, using all eight bits per byte.
    pub fn from_bytea(bytes: &[u8]) -> Self {
        Self {
            length: bytes.len() * 8,
            bytes: bytes.to_vec(),
        }
    }

    /// Combines two equal-length bit strings.
    fn combine<F>(&self, other: &Self, operation: F) -> Result<Self, TypeError>
    where
        F: Fn(u8, u8) -> u8,
    {
        if self.length != other.length {
            return Err(TypeError::InvalidInput(format!(
                "cannot combine bit strings of lengths {} and {}",
                self.length, other.length
            )));
        }
        let bytes = self
            .bytes
            .iter()
            .zip(&other.bytes)
            .map(|(left, right)| operation(*left, *right))
            .collect();
        Self::from_parts(self.length, bytes)
    }
}

impl fmt::Display for BitString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for index in 0..self.length {
            f.write_str(if self.bit(index).unwrap_or(false) {
                "1"
            } else {
                "0"
            })?;
        }
        Ok(())
    }
}

impl FromStr for BitString {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl PartialOrd for BitString {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BitString {
    fn cmp(&self, other: &Self) -> Ordering {
        let length = self.length.min(other.length);
        for index in 0..length {
            match self.bit(index).cmp(&other.bit(index)) {
                Ordering::Equal => {}
                ordering => return ordering,
            }
        }
        self.length.cmp(&other.length)
    }
}

impl std::ops::BitAnd for &BitString {
    type Output = Result<BitString, TypeError>;

    fn bitand(self, rhs: Self) -> Self::Output {
        BitString::and(self, rhs)
    }
}

impl std::ops::BitOr for &BitString {
    type Output = Result<BitString, TypeError>;

    fn bitor(self, rhs: Self) -> Self::Output {
        BitString::or(self, rhs)
    }
}

impl std::ops::BitXor for &BitString {
    type Output = Result<BitString, TypeError>;

    fn bitxor(self, rhs: Self) -> Self::Output {
        BitString::xor(self, rhs)
    }
}

impl std::ops::Not for &BitString {
    type Output = BitString;

    fn not(self) -> Self::Output {
        BitString::not(self)
    }
}

impl std::ops::Shl<i32> for &BitString {
    type Output = BitString;

    fn shl(self, rhs: i32) -> Self::Output {
        BitString::shift_left(self, rhs)
    }
}

impl std::ops::Shr<i32> for &BitString {
    type Output = BitString;

    fn shr(self, rhs: i32) -> Self::Output {
        BitString::shift_right(self, rhs)
    }
}

/// Builds an invalid bit-string error.
fn invalid_bit(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid bit string"))
}
