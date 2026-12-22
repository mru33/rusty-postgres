//! Authenticated encryption for stored profile passwords.
//!
//! # Derivation
//!
//! The operator secret (environment variable [`SECRET_ENV`], or a per-process
//! random secret when it is unset) is stretched per message:
//!
//! 1. `PBKDF2-HMAC-SHA256(secret, salt, `[`PBKDF2_ITERATIONS`]`, 32)` produces
//!    a 32-byte intermediate key.
//! 2. `HKDF-SHA256(salt = empty, ikm = intermediate, info = `[`HKDF_INFO`]`,
//!    length = 32)` produces the ChaCha20-Poly1305 key.
//!
//! A fresh 16-byte salt and 12-byte nonce are generated for every seal.
//!
//! # Envelope
//!
//! Sealed values are lowercase hexadecimal encoding of:
//!
//! ```text
//! [version: 1 byte = 1][salt: 16 bytes][nonce: 12 bytes][ciphertext || tag: N + 16 bytes]
//! ```
//!
//! The associated data is the constant [`AAD`]. Decryption authenticates the
//! tag before releasing any plaintext, so a wrong secret, a modified salt,
//! nonce, ciphertext or tag all fail with an error instead of returning
//! garbage.

use std::fmt;

use rusty_crypto::{ChaCha20Poly1305, CryptoError};

use crate::error::{Error, Result};
use crate::hex;
use crate::profiles::SecretCipher;

/// Environment variable holding the operator secret.
pub const SECRET_ENV: &str = "PGADMIN_SECRET";
/// Version byte of the envelope described in the module documentation.
pub const FORMAT_VERSION: u8 = 1;
/// Length of the per-message salt.
pub const SALT_LEN: usize = 16;
/// Length of the ChaCha20-Poly1305 nonce.
pub const NONCE_LEN: usize = 12;
/// Length of the Poly1305 authentication tag.
pub const TAG_LEN: usize = 16;
/// Smallest possible envelope: version, salt, nonce and tag with no plaintext.
pub const MIN_ENVELOPE_LEN: usize = 1 + SALT_LEN + NONCE_LEN + TAG_LEN;
/// PBKDF2 iteration count used for key derivation.
pub const PBKDF2_ITERATIONS: u32 = 100_000;
/// HKDF `info` string binding keys to this purpose and version.
pub const HKDF_INFO: &[u8] = b"pgadmin/profile-password/aead/v1";
/// Associated data authenticated with every envelope.
pub const AAD: &[u8] = b"pgadmin/profile-password/v1";

/// [`SecretCipher`] backed by ChaCha20-Poly1305.
pub struct AeadCipher {
    secret: Vec<u8>,
    iterations: u32,
}

impl AeadCipher {
    /// Creates a cipher from an operator secret.
    ///
    /// Returns an error for an empty secret.
    pub fn new(secret: &[u8]) -> Result<Self> {
        Self::with_iterations(secret, PBKDF2_ITERATIONS)
    }

    /// Creates a cipher from [`SECRET_ENV`], or from a per-process random
    /// secret when the variable is unset or empty.
    ///
    /// With an ephemeral secret, sealed passwords are readable only by this
    /// process; profiles are held in memory, so nothing is lost on restart.
    pub fn from_env() -> Self {
        match std::env::var(SECRET_ENV) {
            Ok(secret) if !secret.is_empty() => Self {
                secret: secret.into_bytes(),
                iterations: PBKDF2_ITERATIONS,
            },
            _ => Self::ephemeral(),
        }
    }

    /// Creates a cipher from a fresh random secret.
    pub fn ephemeral() -> Self {
        let mut secret = [0u8; 32];
        crate::random::fill(&mut secret);
        Self {
            secret: secret.to_vec(),
            iterations: PBKDF2_ITERATIONS,
        }
    }

    fn with_iterations(secret: &[u8], iterations: u32) -> Result<Self> {
        if secret.is_empty() {
            return Err(Error::internal("profile cipher secret must not be empty"));
        }
        if iterations == 0 {
            return Err(Error::internal(
                "profile cipher iteration count must be positive",
            ));
        }
        Ok(Self {
            secret: secret.to_vec(),
            iterations,
        })
    }

    /// Fast cipher for unit tests; production always uses
    /// [`PBKDF2_ITERATIONS`].
    #[cfg(test)]
    pub(crate) fn for_tests(secret: &[u8]) -> Self {
        Self::with_iterations(secret, 256).expect("test cipher")
    }
}

impl fmt::Debug for AeadCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AeadCipher")
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl Drop for AeadCipher {
    fn drop(&mut self) {
        rusty_crypto::zeroize(&mut self.secret);
    }
}

impl SecretCipher for AeadCipher {
    fn seal(&self, plaintext: &str) -> Result<String> {
        let salt: [u8; SALT_LEN] =
            rusty_crypto::random_array().map_err(|error| crypto_error("salt", error))?;
        let nonce: [u8; NONCE_LEN] =
            rusty_crypto::random_array().map_err(|error| crypto_error("nonce", error))?;
        let mut key = derive_key_with(&self.secret, &salt, self.iterations)?;
        let aead = ChaCha20Poly1305::new(&key).map_err(|error| crypto_error("key", error))?;
        let ciphertext = aead
            .encrypt(&nonce, AAD, plaintext.as_bytes())
            .map_err(|error| crypto_error("encryption", error))?;
        rusty_crypto::zeroize(&mut key);

        let mut envelope = Vec::with_capacity(MIN_ENVELOPE_LEN + ciphertext.len());
        envelope.push(FORMAT_VERSION);
        envelope.extend_from_slice(&salt);
        envelope.extend_from_slice(&nonce);
        envelope.extend_from_slice(&ciphertext);
        Ok(hex::encode(&envelope))
    }

    fn open(&self, sealed: &str) -> Result<String> {
        let envelope = hex::decode(sealed)
            .ok_or_else(|| Error::internal("stored password is not valid hexadecimal"))?;
        if envelope.len() < MIN_ENVELOPE_LEN {
            return Err(Error::internal("stored password envelope is truncated"));
        }
        if envelope[0] != FORMAT_VERSION {
            return Err(Error::internal(
                "stored password envelope has an unknown version",
            ));
        }
        let salt = &envelope[1..1 + SALT_LEN];
        let nonce = &envelope[1 + SALT_LEN..1 + SALT_LEN + NONCE_LEN];
        let ciphertext = &envelope[1 + SALT_LEN + NONCE_LEN..];

        let mut key = derive_key_with(&self.secret, salt, self.iterations)?;
        let aead = ChaCha20Poly1305::new(&key).map_err(|error| crypto_error("key", error))?;
        let plaintext = aead
            .decrypt(nonce, AAD, ciphertext)
            .map_err(|_| Error::internal("stored password could not be authenticated"))?;
        rusty_crypto::zeroize(&mut key);

        String::from_utf8(plaintext)
            .map_err(|_| Error::internal("stored password is not valid UTF-8"))
    }

    fn validate(&self, sealed: &str) -> Result<()> {
        let envelope = hex::decode(sealed)
            .ok_or_else(|| Error::internal("stored password is not valid hexadecimal"))?;
        if envelope.len() < MIN_ENVELOPE_LEN {
            return Err(Error::internal("stored password envelope is truncated"));
        }
        if envelope[0] != FORMAT_VERSION {
            return Err(Error::internal(
                "stored password envelope has an unknown version",
            ));
        }
        Ok(())
    }
}

/// Derives the 32-byte AEAD key for `secret` and `salt`.
///
/// The derivation is deterministic: the same inputs always produce the same
/// key. It is documented in the module-level docs.
pub fn derive_key(secret: &[u8], salt: &[u8]) -> Result<[u8; 32]> {
    derive_key_with(secret, salt, PBKDF2_ITERATIONS)
}

fn derive_key_with(secret: &[u8], salt: &[u8], iterations: u32) -> Result<[u8; 32]> {
    if secret.is_empty() {
        return Err(Error::internal("profile cipher secret must not be empty"));
    }
    let mut stretched = rusty_crypto::pbkdf2_hmac_sha256(secret, salt, iterations, 32)
        .map_err(|error| crypto_error("key stretching", error))?;
    let expanded = rusty_crypto::hkdf_sha256(&[], &stretched, HKDF_INFO, 32)
        .map_err(|error| crypto_error("key expansion", error))?;
    rusty_crypto::zeroize(&mut stretched);
    let mut key = [0u8; 32];
    key.copy_from_slice(&expanded);
    Ok(key)
}

fn crypto_error(context: &str, error: CryptoError) -> Error {
    Error::internal(format!("profile cipher {context} failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cipher(secret: &[u8]) -> AeadCipher {
        AeadCipher::for_tests(secret)
    }

    fn envelope(cipher: &AeadCipher, text: &str) -> Vec<u8> {
        hex::decode(&cipher.seal(text).expect("seal")).expect("hex")
    }

    fn open_raw(cipher: &AeadCipher, raw: &[u8]) -> Result<String> {
        cipher.open(&hex::encode(raw))
    }

    #[test]
    fn aead_roundtrip_and_envelope_layout() {
        let cipher = cipher(b"operator secret");
        let sealed = cipher.seal("hunter2").expect("seal");
        let raw = hex::decode(&sealed).expect("hex");
        assert_eq!(raw[0], FORMAT_VERSION);
        assert_eq!(raw.len(), MIN_ENVELOPE_LEN + "hunter2".len());
        assert_eq!(cipher.open(&sealed).expect("open"), "hunter2");
    }

    #[test]
    fn tampered_tag_is_rejected() {
        let cipher = cipher(b"operator secret");
        let mut raw = envelope(&cipher, "hunter2");
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        assert!(open_raw(&cipher, &raw).is_err());
    }

    #[test]
    fn tampered_nonce_is_rejected() {
        let cipher = cipher(b"operator secret");
        let mut raw = envelope(&cipher, "hunter2");
        raw[1 + SALT_LEN] ^= 0xff;
        assert!(open_raw(&cipher, &raw).is_err());
    }

    #[test]
    fn tampered_salt_is_rejected() {
        let cipher = cipher(b"operator secret");
        let mut raw = envelope(&cipher, "hunter2");
        raw[1] ^= 0xff;
        assert!(open_raw(&cipher, &raw).is_err());
    }

    #[test]
    fn truncated_envelope_is_rejected() {
        let cipher = cipher(b"operator secret");
        let raw = envelope(&cipher, "hunter2");
        assert!(open_raw(&cipher, &raw[..MIN_ENVELOPE_LEN - 1]).is_err());
        assert!(cipher.open("not hex").is_err());
    }

    #[test]
    fn unknown_version_is_rejected() {
        let cipher = cipher(b"operator secret");
        let mut raw = envelope(&cipher, "hunter2");
        raw[0] = 2;
        assert!(open_raw(&cipher, &raw).is_err());
    }

    #[test]
    fn wrong_secret_fails_cleanly() {
        let sealed = cipher(b"secret one").seal("hunter2").expect("seal");
        let error = cipher(b"secret two").open(&sealed).expect_err("must fail");
        assert_eq!(error.status(), 500);
        assert!(error.message().contains("authenticated"));
    }

    #[test]
    fn derivation_is_deterministic_and_salted() {
        let salt = b"0123456789abcdef";
        let first = derive_key_with(b"operator secret", salt, 64).expect("derive");
        let second = derive_key_with(b"operator secret", salt, 64).expect("derive");
        let other_salt =
            derive_key_with(b"operator secret", b"fedcba9876543210", 64).expect("derive");
        let other_secret = derive_key_with(b"different", salt, 64).expect("derive");
        assert_eq!(first, second);
        assert_ne!(first, other_salt);
        assert_ne!(first, other_secret);
    }

    #[test]
    fn seals_are_unique_and_hide_plaintext() {
        let cipher = cipher(b"operator secret");
        let first = cipher.seal("hunter2").expect("seal");
        let second = cipher.seal("hunter2").expect("seal");
        assert_ne!(first, second);
        assert!(!first.contains("hunter2"));
        assert!(
            !hex::decode(&first)
                .unwrap()
                .windows(7)
                .any(|w| w == b"hunter2")
        );
    }

    #[test]
    fn empty_secret_is_rejected() {
        assert!(AeadCipher::new(b"").is_err());
        assert!(derive_key(b"", b"salt").is_err());
    }

    #[test]
    fn debug_redacts_the_secret() {
        let cipher = cipher(b"top-secret-value");
        let debug = format!("{cipher:?}");
        assert!(!debug.contains("top-secret-value"));
        assert!(debug.contains("redacted"));
    }
}
