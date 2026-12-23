//! Hash and HKDF implementations used by the TLS key schedule.

use rusty_crypto::{
    Sha256, Sha384, hkdf_sha256_expand, hkdf_sha256_extract, hkdf_sha384_expand,
    hkdf_sha384_extract, hmac_sha256, hmac_sha384,
};

use crate::error::TlsError;

/// A hash function together with its HMAC and HKDF operations.
///
/// The TLS 1.3 key schedule is parameterized by the hash of the negotiated
/// cipher suite: SHA-256 for ChaCha20-Poly1305 and AES-128-GCM, SHA-384 for
/// AES-256-GCM.
pub trait HashProvider: Send + Sync {
    /// Digest length in bytes.
    fn hash_len(&self) -> usize;

    /// One-shot digest of `data`.
    fn digest(&self, data: &[u8]) -> Vec<u8>;

    /// HMAC of `data` under `key`.
    fn hmac(&self, key: &[u8], data: &[u8]) -> Vec<u8>;

    /// HKDF-Extract step (RFC 5869).
    fn hkdf_extract(&self, salt: &[u8], ikm: &[u8]) -> Vec<u8>;

    /// HKDF-Expand step (RFC 5869).
    fn hkdf_expand(&self, prk: &[u8], info: &[u8], length: usize) -> Result<Vec<u8>, TlsError>;
}

/// SHA-256 with HMAC-SHA-256 and HKDF-SHA-256.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sha256Provider;

impl HashProvider for Sha256Provider {
    fn hash_len(&self) -> usize {
        32
    }

    fn digest(&self, data: &[u8]) -> Vec<u8> {
        Sha256::digest(data).to_vec()
    }

    fn hmac(&self, key: &[u8], data: &[u8]) -> Vec<u8> {
        hmac_sha256(key, data).to_vec()
    }

    fn hkdf_extract(&self, salt: &[u8], ikm: &[u8]) -> Vec<u8> {
        hkdf_sha256_extract(salt, ikm).to_vec()
    }

    fn hkdf_expand(&self, prk: &[u8], info: &[u8], length: usize) -> Result<Vec<u8>, TlsError> {
        Ok(hkdf_sha256_expand(prk, info, length)?)
    }
}

/// SHA-384 with HMAC-SHA-384 and HKDF-SHA-384.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sha384Provider;

impl HashProvider for Sha384Provider {
    fn hash_len(&self) -> usize {
        48
    }

    fn digest(&self, data: &[u8]) -> Vec<u8> {
        Sha384::digest(data).to_vec()
    }

    fn hmac(&self, key: &[u8], data: &[u8]) -> Vec<u8> {
        hmac_sha384(key, data).to_vec()
    }

    fn hkdf_extract(&self, salt: &[u8], ikm: &[u8]) -> Vec<u8> {
        hkdf_sha384_extract(salt, ikm).to_vec()
    }

    fn hkdf_expand(&self, prk: &[u8], info: &[u8], length: usize) -> Result<Vec<u8>, TlsError> {
        Ok(hkdf_sha384_expand(prk, info, length)?)
    }
}

/// The SHA-256 provider instance.
pub static SHA256_PROVIDER: Sha256Provider = Sha256Provider;
/// The SHA-384 provider instance.
pub static SHA384_PROVIDER: Sha384Provider = Sha384Provider;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha384_known_answer() {
        // FIPS 180-4 example: SHA-384("abc").
        let expected = rusty_crypto::hex_decode(
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed\
             8086072ba1e7cc2358baeca134c825a7",
        )
        .expect("hex");
        assert_eq!(SHA384_PROVIDER.digest(b"abc"), expected);
        assert_eq!(SHA384_PROVIDER.hash_len(), 48);
    }

    #[test]
    fn sha256_known_answer() {
        let expected = rusty_crypto::hex_decode(
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )
        .expect("hex");
        assert_eq!(SHA256_PROVIDER.digest(b"abc"), expected);
        assert_eq!(SHA256_PROVIDER.hash_len(), 32);
    }

    #[test]
    fn hkdf_extract_matches_hmac() {
        for provider in [
            &SHA256_PROVIDER as &dyn HashProvider,
            &SHA384_PROVIDER as &dyn HashProvider,
        ] {
            let salt = [1u8; 16];
            let ikm = b"input key material";
            assert_eq!(provider.hkdf_extract(&salt, ikm), provider.hmac(&salt, ikm));
            let prk = provider.hkdf_extract(&salt, ikm);
            let out = provider.hkdf_expand(&prk, b"info", 42).expect("expand");
            assert_eq!(out.len(), 42);
        }
    }
}
