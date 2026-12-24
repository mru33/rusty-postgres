//! Password- and key-derivation functions: PBKDF2 (RFC 2898) and HKDF (RFC 5869).

use crate::{CryptoError, hmac_sha1, hmac_sha256, hmac_sha384, hmac_sha512, zeroize};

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
    pbkdf2(password, salt, iterations, dk_len, 32, |key, data| {
        hmac_sha256(key, data).to_vec()
    })
}

/// PBKDF2-HMAC-SHA-1.
///
/// **Legacy:** SHA-1 is not collision resistant. Provided for compatibility
/// with legacy password databases and protocols.
///
/// Derives `dk_len` bytes from `password` and `salt` using `iterations` rounds.
/// Returns [`CryptoError::InvalidInput`] when `iterations` is zero or `dk_len`
/// exceeds the RFC 2898 maximum of `(2^32 - 1) * 20` bytes.
pub fn pbkdf2_hmac_sha1(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    dk_len: usize,
) -> Result<Vec<u8>, CryptoError> {
    pbkdf2(password, salt, iterations, dk_len, 20, |key, data| {
        hmac_sha1(key, data).to_vec()
    })
}

fn pbkdf2(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    dk_len: usize,
    hash_len: usize,
    mac: impl Fn(&[u8], &[u8]) -> Vec<u8>,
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
    if dk_len > (u32::MAX as usize).saturating_mul(hash_len) {
        return Err(CryptoError::InvalidInput(
            "PBKDF2 derived key length exceeds the RFC 2898 maximum".into(),
        ));
    }

    let mut out = Vec::with_capacity(dk_len);
    let mut block_index: u32 = 1;
    let mut t = vec![0u8; hash_len];
    while out.len() < dk_len {
        let mut message = Vec::with_capacity(salt.len() + 4);
        message.extend_from_slice(salt);
        message.extend_from_slice(&block_index.to_be_bytes());
        let mut u = mac(password, &message);
        zeroize(&mut message);
        t.copy_from_slice(&u);
        for _ in 1..iterations {
            let mut previous = u;
            u = mac(password, &previous);
            zeroize(&mut previous);
            for (t_byte, u_byte) in t.iter_mut().zip(u.iter()) {
                *t_byte ^= u_byte;
            }
        }
        zeroize(&mut u);
        out.extend_from_slice(&t);
        block_index = block_index
            .checked_add(1)
            .ok_or_else(|| CryptoError::InvalidInput("PBKDF2 length overflow".into()))?;
    }
    zeroize(&mut t);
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
    hkdf_expand(prk, info, len, 32, |key, data| {
        hmac_sha256(key, data).to_vec()
    })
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

/// HKDF-SHA-512 extract step (RFC 5869 §2.2).
///
/// Returns the 64-byte pseudorandom key. An empty `salt` is treated as 64 zero
/// bytes.
pub fn hkdf_sha512_extract(salt: &[u8], ikm: &[u8]) -> [u8; 64] {
    if salt.is_empty() {
        hmac_sha512(&[0u8; 64], ikm)
    } else {
        hmac_sha512(salt, ikm)
    }
}

/// HKDF-SHA-512 expand step (RFC 5869 §2.3).
///
/// Returns [`CryptoError::InvalidInput`] when `len` is zero or exceeds
/// `255 * 64` bytes.
pub fn hkdf_sha512_expand(prk: &[u8], info: &[u8], len: usize) -> Result<Vec<u8>, CryptoError> {
    hkdf_expand(prk, info, len, 64, |key, data| {
        hmac_sha512(key, data).to_vec()
    })
}

/// One-shot HKDF-SHA-512 (extract then expand).
pub fn hkdf_sha512(
    salt: &[u8],
    ikm: &[u8],
    info: &[u8],
    len: usize,
) -> Result<Vec<u8>, CryptoError> {
    let prk = hkdf_sha512_extract(salt, ikm);
    hkdf_sha512_expand(&prk, info, len)
}

/// HKDF-SHA-384 extract step (RFC 5869 §2.2), for the TLS 1.3
/// AES-256-GCM-SHA384 key schedule.
///
/// Returns the 48-byte pseudorandom key. An empty `salt` is treated as 48 zero
/// bytes.
pub fn hkdf_sha384_extract(salt: &[u8], ikm: &[u8]) -> [u8; 48] {
    if salt.is_empty() {
        hmac_sha384(&[0u8; 48], ikm)
    } else {
        hmac_sha384(salt, ikm)
    }
}

/// HKDF-SHA-384 expand step (RFC 5869 §2.3).
///
/// Returns [`CryptoError::InvalidInput`] when `len` is zero or exceeds
/// `255 * 48` bytes.
pub fn hkdf_sha384_expand(prk: &[u8], info: &[u8], len: usize) -> Result<Vec<u8>, CryptoError> {
    hkdf_expand(prk, info, len, 48, |key, data| {
        hmac_sha384(key, data).to_vec()
    })
}

/// One-shot HKDF-SHA-384 (extract then expand).
pub fn hkdf_sha384(
    salt: &[u8],
    ikm: &[u8],
    info: &[u8],
    len: usize,
) -> Result<Vec<u8>, CryptoError> {
    let prk = hkdf_sha384_extract(salt, ikm);
    hkdf_sha384_expand(&prk, info, len)
}

fn hkdf_expand(
    prk: &[u8],
    info: &[u8],
    len: usize,
    hash_len: usize,
    mac: impl Fn(&[u8], &[u8]) -> Vec<u8>,
) -> Result<Vec<u8>, CryptoError> {
    if len == 0 || len > 255 * hash_len {
        return Err(CryptoError::InvalidInput(format!(
            "HKDF output length must be between 1 and 255*{hash_len} bytes"
        )));
    }
    let mut out = Vec::with_capacity(len);
    let mut previous: Vec<u8> = Vec::new();
    for block_index in 1u8..=255 {
        let mut message = Vec::with_capacity(previous.len() + info.len() + 1);
        message.extend_from_slice(&previous);
        message.extend_from_slice(info);
        message.push(block_index);
        zeroize(&mut previous);
        previous = mac(prk, &message);
        zeroize(&mut message);
        out.extend_from_slice(&previous);
        if out.len() >= len {
            break;
        }
    }
    zeroize(&mut previous);
    out.truncate(len);
    Ok(out)
}
