//! Tests for certificate chain validation and CertificateVerify.

use super::*;
use crate::test_support::{
    CLIENT_AUTH, CertificateOptions, ExtraExtensions, KeyUsageBits, NOW_2025, SERVER_AUTH,
    TIME_2020, TIME_2021, TIME_2029, TIME_2030, TestKey, UNKNOWN_EXTENSION_OID, build_ca,
    build_certificate, build_certificate_with, build_crl, build_leaf, name_constraints_value, pem,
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
    let intermediate_der = build_certificate_with(
        intermediate,
        root,
        &CertificateOptions::new("Intermediate CA", "Root CA"),
        &ca_extensions(None, true),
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

fn verify_client(chain: &[Vec<u8>], ca: &str, now: u64) -> Result<Certificate, TlsError> {
    verify_client_certificate(chain, ca.as_bytes(), now)
}

fn ca_extensions(path_len: Option<u32>, key_cert_sign: bool) -> ExtraExtensions<'static> {
    ExtraExtensions {
        basic_constraints: Some((true, path_len)),
        key_usage: Some(KeyUsageBits {
            digital_signature: false,
            key_cert_sign,
        }),
        ..ExtraExtensions::default()
    }
}

fn leaf_extensions() -> ExtraExtensions<'static> {
    ExtraExtensions {
        basic_constraints: Some((false, None)),
        key_usage: Some(KeyUsageBits {
            digital_signature: true,
            key_cert_sign: false,
        }),
        ..ExtraExtensions::default()
    }
}

fn build_ca_with(key: TestKey, common_name: &str, extra: &ExtraExtensions<'_>) -> Vec<u8> {
    build_certificate_with(
        key,
        key,
        &CertificateOptions::new(common_name, common_name),
        extra,
    )
}

fn build_intermediate(
    key: TestKey,
    issuer: TestKey,
    issuer_cn: &str,
    common_name: &str,
    extra: &ExtraExtensions<'_>,
) -> Vec<u8> {
    build_certificate_with(
        key,
        issuer,
        &CertificateOptions::new(common_name, issuer_cn),
        extra,
    )
}

fn build_leaf_with(
    key: TestKey,
    issuer: TestKey,
    issuer_cn: &str,
    hostname: &str,
    extra: &ExtraExtensions<'_>,
) -> Vec<u8> {
    let names = [hostname];
    build_certificate_with(
        key,
        issuer,
        &CertificateOptions {
            subject_cn: hostname,
            issuer_cn,
            not_before: TIME_2020,
            not_after: TIME_2030,
            san: Some(&names),
            critical_extension_oid: None,
        },
        extra,
    )
}

#[test]
fn non_ca_intermediate_is_rejected() {
    let root = TestKey::ed25519(1);
    let intermediate = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let root_der = build_ca(root, "Root CA");
    let intermediate_der = build_intermediate(
        intermediate,
        root,
        "Root CA",
        "Intermediate CA",
        &ExtraExtensions::default(),
    );
    let leaf = build_leaf(server, intermediate, "Intermediate CA", "localhost");
    assert!(matches!(
        verify(
            &[leaf, intermediate_der],
            &pem("CERTIFICATE", &root_der),
            "localhost",
            NOW_2025
        ),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn path_length_constraint_is_enforced() {
    let root = TestKey::ed25519(1);
    let intermediate = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let root_der = build_ca_with(root, "Root CA", &ca_extensions(Some(0), true));
    let intermediate_der = build_intermediate(
        intermediate,
        root,
        "Root CA",
        "Intermediate CA",
        &ca_extensions(None, true),
    );
    let leaf = build_leaf(server, intermediate, "Intermediate CA", "localhost");
    assert!(matches!(
        verify(
            &[leaf, intermediate_der],
            &pem("CERTIFICATE", &root_der),
            "localhost",
            NOW_2025
        ),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn path_length_within_limit_is_accepted() {
    let root = TestKey::ed25519(1);
    let intermediate = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let root_der = build_ca_with(root, "Root CA", &ca_extensions(Some(1), true));
    let intermediate_der = build_intermediate(
        intermediate,
        root,
        "Root CA",
        "Intermediate CA",
        &ca_extensions(None, true),
    );
    let leaf = build_leaf(server, intermediate, "Intermediate CA", "localhost");
    verify(
        &[leaf, intermediate_der],
        &pem("CERTIFICATE", &root_der),
        "localhost",
        NOW_2025,
    )
    .expect("path within the limit");
}

#[test]
fn ca_key_usage_without_key_cert_sign_is_rejected() {
    let root = TestKey::ed25519(1);
    let intermediate = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let root_der = build_ca(root, "Root CA");
    let intermediate_der = build_intermediate(
        intermediate,
        root,
        "Root CA",
        "Intermediate CA",
        &ca_extensions(None, false),
    );
    let leaf = build_leaf(server, intermediate, "Intermediate CA", "localhost");
    assert!(matches!(
        verify(
            &[leaf, intermediate_der],
            &pem("CERTIFICATE", &root_der),
            "localhost",
            NOW_2025
        ),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn leaf_key_usage_without_digital_signature_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let extra = ExtraExtensions {
        basic_constraints: Some((false, None)),
        key_usage: Some(KeyUsageBits {
            digital_signature: false,
            key_cert_sign: true,
        }),
        ..ExtraExtensions::default()
    };
    let leaf = build_leaf_with(server, ca, "Test CA", "localhost", &extra);
    assert!(matches!(
        verify(&[leaf], &pem("CERTIFICATE", &ca_der), "localhost", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn server_auth_ext_key_usage_mismatch_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let usages: [&[u8]; 1] = [CLIENT_AUTH];
    let extra = ExtraExtensions {
        extended_key_usage: Some(&usages),
        ..leaf_extensions()
    };
    let leaf = build_leaf_with(server, ca, "Test CA", "localhost", &extra);
    assert!(matches!(
        verify(&[leaf], &pem("CERTIFICATE", &ca_der), "localhost", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn client_auth_ext_key_usage_mismatch_is_rejected() {
    let ca = TestKey::ed25519(1);
    let client = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let usages: [&[u8]; 1] = [SERVER_AUTH];
    let extra = ExtraExtensions {
        extended_key_usage: Some(&usages),
        ..leaf_extensions()
    };
    let leaf = build_leaf_with(client, ca, "Test CA", "client.example", &extra);
    assert!(matches!(
        verify_client(&[leaf], &pem("CERTIFICATE", &ca_der), NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn client_auth_ext_key_usage_is_accepted() {
    let ca = TestKey::ed25519(1);
    let client = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let usages: [&[u8]; 1] = [CLIENT_AUTH];
    let extra = ExtraExtensions {
        extended_key_usage: Some(&usages),
        ..leaf_extensions()
    };
    let leaf = build_leaf_with(client, ca, "Test CA", "client.example", &extra);
    verify_client(&[leaf], &pem("CERTIFICATE", &ca_der), NOW_2025).expect("client auth");
}

#[test]
fn permitted_dns_name_constraint_is_accepted() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let constraints = name_constraints_value(&["example.com"], &[], &[], &[]);
    let ca_extra = ExtraExtensions {
        name_constraints: Some(&constraints),
        ..ExtraExtensions::default()
    };
    let ca_der = build_ca_with(ca, "Test CA", &ca_extra);
    let leaf = build_leaf_with(server, ca, "Test CA", "db.example.com", &leaf_extensions());
    verify(
        &[leaf],
        &pem("CERTIFICATE", &ca_der),
        "db.example.com",
        NOW_2025,
    )
    .expect("permitted subtree");
}

#[test]
fn permitted_dns_name_constraint_rejects_other_names() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let constraints = name_constraints_value(&["example.com"], &[], &[], &[]);
    let ca_extra = ExtraExtensions {
        name_constraints: Some(&constraints),
        ..ExtraExtensions::default()
    };
    let ca_der = build_ca_with(ca, "Test CA", &ca_extra);
    let leaf = build_leaf_with(server, ca, "Test CA", "db.other.test", &leaf_extensions());
    assert!(matches!(
        verify(
            &[leaf],
            &pem("CERTIFICATE", &ca_der),
            "db.other.test",
            NOW_2025
        ),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn excluded_dns_name_constraint_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let constraints = name_constraints_value(&[], &["bad.example.com"], &[], &[]);
    let ca_extra = ExtraExtensions {
        name_constraints: Some(&constraints),
        ..ExtraExtensions::default()
    };
    let ca_der = build_ca_with(ca, "Test CA", &ca_extra);
    let leaf = build_leaf_with(
        server,
        ca,
        "Test CA",
        "db.bad.example.com",
        &leaf_extensions(),
    );
    assert!(matches!(
        verify(
            &[leaf],
            &pem("CERTIFICATE", &ca_der),
            "db.bad.example.com",
            NOW_2025
        ),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn ip_san_matches_v4_and_v6() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    for address in ["127.0.0.1", "::1"] {
        let ips = [address];
        let extra = ExtraExtensions {
            san_ips: &ips,
            ..leaf_extensions()
        };
        let leaf = build_certificate_with(
            server,
            ca,
            &CertificateOptions::new("127.0.0.1", "Test CA"),
            &extra,
        );
        verify(&[leaf], &pem("CERTIFICATE", &ca_der), address, NOW_2025).expect("IP SAN match");
    }
}

#[test]
fn ip_san_mismatch_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let ips = ["127.0.0.1"];
    let extra = ExtraExtensions {
        san_ips: &ips,
        ..leaf_extensions()
    };
    let leaf = build_certificate_with(
        server,
        ca,
        &CertificateOptions::new("127.0.0.1", "Test CA"),
        &extra,
    );
    assert!(matches!(
        verify(&[leaf], &pem("CERTIFICATE", &ca_der), "127.0.0.2", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn ip_name_constraint_is_enforced() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let constraints = name_constraints_value(&[], &[], &[("127.0.0.0", 24)], &[]);
    let ca_extra = ExtraExtensions {
        name_constraints: Some(&constraints),
        ..ExtraExtensions::default()
    };
    let ca_der = build_ca_with(ca, "Test CA", &ca_extra);

    let permitted = ["127.0.0.5"];
    let extra = ExtraExtensions {
        san_ips: &permitted,
        ..leaf_extensions()
    };
    let leaf = build_certificate_with(
        server,
        ca,
        &CertificateOptions::new("127.0.0.5", "Test CA"),
        &extra,
    );
    verify(&[leaf], &pem("CERTIFICATE", &ca_der), "127.0.0.5", NOW_2025).expect("permitted IP");

    let excluded = ["10.0.0.1"];
    let extra = ExtraExtensions {
        san_ips: &excluded,
        ..leaf_extensions()
    };
    let leaf = build_certificate_with(
        server,
        ca,
        &CertificateOptions::new("10.0.0.1", "Test CA"),
        &extra,
    );
    assert!(matches!(
        verify(&[leaf], &pem("CERTIFICATE", &ca_der), "10.0.0.1", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn trust_anchor_without_basic_constraints_terminates_the_chain() {
    let root = TestKey::ed25519(1);
    let intermediate = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let root_der = build_ca(root, "Root CA");
    let intermediate_der = build_intermediate(
        intermediate,
        root,
        "Root CA",
        "Intermediate CA",
        &ca_extensions(None, true),
    );
    let leaf = build_leaf(server, intermediate, "Intermediate CA", "localhost");
    verify(
        &[leaf, intermediate_der],
        &pem("CERTIFICATE", &root_der),
        "localhost",
        NOW_2025,
    )
    .expect("anchor without basicConstraints");
}

#[test]
fn duplicate_extension_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let extra = ExtraExtensions {
        duplicate_san: true,
        ..leaf_extensions()
    };
    let leaf = build_leaf_with(server, ca, "Test CA", "localhost", &extra);
    assert!(matches!(
        verify(&[leaf], &pem("CERTIFICATE", &ca_der), "localhost", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn empty_subject_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let extra = ExtraExtensions {
        empty_subject: true,
        ..leaf_extensions()
    };
    let leaf = build_leaf_with(server, ca, "Test CA", "localhost", &extra);
    assert!(matches!(
        verify(&[leaf], &pem("CERTIFICATE", &ca_der), "localhost", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn unknown_critical_extension_in_intermediate_is_rejected() {
    let root = TestKey::ed25519(1);
    let intermediate = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let root_der = build_ca(root, "Root CA");
    let options = CertificateOptions {
        critical_extension_oid: Some(UNKNOWN_EXTENSION_OID),
        ..CertificateOptions::new("Intermediate CA", "Root CA")
    };
    let intermediate_der =
        build_certificate_with(intermediate, root, &options, &ca_extensions(None, true));
    let leaf = build_leaf(server, intermediate, "Intermediate CA", "localhost");
    assert!(matches!(
        verify(
            &[leaf, intermediate_der],
            &pem("CERTIFICATE", &root_der),
            "localhost",
            NOW_2025
        ),
        Err(TlsError::Alert(43))
    ));
}

#[test]
fn revoked_serial_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let serial: &[u8] = &[7];
    let extra = ExtraExtensions {
        serial: Some(serial),
        ..leaf_extensions()
    };
    let leaf = build_leaf_with(server, ca, "Test CA", "localhost", &extra);
    let crl = build_crl("Test CA", &[serial]);
    assert!(matches!(
        verify_server_certificate_with_crl(
            &[leaf],
            &pem("CERTIFICATE", &ca_der).into_bytes(),
            "localhost",
            NOW_2025,
            Some(&crl)
        ),
        Err(TlsError::Alert(44))
    ));
}

#[test]
fn unrevoked_serial_is_accepted() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let serial: &[u8] = &[7];
    let extra = ExtraExtensions {
        serial: Some(serial),
        ..leaf_extensions()
    };
    let leaf = build_leaf_with(server, ca, "Test CA", "localhost", &extra);
    let other: &[u8] = &[9];
    let crl = build_crl("Test CA", &[other]);
    verify_server_certificate_with_crl(
        &[leaf],
        &pem("CERTIFICATE", &ca_der).into_bytes(),
        "localhost",
        NOW_2025,
        Some(&crl),
    )
    .expect("serial is not revoked");
}
