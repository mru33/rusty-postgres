//! SHA-384, SHA-512/256, SHA-512/224, HMAC-SHA384 and HKDF-SHA384 tests.

use rusty_crypto::{
    Sha384, Sha512_224, Sha512_256, hex_decode, hex_encode, hkdf_sha384, hkdf_sha384_expand,
    hkdf_sha384_extract, hmac_sha384,
};

fn hex(bytes: &[u8]) -> String {
    hex_encode(bytes)
}

fn million_a() -> Vec<u8> {
    vec![b'a'; 1_000_000]
}

// ---------------------------------------------------------------------------
// SHA-384 (FIPS 180-4 / NIST)
// ---------------------------------------------------------------------------

#[test]
fn sha384_empty() {
    assert_eq!(
        hex(&Sha384::digest(b"")),
        "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da\
         274edebfe76f65fbd51ad2f14898b95b"
    );
}

#[test]
fn sha384_abc() {
    assert_eq!(
        hex(&Sha384::digest(b"abc")),
        "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed\
         8086072ba1e7cc2358baeca134c825a7"
    );
}

#[test]
fn sha384_million_a() {
    assert_eq!(
        hex(&Sha384::digest(&million_a())),
        "9d0e1809716474cb086e834e310a4a1ced149e9c00f248527972cec5704c2a5b\
         07b8b3dc38ecc4ebae97ddd87f3d8985"
    );
}

#[test]
fn sha384_streaming_matches_one_shot() {
    let data: Vec<u8> = (0..400u32).map(|i| (i % 251) as u8).collect();
    let expected = Sha384::digest(&data);
    for chunk_size in [1, 3, 127, 128, 129, 256] {
        let mut hasher = Sha384::new();
        for chunk in data.chunks(chunk_size) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finalize(), expected, "chunk size {chunk_size}");
    }
}

// ---------------------------------------------------------------------------
// SHA-512/256 and SHA-512/224
// ---------------------------------------------------------------------------

#[test]
fn sha512_256_vectors() {
    assert_eq!(
        hex(&Sha512_256::digest(b"")),
        "c672b8d1ef56ed28ab87c3622c5114069bdd3ad7b8f9737498d0c01ecef0967a"
    );
    assert_eq!(
        hex(&Sha512_256::digest(b"abc")),
        "53048e2681941ef99b2e29b76b4c7dabe4c2d0c634fc6d46e0e2f13107e7af23"
    );
    assert_eq!(
        hex(&Sha512_256::digest(&million_a())),
        "9a59a052930187a97038cae692f30708aa6491923ef5194394dc68d56c74fb21"
    );
}

#[test]
fn sha512_224_vectors() {
    assert_eq!(
        hex(&Sha512_224::digest(b"")),
        "6ed0dd02806fa89e25de060c19d3ac86cabb87d6a0ddd05c333b84f4"
    );
    assert_eq!(
        hex(&Sha512_224::digest(b"abc")),
        "4634270f707b6a54daae7530460842e20e37ed265ceee9a43e8924aa"
    );
    assert_eq!(
        hex(&Sha512_224::digest(&million_a())),
        "37ab331d76f0d36de422bd0edeb22a28accd487b7a8453ae965dd287"
    );
}

#[test]
fn sha512_256_streaming_matches_one_shot() {
    let data: Vec<u8> = (0..300u32).map(|i| (i % 249) as u8).collect();
    let expected = Sha512_256::digest(&data);
    for chunk_size in [1, 64, 128, 129] {
        let mut hasher = Sha512_256::new();
        for chunk in data.chunks(chunk_size) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finalize(), expected, "chunk size {chunk_size}");
    }
}

#[test]
fn sha512_224_streaming_matches_one_shot() {
    let data: Vec<u8> = (0..300u32).map(|i| (i % 247) as u8).collect();
    let expected = Sha512_224::digest(&data);
    for chunk_size in [1, 64, 128, 129] {
        let mut hasher = Sha512_224::new();
        for chunk in data.chunks(chunk_size) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finalize(), expected, "chunk size {chunk_size}");
    }
}

#[test]
fn truncation_lengths() {
    assert_eq!(Sha384::digest(b"x").len(), 48);
    assert_eq!(Sha512_256::digest(b"x").len(), 32);
    assert_eq!(Sha512_224::digest(b"x").len(), 28);
}

// ---------------------------------------------------------------------------
// HMAC-SHA384 (RFC 4231)
// ---------------------------------------------------------------------------

#[test]
fn hmac_sha384_rfc4231_case1() {
    assert_eq!(
        hex(&hmac_sha384(&[0x0b; 20], b"Hi There")),
        "afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59c\
         faea9ea9076ede7f4af152e8b2fa9cb6"
    );
}

#[test]
fn hmac_sha384_rfc4231_case2() {
    assert_eq!(
        hex(&hmac_sha384(b"Jefe", b"what do ya want for nothing?")),
        "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e\
         8e2240ca5e69e2c78b3239ecfab21649"
    );
}

#[test]
fn hmac_sha384_rfc4231_case3() {
    assert_eq!(
        hex(&hmac_sha384(&[0xaa; 20], &[0xdd; 50])),
        "88062608d3e6ad8a0aa2ace014c8a86f0aa635d947ac9febe83ef4e55966144b\
         2a5ab39dc13814b94e3ab6e101a34f27"
    );
}

#[test]
fn hmac_sha384_rfc4231_case4() {
    let key: Vec<u8> = (1..=25).collect();
    assert_eq!(
        hex(&hmac_sha384(&key, &[0xcd; 50])),
        "3e8a69b7783c25851933ab6290af6ca77a9981480850009cc5577c6e1f573b4e\
         6801dd23c4a7d679ccf8a386c674cffb"
    );
}

#[test]
fn hmac_sha384_rfc4231_case7() {
    let data = b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.";
    assert_eq!(
        hex(&hmac_sha384(&[0xaa; 131], data)),
        "6617178e941f020d351e2f254e8fd32c602420feb0b8fb9adccebb82461e99c5\
         a678cc31e799176d3860e6110c46523e"
    );
}

// ---------------------------------------------------------------------------
// HKDF-SHA384
// ---------------------------------------------------------------------------

#[test]
fn hkdf_sha384_reference_vector() {
    // RFC 5869 only publishes SHA-256 and SHA-1 vectors, so these values were
    // computed independently with Python's hashlib/hmac using the RFC 5869
    // construction.
    let prk = hkdf_sha384_extract(b"salt", b"input key material");
    assert_eq!(
        hex(&prk),
        "7ade0d5e869fec6327e2d46e2253a567c36ff2872edb0c997e4378441bc8fdc4\
         2973bbbb55b5305d0f9edfef9ba2036f"
    );
    let okm = hkdf_sha384_expand(&prk, b"context", 100).unwrap();
    assert_eq!(
        hex(&okm),
        "0a5ae66322a4379b492406d826e76abb67b1e1135739c05ecec195bb9ce09990\
         420098a806bfd177d32ec32d47e79f19e44abcb2c7b7292c2ebb910aa0c5a712\
         9c00a5b026936e86349345a94530ee289c5a5b9aa7395585066d6d4d48a6f793\
         8c471fff"
    );
    assert_eq!(
        hkdf_sha384(b"salt", b"input key material", b"context", 100).unwrap(),
        okm
    );
}

#[test]
fn hkdf_sha384_empty_salt_and_info() {
    let prk = hkdf_sha384_extract(b"", b"");
    assert_eq!(
        hex(&prk),
        "6c1f2ee938fad2e24bd91298474382ca218c75db3d83e114b3d4367776d14d35\
         51289e75e8209cd4b792302840234adc"
    );
    assert_eq!(
        hex(&hkdf_sha384_expand(&prk, b"", 42).unwrap()),
        "470cc65387ca4a10c7a68a3b5148c8e513daa63101000739c4c6659b86118884\
         13b4617b1e75cf30370c"
    );
}

#[test]
fn hkdf_sha384_length_limits() {
    let prk = [0u8; 48];
    assert!(hkdf_sha384_expand(&prk, b"", 0).is_err());
    assert!(hkdf_sha384_expand(&prk, b"", 255 * 48 + 1).is_err());
    assert_eq!(
        hkdf_sha384_expand(&prk, b"", 255 * 48).unwrap().len(),
        255 * 48
    );
}

#[test]
fn hex_helpers_roundtrip() {
    // Keep the shared helper honest for the vectors above.
    assert_eq!(hex_decode("00ff").unwrap(), vec![0x00, 0xff]);
}
