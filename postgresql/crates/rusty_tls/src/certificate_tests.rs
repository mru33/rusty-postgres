//! Tests for certificate chain validation and CertificateVerify.

use super::*;
use crate::test_support::{
    CLIENT_AUTH, CertificateOptions, CrlOptions, ExtraExtensions, KeyUsageBits, NOW_2025,
    SERVER_AUTH, TIME_2020, TIME_2021, TIME_2029, TIME_2030, TestKey, UNKNOWN_EXTENSION_OID,
    build_ca, build_certificate, build_certificate_with, build_crl, build_leaf,
    distinguished_name_multi, name_constraints_value, name_constraints_value_full, pem,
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
fn certificate_verify_accepts_rsa_pkcs1_and_pss() {
    const MESSAGE: &[u8] = b"rusty rsa test message";
    let fixture = include_str!("../../rusty_crypto/tests/fixtures/vec2048.txt");
    let field = |name: &str| -> String {
        fixture
            .lines()
            .find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('='))
            })
            .unwrap_or_else(|| panic!("missing fixture field {name}"))
            .trim()
            .to_owned()
    };
    let mut modulus = rusty_crypto::hex_decode(&field("MOD")).expect("modulus");
    if modulus[0] & 0x80 != 0 {
        modulus.insert(0, 0);
    }
    let public_key = der_sequence(&[&der_tlv(0x02, &modulus), &der_tlv(0x02, &[1, 0, 1])]);
    let certificate = Certificate {
        version: 3,
        serial: vec![1],
        signature_algorithm: String::new(),
        issuer: Vec::new(),
        subject: Vec::new(),
        not_before: 0,
        not_after: 0,
        san_dns: Vec::new(),
        san_ip: Vec::new(),
        key_algorithm: KeyAlgorithm::Rsa,
        public_key,
        signature: Vec::new(),
        tbs_certificate: Vec::new(),
    };
    let pkcs1 = rusty_crypto::hex_decode(&field("PKCS1")).expect("pkcs1 signature");
    verify_certificate_verify(&certificate, RSA_PKCS1_SHA256, MESSAGE, &pkcs1)
        .expect("valid PKCS#1 CertificateVerify");
    let pss = rusty_crypto::hex_decode(&field("PSS")).expect("pss signature");
    verify_certificate_verify(&certificate, RSA_PSS_RSAE_SHA256, MESSAGE, &pss)
        .expect("valid PSS CertificateVerify");

    let mut tampered = pss;
    tampered[0] ^= 0x01;
    assert!(matches!(
        verify_certificate_verify(&certificate, RSA_PSS_RSAE_SHA256, MESSAGE, &tampered),
        Err(TlsError::Alert(51))
    ));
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
    let crl = build_crl(&CrlOptions {
        issuer: ca,
        issuer_cn: "Test CA",
        this_update: TIME_2020,
        next_update: Some(TIME_2030),
        crl_number: Some(1),
        delta_crl_indicator: None,
        serials: &[serial],
    });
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
    let crl = build_crl(&CrlOptions {
        issuer: ca,
        issuer_cn: "Test CA",
        this_update: TIME_2020,
        next_update: Some(TIME_2030),
        crl_number: Some(1),
        delta_crl_indicator: None,
        serials: &[other],
    });
    verify_server_certificate_with_crl(
        &[leaf],
        &pem("CERTIFICATE", &ca_der).into_bytes(),
        "localhost",
        NOW_2025,
        Some(&crl),
    )
    .expect("serial is not revoked");
}

const POLICY_A: &[u8] = &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x01];
const POLICY_B: &[u8] = &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02];
const ANY_POLICY: &[u8] = &[0x55, 0x1d, 0x20, 0x00];

fn leaf_with_serial(server: TestKey, ca: TestKey, serial: &[u8]) -> Vec<u8> {
    let extra = ExtraExtensions {
        serial: Some(serial),
        ..leaf_extensions()
    };
    build_leaf_with(server, ca, "Test CA", "localhost", &extra)
}

fn verify_with_crl(leaf: &[u8], ca_der: &[u8], crl: &[u8]) -> Result<Certificate, TlsError> {
    verify_server_certificate_with_crl(
        &[leaf.to_vec()],
        &pem("CERTIFICATE", ca_der).into_bytes(),
        "localhost",
        NOW_2025,
        Some(crl),
    )
}

#[test]
fn bad_crl_signature_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf = leaf_with_serial(server, ca, &[7]);
    let crl = build_crl(&CrlOptions {
        issuer: TestKey::ed25519(9),
        issuer_cn: "Test CA",
        this_update: TIME_2020,
        next_update: Some(TIME_2030),
        crl_number: Some(1),
        delta_crl_indicator: None,
        serials: &[&[7]],
    });
    assert!(matches!(
        verify_with_crl(&leaf, &ca_der, &crl),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn stale_crl_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf = leaf_with_serial(server, ca, &[7]);
    let crl = build_crl(&CrlOptions {
        issuer: ca,
        issuer_cn: "Test CA",
        this_update: TIME_2020,
        next_update: Some(TIME_2021),
        crl_number: Some(1),
        delta_crl_indicator: None,
        serials: &[],
    });
    assert!(matches!(
        verify_with_crl(&leaf, &ca_der, &crl),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn crl_from_the_future_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf = leaf_with_serial(server, ca, &[7]);
    let crl = build_crl(&CrlOptions {
        issuer: ca,
        issuer_cn: "Test CA",
        this_update: TIME_2029,
        next_update: Some(TIME_2030),
        crl_number: Some(1),
        delta_crl_indicator: None,
        serials: &[],
    });
    assert!(matches!(
        verify_with_crl(&leaf, &ca_der, &crl),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn crl_issuer_mismatch_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf = leaf_with_serial(server, ca, &[7]);
    let crl = build_crl(&CrlOptions {
        issuer: ca,
        issuer_cn: "Other CA",
        this_update: TIME_2020,
        next_update: Some(TIME_2030),
        crl_number: Some(1),
        delta_crl_indicator: None,
        serials: &[],
    });
    assert!(matches!(
        verify_with_crl(&leaf, &ca_der, &crl),
        Err(TlsError::Alert(42))
    ));
}

fn base_crl(ca: TestKey, number: u32) -> Vec<u8> {
    build_crl(&CrlOptions {
        issuer: ca,
        issuer_cn: "Test CA",
        this_update: TIME_2020,
        next_update: Some(TIME_2030),
        crl_number: Some(number),
        delta_crl_indicator: None,
        serials: &[],
    })
}

fn delta_crl(ca: TestKey, base: u32, serial: &[u8]) -> Vec<u8> {
    build_crl(&CrlOptions {
        issuer: ca,
        issuer_cn: "Test CA",
        this_update: TIME_2020,
        next_update: Some(TIME_2030),
        crl_number: Some(base + 1),
        delta_crl_indicator: Some(base),
        serials: &[serial],
    })
}

#[test]
fn delta_crl_revokes_serial() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf = leaf_with_serial(server, ca, &[7]);
    let mut crls = base_crl(ca, 5);
    crls.extend_from_slice(&delta_crl(ca, 5, &[7]));
    assert!(matches!(
        verify_with_crl(&leaf, &ca_der, &crls),
        Err(TlsError::Alert(44))
    ));
}

#[test]
fn delta_crl_without_base_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf = leaf_with_serial(server, ca, &[7]);
    let crls = delta_crl(ca, 5, &[7]);
    assert!(matches!(
        verify_with_crl(&leaf, &ca_der, &crls),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn delta_crl_with_wrong_base_number_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf = leaf_with_serial(server, ca, &[7]);
    let mut crls = base_crl(ca, 5);
    crls.extend_from_slice(&delta_crl(ca, 4, &[7]));
    assert!(matches!(
        verify_with_crl(&leaf, &ca_der, &crls),
        Err(TlsError::Alert(42))
    ));
}

fn intermediate(
    key: TestKey,
    issuer: TestKey,
    issuer_cn: &str,
    extra: &ExtraExtensions<'_>,
) -> Vec<u8> {
    build_certificate_with(
        key,
        issuer,
        &CertificateOptions::new("Intermediate CA", issuer_cn),
        extra,
    )
}

#[test]
fn aki_ski_selects_correct_issuer() {
    let root = TestKey::ed25519(1);
    let first = TestKey::ed25519(2);
    let second = TestKey::ed25519(3);
    let server = TestKey::ed25519(4);
    let root_der = build_ca(root, "Root CA");
    let first_der = intermediate(
        first,
        root,
        "Root CA",
        &ExtraExtensions {
            subject_key_identifier: Some(&[1]),
            ..ca_extensions(None, true)
        },
    );
    let second_der = intermediate(
        second,
        root,
        "Root CA",
        &ExtraExtensions {
            subject_key_identifier: Some(&[2]),
            ..ca_extensions(None, true)
        },
    );
    let leaf_extra = ExtraExtensions {
        authority_key_identifier: Some(&[2]),
        ..leaf_extensions()
    };
    let leaf = build_leaf_with(server, second, "Intermediate CA", "localhost", &leaf_extra);
    verify(
        &[leaf, first_der, second_der],
        &pem("CERTIFICATE", &root_der),
        "localhost",
        NOW_2025,
    )
    .expect("AKI selects the second intermediate");
}

#[test]
fn aki_ski_mismatch_is_rejected() {
    let root = TestKey::ed25519(1);
    let first = TestKey::ed25519(2);
    let second = TestKey::ed25519(3);
    let server = TestKey::ed25519(4);
    let root_der = build_ca(root, "Root CA");
    let first_der = intermediate(
        first,
        root,
        "Root CA",
        &ExtraExtensions {
            subject_key_identifier: Some(&[1]),
            ..ca_extensions(None, true)
        },
    );
    let second_der = intermediate(
        second,
        root,
        "Root CA",
        &ExtraExtensions {
            subject_key_identifier: Some(&[2]),
            ..ca_extensions(None, true)
        },
    );
    let leaf_extra = ExtraExtensions {
        authority_key_identifier: Some(&[9]),
        ..leaf_extensions()
    };
    let leaf = build_leaf_with(server, second, "Intermediate CA", "localhost", &leaf_extra);
    assert!(matches!(
        verify(
            &[leaf, first_der, second_der],
            &pem("CERTIFICATE", &root_der),
            "localhost",
            NOW_2025
        ),
        Err(TlsError::Alert(48))
    ));
}

#[test]
fn multiple_issuer_candidates_are_tried() {
    let root = TestKey::ed25519(1);
    let first = TestKey::ed25519(2);
    let second = TestKey::ed25519(3);
    let server = TestKey::ed25519(4);
    let root_der = build_ca(root, "Root CA");
    let first_der = intermediate(first, root, "Root CA", &ca_extensions(None, true));
    let second_der = intermediate(second, root, "Root CA", &ca_extensions(None, true));
    let leaf = build_leaf(server, second, "Intermediate CA", "localhost");
    verify(
        &[leaf, first_der, second_der],
        &pem("CERTIFICATE", &root_der),
        "localhost",
        NOW_2025,
    )
    .expect("the correct issuer is found after a signature failure");
}

fn certificate_policies(leaf: &[u8], ca_der: &[u8]) -> Result<Vec<String>, TlsError> {
    verify_server_certificate_policies(
        &[leaf.to_vec()],
        &pem("CERTIFICATE", ca_der).into_bytes(),
        "localhost",
        NOW_2025,
        None,
    )
}

#[test]
fn certificate_policies_are_returned() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            certificate_policies: Some(&[POLICY_A]),
            ..ExtraExtensions::default()
        },
    );
    let leaf = build_leaf_with(
        server,
        ca,
        "Test CA",
        "localhost",
        &ExtraExtensions {
            certificate_policies: Some(&[POLICY_A]),
            ..leaf_extensions()
        },
    );
    let policies = certificate_policies(&leaf, &ca_der).expect("policies");
    assert!(policies.contains(&oid_to_string(POLICY_A).expect("oid")));
}

#[test]
fn require_explicit_policy_rejects_any_policy() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            policy_constraints: Some((Some(0), None)),
            ..ExtraExtensions::default()
        },
    );
    let leaf = build_leaf_with(
        server,
        ca,
        "Test CA",
        "localhost",
        &ExtraExtensions {
            certificate_policies: Some(&[ANY_POLICY]),
            ..leaf_extensions()
        },
    );
    assert!(certificate_policies(&leaf, &ca_der).is_err());
}

#[test]
fn require_explicit_policy_accepts_explicit_policy() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            policy_constraints: Some((Some(0), None)),
            ..ExtraExtensions::default()
        },
    );
    let leaf = build_leaf_with(
        server,
        ca,
        "Test CA",
        "localhost",
        &ExtraExtensions {
            certificate_policies: Some(&[POLICY_A]),
            ..leaf_extensions()
        },
    );
    let policies = certificate_policies(&leaf, &ca_der).expect("explicit policy");
    assert!(policies.contains(&oid_to_string(POLICY_A).expect("oid")));
}

#[test]
fn inhibit_any_policy_rejects_wildcard_only_chain() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            certificate_policies: Some(&[POLICY_A]),
            inhibit_any_policy: Some(0),
            policy_constraints: Some((Some(0), None)),
            ..ExtraExtensions::default()
        },
    );
    let leaf = build_leaf_with(
        server,
        ca,
        "Test CA",
        "localhost",
        &ExtraExtensions {
            certificate_policies: Some(&[POLICY_B, ANY_POLICY]),
            ..leaf_extensions()
        },
    );
    assert!(certificate_policies(&leaf, &ca_der).is_err());
}

#[test]
fn policy_mapping_is_applied() {
    let ca = TestKey::ed25519(1);
    let intermediate_key = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            certificate_policies: Some(&[POLICY_A]),
            ..ExtraExtensions::default()
        },
    );
    let mappings: [(&[u8], &[u8]); 1] = [(POLICY_A, POLICY_B)];
    let intermediate_der = build_certificate_with(
        intermediate_key,
        ca,
        &CertificateOptions::new("Intermediate CA", "Test CA"),
        &ExtraExtensions {
            policy_mappings: Some(&mappings),
            ..ca_extensions(None, true)
        },
    );
    let leaf = build_leaf_with(
        server,
        intermediate_key,
        "Intermediate CA",
        "localhost",
        &ExtraExtensions {
            certificate_policies: Some(&[POLICY_B]),
            ..leaf_extensions()
        },
    );
    let policies = verify_server_certificate_policies(
        &[leaf, intermediate_der],
        &pem("CERTIFICATE", &ca_der).into_bytes(),
        "localhost",
        NOW_2025,
        None,
    )
    .expect("mapped policy");
    assert!(policies.contains(&oid_to_string(POLICY_B).expect("oid")));
}

#[test]
fn name_constraints_apply_to_intermediates() {
    let ca = TestKey::ed25519(1);
    let intermediate_key = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let constraints = name_constraints_value(&["example.com"], &[], &[], &[]);
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            name_constraints: Some(&constraints),
            ..ExtraExtensions::default()
        },
    );
    let names = ["bad.test"];
    let intermediate_der = build_certificate_with(
        intermediate_key,
        ca,
        &CertificateOptions {
            subject_cn: "Intermediate CA",
            issuer_cn: "Test CA",
            not_before: TIME_2020,
            not_after: TIME_2030,
            san: Some(&names),
            critical_extension_oid: None,
        },
        &ca_extensions(None, true),
    );
    let leaf = build_leaf(
        server,
        intermediate_key,
        "Intermediate CA",
        "db.example.com",
    );
    assert!(matches!(
        verify(
            &[leaf, intermediate_der],
            &pem("CERTIFICATE", &ca_der),
            "db.example.com",
            NOW_2025
        ),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn directory_name_constraint_is_a_prefix() {
    let ca = TestKey::ed25519(1);
    let intermediate_key = TestKey::ed25519(2);
    let server = TestKey::ed25519(3);
    let constraint = distinguished_name_multi(&["example"]);
    let constraints =
        name_constraints_value_full(&[], &[], &[], &[], &[], &[], &[], &[], &[&constraint], &[]);
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            name_constraints: Some(&constraints),
            ..ExtraExtensions::default()
        },
    );
    let intermediate_der = build_certificate_with(
        intermediate_key,
        ca,
        &CertificateOptions::new("Intermediate CA", "Test CA"),
        &ExtraExtensions {
            subject_cns: Some(&["example", "Intermediate"]),
            issuer_cns: Some(&["Test CA"]),
            ..ca_extensions(None, true)
        },
    );
    let directory = distinguished_name_multi(&["example", "Child"]);
    let leaf = build_certificate_with(
        server,
        intermediate_key,
        &CertificateOptions {
            subject_cn: "Server",
            issuer_cn: "Intermediate CA",
            not_before: TIME_2020,
            not_after: TIME_2030,
            san: Some(&["localhost"]),
            critical_extension_oid: None,
        },
        &ExtraExtensions {
            subject_cns: Some(&["example", "Server"]),
            issuer_cns: Some(&["example", "Intermediate"]),
            san_directory_names: &[&directory],
            ..leaf_extensions()
        },
    );
    verify(
        &[leaf, intermediate_der],
        &pem("CERTIFICATE", &ca_der),
        "localhost",
        NOW_2025,
    )
    .expect("directory name is within the permitted prefix");
}

#[test]
fn excluded_directory_name_constraint_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let constraint = distinguished_name_multi(&["example"]);
    let constraints =
        name_constraints_value_full(&[], &[], &[], &[], &[], &[], &[], &[], &[], &[&constraint]);
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            name_constraints: Some(&constraints),
            ..ExtraExtensions::default()
        },
    );
    let leaf = build_certificate_with(
        server,
        ca,
        &CertificateOptions {
            subject_cn: "Server",
            issuer_cn: "Test CA",
            not_before: TIME_2020,
            not_after: TIME_2030,
            san: Some(&["localhost"]),
            critical_extension_oid: None,
        },
        &ExtraExtensions {
            subject_cns: Some(&["example", "Server"]),
            ..leaf_extensions()
        },
    );
    assert!(matches!(
        verify(&[leaf], &pem("CERTIFICATE", &ca_der), "localhost", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}

#[test]
fn email_name_constraint_is_enforced() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let constraints = name_constraints_value_full(
        &[],
        &[],
        &[],
        &[],
        &["example.com"],
        &[],
        &[],
        &[],
        &[],
        &[],
    );
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            name_constraints: Some(&constraints),
            ..ExtraExtensions::default()
        },
    );
    let leaf = build_leaf_with(
        server,
        ca,
        "Test CA",
        "localhost",
        &ExtraExtensions {
            san_emails: &["user@example.com"],
            ..leaf_extensions()
        },
    );
    verify(&[leaf], &pem("CERTIFICATE", &ca_der), "localhost", NOW_2025)
        .expect("email within permitted domain");
}

#[test]
fn uri_name_constraint_is_enforced() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let constraints = name_constraints_value_full(
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &["example.com"],
        &[],
        &[],
        &[],
    );
    let ca_der = build_ca_with(
        ca,
        "Test CA",
        &ExtraExtensions {
            name_constraints: Some(&constraints),
            ..ExtraExtensions::default()
        },
    );
    let leaf = build_leaf_with(
        server,
        ca,
        "Test CA",
        "localhost",
        &ExtraExtensions {
            san_uris: &["https://db.example.com/path"],
            ..leaf_extensions()
        },
    );
    verify(&[leaf], &pem("CERTIFICATE", &ca_der), "localhost", NOW_2025)
        .expect("URI host within permitted domain");
}

#[test]
fn empty_subject_with_critical_san_is_accepted() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf = build_leaf_with(
        server,
        ca,
        "Test CA",
        "localhost",
        &ExtraExtensions {
            empty_subject: true,
            san_critical: true,
            ..leaf_extensions()
        },
    );
    verify(&[leaf], &pem("CERTIFICATE", &ca_der), "localhost", NOW_2025)
        .expect("empty subject with critical SAN");
}

#[test]
fn empty_subject_without_san_is_rejected() {
    let ca = TestKey::ed25519(1);
    let server = TestKey::ed25519(2);
    let ca_der = build_ca(ca, "Test CA");
    let leaf = build_certificate_with(
        server,
        ca,
        &CertificateOptions::new("unused", "Test CA"),
        &ExtraExtensions {
            empty_subject: true,
            ..leaf_extensions()
        },
    );
    assert!(matches!(
        verify(&[leaf], &pem("CERTIFICATE", &ca_der), "localhost", NOW_2025),
        Err(TlsError::Alert(42))
    ));
}
