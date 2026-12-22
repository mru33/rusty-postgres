//! Identities presented by servers and expected by clients.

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
/// The material is kept in DER form. Certificate-based authentication is
/// unsupported: supplying this to [`crate::TlsAcceptor::accept`] returns
/// [`crate::TlsError::Unsupported`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CertificateKey {
    /// DER-encoded certificates, leaf first.
    pub certificate_chain: Vec<Vec<u8>>,
    /// DER-encoded PKCS#8 private key.
    pub private_key: Vec<u8>,
}

impl CertificateKey {
    /// Build a certificate identity from a DER chain and private key.
    pub fn new(certificate_chain: Vec<Vec<u8>>, private_key: Vec<u8>) -> Self {
        Self {
            certificate_chain,
            private_key,
        }
    }
}

/// The identity a server presents during the handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerIdentity {
    /// No authentication; see [`AnonymousIdentity`].
    Anonymous(AnonymousIdentity),
    /// Certificate-based authentication, which is unsupported.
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
}
