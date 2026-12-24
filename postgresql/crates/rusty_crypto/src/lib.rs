//! Shared cryptography for Rusty PostgreSQL.
//!
//! This crate is the single home for cryptographic primitives used across the
//! project. It is deliberately small and auditable: no dependencies, no
//! `unsafe`, and only the Rust standard library.
//!
//! # Contents
//!
//! - Hashes: [`Sha256`], [`Sha512`], [`Sha384`], [`Sha512_256`],
//!   [`Sha512_224`], and the legacy [`Sha1`] and [`Md5`], all with streaming
//!   state APIs.
//! - AEAD: [`ChaCha20Poly1305`], [`XChaCha20Poly1305`] and [`AesGcm`], with
//!   [`ChaCha20`], [`poly1305`] and [`Aes`] available separately.
//! - Block modes: AES in CBC, CTR, CFB128 and OFB, plus [`aes_cmac`] and the
//!   [`Blowfish`] cipher.
//! - Password hashing: [`argon2id_hash`]/[`argon2id_verify`] (RFC 9106),
//!   [`bcrypt_hash`]/[`bcrypt_verify`], [`scrypt_hash`]/[`scrypt_verify`], and
//!   the [`PasswordHash`] dispatcher, with [`blake2b`] underneath Argon2id.
//! - MAC and KDF: [`hmac_sha256`], [`hmac_sha384`], [`hmac_sha512`],
//!   [`hmac_sha1`], [`pbkdf2_hmac_sha256`], [`pbkdf2_hmac_sha1`],
//!   [`hkdf_sha256`], [`hkdf_sha384`], [`hkdf_sha512`].
//! - Utilities: [`base64_encode`]/[`base64_decode`], [`hex_encode`]/
//!   [`hex_decode`], [`ct_eq`], [`random_bytes`], [`zeroize`].
//! - SCRAM-SHA-256: [`ScramClient`], [`ScramServer`], [`saslprep`],
//!   [`scram_sha256_verifier`] and the PostgreSQL verifier format.
//! - Signatures: [`ed25519_sign`]/[`ed25519_verify`] (RFC 8032) and
//!   [`ecdsa_p256_sign`]/[`ecdsa_p256_verify`] with RFC 6979 nonces.
//! - Certificates: [`DerReader`], [`parse_certificate`], [`pem_decode`] and
//!   [`Certificate::verify_self_signature`].
//!
//! # Security notes
//!
//! - MD5 is legacy and must not be used for new security-sensitive work; see
//!   the [`Md5`] documentation. The same applies to [`Sha1`].
//! - The implementations aim to avoid secret-dependent branches and table
//!   lookups, but this crate has not been independently audited and makes no
//!   formal side-channel guarantees.
//! - [`zeroize`] is best effort: it uses a fill plus [`std::hint::black_box`]
//!   because safe Rust cannot express `memset_s` semantics exactly.
//!
//! ```
//! use rusty_crypto::{base64_encode, hex_encode};
//! assert_eq!(base64_encode(b"hi"), "aGk=");
//! assert_eq!(hex_encode(&[0xde, 0xad]), "dead");
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod aead;
mod aes;
mod argon2;
mod bcrypt;
mod bigint;
mod blake2b;
mod blowfish;
mod chacha20;
mod cmac;
mod ct;
mod der;
mod ed25519;
mod encoding;
mod error;
mod gcm;
mod hmac;
mod kdf;
mod md5;
mod modes;
mod p256;
mod password;
mod poly1305;
mod random;
mod rsa;
mod scram;
mod scrypt;
mod sha1;
mod sha256;
mod sha512;
mod x509;
mod zeroize;

pub use aead::{ChaCha20Poly1305, XChaCha20Poly1305};
pub use aes::Aes;
pub use argon2::{Argon2Params, argon2id_hash, argon2id_raw, argon2id_verify};
pub use bcrypt::{bcrypt_hash, bcrypt_verify};
pub use blake2b::{blake2b, blake2b512};
pub use blowfish::Blowfish;
pub use chacha20::{ChaCha20, chacha20_block, chacha20_xor, chacha20_xor_in_place, hchacha20};
pub use cmac::aes_cmac;
pub use ct::ct_eq;
pub use der::{DerReader, DerValue, der_sequence, der_tlv};
pub use ed25519::{ed25519_public_key, ed25519_sign, ed25519_verify};
pub use encoding::{base64_decode, base64_encode, hex_decode, hex_encode};
pub use error::CryptoError;
pub use gcm::AesGcm;
pub use hmac::{hmac_sha1, hmac_sha256, hmac_sha384, hmac_sha512};
pub use kdf::{
    hkdf_sha256, hkdf_sha256_expand, hkdf_sha256_extract, hkdf_sha384, hkdf_sha384_expand,
    hkdf_sha384_extract, hkdf_sha512, hkdf_sha512_expand, hkdf_sha512_extract, pbkdf2_hmac_sha1,
    pbkdf2_hmac_sha256,
};
pub use md5::Md5;
pub use modes::{
    Padding, aes_cbc_decrypt, aes_cbc_encrypt, aes_cfb128_decrypt, aes_cfb128_encrypt, aes_ctr,
    aes_ofb,
};
pub use p256::{ecdsa_p256_public_key, ecdsa_p256_sign, ecdsa_p256_verify};
pub use password::PasswordHash;
pub use poly1305::poly1305;
pub use random::{random_array, random_bytes};
pub use rsa::{RsaHash, RsaPublicKey};
pub use scram::{
    ScramClient, ScramKeys, ScramServer, parse_scram_sha256_verifier, prepared_password, saslprep,
    scram_sha256_client, scram_sha256_keys, scram_sha256_server, scram_sha256_verifier,
    tls_server_end_point, validate_nonce,
};
pub use scrypt::{scrypt, scrypt_hash, scrypt_verify};
pub use sha1::Sha1;
pub use sha256::Sha256;
pub use sha512::{Sha384, Sha512, Sha512_224, Sha512_256};
pub use x509::{
    Certificate, KeyAlgorithm, Rdn, SelfSignedCertificate, generate_self_signed_certificate,
    oid_to_string, parse_certificate, parse_certificate_pem, pem_decode, pem_encode, rdn_value,
    self_signed_certificate,
};
pub use zeroize::zeroize;
