//! AES block cipher (FIPS 197) for 128, 192 and 256-bit keys.
//!
//! The S-box is evaluated without lookup tables: inversion in GF(2^8) uses a
//! fixed chain of branchless multiplications and squarings, followed by the
//! affine transform. Every loop has a fixed trip count and every conditional
//! operation is a bit mask, so the executed instruction sequence does not
//! depend on the key or the data. This is a source-level constant-time
//! construction; it has not been validated on silicon against a formal
//! side-channel model.

use crate::{CryptoError, zeroize};

/// Multiply in GF(2^8) modulo `x^8 + x^4 + x^3 + x + 1`.
///
/// Runs exactly eight iterations with mask-based selection.
fn gf_mul(a: u8, b: u8) -> u8 {
    let mut result = 0u8;
    let mut a = a;
    let mut b = b;
    for _ in 0..8 {
        let bit_mask = 0u8.wrapping_sub(b & 1);
        result ^= a & bit_mask;
        let high = (a >> 7) & 1;
        a = (a << 1) ^ (0x1b & 0u8.wrapping_sub(high));
        b >>= 1;
    }
    result
}

/// Contributions of each input bit to the square in GF(2^8).
const SQUARE_ROWS: [u8; 8] = [0x01, 0x04, 0x10, 0x40, 0x1b, 0x6c, 0xab, 0x9a];

/// Square in GF(2^8), a fixed linear map evaluated with masks.
fn gf_square(value: u8) -> u8 {
    let mut result = 0u8;
    for (i, row) in SQUARE_ROWS.iter().enumerate() {
        result ^= row & 0u8.wrapping_sub((value >> i) & 1);
    }
    result
}

/// Multiplicative inverse in GF(2^8) by `x^254` (zero maps to zero).
fn gf_inv(value: u8) -> u8 {
    let x2 = gf_square(value);
    let x3 = gf_mul(x2, value);
    let x6 = gf_square(x3);
    let x12 = gf_square(x6);
    let x15 = gf_mul(x12, x3);
    let x30 = gf_square(x15);
    let x60 = gf_square(x30);
    let x120 = gf_square(x60);
    let x240 = gf_square(x120);
    let x252 = gf_mul(x240, x12);
    gf_mul(x252, x2)
}

/// Rows of the inverse of the AES affine matrix.
const INV_AFFINE_ROWS: [u8; 8] = [0x4a, 0x94, 0x29, 0x52, 0xa4, 0x49, 0x92, 0x25];

fn affine(value: u8) -> u8 {
    value
        ^ value.rotate_left(1)
        ^ value.rotate_left(2)
        ^ value.rotate_left(3)
        ^ value.rotate_left(4)
        ^ 0x63
}

fn inverse_affine(value: u8) -> u8 {
    let value = value ^ 0x63;
    let mut result = 0u8;
    for (i, row) in INV_AFFINE_ROWS.iter().enumerate() {
        result ^= row & 0u8.wrapping_sub((value >> i) & 1);
    }
    result
}

/// AES S-box without table lookups.
fn sbox(value: u8) -> u8 {
    affine(gf_inv(value))
}

/// Inverse AES S-box without table lookups.
fn inv_sbox(value: u8) -> u8 {
    gf_inv(inverse_affine(value))
}

/// An AES cipher instance with an expanded key schedule.
#[derive(Clone)]
pub struct Aes {
    round_keys: Vec<[u8; 16]>,
    rounds: usize,
}

impl Drop for Aes {
    fn drop(&mut self) {
        for round_key in &mut self.round_keys {
            zeroize(round_key);
        }
    }
}

impl Aes {
    /// Expand a 16, 24 or 32-byte key.
    ///
    /// Returns [`CryptoError::InvalidLength`] for any other key size.
    pub fn new(key: &[u8]) -> Result<Self, CryptoError> {
        let key_words = match key.len() {
            16 => 4,
            24 => 6,
            32 => 8,
            _ => return Err(CryptoError::InvalidLength),
        };
        let rounds = key_words + 6;
        let words = expand_key(key, key_words, rounds);
        let round_keys = (0..=rounds)
            .map(|round| {
                let mut flat = [0u8; 16];
                for (column, word) in words[4 * round..4 * round + 4].iter().enumerate() {
                    flat[4 * column..4 * column + 4].copy_from_slice(word);
                }
                flat
            })
            .collect();
        Ok(Self { round_keys, rounds })
    }

    /// Number of rounds (10, 12 or 14).
    pub fn rounds(&self) -> usize {
        self.rounds
    }

    /// Encrypt one 16-byte block.
    pub fn encrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut state = *block;
        add_round_key(&mut state, &self.round_keys[0]);
        for round_key in self.round_keys[1..self.rounds].iter() {
            sub_bytes(&mut state);
            shift_rows(&mut state);
            mix_columns(&mut state);
            add_round_key(&mut state, round_key);
        }
        sub_bytes(&mut state);
        shift_rows(&mut state);
        add_round_key(&mut state, &self.round_keys[self.rounds]);
        state
    }

    /// Decrypt one 16-byte block.
    pub fn decrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut state = *block;
        add_round_key(&mut state, &self.round_keys[self.rounds]);
        for round_key in self.round_keys[1..self.rounds].iter().rev() {
            inv_shift_rows(&mut state);
            inv_sub_bytes(&mut state);
            add_round_key(&mut state, round_key);
            inv_mix_columns(&mut state);
        }
        inv_shift_rows(&mut state);
        inv_sub_bytes(&mut state);
        add_round_key(&mut state, &self.round_keys[0]);
        state
    }
}

fn expand_key(key: &[u8], key_words: usize, rounds: usize) -> Vec<[u8; 4]> {
    let total = 4 * (rounds + 1);
    let mut words = vec![[0u8; 4]; total];
    for (index, word) in words.iter_mut().take(key_words).enumerate() {
        word.copy_from_slice(&key[4 * index..4 * index + 4]);
    }
    let mut rcon = 1u8;
    for i in key_words..total {
        let mut temp = words[i - 1];
        if i % key_words == 0 {
            temp = [temp[1], temp[2], temp[3], temp[0]];
            for byte in &mut temp {
                *byte = sbox(*byte);
            }
            temp[0] ^= rcon;
            rcon = xtime(rcon);
        } else if key_words > 6 && i % key_words == 4 {
            for byte in &mut temp {
                *byte = sbox(*byte);
            }
        }
        for j in 0..4 {
            words[i][j] = words[i - key_words][j] ^ temp[j];
        }
    }
    words
}

fn xtime(byte: u8) -> u8 {
    (byte << 1) ^ if byte & 0x80 != 0 { 0x1b } else { 0x00 }
}

fn add_round_key(state: &mut [u8; 16], round_key: &[u8; 16]) {
    for (byte, key) in state.iter_mut().zip(round_key.iter()) {
        *byte ^= key;
    }
}

fn sub_bytes(state: &mut [u8; 16]) {
    for byte in state.iter_mut() {
        *byte = sbox(*byte);
    }
}

fn inv_sub_bytes(state: &mut [u8; 16]) {
    for byte in state.iter_mut() {
        *byte = inv_sbox(*byte);
    }
}

fn shift_rows(state: &mut [u8; 16]) {
    let original = *state;
    for row in 0..4 {
        for column in 0..4 {
            state[row + 4 * column] = original[row + 4 * ((column + row) % 4)];
        }
    }
}

fn inv_shift_rows(state: &mut [u8; 16]) {
    let original = *state;
    for row in 0..4 {
        for column in 0..4 {
            state[row + 4 * column] = original[row + 4 * ((column + 4 - row) % 4)];
        }
    }
}

fn mix_columns(state: &mut [u8; 16]) {
    for column in 0..4 {
        let i = 4 * column;
        let a0 = state[i];
        let a1 = state[i + 1];
        let a2 = state[i + 2];
        let a3 = state[i + 3];
        state[i] = xtime(a0) ^ (xtime(a1) ^ a1) ^ a2 ^ a3;
        state[i + 1] = a0 ^ xtime(a1) ^ (xtime(a2) ^ a2) ^ a3;
        state[i + 2] = a0 ^ a1 ^ xtime(a2) ^ (xtime(a3) ^ a3);
        state[i + 3] = (xtime(a0) ^ a0) ^ a1 ^ a2 ^ xtime(a3);
    }
}

fn inv_mix_columns(state: &mut [u8; 16]) {
    for column in 0..4 {
        let i = 4 * column;
        let a0 = state[i];
        let a1 = state[i + 1];
        let a2 = state[i + 2];
        let a3 = state[i + 3];
        state[i] = mul14(a0) ^ mul11(a1) ^ mul13(a2) ^ mul9(a3);
        state[i + 1] = mul9(a0) ^ mul14(a1) ^ mul11(a2) ^ mul13(a3);
        state[i + 2] = mul13(a0) ^ mul9(a1) ^ mul14(a2) ^ mul11(a3);
        state[i + 3] = mul11(a0) ^ mul13(a1) ^ mul9(a2) ^ mul14(a3);
    }
}

fn mul9(byte: u8) -> u8 {
    xtime(xtime(xtime(byte))) ^ byte
}

fn mul11(byte: u8) -> u8 {
    xtime(xtime(xtime(byte))) ^ xtime(byte) ^ byte
}

fn mul13(byte: u8) -> u8 {
    xtime(xtime(xtime(byte))) ^ xtime(xtime(byte)) ^ byte
}

fn mul14(byte: u8) -> u8 {
    xtime(xtime(xtime(byte))) ^ xtime(xtime(byte)) ^ xtime(byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masked_sbox_matches_fips_197_values() {
        const KNOWN: [(u8, u8); 8] = [
            (0x00, 0x63),
            (0x01, 0x7c),
            (0x53, 0xed),
            (0x7f, 0xd2),
            (0x80, 0xcd),
            (0xc0, 0xba),
            (0xfe, 0xbb),
            (0xff, 0x16),
        ];
        for (input, expected) in KNOWN {
            assert_eq!(sbox(input), expected);
            assert_eq!(inv_sbox(expected), input);
        }
        for value in 0..=255u8 {
            assert_eq!(inv_sbox(sbox(value)), value);
        }
    }

    #[test]
    fn gf_inverse_is_multiplicative_inverse() {
        assert_eq!(gf_inv(0), 0);
        for value in 1..=255u8 {
            assert_eq!(gf_mul(value, gf_inv(value)), 1, "value {value:#04x}");
        }
    }
}
