//! Cipher-suite abstraction for the record layer.

use rusty_crypto::ChaCha20Poly1305;

use crate::error::TlsError;
use crate::handshake::{CHACHA20_POLY1305_SHA256, TLS_AES_128_GCM_SHA256};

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
///
/// The suite is part of the negotiation table, but `rusty_crypto` does not
/// provide AES-GCM, so [`CryptoProvider::is_available`] is false and the AEAD
/// methods return [`TlsError::Unsupported`]. A future backend only needs to
/// implement this trait.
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
        false
    }

    fn seal(
        &self,
        _key: &[u8],
        _nonce: &[u8],
        _aad: &[u8],
        _plaintext: &[u8],
    ) -> Result<Vec<u8>, TlsError> {
        Err(TlsError::Unsupported("AES-128-GCM backend".into()))
    }

    fn open(
        &self,
        _key: &[u8],
        _nonce: &[u8],
        _aad: &[u8],
        _ciphertext: &[u8],
    ) -> Result<Vec<u8>, TlsError> {
        Err(TlsError::Unsupported("AES-128-GCM backend".into()))
    }
}

/// The ChaCha20-Poly1305 provider instance.
pub static CHACHA20_POLY1305_PROVIDER: ChaCha20Poly1305Provider = ChaCha20Poly1305Provider;
/// The AES-128-GCM provider instance.
pub static AES_128_GCM_PROVIDER: Aes128GcmProvider = Aes128GcmProvider;

/// The default cipher provider, ChaCha20-Poly1305.
pub fn default_provider() -> &'static dyn CryptoProvider {
    &CHACHA20_POLY1305_PROVIDER
}

/// Look up a provider by cipher suite code point.
pub fn provider_for_suite(suite: u16) -> Option<&'static dyn CryptoProvider> {
    match suite {
        CHACHA20_POLY1305_SHA256 => Some(&CHACHA20_POLY1305_PROVIDER),
        TLS_AES_128_GCM_SHA256 => Some(&AES_128_GCM_PROVIDER),
        _ => None,
    }
}

/// Choose the first available suite the client offered.
pub(crate) fn select_cipher_suite(
    offered: &[u16],
) -> Result<&'static dyn CryptoProvider, TlsError> {
    for provider in [
        &CHACHA20_POLY1305_PROVIDER as &dyn CryptoProvider,
        &AES_128_GCM_PROVIDER as &dyn CryptoProvider,
    ] {
        if provider.is_available() && offered.contains(&provider.cipher_suite()) {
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
    fn rejects_unavailable_or_unknown_suites() {
        assert!(matches!(
            select_cipher_suite(&[TLS_AES_128_GCM_SHA256]),
            Err(TlsError::Alert(40))
        ));
        assert!(matches!(
            select_cipher_suite(&[0x1234]),
            Err(TlsError::Alert(40))
        ));
    }

    #[test]
    fn aes_provider_is_a_documented_placeholder() {
        assert!(!AES_128_GCM_PROVIDER.is_available());
        assert_eq!(AES_128_GCM_PROVIDER.key_len(), 16);
        assert!(matches!(
            AES_128_GCM_PROVIDER.seal(&[0; 16], &[0; 12], &[], b"x"),
            Err(TlsError::Unsupported(_))
        ));
    }
}
