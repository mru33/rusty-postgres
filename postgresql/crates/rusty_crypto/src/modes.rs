//! AES block-cipher modes: CBC, CTR, CFB128 and OFB (NIST SP 800-38A).
//!
//! CBC supports PKCS#7 padding or no padding; the other modes are
//! length-preserving and need no padding. Decryption returns
//! [`CryptoError::InvalidInput`] for bad padding and
//! [`CryptoError::InvalidLength`] for a bad IV or ciphertext length.

use crate::CryptoError;
use crate::aes::Aes;

/// Padding policy for CBC mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Padding {
    /// PKCS#7 padding: always adds 1 to 16 bytes.
    Pkcs7,
    /// No padding: the input length must be a multiple of the block size.
    None,
}

fn iv_array(iv: &[u8]) -> Result<[u8; 16], CryptoError> {
    if iv.len() != 16 {
        return Err(CryptoError::InvalidLength);
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(iv);
    Ok(out)
}

fn xor_block(block: &mut [u8], mask: &[u8; 16]) {
    for (byte, mask_byte) in block.iter_mut().zip(mask.iter()) {
        *byte ^= mask_byte;
    }
}

/// Encrypt with AES-CBC.
///
/// Returns [`CryptoError::InvalidLength`] for a non-16-byte IV, and for
/// [`Padding::None`] when the input is not a block multiple.
pub fn aes_cbc_encrypt(
    key: &[u8],
    iv: &[u8],
    plaintext: &[u8],
    padding: Padding,
) -> Result<Vec<u8>, CryptoError> {
    let cipher = Aes::new(key)?;
    let mut chain = iv_array(iv)?;
    let mut out = plaintext.to_vec();
    match padding {
        Padding::Pkcs7 => {
            let pad = 16 - out.len() % 16;
            out.extend(std::iter::repeat_n(pad as u8, pad));
        }
        Padding::None => {
            if out.len() % 16 != 0 {
                return Err(CryptoError::InvalidLength);
            }
        }
    }
    for chunk in out.chunks_mut(16) {
        xor_block(chunk, &chain);
        let mut block = [0u8; 16];
        block.copy_from_slice(chunk);
        chain = cipher.encrypt_block(&block);
        chunk.copy_from_slice(&chain);
    }
    Ok(out)
}

/// Decrypt with AES-CBC.
///
/// With [`Padding::Pkcs7`] the padding is checked and removed; invalid
/// padding yields [`CryptoError::InvalidInput`]. Non-block-multiple input
/// yields [`CryptoError::InvalidLength`].
///
/// CBC provides confidentiality only and is malleable. Distinguishing padding
/// errors from other failures enables padding-oracle attacks; use
/// [`AesGcm`](crate::AesGcm) or encrypt-then-MAC when an attacker can observe
/// errors.
pub fn aes_cbc_decrypt(
    key: &[u8],
    iv: &[u8],
    ciphertext: &[u8],
    padding: Padding,
) -> Result<Vec<u8>, CryptoError> {
    if ciphertext.len() % 16 != 0 {
        return Err(CryptoError::InvalidLength);
    }
    let cipher = Aes::new(key)?;
    let mut chain = iv_array(iv)?;
    let mut out = ciphertext.to_vec();
    for chunk in out.chunks_mut(16) {
        let mut block = [0u8; 16];
        block.copy_from_slice(chunk);
        let decrypted = cipher.decrypt_block(&block);
        for (byte, (plain, previous)) in chunk.iter_mut().zip(decrypted.iter().zip(chain.iter())) {
            *byte = plain ^ previous;
        }
        chain = block;
    }
    if padding == Padding::Pkcs7 {
        let pad = *out
            .last()
            .ok_or_else(|| CryptoError::InvalidInput("invalid PKCS#7 padding".into()))?
            as usize;
        if pad == 0
            || pad > 16
            || pad > out.len()
            || out[out.len() - pad..]
                .iter()
                .any(|byte| *byte as usize != pad)
        {
            return Err(CryptoError::InvalidInput("invalid PKCS#7 padding".into()));
        }
        out.truncate(out.len() - pad);
    }
    Ok(out)
}

fn increment_counter(counter: &mut [u8; 16]) {
    for byte in counter.iter_mut().rev() {
        let (value, overflow) = byte.overflowing_add(1);
        *byte = value;
        if !overflow {
            break;
        }
    }
}

/// Encrypt or decrypt with AES-CTR using the full 128-bit counter.
///
/// The counter block is incremented as one big-endian 128-bit integer.
/// Returns [`CryptoError::InvalidLength`] unless `iv` is 16 bytes.
pub fn aes_ctr(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let cipher = Aes::new(key)?;
    let mut counter = iv_array(iv)?;
    let mut out = data.to_vec();
    for chunk in out.chunks_mut(16) {
        let keystream = cipher.encrypt_block(&counter);
        increment_counter(&mut counter);
        for (byte, key_byte) in chunk.iter_mut().zip(keystream.iter()) {
            *byte ^= key_byte;
        }
    }
    Ok(out)
}

/// Encrypt with AES-CFB128.
///
/// Returns [`CryptoError::InvalidLength`] unless `iv` is 16 bytes.
pub fn aes_cfb128_encrypt(key: &[u8], iv: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let cipher = Aes::new(key)?;
    let mut feedback = iv_array(iv)?;
    let mut out = plaintext.to_vec();
    for chunk in out.chunks_mut(16) {
        let keystream = cipher.encrypt_block(&feedback);
        for (byte, key_byte) in chunk.iter_mut().zip(keystream.iter()) {
            *byte ^= key_byte;
        }
        let mut next = [0u8; 16];
        next[..chunk.len()].copy_from_slice(chunk);
        feedback = next;
    }
    Ok(out)
}

/// Decrypt with AES-CFB128.
///
/// Returns [`CryptoError::InvalidLength`] unless `iv` is 16 bytes.
pub fn aes_cfb128_decrypt(
    key: &[u8],
    iv: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let cipher = Aes::new(key)?;
    let mut feedback = iv_array(iv)?;
    let mut out = ciphertext.to_vec();
    for chunk in out.chunks_mut(16) {
        let keystream = cipher.encrypt_block(&feedback);
        let mut next = [0u8; 16];
        next[..chunk.len()].copy_from_slice(chunk);
        for (byte, key_byte) in chunk.iter_mut().zip(keystream.iter()) {
            *byte ^= key_byte;
        }
        feedback = next;
    }
    Ok(out)
}

/// Encrypt or decrypt with AES-OFB.
///
/// Returns [`CryptoError::InvalidLength`] unless `iv` is 16 bytes.
pub fn aes_ofb(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let cipher = Aes::new(key)?;
    let mut feedback = iv_array(iv)?;
    let mut out = data.to_vec();
    for chunk in out.chunks_mut(16) {
        feedback = cipher.encrypt_block(&feedback);
        for (byte, key_byte) in chunk.iter_mut().zip(feedback.iter()) {
            *byte ^= key_byte;
        }
    }
    Ok(out)
}
