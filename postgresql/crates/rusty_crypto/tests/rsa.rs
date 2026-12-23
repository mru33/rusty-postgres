//! RSA PKCS#1 v1.5 and PSS verification against OpenSSL-generated vectors.

use rusty_crypto::{CryptoError, RsaHash, RsaPublicKey, der_sequence, der_tlv, hex_decode};

const MESSAGE: &[u8] = b"rusty rsa test message";

fn field<'a>(text: &'a str, name: &str) -> &'a str {
    text.lines()
        .find_map(|line| {
            line.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('='))
        })
        .unwrap_or_else(|| panic!("fixture is missing {name}"))
        .trim()
}

fn from_hex(text: &str) -> Vec<u8> {
    hex_decode(text).expect("fixture hex")
}

fn public_key(modulus_hex: &str) -> RsaPublicKey {
    let mut modulus = from_hex(modulus_hex);
    if modulus[0] & 0x80 != 0 {
        modulus.insert(0, 0);
    }
    // RSAPublicKey ::= SEQUENCE { modulus INTEGER, publicExponent INTEGER }
    let der = der_sequence(&[
        &der_tlv(0x02, &modulus),
        &der_tlv(0x02, &[0x01, 0x00, 0x01]),
    ]);
    RsaPublicKey::from_der(&der).expect("RSA public key")
}

#[test]
fn pkcs1_sha256_vector() {
    let fixture = include_str!("fixtures/vec2048.txt");
    let key = public_key(field(fixture, "MOD"));
    let signature = from_hex(field(fixture, "PKCS1"));
    key.verify_pkcs1(RsaHash::Sha256, MESSAGE, &signature)
        .expect("valid PKCS#1 signature");
    assert_eq!(key.exponent(), [0x01, 0x00, 0x01]);
}

#[test]
fn pss_sha256_vector() {
    let fixture = include_str!("fixtures/vec2048.txt");
    let key = public_key(field(fixture, "MOD"));
    let signature = from_hex(field(fixture, "PSS"));
    key.verify_pss(RsaHash::Sha256, MESSAGE, &signature)
        .expect("valid PSS signature");
}

#[test]
fn pkcs1_sha384_vector_with_4096_bit_modulus() {
    let fixture = include_str!("fixtures/vec4096.txt");
    let key = public_key(field(fixture, "MOD4096"));
    let signature = from_hex(field(fixture, "PKCS1_4096"));
    key.verify_pkcs1(RsaHash::Sha384, MESSAGE, &signature)
        .expect("valid 4096-bit PKCS#1 signature");
}

#[test]
fn tampered_signature_or_message_is_rejected() {
    let fixture = include_str!("fixtures/vec2048.txt");
    let key = public_key(field(fixture, "MOD"));
    let signature = from_hex(field(fixture, "PKCS1"));
    let mut tampered = signature.clone();
    tampered[10] ^= 0x01;
    assert_eq!(
        key.verify_pkcs1(RsaHash::Sha256, MESSAGE, &tampered),
        Err(CryptoError::AuthenticationFailed)
    );
    assert_eq!(
        key.verify_pkcs1(RsaHash::Sha256, b"other message", &signature),
        Err(CryptoError::AuthenticationFailed)
    );
    assert_eq!(
        key.verify_pkcs1(RsaHash::Sha512, MESSAGE, &signature),
        Err(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn pss_rejects_tampering_and_wrong_hash() {
    let fixture = include_str!("fixtures/vec2048.txt");
    let key = public_key(field(fixture, "MOD"));
    let signature = from_hex(field(fixture, "PSS"));
    let mut tampered = signature.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    assert_eq!(
        key.verify_pss(RsaHash::Sha256, MESSAGE, &tampered),
        Err(CryptoError::AuthenticationFailed)
    );
    assert_eq!(
        key.verify_pss(RsaHash::Sha384, MESSAGE, &signature),
        Err(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn malformed_public_operation_inputs_are_rejected() {
    let fixture = include_str!("fixtures/vec2048.txt");
    let key = public_key(field(fixture, "MOD"));
    let signature = from_hex(field(fixture, "PKCS1"));
    assert_eq!(
        key.verify_pkcs1(RsaHash::Sha256, MESSAGE, &signature[1..]),
        Err(CryptoError::InvalidLength)
    );
    // A representative at least as large as the modulus is out of range.
    let out_of_range = vec![0xff; signature.len()];
    assert!(matches!(
        key.verify_pkcs1(RsaHash::Sha256, MESSAGE, &out_of_range),
        Err(CryptoError::InvalidInput(_))
    ));
}
