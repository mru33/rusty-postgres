//! HMAC keyed-hash message authentication (RFC 2104).

use crate::{Sha1, Sha256, Sha384, Sha512, zeroize};

/// Generic HMAC over a hash function with the given block and output sizes.
fn hmac<const BLOCK: usize, const OUT: usize>(
    key: &[u8],
    data: &[u8],
    hash: impl Fn(&[u8]) -> Vec<u8>,
) -> [u8; OUT] {
    let mut padded_key = [0u8; BLOCK];
    if key.len() > BLOCK {
        let mut hashed = hash(key);
        padded_key[..hashed.len()].copy_from_slice(&hashed);
        zeroize(&mut hashed);
    } else {
        padded_key[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(BLOCK + data.len());
    inner.extend(padded_key.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(data);
    let mut inner_hash = hash(&inner);
    zeroize(&mut inner);

    let mut outer = Vec::with_capacity(BLOCK + inner_hash.len());
    outer.extend(padded_key.iter().map(|b| b ^ 0x5c));
    outer.extend_from_slice(&inner_hash);
    zeroize(&mut inner_hash);

    let mut result = hash(&outer);
    zeroize(&mut outer);
    zeroize(&mut padded_key);
    let mut out = [0u8; OUT];
    out.copy_from_slice(&result);
    zeroize(&mut result);
    out
}

/// HMAC-SHA-256 of `data` under `key`.
///
/// Keys of any length are accepted; keys longer than the 64-byte block size
/// are hashed first, as RFC 2104 requires.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    hmac::<64, 32>(key, data, |d| Sha256::digest(d).to_vec())
}

/// HMAC-SHA-512 of `data` under `key`.
///
/// Keys of any length are accepted; keys longer than the 128-byte block size
/// are hashed first, as RFC 2104 requires.
pub fn hmac_sha512(key: &[u8], data: &[u8]) -> [u8; 64] {
    hmac::<128, 64>(key, data, |d| Sha512::digest(d).to_vec())
}

/// HMAC-SHA-384 of `data` under `key`.
///
/// Keys of any length are accepted; keys longer than the 128-byte block size
/// are hashed first, as RFC 2104 requires.
pub fn hmac_sha384(key: &[u8], data: &[u8]) -> [u8; 48] {
    hmac::<128, 48>(key, data, |d| Sha384::digest(d).to_vec())
}

/// HMAC-SHA-1 of `data` under `key`.
///
/// **Legacy:** SHA-1 is not collision resistant. Use only for compatibility
/// with legacy protocols and data formats.
pub fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    hmac::<64, 20>(key, data, |d| Sha1::digest(d).to_vec())
}
