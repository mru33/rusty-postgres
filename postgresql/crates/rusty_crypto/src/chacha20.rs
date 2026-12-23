//! ChaCha20 stream cipher (RFC 8439).

use crate::{CryptoError, zeroize};

const KEY_WORDS: usize = 8;
const NONCE_WORDS: usize = 3;

fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(16);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(12);
    state[a] = state[a].wrapping_add(state[b]);
    state[d] ^= state[a];
    state[d] = state[d].rotate_left(8);
    state[c] = state[c].wrapping_add(state[d]);
    state[b] ^= state[c];
    state[b] = state[b].rotate_left(7);
}

/// Compute one 64-byte ChaCha20 keystream block.
///
/// `key`, `nonce` and `counter` are the RFC 8439 inputs. This is exposed
/// because the Poly1305 key generation inside the AEAD construction uses the
/// block at counter zero.
pub(crate) fn block_with_key(key: &[u8; 32], nonce: &[u8; 12], counter: u32) -> [u8; 64] {
    let mut state = [0u32; 16];
    state[0] = 0x6170_7865;
    state[1] = 0x3320_646e;
    state[2] = 0x7962_2d32;
    state[3] = 0x6b20_6574;
    for i in 0..KEY_WORDS {
        let j = i * 4;
        state[4 + i] = u32::from_le_bytes([key[j], key[j + 1], key[j + 2], key[j + 3]]);
    }
    state[12] = counter;
    for i in 0..NONCE_WORDS {
        let j = i * 4;
        state[13 + i] = u32::from_le_bytes([nonce[j], nonce[j + 1], nonce[j + 2], nonce[j + 3]]);
    }

    let mut working = state;
    run_rounds(&mut working);

    let mut out = [0u8; 64];
    for i in 0..16 {
        let word = working[i].wrapping_add(state[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

fn run_rounds(state: &mut [u32; 16]) {
    for _ in 0..10 {
        quarter_round(state, 0, 4, 8, 12);
        quarter_round(state, 1, 5, 9, 13);
        quarter_round(state, 2, 6, 10, 14);
        quarter_round(state, 3, 7, 11, 15);
        quarter_round(state, 0, 5, 10, 15);
        quarter_round(state, 1, 6, 11, 12);
        quarter_round(state, 2, 7, 8, 13);
        quarter_round(state, 3, 4, 9, 14);
    }
}

/// HChaCha20: derive a 32-byte subkey from a key and a 16-byte nonce.
///
/// This is the core of XChaCha20's extended-nonce construction. Returns
/// [`CryptoError::InvalidLength`] unless `key` is 32 bytes and `nonce` is 16
/// bytes.
pub fn hchacha20(key: &[u8], nonce: &[u8]) -> Result<[u8; 32], CryptoError> {
    let key = key_array(key)?;
    if nonce.len() != 16 {
        return Err(CryptoError::InvalidLength);
    }
    let mut state = [0u32; 16];
    state[0] = 0x6170_7865;
    state[1] = 0x3320_646e;
    state[2] = 0x7962_2d32;
    state[3] = 0x6b20_6574;
    for i in 0..KEY_WORDS {
        let j = i * 4;
        state[4 + i] = u32::from_le_bytes([key[j], key[j + 1], key[j + 2], key[j + 3]]);
    }
    for i in 0..4 {
        let j = i * 4;
        state[12 + i] = u32::from_le_bytes([nonce[j], nonce[j + 1], nonce[j + 2], nonce[j + 3]]);
    }
    run_rounds(&mut state);

    let mut out = [0u8; 32];
    for (chunk, word) in out.chunks_exact_mut(4).zip(
        [
            state[0], state[1], state[2], state[3], state[12], state[13], state[14], state[15],
        ]
        .iter(),
    ) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    Ok(out)
}

/// Compute one 64-byte ChaCha20 keystream block from raw byte inputs.
///
/// Returns [`CryptoError::InvalidLength`] unless `key` is 32 bytes and `nonce`
/// is 12 bytes.
pub fn chacha20_block(key: &[u8], nonce: &[u8], counter: u32) -> Result<[u8; 64], CryptoError> {
    let key = key_array(key)?;
    let nonce = nonce_array(nonce)?;
    Ok(block_with_key(&key, &nonce, counter))
}

fn key_array(key: &[u8]) -> Result<[u8; 32], CryptoError> {
    if key.len() != 32 {
        return Err(CryptoError::InvalidLength);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(key);
    Ok(out)
}

fn nonce_array(nonce: &[u8]) -> Result<[u8; 12], CryptoError> {
    if nonce.len() != 12 {
        return Err(CryptoError::InvalidLength);
    }
    let mut out = [0u8; 12];
    out.copy_from_slice(nonce);
    Ok(out)
}

/// Streaming ChaCha20 keystream generator.
///
/// ```
/// use rusty_crypto::ChaCha20;
/// let key = [7u8; 32];
/// let nonce = [9u8; 12];
/// let mut a = ChaCha20::new(&key, &nonce, 1).unwrap();
/// let mut b = ChaCha20::new(&key, &nonce, 1).unwrap();
/// let mut data = *b"attack at dawn";
/// let original = data;
/// a.apply_keystream(&mut data);
/// assert_ne!(data, original);
/// b.apply_keystream(&mut data);
/// assert_eq!(data, original);
/// ```
pub struct ChaCha20 {
    state: [u32; 16],
    keystream: [u8; 64],
    offset: usize,
}

impl Drop for ChaCha20 {
    fn drop(&mut self) {
        zeroize(&mut self.keystream);
        self.state = [0u32; 16];
        std::hint::black_box(&mut self.state);
    }
}

impl ChaCha20 {
    /// Create a cipher for a 32-byte `key`, 12-byte `nonce` and initial block
    /// `counter`.
    ///
    /// Returns [`CryptoError::InvalidLength`] for wrong key or nonce sizes.
    /// The 32-bit counter wraps after 2^32 blocks (256 GiB) as in RFC 8439;
    /// callers must not reuse a (key, nonce) pair.
    pub fn new(key: &[u8], nonce: &[u8], counter: u32) -> Result<Self, CryptoError> {
        let key = key_array(key)?;
        let nonce = nonce_array(nonce)?;
        let mut state = [0u32; 16];
        state[0] = 0x6170_7865;
        state[1] = 0x3320_646e;
        state[2] = 0x7962_2d32;
        state[3] = 0x6b20_6574;
        for i in 0..KEY_WORDS {
            let j = i * 4;
            state[4 + i] = u32::from_le_bytes([key[j], key[j + 1], key[j + 2], key[j + 3]]);
        }
        state[12] = counter;
        for i in 0..NONCE_WORDS {
            let j = i * 4;
            state[13 + i] =
                u32::from_le_bytes([nonce[j], nonce[j + 1], nonce[j + 2], nonce[j + 3]]);
        }
        Ok(Self {
            state,
            keystream: [0; 64],
            offset: 64,
        })
    }

    fn refill(&mut self) {
        let mut key = [0u8; 32];
        for i in 0..KEY_WORDS {
            key[i * 4..i * 4 + 4].copy_from_slice(&self.state[4 + i].to_le_bytes());
        }
        let mut nonce = [0u8; 12];
        for i in 0..NONCE_WORDS {
            nonce[i * 4..i * 4 + 4].copy_from_slice(&self.state[13 + i].to_le_bytes());
        }
        self.keystream = block_with_key(&key, &nonce, self.state[12]);
        self.state[12] = self.state[12].wrapping_add(1);
        self.offset = 0;
    }

    /// XOR the keystream into `data` in place (encryption and decryption are
    /// the same operation).
    pub fn apply_keystream(&mut self, data: &mut [u8]) {
        for byte in data {
            if self.offset == 64 {
                self.refill();
            }
            *byte ^= self.keystream[self.offset];
            self.offset += 1;
        }
    }
}

/// Encrypt or decrypt `data` with ChaCha20, returning a new buffer.
///
/// See [`ChaCha20::new`] for the length requirements.
pub fn chacha20_xor(
    key: &[u8],
    nonce: &[u8],
    counter: u32,
    data: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut out = data.to_vec();
    chacha20_xor_in_place(key, nonce, counter, &mut out)?;
    Ok(out)
}

/// Encrypt or decrypt `data` with ChaCha20 in place.
///
/// See [`ChaCha20::new`] for the length requirements.
pub fn chacha20_xor_in_place(
    key: &[u8],
    nonce: &[u8],
    counter: u32,
    data: &mut [u8],
) -> Result<(), CryptoError> {
    let mut cipher = ChaCha20::new(key, nonce, counter)?;
    cipher.apply_keystream(data);
    Ok(())
}
