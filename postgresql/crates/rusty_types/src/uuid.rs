//! Universally unique identifiers.
//!
//! [`Uuid`] stores 16 bytes and parses/displays the canonical hyphenated form
//! `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`. Version 4 identifiers are generated
//! from `/dev/urandom`; when that file is unavailable a documented,
//! non-cryptographic fallback based on `RandomState`, the clock, and an atomic
//! counter is used.

use std::fmt;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::TypeError;

/// A 128-bit universally unique identifier.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Uuid([u8; 16]);

impl Uuid {
    /// The all-zero identifier.
    pub const NIL: Self = Self([0; 16]);

    /// Creates an identifier from raw bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Returns the raw bytes.
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Parses the canonical hyphenated form.
    ///
    /// Hyphen placement is validated, surrounding braces are accepted, and a
    /// bare 32-digit hexadecimal form is accepted. Hexadecimal digits may be
    /// upper or lower case.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for wrong length, misplaced
    /// hyphens, or non-hexadecimal digits.
    pub fn parse(input: &str) -> Result<Self, TypeError> {
        let text = input.trim();
        let text = text
            .strip_prefix('{')
            .and_then(|inner| inner.strip_suffix('}'))
            .unwrap_or(text);
        let mut digits = String::with_capacity(32);
        if text.len() == 36 {
            for (index, character) in text.chars().enumerate() {
                match index {
                    8 | 13 | 18 | 23 => {
                        if character != '-' {
                            return Err(invalid_uuid(input));
                        }
                    }
                    _ => digits.push(character),
                }
            }
        } else if text.len() == 32 {
            digits.push_str(text);
        } else {
            return Err(invalid_uuid(input));
        }
        if digits.len() != 32 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(invalid_uuid(input));
        }
        let mut bytes = [0u8; 16];
        for (index, chunk) in digits.as_bytes().chunks_exact(2).enumerate() {
            let high = hex_value(chunk[0]).ok_or_else(|| invalid_uuid(input))?;
            let low = hex_value(chunk[1]).ok_or_else(|| invalid_uuid(input))?;
            bytes[index] = high * 16 + low;
        }
        Ok(Self(bytes))
    }

    /// Generates a random version 4 identifier.
    ///
    /// Reads `/dev/urandom` when available. Otherwise it falls back to a
    /// non-cryptographic seed derived from `RandomState`, the system clock,
    /// and an atomic counter; that fallback is not suitable for secrets.
    pub fn new_v4() -> Self {
        let mut bytes = random_bytes().unwrap_or_else(fallback_bytes);
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Self(bytes)
    }

    /// Generates a version 7 identifier per RFC 9562.
    ///
    /// The first 48 bits hold the current Unix time in milliseconds in
    /// big-endian order. The remaining bits are random, apart from the
    /// version (`7`) and variant (`10`) fields. Random bytes come from
    /// `/dev/urandom` when available, using the same non-cryptographic
    /// fallback as [`Uuid::new_v4`].
    pub fn new_v7() -> Self {
        let mut bytes = random_bytes().unwrap_or_else(fallback_bytes);
        let milliseconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() & 0x0000_ffff_ffff_ffff)
            .unwrap_or(0) as u64;
        bytes[..6].copy_from_slice(&milliseconds.to_be_bytes()[2..]);
        bytes[6] = (bytes[6] & 0x0f) | 0x70;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Self(bytes)
    }

    /// Returns the version nibble.
    pub const fn version(&self) -> u8 {
        self.0[6] >> 4
    }

    /// Returns the variant bits (the top two bits of byte 8).
    ///
    /// RFC 4122 identifiers return `2` (`0b10`).
    pub const fn variant(&self) -> u8 {
        self.0[8] >> 6
    }
}

impl Default for Uuid {
    fn default() -> Self {
        Self::NIL
    }
}

impl fmt::Debug for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Uuid({self})")
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            if matches!(index, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for Uuid {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Reads 16 bytes from `/dev/urandom`.
fn random_bytes() -> Option<[u8; 16]> {
    let mut bytes = [0u8; 16];
    let mut file = File::open("/dev/urandom").ok()?;
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

/// Produces fallback random bytes without external crates.
fn fallback_bytes() -> [u8; 16] {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let state = std::collections::hash_map::RandomState::new();
    let mut hasher = state.build_hasher();
    hasher.write_u128(nanos);
    hasher.write_u64(counter);
    let first = hasher.finish();
    let mut hasher = state.build_hasher();
    hasher.write_u64(first);
    let second = hasher.finish();

    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&first.to_le_bytes());
    bytes[8..].copy_from_slice(&second.to_le_bytes());
    bytes
}

/// Converts one hexadecimal digit.
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Builds an invalid UUID error.
fn invalid_uuid(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid UUID"))
}
