//! bcrypt password hashing (`$2b$` format).
//!
//! bcrypt is the OpenBSD password hash built on the Blowfish cipher. Only the
//! 72 bytes of key material influence the result: the password is truncated
//! to 72 bytes (NUL-terminated when shorter), so longer passwords are not
//! distinguished beyond that prefix. This is a property of the algorithm and
//! is documented rather than worked around.
//!
//! The cost factor is exponential: cost `c` performs `2^c` key expansions.
//! Verifying attacker-supplied hashes with a high cost is expensive; bound it
//! at the application level when that matters.

use crate::blowfish::BlowfishState;
use crate::{CryptoError, ct_eq};

const BASE64_ALPHABET: &[u8; 64] =
    b"./ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// The string "OrpheanBeholderScryDoubt" as big-endian words.
const MAGIC: [u32; 6] = [
    0x4f72_7068,
    0x6561_6e42,
    0x6568_6f6c,
    0x6465_7253,
    0x6372_7944,
    0x6f75_6274,
];

fn invalid(reason: &str) -> CryptoError {
    CryptoError::InvalidInput(reason.to_string())
}

fn validate_cost(cost: u32) -> Result<(), CryptoError> {
    if (4..=31).contains(&cost) {
        Ok(())
    } else {
        Err(invalid("bcrypt cost must be between 4 and 31"))
    }
}

fn encode_base64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(BASE64_ALPHABET[(b0 >> 2) as usize] as char);
        out.push(BASE64_ALPHABET[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[(b2 & 0x3f) as usize] as char);
        }
    }
    out
}

fn decode_base64(data: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    for byte in data {
        let value = BASE64_ALPHABET
            .iter()
            .position(|candidate| candidate == byte)
            .ok_or_else(|| invalid("invalid bcrypt base64 character"))?;
        accumulator = (accumulator << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
        }
    }
    Ok(out)
}

/// Key material used by bcrypt: at most 72 password bytes plus a NUL when the
/// password is shorter than 72 bytes.
fn bcrypt_key(password: &[u8]) -> Vec<u8> {
    let take = password.len().min(72);
    let mut key = Vec::with_capacity(take + 1);
    key.extend_from_slice(&password[..take]);
    if password.len() < 72 {
        key.push(0);
    }
    key
}

fn bcrypt_raw(password: &[u8], cost: u32, salt: &[u8; 16]) -> [u8; 23] {
    let key = bcrypt_key(password);
    let mut state = BlowfishState::new();
    state.expand_state(salt, &key);
    let rounds = 1u64 << cost;
    for _ in 0..rounds {
        state.expand_key(&key);
        state.expand_key(salt);
    }

    let mut data = MAGIC;
    for _ in 0..64 {
        for i in (0..6).step_by(2) {
            let (l, r) = state.encipher(data[i], data[i + 1]);
            data[i] = l;
            data[i + 1] = r;
        }
    }

    let mut full = [0u8; 24];
    for (chunk, word) in full.chunks_exact_mut(4).zip(data.iter()) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    let mut hash = [0u8; 23];
    hash.copy_from_slice(&full[..23]);
    hash
}

struct ParsedBcrypt {
    cost: u32,
    salt: [u8; 16],
    hash: [u8; 23],
}

fn parse_bcrypt(encoded: &str) -> Result<ParsedBcrypt, CryptoError> {
    let bytes = encoded.as_bytes();
    if bytes.len() != 60 || &bytes[..4] != b"$2b$" {
        return Err(invalid("bcrypt hash must be the 60-character $2b$ format"));
    }
    if !bytes[4..6].iter().all(u8::is_ascii_digit) || bytes[6] != b'$' {
        return Err(invalid("invalid bcrypt cost field"));
    }
    let cost = u32::from(bytes[4] - b'0') * 10 + u32::from(bytes[5] - b'0');
    validate_cost(cost)?;
    let salt = decode_base64(&bytes[7..29])?;
    if salt.len() != 16 {
        return Err(invalid("bcrypt salt must decode to 16 bytes"));
    }
    let hash = decode_base64(&bytes[29..60])?;
    if hash.len() != 23 {
        return Err(invalid("bcrypt hash must decode to 23 bytes"));
    }
    let mut salt_array = [0u8; 16];
    salt_array.copy_from_slice(&salt);
    let mut hash_array = [0u8; 23];
    hash_array.copy_from_slice(&hash);
    Ok(ParsedBcrypt {
        cost,
        salt: salt_array,
        hash: hash_array,
    })
}

/// Hash a password with bcrypt and a caller-supplied 16-byte salt.
///
/// Returns a `$2b$<cost>$<salt><hash>` string. The cost must be between 4 and
/// 31. Use a fresh random salt from [`random_bytes`](crate::random_bytes) for
/// each password.
pub fn bcrypt_hash(password: &[u8], cost: u32, salt: &[u8; 16]) -> Result<String, CryptoError> {
    validate_cost(cost)?;
    let hash = bcrypt_raw(password, cost, salt);
    Ok(format!(
        "$2b${cost:02}${}{}",
        encode_base64(salt),
        encode_base64(&hash)
    ))
}

/// Verify a password against a `$2b$` bcrypt hash.
///
/// Returns [`CryptoError::AuthenticationFailed`] on a mismatch and
/// [`CryptoError::InvalidInput`] for a malformed or unsupported encoding.
/// Bytes beyond the first 72 of the password do not affect the result.
pub fn bcrypt_verify(encoded: &str, password: &[u8]) -> Result<(), CryptoError> {
    let parsed = parse_bcrypt(encoded)?;
    let hash = bcrypt_raw(password, parsed.cost, &parsed.salt);
    if ct_eq(&hash, &parsed.hash) {
        Ok(())
    } else {
        Err(CryptoError::AuthenticationFailed)
    }
}
