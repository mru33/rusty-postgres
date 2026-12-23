//! TLS 1.3 (RFC 8446) for Rusty PostgreSQL.
//!
//! This crate implements the parts of TLS 1.3 that PostgreSQL needs for
//! encrypted client/server connections, using only the standard library and
//! [`rusty_crypto`]:
//!
//! - X25519 key exchange with field arithmetic over `2^255 - 19`
//!   ([`x25519`], [`x25519_base`]).
//! - The TLS 1.3 key schedule with HKDF-SHA-256 ([`KeySchedule`],
//!   [`hkdf_expand_label`], [`derive_secret`]).
//! - Handshake messages ([`ClientHello`], [`ServerHello`],
//!   [`EncryptedExtensions`], [`CertificateRequest`], [`CertificateMessage`],
//!   [`CertificateVerify`], [`KeyUpdate`], [`NewSessionTicket`], [`Finished`]).
//! - The record layer with ChaCha20-Poly1305 or AES-GCM ([`RecordKeys`],
//!   [`CryptoProvider`]).
//! - Client and server state machines over any [`std::io::Read`] +
//!   [`std::io::Write`] stream ([`TlsAcceptor`], [`TlsConnector`],
//!   [`TlsStream`]), including HelloRetryRequest, mutual authentication and
//!   PSK resumption.
//!
//! The cipher suites are `TLS_CHACHA20_POLY1305_SHA256` (the default),
//! `TLS_AES_128_GCM_SHA256` and `TLS_AES_256_GCM_SHA384`, negotiated in that
//! preference order. The first two use SHA-256 for the transcript and key
//! schedule; AES-256-GCM uses SHA-384. The only key exchange group is
//! `x25519`.
//!
//! # Authentication
//!
//! Servers authenticate with a certificate chain and an Ed25519 or ECDSA
//! P-256 private key ([`CertificateKey`]). Clients verify the chain against a
//! PEM CA bundle, check the certificate validity window and match the
//! requested server name against subjectAltName DNS entries
//! ([`TlsConnector::connect`], [`TlsConnector::connect_at`]).
//!
//! A server configured with a client CA sends a [`CertificateRequest`], and
//! the client answers with its own Certificate and CertificateVerify. Sessions
//! can be resumed through a [`SessionCache`] using the tickets issued in
//! [`NewSessionTicket`] messages, and either side can rotate keys with
//! [`TlsStream::key_update`].
//!
//! CertificateVerify signatures always use Ed25519 or ECDSA P-256 with
//! SHA-256, independently of the cipher suite's transcript hash (SHA-256 or
//! SHA-384).
//!
//! [`AnonymousIdentity`] remains available for in-memory tests and other
//! already-trusted channels. It performs the key exchange, key schedule and
//! Finished exchange without sending a certificate, so it provides
//! confidentiality and integrity but no authentication.
//!
//! # Example
//!
//! The handshake needs a bidirectional stream, so this example is limited to
//! constructing an identity:
//!
//! ```
//! use rusty_tls::{AnonymousIdentity, ServerIdentity};
//! let identity = ServerIdentity::Anonymous(AnonymousIdentity);
//! assert!(identity.is_anonymous());
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod certificate;
mod crypto_provider;
mod error;
mod field;
mod handshake;
mod hash;
mod identity;
mod keyschedule;
mod private_key;
mod record;
mod session;
mod stream;
#[cfg(test)]
mod test_support;
mod x25519;

pub use crypto_provider::{
    AES_128_GCM_PROVIDER, AES_256_GCM_PROVIDER, Aes128GcmProvider, Aes256GcmProvider,
    CHACHA20_POLY1305_PROVIDER, ChaCha20Poly1305Provider, CryptoProvider, default_provider,
    provider_for_suite,
};
pub use error::TlsError;
pub use handshake::{
    ALPN_POSTGRESQL, CHACHA20_POLY1305_SHA256, CertificateEntry, CertificateMessage,
    CertificateRequest, CertificateVerify, ClientHello, ECDSA_P256_SHA256, ED25519_SIGNATURE,
    EncryptedExtensions, Finished, KeyShareEntry, KeyUpdate, NewSessionTicket, PskIdentity,
    RSA_PKCS1_SHA256, RSA_PSS_RSAE_SHA256, ServerHello, TLS_AES_128_GCM_SHA256,
    TLS_AES_256_GCM_SHA384, TLS13_VERSION, X25519_GROUP,
};
pub use hash::{HashProvider, SHA256_PROVIDER, SHA384_PROVIDER, Sha256Provider, Sha384Provider};
pub use identity::{AnonymousIdentity, CertificateKey, ServerIdentity};
pub use keyschedule::{
    ApplicationSecrets, HASH_LEN, HandshakeSecrets, IV_LEN, KEY_LEN, KeySchedule, TrafficSecret,
    derive_secret, finished_verify_data, hkdf_expand_label, verify_finished,
};
pub use record::{ContentType, MAX_CIPHERTEXT_LEN, MAX_PLAINTEXT_LEN, RecordKeys, TAG_LEN};
pub use session::{MemorySessionCache, Session, SessionCache};
pub use stream::{ClientConfig, PskMode, ServerConfig, TlsAcceptor, TlsConnector, TlsStream};
pub use x25519::{BASE_POINT, X25519_LEN, is_all_zero, x25519, x25519_base};
