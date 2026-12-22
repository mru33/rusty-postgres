//! Password verification behind a trait, with PBKDF2-HMAC-SHA256 and
//! constant-time comparison from [`rusty_crypto`].
//!
//! Hashes use the encoded form `pbkdf2_sha256$<iterations>$<salt-hex>$<hash-hex>`.
//! The format is versioned so existing hashes keep verifying.

use crate::hex;

/// Default PBKDF2 iteration count.
pub const DEFAULT_ITERATIONS: u32 = 100_000;

/// Verifies a plaintext password against an encoded hash.
pub trait PasswordVerifier: Send + Sync {
    /// Returns `true` only when `password` matches `encoded`.
    fn verify(&self, password: &str, encoded: &str) -> bool;
}

/// PBKDF2-HMAC-SHA256 password verifier.
#[derive(Debug, Clone)]
pub struct Pbkdf2Verifier {
    iterations: u32,
}

impl Pbkdf2Verifier {
    /// Creates a verifier that accepts hashes with at least `iterations`
    /// rounds. The iteration count actually used is read from the hash.
    pub fn new(iterations: u32) -> Self {
        Self {
            iterations: iterations.max(1),
        }
    }

    /// The minimum iteration count this verifier accepts.
    pub fn iterations(&self) -> u32 {
        self.iterations
    }

    /// Hashes `password` with `salt` and returns the encoded representation.
    pub fn hash(&self, password: &str, salt: &[u8]) -> String {
        let mut out = [0u8; 32];
        pbkdf2_hmac_sha256(password.as_bytes(), salt, self.iterations, &mut out);
        format!(
            "pbkdf2_sha256${}${}${}",
            self.iterations,
            hex::encode(salt),
            hex::encode(&out)
        )
    }
}

impl Default for Pbkdf2Verifier {
    fn default() -> Self {
        Self::new(DEFAULT_ITERATIONS)
    }
}

impl PasswordVerifier for Pbkdf2Verifier {
    fn verify(&self, password: &str, encoded: &str) -> bool {
        let mut parts = encoded.split('$');
        if parts.next() != Some("pbkdf2_sha256") {
            return false;
        }
        let Ok(iterations) = parts.next().unwrap_or("").parse::<u32>() else {
            return false;
        };
        if iterations < self.iterations {
            return false;
        }
        let Some(salt) = parts.next().and_then(hex::decode) else {
            return false;
        };
        let Some(expected) = parts.next().and_then(hex::decode) else {
            return false;
        };
        if parts.next().is_some() || expected.len() != 32 {
            return false;
        }
        let mut actual = [0u8; 32];
        pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations, &mut actual);
        constant_time_eq(&actual, &expected)
    }
}

/// Compares two byte slices without early exit.
///
/// Slices of different length return `false`; the comparison of equal-length
/// slices always touches every byte.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    rusty_crypto::ct_eq(left, right)
}

/// Computes SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    rusty_crypto::Sha256::digest(data)
}

/// Computes HMAC-SHA256 of `data` with `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    rusty_crypto::hmac_sha256(key, data)
}

/// Fills `output` with PBKDF2-HMAC-SHA256 derived bytes.
///
/// A zero iteration count or empty output leaves `output` untouched, matching
/// the historical behaviour of this helper.
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, output: &mut [u8]) {
    if iterations == 0 || output.is_empty() {
        return;
    }
    if let Ok(derived) = rusty_crypto::pbkdf2_hmac_sha256(password, salt, iterations, output.len())
    {
        output.copy_from_slice(&derived);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            hex::encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex::encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hmac_known_vector() {
        let key = [0x0b; 20];
        assert_eq!(
            hex::encode(&hmac_sha256(&key, b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn pbkdf2_known_vectors() {
        let mut out = [0u8; 32];
        pbkdf2_hmac_sha256(b"password", b"salt", 1, &mut out);
        assert_eq!(
            hex::encode(&out),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        pbkdf2_hmac_sha256(b"password", b"salt", 4096, &mut out);
        assert_eq!(
            hex::encode(&out),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );
    }

    #[test]
    fn constant_time_eq_behaviour() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrez"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn verifier_accepts_correct_password_and_rejects_others() {
        let verifier = Pbkdf2Verifier::new(1_000);
        let encoded = verifier.hash("correct horse", b"0123456789abcdef");
        assert!(verifier.verify("correct horse", &encoded));
        assert!(!verifier.verify("wrong horse", &encoded));
        assert!(!verifier.verify("correct horse", "not-a-hash"));
    }

    #[test]
    fn verifier_rejects_low_iteration_hashes() {
        let weak = Pbkdf2Verifier::new(10).hash("pw", b"salt");
        assert!(!Pbkdf2Verifier::new(100).verify("pw", &weak));
        assert!(Pbkdf2Verifier::new(10).verify("pw", &weak));
    }
}
