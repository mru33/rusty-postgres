//! AES-CMAC message authentication (RFC 4493).

use crate::CryptoError;
use crate::aes::Aes;

fn xor(a: &[u8; 16], b: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = a[i] ^ b[i];
    }
    out
}

fn shift(block: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    let mut carry = 0u8;
    for i in (0..16).rev() {
        out[i] = (block[i] << 1) | carry;
        carry = block[i] >> 7;
    }
    if block[0] & 0x80 != 0 {
        out[15] ^= 0x87;
    }
    out
}

/// Compute the AES-CMAC of `message` under `key` (16, 24 or 32 bytes).
///
/// Returns [`CryptoError::InvalidLength`] for an invalid AES key size.
pub fn aes_cmac(key: &[u8], message: &[u8]) -> Result<[u8; 16], CryptoError> {
    let cipher = Aes::new(key)?;
    let l = cipher.encrypt_block(&[0u8; 16]);
    let k1 = shift(&l);
    let k2 = shift(&k1);

    let mut x = [0u8; 16];
    let blocks = message.len().div_ceil(16);
    if blocks == 0 {
        let mut last = [0u8; 16];
        last[0] = 0x80;
        x = cipher.encrypt_block(&xor(&x, &xor(&last, &k2)));
        return Ok(x);
    }
    for (index, chunk) in message.chunks(16).enumerate() {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        if index + 1 == blocks {
            if chunk.len() == 16 {
                block = xor(&block, &k1);
            } else {
                block[chunk.len()] = 0x80;
                block = xor(&block, &k2);
            }
        }
        x = cipher.encrypt_block(&xor(&x, &block));
    }
    Ok(x)
}
