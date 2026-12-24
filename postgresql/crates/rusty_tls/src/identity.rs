//! Identities presented by servers and expected by clients.

use std::fmt;

use rusty_crypto::{pem_decode, zeroize};

use crate::certificate::pem_blocks;
use crate::error::TlsError;
use crate::private_key::PrivateKey;

/// Marker for peers that intentionally skip authentication.
///
/// Anonymous mode still performs the X25519 key exchange, the full key
/// schedule and the Finished exchange, but no Certificate or
/// CertificateVerify message is sent. It provides confidentiality and
/// integrity against a passive observer, but it does not authenticate the
/// server: a client must only use it on a channel it already trusts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnonymousIdentity;

/// A certificate chain and the matching private key.
///
/// The chain is kept as DER certificates (leaf first) and the private key as a
/// DER-encoded PKCS#8 object. Use [`CertificateKey::from_pem`] to load PEM
/// input.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CertificateKey {
    /// DER-encoded certificates, leaf first.
    pub certificate_chain: Vec<Vec<u8>>,
    /// DER-encoded PKCS#8 private key.
    pub private_key: Vec<u8>,
}

impl fmt::Debug for CertificateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CertificateKey")
            .field("certificate_chain", &self.certificate_chain)
            .field("private_key", &"<redacted>")
            .finish()
    }
}

impl Drop for CertificateKey {
    fn drop(&mut self) {
        zeroize(&mut self.private_key);
    }
}

impl CertificateKey {
    /// Build a certificate identity from a DER chain and private key.
    pub fn new(certificate_chain: Vec<Vec<u8>>, private_key: Vec<u8>) -> Self {
        Self {
            certificate_chain,
            private_key,
        }
    }

    /// Build a certificate identity from PEM text.
    ///
    /// The chain may contain the leaf and any intermediates, leaf first. The
    /// private key must be an unencrypted PKCS#8 block for Ed25519 or ECDSA
    /// P-256.
    pub fn from_pem(certificate_chain_pem: &str, private_key_pem: &str) -> Result<Self, TlsError> {
        let mut certificate_chain = Vec::new();
        for block in pem_blocks(certificate_chain_pem) {
            certificate_chain.push(pem_decode(&block)?);
        }
        if certificate_chain.is_empty() {
            return Err(TlsError::Unsupported(
                "certificate chain contains no certificates".into(),
            ));
        }
        let private_key = pem_decode(private_key_pem)?;
        if !private_key_pem
            .lines()
            .any(|line| line.trim() == "-----BEGIN PRIVATE KEY-----")
        {
            return Err(TlsError::Unsupported(
                "private key must be PKCS#8 PEM".into(),
            ));
        }
        PrivateKey::parse_pkcs8_der(&private_key)?;
        Ok(Self {
            certificate_chain,
            private_key,
        })
    }
}

/// The identity a server presents during the handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerIdentity {
    /// No authentication; see [`AnonymousIdentity`].
    Anonymous(AnonymousIdentity),
    /// Certificate-based authentication with Ed25519 or ECDSA P-256.
    Certificate(CertificateKey),
}

impl Default for ServerIdentity {
    fn default() -> Self {
        Self::Anonymous(AnonymousIdentity)
    }
}

impl ServerIdentity {
    /// Whether this identity is anonymous.
    pub fn is_anonymous(&self) -> bool {
        matches!(self, Self::Anonymous(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_identity_is_anonymous() {
        assert!(ServerIdentity::default().is_anonymous());
    }

    #[test]
    fn certificate_identity_is_not_anonymous() {
        let identity = ServerIdentity::Certificate(CertificateKey::new(
            vec![vec![0x30, 0x00]],
            vec![0x30, 0x00],
        ));
        assert!(!identity.is_anonymous());
    }

    #[test]
    fn certificate_key_debug_redacts_the_private_key() {
        let key = CertificateKey::new(vec![vec![0x30, 0x00]], vec![0xde, 0xad, 0xbe, 0xef]);
        let rendered = format!("{key:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("222"));
    }
}
