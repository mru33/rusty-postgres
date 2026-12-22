//! Password- and key-derivation functions: PBKDF2 (RFC 2898) and HKDF (RFC 5869).

use crate::{CryptoError, hmac_sha256};

/// PBKDF2-HMAC-SHA-256.
///
/// Derives `dk_len` bytes from `password` and `salt` using `iterations` rounds.
/// Returns [`CryptoError::InvalidInput`] when `iterations` is zero (no key
/// stretching would happen) or `dk_len` exceeds the RFC 2898 maximum of
/// `(2^32 - 1) * 32` bytes.
///
/// ```
/// use rusty_crypto::pbkdf2_hmac_sha256;
/// let dk = pbkdf2_hmac_sha256(b"password", b"salt", 1, 32).unwrap();
/// assert_eq!(dk.len(), 32);
/// ```
pub fn pbkdf2_hmac_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    dk_len: usize,
) -> Result<Vec<u8>, CryptoError> {
    if iterations == 0 {
        return Err(CryptoError::InvalidInput(
            "PBKDF2 iteration count must be positive".into(),
        ));
    }
    if dk_len == 0 {
        return Err(CryptoError::InvalidInput(
            "PBKDF2 derived key length must be positive".into(),
        ));
    }
    if dk_len > (u32::MAX as usize) * 32 {
        return Err(CryptoError::InvalidInput(
            "PBKDF2 derived key length exceeds the RFC 2898 maximum".into(),
        ));
    }

    let mut out = Vec::with_capacity(dk_len);
    let mut block_index: u32 = 1;
    while out.len() < dk_len {
        let mut message = Vec::with_capacity(salt.len() + 4);
        message.extend_from_slice(salt);
        message.extend_from_slice(&block_index.to_be_bytes());
        let mut u = hmac_sha256(password, &message);
        let mut t = u;
        for _ in 1..iterations {
            u = hmac_sha256(password, &u);
            for (t_byte, u_byte) in t.iter_mut().zip(u.iter()) {
                *t_byte ^= u_byte;
            }
        }
        out.extend_from_slice(&t);
        block_index += 1;
    }
    out.truncate(dk_len);
    Ok(out)
}

/// HKDF-SHA-256 extract step (RFC 5869 §2.2).
///
/// Returns the pseudorandom key (PRK). An empty `salt` is treated as 32 zero
/// bytes, as the RFC specifies.
pub fn hkdf_sha256_extract(salt: &[u8], ikm: &[u8]) -> [u8; 32] {
    if salt.is_empty() {
        hmac_sha256(&[0u8; 32], ikm)
    } else {
        hmac_sha256(salt, ikm)
    }
}

/// HKDF-SHA-256 expand step (RFC 5869 §2.3).
///
/// Returns [`CryptoError::InvalidInput`] when `len` is zero or exceeds the
/// RFC limit of `255 * 32` bytes.
pub fn hkdf_sha256_expand(prk: &[u8], info: &[u8], len: usize) -> Result<Vec<u8>, CryptoError> {
    if len == 0 || len > 255 * 32 {
        return Err(CryptoError::InvalidInput(
            "HKDF output length must be between 1 and 255*32 bytes".into(),
        ));
    }
    let mut out = Vec::with_capacity(len);
    let mut previous: Vec<u8> = Vec::new();
    for block_index in 1u8..=255 {
        let mut message = Vec::with_capacity(previous.len() + info.len() + 1);
        message.extend_from_slice(&previous);
        message.extend_from_slice(info);
        message.push(block_index);
        previous = hmac_sha256(prk, &message).to_vec();
        out.extend_from_slice(&previous);
        if out.len() >= len {
            break;
        }
    }
    out.truncate(len);
    Ok(out)
}

/// One-shot HKDF-SHA-256 (extract then expand).
///
/// See [`hkdf_sha256_extract`] and [`hkdf_sha256_expand`] for the individual
/// steps and their limits.
pub fn hkdf_sha256(
    salt: &[u8],
    ikm: &[u8],
    info: &[u8],
    len: usize,
) -> Result<Vec<u8>, CryptoError> {
    let prk = hkdf_sha256_extract(salt, ikm);
    hkdf_sha256_expand(&prk, info, len)
}
