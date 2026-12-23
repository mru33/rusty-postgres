//! ChaCha20-Poly1305 authenticated encryption with associated data (RFC 8439 §2.8).

use crate::chacha20::{ChaCha20, block_with_key, hchacha20};
use crate::poly1305::poly1305_with_key;
use crate::{CryptoError, ct_eq, zeroize};

const TAG_LEN: usize = 16;

/// ChaCha20-Poly1305 AEAD with a 256-bit key and 96-bit nonce.
///
/// The same key and nonce pair must never be used for two different messages.
#[derive(Clone)]
pub struct ChaCha20Poly1305 {
    key: [u8; 32],
}

impl Drop for ChaCha20Poly1305 {
    fn drop(&mut self) {
        zeroize(&mut self.key);
    }
}

impl ChaCha20Poly1305 {
    /// Create an AEAD instance from a 32-byte key.
    ///
    /// Returns [`CryptoError::InvalidLength`] for any other key size.
    pub fn new(key: &[u8]) -> Result<Self, CryptoError> {
        if key.len() != 32 {
            return Err(CryptoError::InvalidLength);
        }
        let mut k = [0u8; 32];
        k.copy_from_slice(key);
        Ok(Self { key: k })
    }

    fn nonce(nonce: &[u8]) -> Result<[u8; 12], CryptoError> {
        if nonce.len() != 12 {
            return Err(CryptoError::InvalidLength);
        }
        let mut n = [0u8; 12];
        n.copy_from_slice(nonce);
        Ok(n)
    }

    fn tag(&self, nonce: &[u8; 12], aad: &[u8], ciphertext: &[u8]) -> [u8; TAG_LEN] {
        let poly_key_block = block_with_key(&self.key, nonce, 0);
        let mut poly_key = [0u8; 32];
        poly_key.copy_from_slice(&poly_key_block[..32]);

        let mut mac_input = Vec::with_capacity(aad.len() + ciphertext.len() + 32 + TAG_LEN);
        mac_input.extend_from_slice(aad);
        pad16(&mut mac_input);
        mac_input.extend_from_slice(ciphertext);
        pad16(&mut mac_input);
        mac_input.extend_from_slice(&(aad.len() as u64).to_le_bytes());
        mac_input.extend_from_slice(&(ciphertext.len() as u64).to_le_bytes());

        poly1305_with_key(&mac_input, &poly_key)
    }

    /// Encrypt `buffer` in place and return the 16-byte tag.
    ///
    /// `aad` is authenticated but not encrypted. `buffer` is the plaintext on
    /// entry and the ciphertext on return. Returns
    /// [`CryptoError::InvalidLength`] unless `nonce` is 12 bytes.
    pub fn encrypt_in_place(
        &self,
        nonce: &[u8],
        aad: &[u8],
        buffer: &mut [u8],
    ) -> Result<[u8; TAG_LEN], CryptoError> {
        let nonce = Self::nonce(nonce)?;
        let mut cipher = ChaCha20::new(&self.key, &nonce, 1)?;
        cipher.apply_keystream(buffer);
        Ok(self.tag(&nonce, aad, buffer))
    }

    /// Decrypt `buffer` in place, verifying `tag` first.
    ///
    /// `buffer` is the ciphertext on entry and the plaintext on return.
    /// Returns [`CryptoError::AuthenticationFailed`] and leaves `buffer`
    /// untouched if the tag does not match, [`CryptoError::InvalidLength`]
    /// unless `nonce` is 12 bytes and `tag` is 16 bytes.
    pub fn decrypt_in_place(
        &self,
        nonce: &[u8],
        aad: &[u8],
        buffer: &mut [u8],
        tag: &[u8],
    ) -> Result<(), CryptoError> {
        let nonce = Self::nonce(nonce)?;
        if tag.len() != TAG_LEN {
            return Err(CryptoError::InvalidLength);
        }
        let expected = self.tag(&nonce, aad, buffer);
        if !ct_eq(&expected, tag) {
            return Err(CryptoError::AuthenticationFailed);
        }
        let mut cipher = ChaCha20::new(&self.key, &nonce, 1)?;
        cipher.apply_keystream(buffer);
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

    /// Decrypt `ciphertext || tag`, authenticating before releasing plaintext.
    pub fn decrypt(
        &self,
        nonce: &[u8],
        aad: &[u8],
        ciphertext_and_tag: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        if ciphertext_and_tag.len() < TAG_LEN {
            return Err(CryptoError::InvalidLength);
        }
        let (ciphertext, tag) = ciphertext_and_tag.split_at(ciphertext_and_tag.len() - TAG_LEN);
        let mut out = ciphertext.to_vec();
        self.decrypt_in_place(nonce, aad, &mut out, tag)?;
        Ok(out)
    }
}

fn pad16(buffer: &mut Vec<u8>) {
    let remainder = buffer.len() % 16;
    if remainder != 0 {
        buffer.resize(buffer.len() + (16 - remainder), 0);
    }
}

/// XChaCha20-Poly1305 AEAD with a 256-bit key and a 24-byte nonce.
///
/// The first 16 nonce bytes are used with HChaCha20 to derive a subkey; the
/// remaining 8 bytes form a 96-bit ChaCha20-Poly1305 nonce with a zero prefix.
/// The same key and nonce pair must never be used for two different messages.
#[derive(Clone)]
pub struct XChaCha20Poly1305 {
    key: [u8; 32],
}

impl Drop for XChaCha20Poly1305 {
    fn drop(&mut self) {
        zeroize(&mut self.key);
    }
}

impl XChaCha20Poly1305 {
    /// Create an AEAD instance from a 32-byte key.
    ///
    /// Returns [`CryptoError::InvalidLength`] for any other key size.
    pub fn new(key: &[u8]) -> Result<Self, CryptoError> {
        if key.len() != 32 {
            return Err(CryptoError::InvalidLength);
        }
        let mut k = [0u8; 32];
        k.copy_from_slice(key);
        Ok(Self { key: k })
    }

    fn derive(&self, nonce: &[u8]) -> Result<([u8; 32], [u8; 12]), CryptoError> {
        if nonce.len() != 24 {
            return Err(CryptoError::InvalidLength);
        }
        let subkey = hchacha20(&self.key, &nonce[..16])?;
        let mut inner = [0u8; 12];
        inner[4..].copy_from_slice(&nonce[16..]);
        Ok((subkey, inner))
    }

    /// Encrypt `plaintext`, returning `ciphertext || tag`.
    ///
    /// Returns [`CryptoError::InvalidLength`] unless `nonce` is 24 bytes.
    pub fn encrypt(
        &self,
        nonce: &[u8],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, CryptoError> {
        let (mut subkey, inner) = self.derive(nonce)?;
        let result =
            ChaCha20Poly1305::new(&subkey).and_then(|aead| aead.encrypt(&inner, aad, plaintext));
        zeroize(&mut subkey);
        result
    }

    /// Decrypt `ciphertext || tag`, authenticating before releasing plaintext.
    ///
    /// Returns [`CryptoError::InvalidLength`] unless `nonce` is 24 bytes and
    /// [`CryptoError::AuthenticationFailed`] on a bad tag.
    pub fn decrypt(&self, nonce: &[u8], aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let (mut subkey, inner) = self.derive(nonce)?;
        let result =
            ChaCha20Poly1305::new(&subkey).and_then(|aead| aead.decrypt(&inner, aad, sealed));
        zeroize(&mut subkey);
        result
    }
}
