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
//!   [`EncryptedExtensions`], [`CertificateMessage`],
//!   [`CertificateVerify`], [`Finished`]).
//! - The record layer with ChaCha20-Poly1305 ([`RecordKeys`]).
//! - Client and server state machines over any [`std::io::Read`] +
//!   [`std::io::Write`] stream ([`TlsAcceptor`], [`TlsConnector`],
//!   [`TlsStream`]).
//!
//! The only cipher suite is `TLS_CHACHA20_POLY1305_SHA256` and the only key
//! exchange group is `x25519`, matching what this project's PostgreSQL
//! endpoints negotiate.
//!
//! # Authentication
//!
//! Certificate verification is unsupported. Servers may use an
//! [`AnonymousIdentity`], which still performs the key exchange, key schedule
//! and Finished exchange but sends no certificate. Clients that are given
//! certificate authority material, and clients that receive a certificate
//! from the server, fail with [`TlsError::Unsupported`]. Anonymous mode gives
//! confidentiality and integrity against passive observers, but it does not
//! authenticate the server, so it must only be used over a channel that is
//! already trusted.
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

mod error;
mod field;
mod handshake;
mod identity;
mod keyschedule;
mod record;
mod stream;
mod x25519;

pub use error::TlsError;
pub use handshake::{
    ALPN_POSTGRESQL, CHACHA20_POLY1305_SHA256, CertificateEntry, CertificateMessage,
    CertificateVerify, ClientHello, ECDSA_P256_SHA256, ED25519_SIGNATURE, EncryptedExtensions,
    Finished, KeyShareEntry, ServerHello, TLS13_VERSION, X25519_GROUP,
};
pub use identity::{AnonymousIdentity, CertificateKey, ServerIdentity};
pub use keyschedule::{
    ApplicationSecrets, HASH_LEN, HandshakeSecrets, IV_LEN, KEY_LEN, KeySchedule, TrafficSecret,
    derive_secret, finished_verify_data, hkdf_expand_label, verify_finished,
};
pub use record::{ContentType, MAX_CIPHERTEXT_LEN, MAX_PLAINTEXT_LEN, RecordKeys, TAG_LEN};
pub use stream::{TlsAcceptor, TlsConnector, TlsStream};
pub use x25519::{BASE_POINT, X25519_LEN, is_all_zero, x25519, x25519_base};
