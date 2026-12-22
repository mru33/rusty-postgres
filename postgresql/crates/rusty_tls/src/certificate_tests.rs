//! Tests for certificate chain validation and CertificateVerify.

use super::*;
use crate::test_support::{
    CertificateOptions, NOW_2025, TIME_2020, TIME_2021, TIME_2029, TIME_2030, TestKey, build_ca,
    build_certificate, build_leaf, pem,
};

fn ca_text(key: TestKey, common_name: &str) -> String {
    pem("CERTIFICATE", &build_ca(key, common_name))
}

fn verify(
    chain: &[Vec<u8>],
    ca: &str,
    server_name: &str,
    now: u64,
) -> Result<Certificate, TlsError> {
    verify_server_certificate(chain, ca.as_bytes(), server_name, now)
}

#[test]
fn hostname_exact_match() {
    assert!(dns_name_matches("db.example.com", "db.example.com"));
    assert!(dns_name_matches("DB.EXAMPLE.COM", "db.example.com"));
    assert!(dns_name_matches("db.example.com.", "db.example.com"));
    assert!(!dns_name_matches("db.example.com", "other.example.com"));
}

#[test]
fn hostname_wildcard_matches_exactly_one_label() {
    assert!(dns_name_matches("*.example.com", "db.example.com"));
    assert!(!dns_name_matches("*.example.com", "example.com"));
    assert!(!dns_name_matches("*.example.com", "a.db.example.com"));
}

#[test]
fn hostname_rejects_non_leading_wildcards() {
    assert!(!dns_name_matches("db.*.com", "db.example.com"));
    assert!(!dns_name_matches("db.example.*", "db.example.com"));
    assert!(!dns_name_matches("*", "example.com"));
}

#[test]
fn valid_ed25519_chain_and_hostname() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let chain = [build_leaf(server, ca, "Test CA", "localhost")];
    let certificate =
        verify(&chain, &ca_text(ca, "Test CA"), "localhost", NOW_2025).expect("valid chain");
    assert_eq!(certificate.key_algorithm, KeyAlgorithm::Ed25519);
}

#[test]
fn valid_p256_chain_and_hostname() {
    let ca = TestKey::p256(1);
    let server = TestKey::p256(2);
    let chain = [build_leaf(server, ca, "Test CA", "db.example")];
    let certificate =
        verify(&chain, &ca_text(ca, "Test CA"), "db.example", NOW_2025).expect("valid chain");
    assert_eq!(certificate.key_algorithm, KeyAlgorithm::EcdsaP256);
}

#[test]
fn chain_through_intermediate() {
    let root = TestKey::ed25519(1);
    let intermediate = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let root_der = build_ca(root, "Root CA");
    let intermediate_der = build_certificate(
        intermediate,
        root,
        &CertificateOptions::new("Intermediate CA", "Root CA"),
    );
    let leaf = build_leaf(server, intermediate, "Intermediate CA", "localhost");
    let ca = pem("CERTIFICATE", &root_der);
    verify(&[leaf, intermediate_der], &ca, "localhost", NOW_2025).expect("chain");
}

#[test]
fn wrong_hostname_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let chain = [build_leaf(server, ca, "Test CA", "localhost")];
    assert!(matches!(
        verify(&chain, &ca_text(ca, "Test CA"), "other.example", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn expired_certificate_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let names = ["localhost"];
    let leaf = build_certificate(
        server,
        ca,
        &CertificateOptions {
            subject_cn: "localhost",
            issuer_cn: "Test CA",
            not_before: TIME_2020,
            not_after: TIME_2021,
            san: Some(&names),
            critical_extension_oid: None,
        },
    );
    assert!(matches!(
        verify(&[leaf], &ca_text(ca, "Test CA"), "localhost", NOW_2025),
        Err(TlsError::Alert(45))
    ));
}

#[test]
fn not_yet_valid_certificate_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let names = ["localhost"];
    let leaf = build_certificate(
        server,
        ca,
        &CertificateOptions {
            subject_cn: "localhost",
            issuer_cn: "Test CA",
            not_before: TIME_2029,
            not_after: TIME_2030,
            san: Some(&names),
            critical_extension_oid: None,
        },
    );
    assert!(matches!(
        verify(&[leaf], &ca_text(ca, "Test CA"), "localhost", NOW_2025),
        Err(TlsError::Alert(46))
    ));
}

#[test]
fn wrong_ca_is_rejected() {
    let ca = TestKey::ed25519(1);
    let other = TestKey::ed25519(9);
    let server = TestKey::ed25519(2);
    let chain = [build_leaf(server, ca, "Test CA", "localhost")];
    assert!(matches!(
        verify(&chain, &ca_text(other, "Other CA"), "localhost", NOW_2025),
        Err(TlsError::Alert(48))
    ));
}

#[test]
fn tampered_certificate_signature_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let mut leaf = build_leaf(server, ca, "Test CA", "localhost");
    let last = leaf.len() - 1;
    leaf[last] ^= 0x01;
    assert!(matches!(
        verify(&[leaf], &ca_text(ca, "Test CA"), "localhost", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn unknown_critical_extension_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let names = ["localhost"];
    let unknown_oid = [0x2a, 0x03, 0x04];
    let leaf = build_certificate(
        server,
        ca,
        &CertificateOptions {
            subject_cn: "localhost",
            issuer_cn: "Test CA",
            not_before: TIME_2020,
            not_after: TIME_2030,
            san: Some(&names),
            critical_extension_oid: Some(&unknown_oid),
        },
    );
    assert!(matches!(
        verify(&[leaf], &ca_text(ca, "Test CA"), "localhost", NOW_2025),
        Err(TlsError::Alert(43))
    ));
}

#[test]
fn missing_san_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let leaf = build_certificate(server, ca, &CertificateOptions::new("localhost", "Test CA"));
    assert!(matches!(
        verify(&[leaf], &ca_text(ca, "Test CA"), "localhost", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn certificate_verify_accepts_and_rejects_ed25519() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let leaf = parse_certificate(&build_leaf(server, ca, "Test CA", "localhost")).expect("leaf");
    let content = certificate_verify_content(&[9u8; 32], true);
    let signature = server.sign(&content);
    verify_certificate_verify(&leaf, ED25519_SIGNATURE, &content, &signature)
        .expect("valid signature");

    let mut tampered = signature;
    tampered[0] ^= 0x01;
    assert!(matches!(
        verify_certificate_verify(&leaf, ED25519_SIGNATURE, &content, &tampered),
        Err(TlsError::Alert(51))
    ));
}

#[test]
fn certificate_verify_accepts_p256() {
    let ca = TestKey::p256(1);
    let server = TestKey::p256(2);
    let leaf = parse_certificate(&build_leaf(server, ca, "Test CA", "localhost")).expect("leaf");
    let content = certificate_verify_content(&[4u8; 32], true);
    let signature = server.sign(&content);
    verify_certificate_verify(&leaf, ECDSA_P256_SHA256, &content, &signature)
        .expect("valid signature");
}

#[test]
fn certificate_verify_rejects_scheme_mismatch() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let leaf = parse_certificate(&build_leaf(server, ca, "Test CA", "localhost")).expect("leaf");
    let content = certificate_verify_content(&[1u8; 32], true);
    let signature = server.sign(&content);
    assert!(matches!(
        verify_certificate_verify(&leaf, ECDSA_P256_SHA256, &content, &signature),
        Err(TlsError::Alert(47))
    ));
}
