//! Cryptographic primitives implemented in this crate.
//!
//! Rusty PostgreSQL has a zero-third-party-runtime-dependency policy, so the
//! pieces needed for PostgreSQL authentication live here: MD5, SHA-256,
//! HMAC-SHA-256, PBKDF2-HMAC-SHA-256, base64 and SCRAM-SHA-256.
//!
//! MD5 is kept only for compatibility with legacy `md5` password
//! authentication. New servers and clients should use SCRAM-SHA-256, which is
//! the default.

pub(crate) mod base64;
pub(crate) mod hmac;
pub(crate) mod md5;
pub(crate) mod pbkdf2;
pub(crate) mod scram;
pub(crate) mod sha256;

/// Compares two byte strings without an early exit on the first mismatch.
///
/// The length comparison itself is not constant time, which is fine for
/// authentication values because their lengths are fixed by the protocol.
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut difference = (left.len() ^ right.len()) as u64;
    let longest = left.len().max(right.len());
    for index in 0..longest {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        difference |= u64::from(a ^ b);
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_matches_semantics() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreu"));
        assert!(!constant_time_eq(b"secret", b"secret!"));
        assert!(!constant_time_eq(b"", b"x"));
    }
}
