//! Optional encryption of a part's data region.
//!
//! The footer stays readable so it can carry the key id and nonce; it is
//! authenticated as the AEAD associated data. The authentication tag sits
//! between the footer and the CRC trailer.

use std::fmt;

use rusty_crypto::{ChaCha20Poly1305, random_array};

use crate::error::TableError;

/// Length of the AEAD nonce.
pub const NONCE_LEN: usize = 12;
/// Length of the AEAD tag.
pub const TAG_LEN: usize = 16;

/// Encryption hook for part data.
pub trait PartCodec: fmt::Debug + Send + Sync {
    /// One-byte tag stored in the footer.
    fn codec_tag(&self) -> u8;
    /// Key identifier stored in the footer.
    fn key_id(&self) -> u32;
    /// Generates the nonce for a new part.
    fn make_nonce(&self) -> Result<[u8; NONCE_LEN], TableError>;
    /// Encrypts `buffer` in place and returns the authentication tag.
    fn encrypt(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
    ) -> Result<[u8; TAG_LEN], TableError>;
    /// Verifies and decrypts `buffer` in place.
    fn decrypt(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
        tag: &[u8; TAG_LEN],
    ) -> Result<(), TableError>;
}

/// A codec that stores the data region unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoEncryption;

impl PartCodec for NoEncryption {
    fn codec_tag(&self) -> u8 {
        0
    }

    fn key_id(&self) -> u32 {
        0
    }

    fn make_nonce(&self) -> Result<[u8; NONCE_LEN], TableError> {
        Ok([0; NONCE_LEN])
    }

    fn encrypt(
        &self,
        _nonce: &[u8; NONCE_LEN],
        _aad: &[u8],
        _buffer: &mut [u8],
    ) -> Result<[u8; TAG_LEN], TableError> {
        Ok([0; TAG_LEN])
    }

    fn decrypt(
        &self,
        _nonce: &[u8; NONCE_LEN],
        _aad: &[u8],
        _buffer: &mut [u8],
        _tag: &[u8; TAG_LEN],
    ) -> Result<(), TableError> {
        Ok(())
    }
}

/// ChaCha20-Poly1305 encryption of the data region.
pub struct AeadCodec {
    key_id: u32,
    cipher: ChaCha20Poly1305,
}

impl AeadCodec {
    /// Creates a codec from a 32-byte key.
    pub fn new(key_id: u32, key: &[u8]) -> Result<Self, TableError> {
        Ok(Self {
            key_id,
            cipher: ChaCha20Poly1305::new(key)?,
        })
    }
}

impl fmt::Debug for AeadCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AeadCodec")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl PartCodec for AeadCodec {
    fn codec_tag(&self) -> u8 {
        1
    }

    fn key_id(&self) -> u32 {
        self.key_id
    }

    fn make_nonce(&self) -> Result<[u8; NONCE_LEN], TableError> {
        Ok(random_array::<NONCE_LEN>()?)
    }

    fn encrypt(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
    ) -> Result<[u8; TAG_LEN], TableError> {
        Ok(self.cipher.encrypt_in_place(nonce, aad, buffer)?)
    }

    fn decrypt(
        &self,
        nonce: &[u8; NONCE_LEN],
        aad: &[u8],
        buffer: &mut [u8],
        tag: &[u8; TAG_LEN],
    ) -> Result<(), TableError> {
        self.cipher.decrypt_in_place(nonce, aad, buffer, tag)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_encryption_is_a_no_op() {
        let codec = NoEncryption;
        let mut data = b"hello".to_vec();
        let tag = codec.encrypt(&[0; 12], b"aad", &mut data).expect("encrypt");
        assert_eq!(data, b"hello");
        codec
            .decrypt(&[0; 12], b"aad", &mut data, &tag)
            .expect("decrypt");
        assert_eq!(data, b"hello");
    }

    #[test]
    fn aead_roundtrip_and_tamper_detection() {
        let codec = AeadCodec::new(7, &[9u8; 32]).expect("codec");
        let nonce = [1u8; 12];
        let mut data = b"columnar payload".to_vec();
        let tag = codec
            .encrypt(&nonce, b"footer", &mut data)
            .expect("encrypt");
        assert_ne!(data, b"columnar payload");
        let mut tampered = data.clone();
        tampered[0] ^= 0xff;
        assert!(
            codec
                .decrypt(&nonce, b"footer", &mut tampered, &tag)
                .is_err()
        );
        codec
            .decrypt(&nonce, b"footer", &mut data, &tag)
            .expect("decrypt");
        assert_eq!(data, b"columnar payload");
    }

    #[test]
    fn key_id_is_reported() {
        let codec = AeadCodec::new(42, &[0u8; 32]).expect("codec");
        assert_eq!(codec.key_id(), 42);
        assert_eq!(codec.codec_tag(), 1);
        assert!(format!("{codec:?}").contains("key_id"));
    }
}
