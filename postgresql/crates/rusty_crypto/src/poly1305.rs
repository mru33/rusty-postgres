//! Poly1305 one-time authenticator (RFC 8439 §2.5).
//!
//! Poly1305 is a one-time MAC: **the 32-byte key must never be reused** for two
//! different messages. In this crate it is used only inside
//! [`ChaCha20Poly1305`](crate::ChaCha20Poly1305), which derives a fresh key per
//! message.

use crate::CryptoError;

const MASK26: u64 = 0x3ff_ffff;

/// Compute a Poly1305 tag over `message` with a 32-byte one-time `key`.
///
/// Returns [`CryptoError::InvalidLength`] unless `key` is 32 bytes.
pub fn poly1305(message: &[u8], key: &[u8]) -> Result<[u8; 16], CryptoError> {
    if key.len() != 32 {
        return Err(CryptoError::InvalidLength);
    }
    let mut k = [0u8; 32];
    k.copy_from_slice(key);
    Ok(poly1305_with_key(message, &k))
}

/// Poly1305 with a statically-sized key, used internally by the AEAD.
pub(crate) fn poly1305_with_key(message: &[u8], key: &[u8; 32]) -> [u8; 16] {
    // r = key[0..16] clamped per RFC 8439, split into 26-bit limbs.
    let mut r_bytes = [0u8; 16];
    r_bytes.copy_from_slice(&key[..16]);
    r_bytes[3] &= 15;
    r_bytes[7] &= 15;
    r_bytes[11] &= 15;
    r_bytes[15] &= 15;
    r_bytes[4] &= 252;
    r_bytes[8] &= 252;
    r_bytes[12] &= 252;

    let r_value = u128::from_le_bytes(r_bytes);
    let mut r = [0u64; 5];
    for (i, limb) in r.iter_mut().enumerate() {
        *limb = ((r_value >> (26 * i)) & u128::from(MASK26)) as u64;
    }
    let s1 = r[1] * 5;
    let s2 = r[2] * 5;
    let s3 = r[3] * 5;
    let s4 = r[4] * 5;

    let mut h = [0u64; 5];
    for chunk in message.chunks(16) {
        // The block is the little-endian chunk with a 1 bit appended after the
        // last byte (2^128 for a full block, 2^(8*n) for a short final one).
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        let low = u128::from_le_bytes(block);
        let mut t = [0u64; 5];
        for (i, limb) in t.iter_mut().enumerate() {
            *limb = ((low >> (26 * i)) & u128::from(MASK26)) as u64;
        }
        let high_bit = 8 * chunk.len();
        t[high_bit / 26] += 1 << (high_bit % 26);

        for (h_limb, t_limb) in h.iter_mut().zip(t.iter()) {
            *h_limb += t_limb;
        }

        let d0 = h[0] * r[0] + h[1] * s4 + h[2] * s3 + h[3] * s2 + h[4] * s1;
        let d1 = h[0] * r[1] + h[1] * r[0] + h[2] * s4 + h[3] * s3 + h[4] * s2;
        let d2 = h[0] * r[2] + h[1] * r[1] + h[2] * r[0] + h[3] * s4 + h[4] * s3;
        let d3 = h[0] * r[3] + h[1] * r[2] + h[2] * r[1] + h[3] * r[0] + h[4] * s4;
        let d4 = h[0] * r[4] + h[1] * r[3] + h[2] * r[2] + h[3] * r[1] + h[4] * r[0];

        let mut carry = d0 >> 26;
        h[0] = d0 & MASK26;
        let d1 = d1 + carry;
        carry = d1 >> 26;
        h[1] = d1 & MASK26;
        let d2 = d2 + carry;
        carry = d2 >> 26;
        h[2] = d2 & MASK26;
        let d3 = d3 + carry;
        carry = d3 >> 26;
        h[3] = d3 & MASK26;
        let d4 = d4 + carry;
        carry = d4 >> 26;
        h[4] = d4 & MASK26;
        h[0] += carry * 5;
        carry = h[0] >> 26;
        h[0] &= MASK26;
        h[1] += carry;
    }

    // Fully carry h.
    let mut carry = h[1] >> 26;
    h[1] &= MASK26;
    h[2] += carry;
    carry = h[2] >> 26;
    h[2] &= MASK26;
    h[3] += carry;
    carry = h[3] >> 26;
    h[3] &= MASK26;
    h[4] += carry;
    carry = h[4] >> 26;
    h[4] &= MASK26;
    h[0] += carry * 5;
    carry = h[0] >> 26;
    h[0] &= MASK26;
    h[1] += carry;

    // Compute h + 5 and select it if that overflowed 130 bits (h >= p).
    let mut g = [0u64; 5];
    let mut carry = 5;
    for (g_limb, h_limb) in g.iter_mut().zip(h.iter()) {
        *g_limb = h_limb + carry;
        carry = *g_limb >> 26;
        *g_limb &= MASK26;
    }
    let mask = carry.wrapping_neg();
    for (h_limb, g_limb) in h.iter_mut().zip(g.iter()) {
        *h_limb = (*h_limb & !mask) | (g_limb & mask);
    }

    let words = [
        (h[0] | (h[1] << 26)) as u32,
        ((h[1] >> 6) | (h[2] << 20)) as u32,
        ((h[2] >> 12) | (h[3] << 14)) as u32,
        ((h[3] >> 18) | (h[4] << 8)) as u32,
    ];

    // tag = (h + s) mod 2^128, where s = key[16..32].
    let mut out = [0u8; 16];
    let mut f = 0u64;
    for (i, word) in words.iter().enumerate() {
        let pad = u32::from_le_bytes([
            key[16 + i * 4],
            key[16 + i * 4 + 1],
            key[16 + i * 4 + 2],
            key[16 + i * 4 + 3],
        ]);
        f += u64::from(*word) + u64::from(pad);
        out[i * 4..i * 4 + 4].copy_from_slice(&(f as u32).to_le_bytes());
        f >>= 32;
    }
    out
}
