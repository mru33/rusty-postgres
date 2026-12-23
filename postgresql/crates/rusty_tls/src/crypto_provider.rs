//! Cipher-suite abstraction for the record layer.

use rusty_crypto::{AesGcm, ChaCha20Poly1305};

use crate::error::TlsError;
use crate::handshake::{CHACHA20_POLY1305_SHA256, TLS_AES_128_GCM_SHA256, TLS_AES_256_GCM_SHA384};

/// A cipher suite implementation used by [`crate::RecordKeys`].
///
/// The trait keeps the record layer independent of a concrete AEAD. Two
/// providers ship with this crate: ChaCha20-Poly1305, which is available, and
/// an AES-128-GCM provider whose AEAD operations report
/// [`TlsError::Unsupported`] because `rusty_crypto` does not export an AES-GCM
/// implementation.
pub trait CryptoProvider: Send + Sync {
    /// The TLS cipher suite code point, for example
    /// [`CHACHA20_POLY1305_SHA256`].
    fn cipher_suite(&self) -> u16;

    /// Length in bytes of a traffic key for this suite.
    fn key_len(&self) -> usize;

    /// Length in bytes of a record IV for this suite.
    fn iv_len(&self) -> usize;

    /// Whether the AEAD operations can actually run.
    fn is_available(&self) -> bool;

    /// Whether the TLS handshake key schedule can use this suite.
    ///
    /// The record layer only needs the AEAD, but a TLS 1.3 handshake also
    /// needs the suite's hash for the transcript, HKDF and Finished. Suites
    /// whose hash is not provided override this to return false.
    fn supports_handshake(&self) -> bool {
        true
    }

    /// Encrypt `plaintext` with `key`, `nonce` and associated data `aad`,
    /// returning ciphertext followed by the authentication tag.
    fn seal(
        &self,
        key: &[u8],
        nonce: &[u8],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, TlsError>;

    /// Authenticate and decrypt `ciphertext` (including its tag).
    fn open(
        &self,
        key: &[u8],
        nonce: &[u8],
        aad: &[u8],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, TlsError>;
}

/// ChaCha20-Poly1305 with SHA-256, the default suite.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChaCha20Poly1305Provider;

impl CryptoProvider for ChaCha20Poly1305Provider {
    fn cipher_suite(&self) -> u16 {
        CHACHA20_POLY1305_SHA256
    }

    fn key_len(&self) -> usize {
        32
    }

    fn iv_len(&self) -> usize {
        12
    }

    fn is_available(&self) -> bool {
        true
    }

    fn seal(
        &self,
        key: &[u8],
        nonce: &[u8],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, TlsError> {
        Ok(ChaCha20Poly1305::new(key)?.encrypt(nonce, aad, plaintext)?)
    }

    fn open(
        &self,
        key: &[u8],
        nonce: &[u8],
        aad: &[u8],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, TlsError> {
        Ok(ChaCha20Poly1305::new(key)?.decrypt(nonce, aad, ciphertext)?)
    }
}

/// AES-128-GCM with SHA-256.
#[derive(Clone, Copy, Debug, Default)]
pub struct Aes128GcmProvider;

impl CryptoProvider for Aes128GcmProvider {
    fn cipher_suite(&self) -> u16 {
        TLS_AES_128_GCM_SHA256
    }

    fn key_len(&self) -> usize {
        16
    }

    fn iv_len(&self) -> usize {
        12
    }

    fn is_available(&self) -> bool {
        true
    }

    fn seal(
        &self,
        key: &[u8],
        nonce: &[u8],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, TlsError> {
        Ok(AesGcm::new(key)?.encrypt(nonce, aad, plaintext)?)
    }

    fn open(
        &self,
        key: &[u8],
        nonce: &[u8],
        aad: &[u8],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, TlsError> {
        Ok(AesGcm::new(key)?.decrypt(nonce, aad, ciphertext)?)
    }
}

/// AES-256-GCM with SHA-384.
///
/// The AEAD is available for the record layer, but the TLS 1.3 key schedule
/// for this suite needs SHA-384, which this implementation does not provide.
/// [`CryptoProvider::supports_handshake`] is therefore false and the suite is
/// never selected during negotiation.
#[derive(Clone, Copy, Debug, Default)]
pub struct Aes256GcmProvider;

impl CryptoProvider for Aes256GcmProvider {
    fn cipher_suite(&self) -> u16 {
        TLS_AES_256_GCM_SHA384
    }

    fn key_len(&self) -> usize {
        32
    }

    fn iv_len(&self) -> usize {
        12
    }

    fn is_available(&self) -> bool {
        true
    }

    fn supports_handshake(&self) -> bool {
        false
    }

    fn seal(
        &self,
        key: &[u8],
        nonce: &[u8],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, TlsError> {
        Ok(AesGcm::new(key)?.encrypt(nonce, aad, plaintext)?)
    }

    fn open(
        &self,
        key: &[u8],
        nonce: &[u8],
        aad: &[u8],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, TlsError> {
        Ok(AesGcm::new(key)?.decrypt(nonce, aad, ciphertext)?)
    }
}

/// The ChaCha20-Poly1305 provider instance.
pub static CHACHA20_POLY1305_PROVIDER: ChaCha20Poly1305Provider = ChaCha20Poly1305Provider;
/// The AES-128-GCM provider instance.
pub static AES_128_GCM_PROVIDER: Aes128GcmProvider = Aes128GcmProvider;
/// The AES-256-GCM provider instance.
pub static AES_256_GCM_PROVIDER: Aes256GcmProvider = Aes256GcmProvider;

/// The default cipher provider, ChaCha20-Poly1305.
pub fn default_provider() -> &'static dyn CryptoProvider {
    &CHACHA20_POLY1305_PROVIDER
}

/// Look up a provider by cipher suite code point.
pub fn provider_for_suite(suite: u16) -> Option<&'static dyn CryptoProvider> {
    match suite {
        CHACHA20_POLY1305_SHA256 => Some(&CHACHA20_POLY1305_PROVIDER),
        TLS_AES_128_GCM_SHA256 => Some(&AES_128_GCM_PROVIDER),
        TLS_AES_256_GCM_SHA384 => Some(&AES_256_GCM_PROVIDER),
        _ => None,
    }
}

/// Choose a suite the client offered.
///
/// Preference order is ChaCha20-Poly1305, AES-128-GCM, then AES-256-GCM.
/// Only suites whose handshake hash is provided are eligible, so AES-256-GCM
/// is skipped until a SHA-384 key schedule exists.
pub(crate) fn select_cipher_suite(
    offered: &[u16],
) -> Result<&'static dyn CryptoProvider, TlsError> {
    for provider in [
        &CHACHA20_POLY1305_PROVIDER as &dyn CryptoProvider,
        &AES_128_GCM_PROVIDER as &dyn CryptoProvider,
        &AES_256_GCM_PROVIDER as &dyn CryptoProvider,
    ] {
        if provider.is_available()
            && provider.supports_handshake()
            && offered.contains(&provider.cipher_suite())
        {
            return Ok(provider);
        }
    }
    Err(TlsError::Alert(40))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_chacha_when_offered() {
        assert_eq!(
            select_cipher_suite(&[TLS_AES_128_GCM_SHA256, CHACHA20_POLY1305_SHA256])
                .unwrap()
                .cipher_suite(),
            CHACHA20_POLY1305_SHA256
        );
    }

    #[test]
    fn selects_aes128_when_chacha_is_absent() {
        assert_eq!(
            select_cipher_suite(&[TLS_AES_128_GCM_SHA256])
                .unwrap()
                .cipher_suite(),
            TLS_AES_128_GCM_SHA256
        );
    }

    #[test]
    fn rejects_unsupported_or_unknown_suites() {
        assert!(matches!(
            select_cipher_suite(&[TLS_AES_256_GCM_SHA384]),
            Err(TlsError::Alert(40))
        ));
        assert!(matches!(
            select_cipher_suite(&[0x1234]),
            Err(TlsError::Alert(40))
        ));
    }

    #[test]
    fn aes_gcm_providers_roundtrip() {
        for provider in [
            &AES_128_GCM_PROVIDER as &dyn CryptoProvider,
            &AES_256_GCM_PROVIDER as &dyn CryptoProvider,
        ] {
            let key = vec![7u8; provider.key_len()];
            let nonce = [3u8; 12];
            let sealed = provider
                .seal(&key, &nonce, b"aad", b"plaintext")
                .expect("seal");
            assert_eq!(
                provider.open(&key, &nonce, b"aad", &sealed).expect("open"),
                b"plaintext"
            );
            assert!(provider.open(&key, &nonce, b"other", &sealed).is_err());
        }
        assert!(AES_256_GCM_PROVIDER.is_available());
        assert!(!AES_256_GCM_PROVIDER.supports_handshake());
    }
}
