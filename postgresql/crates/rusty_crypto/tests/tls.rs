//! P-256/ECDSA, DER and X.509 tests, plus Ed25519 edge cases.

use std::net::IpAddr;

use rusty_crypto::{
    Certificate, CryptoError, DerReader, KeyAlgorithm, ecdsa_p256_public_key, ecdsa_p256_sign,
    ecdsa_p256_verify, ed25519_public_key, ed25519_sign, ed25519_verify, hex_decode, oid_to_string,
    parse_certificate, parse_certificate_pem, pem_decode, rdn_value,
};

fn from_hex(text: &str) -> Vec<u8> {
    hex_decode(text).expect("test vector is valid hex")
}

fn hex(bytes: &[u8]) -> String {
    rusty_crypto::hex_encode(bytes)
}

// ---------------------------------------------------------------------------
// Ed25519 edge cases (RFC 8032 vectors live in tests/rfc8032.rs)
// ---------------------------------------------------------------------------

const ED_SEED: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const ED_PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const ED_SIGNATURE: &str = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";
const LITTLE_ENDIAN_ORDER: &str =
    "edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010";

#[test]
fn ed25519_roundtrip() {
    let seed = from_hex(ED_SEED);
    assert_eq!(hex(&ed25519_public_key(&seed).unwrap()), ED_PUBLIC);
    let signature = ed25519_sign(&seed, b"hello").unwrap();
    ed25519_verify(&from_hex(ED_PUBLIC), b"hello", &signature).unwrap();
}

#[test]
fn ed25519_rejects_non_canonical_s() {
    let original = from_hex(ED_SIGNATURE);
    let order = from_hex(LITTLE_ENDIAN_ORDER);
    let mut s = [0u8; 32];
    s.copy_from_slice(&original[32..]);
    let mut carry = 0u16;
    for i in 0..32 {
        let sum = u16::from(s[i]) + u16::from(order[i]) + carry;
        s[i] = sum as u8;
        carry = sum >> 8;
    }
    assert_eq!(carry, 0, "test scalar stays below 2^256");
    let mut mutated = original;
    mutated[32..].copy_from_slice(&s);
    assert!(matches!(
        ed25519_verify(&from_hex(ED_PUBLIC), b"", &mutated),
        Err(CryptoError::InvalidInput(_))
    ));
}

#[test]
fn ed25519_rejects_invalid_points() {
    let signature = from_hex(ED_SIGNATURE);
    assert!(matches!(
        ed25519_verify(&[0xff; 32], b"", &signature),
        Err(CryptoError::InvalidInput(_))
    ));
    let mut identity = [0u8; 32];
    identity[0] = 1;
    assert!(matches!(
        ed25519_verify(&identity, b"", &signature),
        Err(CryptoError::InvalidInput(_))
    ));
    let mut bad_r = signature;
    bad_r[0] ^= 0xff;
    bad_r[31] |= 0x80;
    assert!(matches!(
        ed25519_verify(&from_hex(ED_PUBLIC), b"", &bad_r),
        Err(CryptoError::InvalidInput(_))
    ));
}

#[test]
fn ed25519_rejects_bad_signature() {
    let mut signature = from_hex(ED_SIGNATURE);
    signature[0] ^= 1;
    assert_eq!(
        ed25519_verify(&from_hex(ED_PUBLIC), b"", &signature).err(),
        Some(CryptoError::AuthenticationFailed)
    );
    assert_eq!(
        ed25519_verify(&from_hex(ED_PUBLIC), b"x", &from_hex(ED_SIGNATURE)).err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn ed25519_rejects_bad_lengths() {
    assert_eq!(
        ed25519_public_key(&[0u8; 31]).err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        ed25519_sign(&[0u8; 33], b"m").err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        ed25519_verify(&[0u8; 31], b"m", &[0u8; 64]).err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        ed25519_verify(&[0u8; 32], b"m", &[0u8; 63]).err(),
        Some(CryptoError::InvalidLength)
    );
}

// ---------------------------------------------------------------------------
// ECDSA P-256 (RFC 6979 A.2.5 and NIST CAVP SigVer vectors)
// ---------------------------------------------------------------------------

const RFC6979_D: &str = "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721";
const RFC6979_UX: &str = "60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6";
const RFC6979_UY: &str = "7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";
const RFC6979_K: &str = "a6e3c57dd01abe90086538398355dd4c3b17aa873382b0f24d6129493d8aad60";
const RFC6979_R: &str = "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716";
const RFC6979_S: &str = "f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8";

const RFC6979_TEST_R: &str = "f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d38367";
const RFC6979_TEST_S: &str = "019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083";
const P256_ORDER: &str = "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551";

struct CavpVector {
    message: &'static str,
    qx: &'static str,
    qy: &'static str,
    r: &'static str,
    s: &'static str,
    valid: bool,
}

const CAVP_VECTORS: &[CavpVector] = &[
    CavpVector {
        message: "e1130af6a38ccb412a9c8d13e15dbfc9e69a16385af3c3f1e5da954fd5e7c45fd75e2b8c36699228e92840c0562fbf3772f07e17f1add56588dd45f7450e1217ad239922dd9c32695dc71ff2424ca0dec1321aa47064a044b7fe3c2b97d03ce470a592304c5ef21eed9f93da56bb232d1eeb0035f9bf0dfafdcc4606272b20a3",
        qx: "e424dc61d4bb3cb7ef4344a7f8957a0c5134e16f7a67c074f82e6e12f49abf3c",
        qy: "970eed7aa2bc48651545949de1dddaf0127e5965ac85d1243d6f60e7dfaee927",
        r: "bf96b99aa49c705c910be33142017c642ff540c76349b9dab72f981fd9347f4f",
        s: "17c55095819089c2e03b9cd415abdf12444e323075d98f31920b9e0f57ec871c",
        valid: true,
    },
    CavpVector {
        message: "73c5f6a67456ae48209b5f85d1e7de7758bf235300c6ae2bdceb1dcb27a7730fb68c950b7fcada0ecc4661d3578230f225a875e69aaa17f1e71c6be5c831f22663bac63d0c7a9635edb0043ff8c6f26470f02a7bc56556f1437f06dfa27b487a6c4290d8bad38d4879b334e341ba092dde4e4ae694a9c09302e2dbf443581c08",
        qx: "e0fc6a6f50e1c57475673ee54e3a57f9a49f3328e743bf52f335e3eeaa3d2864",
        qy: "7f59d689c91e463607d9194d99faf316e25432870816dde63f5d4b373f12f22a",
        r: "1d75830cd36f4c9aa181b2c4221e87f176b7f05b7c87824e82e396c88315c407",
        s: "cb2acb01dac96efc53a32d4a0d85d0c2e48955214783ecf50a4f0414a319c05a",
        valid: true,
    },
    CavpVector {
        message: "069a6e6b93dfee6df6ef6997cd80dd2182c36653cef10c655d524585655462d683877f95ecc6d6c81623d8fac4e900ed0019964094e7de91f1481989ae1873004565789cbf5dc56c62aedc63f62f3b894c9c6f7788c8ecaadc9bd0e81ad91b2b3569ea12260e93924fdddd3972af5273198f5efda0746219475017557616170e",
        qx: "5cf02a00d205bdfee2016f7421807fc38ae69e6b7ccd064ee689fc1a94a9f7d2",
        qy: "ec530ce3cc5c9d1af463f264d685afe2b4db4b5828d7e61b748930f3ce622a85",
        r: "dc23d130c6117fb5751201455e99f36f59aba1a6a21cf2d0e7481a97451d6693",
        s: "d6ce7708c18dbf35d4f8aa7240922dc6823f2e7058cbc1484fcad1599db5018c",
        valid: false,
    },
    CavpVector {
        message: "e4796db5f785f207aa30d311693b3702821dff1168fd2e04c0836825aefd850d9aa60326d88cde1a23c7745351392ca2288d632c264f197d05cd424a30336c19fd09bb229654f0222fcb881a4b35c290a093ac159ce13409111ff0358411133c24f5b8e2090d6db6558afc36f06ca1f6ef779785adba68db27a409859fc4c4a0",
        qx: "87f8f2b218f49845f6f10eec3877136269f5c1a54736dbdf69f89940cad41555",
        qy: "e15f369036f49842fac7a86c8a2b0557609776814448b8f5e84aa9f4395205e9",
        r: "d19ff48b324915576416097d2544f7cbdf8768b1454ad20e0baac50e211f23b0",
        s: "a3e81e59311cdfff2d4784949f7a2cb50ba6c3a91fa54710568e61aca3e847c6",
        valid: false,
    },
];

#[test]
fn ecdsa_p256_rfc6979_vector() {
    let private_key = from_hex(RFC6979_D);
    let public_key = ecdsa_p256_public_key(&private_key).unwrap();
    let mut expected = vec![0x04];
    expected.extend(from_hex(RFC6979_UX));
    expected.extend(from_hex(RFC6979_UY));
    assert_eq!(public_key.to_vec(), expected);

    let (r, s) = ecdsa_p256_sign(&private_key, b"sample").unwrap();
    assert_eq!(hex(&r), RFC6979_R);
    assert_eq!(hex(&s), RFC6979_S);
    ecdsa_p256_verify(&public_key, b"sample", &r, &s).unwrap();

    // The nonce itself is deterministic; verify the published k indirectly by
    // checking a second RFC 6979 vector for the message "test".
    let (r, s) = ecdsa_p256_sign(&private_key, b"test").unwrap();
    assert_eq!(hex(&r), RFC6979_TEST_R);
    assert_eq!(hex(&s), RFC6979_TEST_S);
    ecdsa_p256_verify(&public_key, b"test", &r, &s).unwrap();
    // k is not exposed by the API; keep the RFC value referenced so the
    // constant documents where the vectors come from.
    assert_eq!(RFC6979_K.len(), 64);
}

#[test]
fn ecdsa_p256_cavp_vectors() {
    for (index, vector) in CAVP_VECTORS.iter().enumerate() {
        let mut public_key = vec![0x04];
        public_key.extend(from_hex(vector.qx));
        public_key.extend(from_hex(vector.qy));
        let result = ecdsa_p256_verify(
            &public_key,
            &from_hex(vector.message),
            &from_hex(vector.r),
            &from_hex(vector.s),
        );
        if vector.valid {
            assert_eq!(result, Ok(()), "CAVP vector {index} should verify");
        } else {
            assert_eq!(
                result.err(),
                Some(CryptoError::AuthenticationFailed),
                "CAVP vector {index} should fail"
            );
        }
    }
}

#[test]
fn ecdsa_p256_rejects_out_of_range_scalars() {
    let public_key = ecdsa_p256_public_key(&from_hex(RFC6979_D)).unwrap();
    let r = from_hex(RFC6979_R);
    let s = from_hex(RFC6979_S);
    let order = from_hex(P256_ORDER);
    assert!(matches!(
        ecdsa_p256_verify(&public_key, b"sample", &[0u8; 32], &s),
        Err(CryptoError::InvalidInput(_))
    ));
    assert!(matches!(
        ecdsa_p256_verify(&public_key, b"sample", &r, &[0u8; 32]),
        Err(CryptoError::InvalidInput(_))
    ));
    assert!(matches!(
        ecdsa_p256_verify(&public_key, b"sample", &order, &s),
        Err(CryptoError::InvalidInput(_))
    ));
    assert_eq!(
        ecdsa_p256_verify(&public_key, b"sample", &r[..31], &s).err(),
        Some(CryptoError::InvalidLength)
    );
}

#[test]
fn ecdsa_p256_rejects_invalid_public_key() {
    let r = from_hex(RFC6979_R);
    let s = from_hex(RFC6979_S);
    let mut key = ecdsa_p256_public_key(&from_hex(RFC6979_D)).unwrap();
    key[0] = 0x05;
    assert!(matches!(
        ecdsa_p256_verify(&key, b"sample", &r, &s),
        Err(CryptoError::InvalidInput(_))
    ));
    let mut key = ecdsa_p256_public_key(&from_hex(RFC6979_D)).unwrap();
    key[64] ^= 1;
    assert!(matches!(
        ecdsa_p256_verify(&key, b"sample", &r, &s),
        Err(CryptoError::InvalidInput(_))
    ));
    assert!(matches!(
        ecdsa_p256_verify(&[4u8; 64], b"sample", &r, &s),
        Err(CryptoError::InvalidLength)
    ));
}

#[test]
fn ecdsa_p256_rejects_invalid_private_key() {
    assert!(matches!(
        ecdsa_p256_sign(&[0u8; 32], b"message"),
        Err(CryptoError::InvalidInput(_))
    ));
    assert_eq!(
        ecdsa_p256_sign(&[0u8; 31], b"message").err(),
        Some(CryptoError::InvalidLength)
    );
}

#[test]
fn ecdsa_p256_rejects_wrong_message() {
    let public_key = ecdsa_p256_public_key(&from_hex(RFC6979_D)).unwrap();
    assert_eq!(
        ecdsa_p256_verify(
            &public_key,
            b"Sample",
            &from_hex(RFC6979_R),
            &from_hex(RFC6979_S)
        )
        .err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

// ---------------------------------------------------------------------------
// DER
// ---------------------------------------------------------------------------

#[test]
fn der_roundtrip() {
    let integer = rusty_crypto::der_tlv(0x02, &[0x2a]);
    let octets = rusty_crypto::der_tlv(0x04, &[1, 2, 3]);
    let sequence = rusty_crypto::der_sequence(&[&integer, &octets]);
    let mut reader = DerReader::new(&sequence);
    let contents = reader.expect(0x30).unwrap();
    reader.finish().unwrap();
    let mut inner = DerReader::new(contents);
    assert_eq!(inner.expect(0x02).unwrap(), &[0x2a]);
    assert_eq!(inner.expect(0x04).unwrap(), &[1, 2, 3]);
    inner.finish().unwrap();
}

#[test]
fn der_long_form_lengths() {
    let value: Vec<u8> = (0..=255).collect();
    let encoded = rusty_crypto::der_tlv(0x04, &value);
    assert_eq!(encoded[0], 0x04);
    assert_eq!(encoded[1], 0x82);
    assert_eq!(&encoded[2..4], &[0x01, 0x00]);
    let mut reader = DerReader::new(&encoded);
    assert_eq!(reader.expect(0x04).unwrap(), &value[..]);
}

#[test]
fn der_rejects_indefinite_length() {
    let mut reader = DerReader::new(&[0x30, 0x80, 0x00, 0x00]);
    assert!(matches!(reader.read(), Err(CryptoError::InvalidInput(_))));
}

#[test]
fn der_rejects_truncated_input() {
    assert!(DerReader::new(&[0x04, 0x05, 0x01, 0x02]).read().is_err());
    assert!(DerReader::new(&[0x04]).read().is_err());
    assert!(DerReader::new(&[0x04, 0x82, 0x01]).read().is_err());
    assert!(DerReader::new(&[]).read().is_err());
}

#[test]
fn der_rejects_non_minimal_length() {
    assert!(
        DerReader::new(&[0x04, 0x81, 0x05, 0, 0, 0, 0, 0])
            .read()
            .is_err()
    );
    assert!(DerReader::new(&[0x04, 0x81, 0x00]).read().is_err());
    assert!(DerReader::new(&[0x04, 0x82, 0x00, 0x80]).read().is_err());
}

#[test]
fn der_rejects_trailing_data() {
    let mut encoded = rusty_crypto::der_tlv(0x05, &[]);
    encoded.push(0x00);
    let mut reader = DerReader::new(&encoded);
    reader.read().unwrap();
    assert!(reader.finish().is_err());
}

#[test]
fn der_rejects_high_tag_number() {
    assert!(DerReader::new(&[0x1f, 0x01, 0x00]).read().is_err());
}

#[test]
fn der_exposes_tags_and_values() {
    let encoded = rusty_crypto::der_tlv(0xa0, &[9, 8]);
    let mut reader = DerReader::new(&encoded);
    assert_eq!(reader.peek_tag(), Some(0xa0));
    let value = reader.read().unwrap();
    assert_eq!(value.tag, 0xa0);
    assert_eq!(value.value, &[9, 8]);
    assert!(reader.read_optional().unwrap().is_none());
}

// ---------------------------------------------------------------------------
// X.509
// ---------------------------------------------------------------------------

const ED_CERT_DER: &str = "30820210308201c2a003020102021433b102386e70ab48d0bc2da04121a1820b5938b0300506032b65703059310b300906035504061302555331193017060355040a0c10527573747920506f737467726553514c310f300d060355040b0c0643727970746f311e301c06035504030c1572757374792d656432353531392e6578616d706c65301e170d3236313232323232353432325a170d3237313232323232353432325a3059310b300906035504061302555331193017060355040a0c10527573747920506f737467726553514c310f300d060355040b0c0643727970746f311e301c06035504030c1572757374792d656432353531392e6578616d706c65302a300506032b657003210075ce869b8bce629b3e70446f27a591ad626185c3c258e9fd86700e33e335f25aa3819b308198301d0603551d0e041604149351c8c6734c28cc1b2c28b74cebd4b1e2184bf0301f0603551d230418301680149351c8c6734c28cc1b2c28b74cebd4b1e2184bf0300f0603551d130101ff040530030101ff30450603551d11043e303c821572757374792d656432353531392e6578616d706c65820b616c742e6578616d706c6587047f000001871020010db8000000000000000000000001300506032b6570034100df555bdf164b9a10a91b9cc1f682be6b85ac293c095ee2d71faf2bbe0874591ccbf04fcfb760837555ce46213f648861437f18b1c07f1ad20238cff24812710e";

const EC_CERT_DER: &str = "30820224308201c9a00302010202140f9a098cfcac52da5cb0cf6f198e036e833d3ee9300a06082a8648ce3d0403023054310b300906035504061302444531193017060355040a0c10527573747920506f737467726553514c310c300a060355040b0c03544c53311c301a06035504030c1372757374792d65636473612e6578616d706c65301e170d3236313232323232353432365a170d3238313232313232353432365a3054310b300906035504061302444531193017060355040a0c10527573747920506f737467726553514c310c300a060355040b0c03544c53311c301a06035504030c1372757374792d65636473612e6578616d706c653059301306072a8648ce3d020106082a8648ce3d03010703420004f451ddca27e684a2c91b551110bbbc3f50c45dd73d2d97a187e44dc1b676792503e0ca265f60db32f57b04f89f51b13a0be2b60fc7052078b3041bc9228f4096a3793077301d0603551d0e04160414e4aa263cdcd747d9d5c08393b2818d08183d1eb3301f0603551d23041830168014e4aa263cdcd747d9d5c08393b2818d08183d1eb3300f0603551d130101ff040530030101ff30240603551d11041d301b821372757374792d65636473612e6578616d706c658704c6336409300a06082a8648ce3d0403020349003046022100bf08ffa1f8b844488d5163a804f858eed163b8d02ca2b84e5302a3e7220778860221009fbdb624508a84961ebe04758da754e8e4a0cd2b5cd06f05b1961e69d1a73f0e";

const ED_CERT_PEM: &str = r"-----BEGIN CERTIFICATE-----
MIICEDCCAcKgAwIBAgIUM7ECOG5wq0jQvC2gQSGhggtZOLAwBQYDK2VwMFkxCzAJ
BgNVBAYTAlVTMRkwFwYDVQQKDBBSdXN0eSBQb3N0Z3JlU1FMMQ8wDQYDVQQLDAZD
cnlwdG8xHjAcBgNVBAMMFXJ1c3R5LWVkMjU1MTkuZXhhbXBsZTAeFw0yNjEyMjIy
MjU0MjJaFw0yNzEyMjIyMjU0MjJaMFkxCzAJBgNVBAYTAlVTMRkwFwYDVQQKDBBS
dXN0eSBQb3N0Z3JlU1FMMQ8wDQYDVQQLDAZDcnlwdG8xHjAcBgNVBAMMFXJ1c3R5
LWVkMjU1MTkuZXhhbXBsZTAqMAUGAytlcAMhAHXOhpuLzmKbPnBEbyelka1iYYXD
wljp/YZwDjPjNfJao4GbMIGYMB0GA1UdDgQWBBSTUcjGc0wozBssKLdM69Sx4hhL
8DAfBgNVHSMEGDAWgBSTUcjGc0wozBssKLdM69Sx4hhL8DAPBgNVHRMBAf8EBTAD
AQH/MEUGA1UdEQQ+MDyCFXJ1c3R5LWVkMjU1MTkuZXhhbXBsZYILYWx0LmV4YW1w
bGWHBH8AAAGHECABDbgAAAAAAAAAAAAAAAEwBQYDK2VwA0EA31Vb3xZLmhCpG5zB
9oK+a4WsKTwJXuLXH68rvgh0WRzL8E/Pt2CDdVXORiE/ZIhhQ38YscB/GtICOM/y
SBJxDg==
-----END CERTIFICATE-----
";

fn ed_certificate() -> Certificate {
    parse_certificate(&from_hex(ED_CERT_DER)).expect("embedded Ed25519 certificate parses")
}

fn ec_certificate() -> Certificate {
    parse_certificate(&from_hex(EC_CERT_DER)).expect("embedded ECDSA certificate parses")
}

#[test]
fn x509_parses_ed25519_certificate() {
    let cert = ed_certificate();
    assert_eq!(cert.version, 3);
    assert_eq!(cert.signature_algorithm, "1.3.101.112");
    assert_eq!(cert.key_algorithm, KeyAlgorithm::Ed25519);
    assert_eq!(cert.public_key.len(), 32);
    assert_eq!(cert.signature.len(), 64);
    assert_eq!(cert.subject_common_name(), Some("rusty-ed25519.example"));
    assert_eq!(cert.issuer_common_name(), Some("rusty-ed25519.example"));
    assert_eq!(
        rdn_value(&cert.subject, "2.5.4.3"),
        Some("rusty-ed25519.example")
    );
    assert_eq!(rdn_value(&cert.subject, "2.5.4.6"), Some("US"));
    assert_eq!(
        rdn_value(&cert.subject, "2.5.4.10"),
        Some("Rusty PostgreSQL")
    );
    assert_eq!(rdn_value(&cert.subject, "2.5.4.11"), Some("Crypto"));
    assert_eq!(
        hex(&cert.serial),
        "33b102386e70ab48d0bc2da04121a1820b5938b0"
    );
    assert!(!cert.tbs_certificate.is_empty());
}

#[test]
fn x509_parses_ecdsa_certificate() {
    let cert = ec_certificate();
    assert_eq!(cert.version, 3);
    assert_eq!(cert.signature_algorithm, "1.2.840.10045.4.3.2");
    assert_eq!(cert.key_algorithm, KeyAlgorithm::EcdsaP256);
    assert_eq!(cert.public_key.len(), 65);
    assert_eq!(cert.public_key[0], 0x04);
    assert_eq!(cert.subject_common_name(), Some("rusty-ecdsa.example"));
    assert_eq!(rdn_value(&cert.subject, "2.5.4.6"), Some("DE"));
    assert_eq!(rdn_value(&cert.subject, "2.5.4.11"), Some("TLS"));
    assert_eq!(
        hex(&cert.serial),
        "0f9a098cfcac52da5cb0cf6f198e036e833d3ee9"
    );
}

#[test]
fn x509_verifies_self_signatures() {
    ed_certificate().verify_self_signature().unwrap();
    ec_certificate().verify_self_signature().unwrap();
}

#[test]
fn x509_rejects_tampered_signature() {
    let mut cert = ed_certificate();
    cert.signature[0] ^= 1;
    assert_eq!(
        cert.verify_self_signature().err(),
        Some(CryptoError::AuthenticationFailed)
    );
    let mut cert = ec_certificate();
    cert.signature[10] ^= 1;
    assert_eq!(
        cert.verify_self_signature().err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn x509_parses_subject_alt_names() {
    let cert = ed_certificate();
    assert_eq!(cert.san_dns, vec!["rusty-ed25519.example", "alt.example"]);
    let expected: Vec<IpAddr> = vec!["127.0.0.1".parse().unwrap(), "2001:db8::1".parse().unwrap()];
    assert_eq!(cert.san_ip, expected);

    let cert = ec_certificate();
    assert_eq!(cert.san_dns, vec!["rusty-ecdsa.example"]);
    assert_eq!(cert.san_ip, vec!["198.51.100.9".parse::<IpAddr>().unwrap()]);
}

#[test]
fn x509_extracts_validity() {
    let cert = ed_certificate();
    assert_eq!(cert.not_before, 1_797_980_062);
    assert_eq!(cert.not_after, 1_829_516_062);
    assert!(cert.is_valid_at(1_797_980_062));
    assert!(cert.is_valid_at(1_829_516_062));
    assert!(!cert.is_valid_at(1_797_980_061));
    assert!(!cert.is_valid_at(1_829_516_063));

    let cert = ec_certificate();
    assert_eq!(cert.not_before, 1_797_980_066);
    assert_eq!(cert.not_after, 1_861_052_066);
    assert_eq!(cert.not_after - cert.not_before, 730 * 86_400);
}

#[test]
fn x509_pem_decode() {
    assert_eq!(pem_decode(ED_CERT_PEM).unwrap(), from_hex(ED_CERT_DER));
    let cert = parse_certificate_pem(ED_CERT_PEM).unwrap();
    assert_eq!(cert.subject_common_name(), Some("rusty-ed25519.example"));
    cert.verify_self_signature().unwrap();
}

#[test]
fn x509_rejects_malformed_certificate() {
    assert!(parse_certificate(&[]).is_err());
    let der = from_hex(ED_CERT_DER);
    assert!(parse_certificate(&der[..100]).is_err());
    let mut trailing = der.clone();
    trailing.push(0);
    assert!(parse_certificate(&trailing).is_err());
    let mut truncated = der;
    truncated.pop();
    assert!(parse_certificate(&truncated).is_err());
}

#[test]
fn pem_rejects_bad_input() {
    assert!(pem_decode("not a pem").is_err());
    assert!(pem_decode("-----BEGIN CERTIFICATE-----\nAAAA\n-----END PRIVATE KEY-----").is_err());
    assert!(pem_decode("-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----").is_err());
    assert!(pem_decode("-----BEGIN CERTIFICATE-----\nAAAA\n").is_err());
}

#[test]
fn oid_decoding() {
    assert_eq!(oid_to_string(&[0x2b, 0x65, 0x70]).unwrap(), "1.3.101.112");
    assert_eq!(oid_to_string(&[0x55, 0x04, 0x03]).unwrap(), "2.5.4.3");
    assert_eq!(
        oid_to_string(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]).unwrap(),
        "1.2.840.10045.3.1.7"
    );
    assert!(oid_to_string(&[]).is_err());
    assert!(oid_to_string(&[0x2b, 0x80]).is_err());
}
