//! Unified password-hash parsing and verification.

use crate::{CryptoError, argon2id_verify, bcrypt_verify, scrypt_verify};

/// A parsed password hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordHash {
    /// Argon2id, encoded as `$argon2id$...`.
    Argon2id(String),
    /// bcrypt, encoded as `$2b$...`.
    Bcrypt(String),
    /// scrypt, encoded as `$scrypt$ln=...,r=...,p=...$salt$tag`.
    Scrypt(String),
}

impl PasswordHash {
    /// Identify the scheme from the encoding's prefix.
    ///
    /// This checks the prefix only; [`Self::verify`] performs full validation
    /// of the encoding and its parameters.
    pub fn parse(encoded: &str) -> Result<Self, CryptoError> {
        if encoded.starts_with("$argon2id$") {
            Ok(Self::Argon2id(encoded.to_string()))
        } else if encoded.starts_with("$2b$") {
            Ok(Self::Bcrypt(encoded.to_string()))
        } else if encoded.starts_with("$scrypt$") {
            Ok(Self::Scrypt(encoded.to_string()))
        } else {
            Err(CryptoError::InvalidInput(
                "unsupported password hash format".into(),
            ))
        }
    }

    /// Verify `password` against this hash.
    ///
    /// Returns [`CryptoError::AuthenticationFailed`] on a mismatch and
    /// [`CryptoError::InvalidInput`] for malformed encodings.
    pub fn verify(&self, password: &[u8]) -> Result<(), CryptoError> {
        match self {
            Self::Argon2id(encoded) => argon2id_verify(encoded, password),
            Self::Bcrypt(encoded) => bcrypt_verify(encoded, password),
            Self::Scrypt(encoded) => scrypt_verify(encoded, password),
        }
    }
}
