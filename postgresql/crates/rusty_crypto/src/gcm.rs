//! AES-GCM authenticated encryption (NIST SP 800-38D).
//!
//! Supports 96-bit nonces with the fast `J0 = nonce || 1` path as well as
//! arbitrary non-empty nonce lengths through GHASH. The authentication tag is
//! always 128 bits and is compared with [`ct_eq`](crate::ct_eq).
//!
//! AES itself uses table lookups (see [`Aes`](crate::Aes)); GHASH multiplication
//! is mask-based and does not branch on the data.

use crate::aes::Aes;
use crate::{CryptoError, ct_eq};

/// AES-GCM with a 128 or 256-bit key.
#[derive(Clone)]
pub struct AesGcm {
    aes: Aes,
    h: [u8; 16],
}

impl AesGcm {
    /// Create an AEAD instance from a 16 or 32-byte AES key.
    ///
    /// Returns [`CryptoError::InvalidLength`] for any other key size.
    pub fn new(key: &[u8]) -> Result<Self, CryptoError> {
        let aes = Aes::new(key)?;
        let h = aes.encrypt_block(&[0u8; 16]);
        Ok(Self { aes, h })
    }

    fn j0(&self, nonce: &[u8]) -> Result<[u8; 16], CryptoError> {
        if nonce.is_empty() {
            return Err(invalid("GCM nonce must not be empty"));
        }
        if nonce.len() == 12 {
            let mut j0 = [0u8; 16];
            j0[..12].copy_from_slice(nonce);
            j0[15] = 1;
            return Ok(j0);
        }
        let mut ghash = GHash::new(&self.h);
        ghash.update(nonce);
        let mut length_block = [0u8; 16];
        let bits = (nonce.len() as u64).wrapping_mul(8);
        length_block[8..].copy_from_slice(&bits.to_be_bytes());
        ghash.absorb(&length_block);
        Ok(ghash.finalize())
    }

    fn tag(&self, j0: &[u8; 16], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
        let mut ghash = GHash::new(&self.h);
        ghash.update(aad);
        ghash.update(ciphertext);
        let mut length_block = [0u8; 16];
        length_block[..8].copy_from_slice(&(aad.len() as u64).wrapping_mul(8).to_be_bytes());
        length_block[8..].copy_from_slice(&(ciphertext.len() as u64).wrapping_mul(8).to_be_bytes());
        ghash.absorb(&length_block);
        let s = ghash.finalize();
        let mask = self.aes.encrypt_block(j0);
        let mut out = [0u8; 16];
        for i in 0..16 {
            out[i] = s[i] ^ mask[i];
        }
        out
    }

    fn apply_keystream(&self, j0: &[u8; 16], data: &mut [u8]) {
        let mut counter = *j0;
        for chunk in data.chunks_mut(16) {
            increment_counter(&mut counter);
            let keystream = self.aes.encrypt_block(&counter);
            for (byte, key_byte) in chunk.iter_mut().zip(keystream.iter()) {
                *byte ^= key_byte;
            }
        }
    }

    /// Encrypt `plaintext` in place and return the 16-byte tag.
    ///
    /// The nonce must not be empty. `aad` is authenticated but not encrypted.
    pub fn encrypt_in_place(
        &self,
        nonce: &[u8],
        aad: &[u8],
        buffer: &mut [u8],
    ) -> Result<[u8; 16], CryptoError> {
        let tag = self.encrypt_in_place_with_tag_len(nonce, aad, buffer, 16)?;
        let mut out = [0u8; 16];
        out.copy_from_slice(&tag);
        Ok(out)
    }

    /// Encrypt `buffer` in place and return a tag of `tag_len` bytes.
    ///
    /// `tag_len` must be between 12 and 16 inclusive; shorter tags are
    /// rejected because they give too little forgery resistance. The returned
    /// vector is the leftmost `tag_len` bytes of the full GCM tag.
    pub fn encrypt_in_place_with_tag_len(
        &self,
        nonce: &[u8],
        aad: &[u8],
        buffer: &mut [u8],
        tag_len: usize,
    ) -> Result<Vec<u8>, CryptoError> {
        validate_tag_len(tag_len)?;
        let j0 = self.j0(nonce)?;
        self.apply_keystream(&j0, buffer);
        let tag = self.tag(&j0, aad, buffer);
        Ok(tag[..tag_len].to_vec())
    }

    /// Decrypt `buffer` in place after verifying `tag`.
    ///
    /// Returns [`CryptoError::AuthenticationFailed`] and leaves `buffer`
    /// untouched when the tag does not match, and
    /// [`CryptoError::InvalidLength`] unless `tag` is 16 bytes.
    pub fn decrypt_in_place(
        &self,
        nonce: &[u8],
        aad: &[u8],
        buffer: &mut [u8],
        tag: &[u8],
    ) -> Result<(), CryptoError> {
        self.decrypt_in_place_with_tag_len(nonce, aad, buffer, tag, 16)
    }

    /// Decrypt `buffer` in place after verifying a truncated `tag`.
    ///
    /// `tag_len` must be between 12 and 16 inclusive and `tag` must be exactly
    /// that long. Authentication happens before any plaintext is written.
    pub fn decrypt_in_place_with_tag_len(
        &self,
        nonce: &[u8],
        aad: &[u8],
        buffer: &mut [u8],
        tag: &[u8],
        tag_len: usize,
    ) -> Result<(), CryptoError> {
        validate_tag_len(tag_len)?;
        if tag.len() != tag_len {
            return Err(CryptoError::InvalidLength);
        }
        let j0 = self.j0(nonce)?;
        let expected = self.tag(&j0, aad, buffer);
        if !ct_eq(&expected[..tag_len], tag) {
            return Err(CryptoError::AuthenticationFailed);
        }
        self.apply_keystream(&j0, buffer);
        Ok(())
    }

    /// Encrypt `plaintext`, returning `ciphertext || tag`.
    pub fn encrypt(
        &self,
        nonce: &[u8],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let mut out = plaintext.to_vec();
        let tag = self.encrypt_in_place(nonce, aad, &mut out)?;
        out.extend_from_slice(&tag);
        Ok(out)
    }

    /// Encrypt `plaintext`, returning `ciphertext || truncated tag`.
    ///
    /// See [`Self::encrypt_in_place_with_tag_len`] for the `tag_len` rules.
    pub fn encrypt_with_tag_len(
        &self,
        nonce: &[u8],
        aad: &[u8],
        plaintext: &[u8],
        tag_len: usize,
    ) -> Result<Vec<u8>, CryptoError> {
        let mut out = plaintext.to_vec();
        let tag = self.encrypt_in_place_with_tag_len(nonce, aad, &mut out, tag_len)?;
        out.extend_from_slice(&tag);
        Ok(out)
    }

    /// Decrypt `ciphertext || tag`, authenticating before releasing plaintext.
    pub fn decrypt(&self, nonce: &[u8], aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if sealed.len() < 16 {
            return Err(CryptoError::InvalidLength);
        }
        let (ciphertext, tag) = sealed.split_at(sealed.len() - 16);
        let mut out = ciphertext.to_vec();
        self.decrypt_in_place(nonce, aad, &mut out, tag)?;
        Ok(out)
    }

    /// Decrypt `ciphertext || truncated tag`.
    ///
    /// See [`Self::decrypt_in_place_with_tag_len`] for the `tag_len` rules.
    pub fn decrypt_with_tag_len(
        &self,
        nonce: &[u8],
        aad: &[u8],
        sealed: &[u8],
        tag_len: usize,
    ) -> Result<Vec<u8>, CryptoError> {
        validate_tag_len(tag_len)?;
        if sealed.len() < tag_len {
            return Err(CryptoError::InvalidLength);
        }
        let (ciphertext, tag) = sealed.split_at(sealed.len() - tag_len);
        let mut out = ciphertext.to_vec();
        self.decrypt_in_place_with_tag_len(nonce, aad, &mut out, tag, tag_len)?;
        Ok(out)
    }
}

fn validate_tag_len(tag_len: usize) -> Result<(), CryptoError> {
    if (12..=16).contains(&tag_len) {
        Ok(())
    } else {
        Err(CryptoError::InvalidLength)
    }
}

fn increment_counter(counter: &mut [u8; 16]) {
    let value = u32::from_be_bytes([counter[12], counter[13], counter[14], counter[15]]);
    counter[12..].copy_from_slice(&value.wrapping_add(1).to_be_bytes());
}

/// GHASH accumulator over GF(2^128) with the GCM bit ordering.
struct GHash {
    h: [u8; 16],
    y: [u8; 16],
}

impl GHash {
    fn new(h: &[u8; 16]) -> Self {
        Self {
            h: *h,
            y: [0u8; 16],
        }
    }

    fn absorb(&mut self, block: &[u8; 16]) {
        for (value, byte) in self.y.iter_mut().zip(block.iter()) {
            *value ^= byte;
        }
        self.y = gf_mul(&self.y, &self.h);
    }

    /// Absorb `data`, zero-padding the final partial block.
    ///
    /// Each call pads independently, which is what GCM requires for the AAD
    /// and the ciphertext.
    fn update(&mut self, data: &[u8]) {
        for chunk in data.chunks(16) {
            let mut block = [0u8; 16];
            block[..chunk.len()].copy_from_slice(chunk);
            self.absorb(&block);
        }
    }

    fn finalize(&self) -> [u8; 16] {
        self.y
    }
}

fn gf_mul(x: &[u8; 16], y: &[u8; 16]) -> [u8; 16] {
    let mut z = [0u8; 16];
    let mut v = *y;
    for i in 0..128 {
        let bit = (x[i / 8] >> (7 - i % 8)) & 1;
        let mask = 0u8.wrapping_sub(bit);
        for (z_byte, v_byte) in z.iter_mut().zip(v.iter()) {
            *z_byte ^= v_byte & mask;
        }
        let lsb = v[15] & 1;
        let mut carry = 0u8;
        for byte in v.iter_mut() {
            let next = *byte & 1;
            *byte = (*byte >> 1) | (carry << 7);
            carry = next;
        }
        v[0] ^= 0xe1 & 0u8.wrapping_sub(lsb);
    }
    z
}

fn invalid(reason: &str) -> CryptoError {
    CryptoError::InvalidInput(reason.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ghash_multiplication_matches_reference() {
        let h = crate::Aes::new(&[0u8; 16])
            .unwrap()
            .encrypt_block(&[0u8; 16]);
        assert_eq!(crate::hex_encode(&h), "66e94bd4ef8a2c3b884cfa59ca342b2e");
        let c = crate::hex_decode("0388dace60b6a392f328c2b971b2fe78").unwrap();
        let mut cb = [0u8; 16];
        cb.copy_from_slice(&c);
        let y1 = gf_mul(&cb, &h);
        assert_eq!(crate::hex_encode(&y1), "5e2ec746917062882c85b0685353deb7");
        let mut lenblk = [0u8; 16];
        lenblk[15] = 128;
        let mut mixed = [0u8; 16];
        for i in 0..16 {
            mixed[i] = y1[i] ^ lenblk[i];
        }
        let y2 = gf_mul(&mixed, &h);
        assert_eq!(crate::hex_encode(&y2), "f38cbb1ad69223dcc3457ae5b6b0f885");
    }
}
