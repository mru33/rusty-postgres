//! AES/GCM, Argon2id, BLAKE2b, XChaCha20-Poly1305 and HKDF-SHA-512 tests.

use std::hint::black_box;
use std::time::{Duration, Instant};

use rusty_crypto::{
    Aes, AesGcm, Argon2Params, CryptoError, XChaCha20Poly1305, argon2id_hash, argon2id_raw,
    argon2id_verify, blake2b, blake2b512, ecdsa_p256_sign, hchacha20, hex_decode, hex_encode,
    hkdf_sha512, hkdf_sha512_expand, hkdf_sha512_extract,
};

/// Best (smallest) elapsed time over several samples, to reduce scheduler noise.
fn best_of(samples: usize, mut operation: impl FnMut()) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..samples {
        let start = Instant::now();
        operation();
        best = best.min(start.elapsed());
    }
    best
}

/// Compare two timings with a deliberately loose bound.
///
/// This is a smoke test, not a side-channel proof: it only catches gross
/// data-dependent timing differences.
fn assert_similar_timing(a: Duration, b: Duration) {
    let (fast, slow) = if a <= b { (a, b) } else { (b, a) };
    let ratio = slow.as_secs_f64() / fast.as_secs_f64().max(1e-9);
    assert!(
        ratio < 5.0,
        "timing differs by {ratio:.2}x ({a:?} vs {b:?})"
    );
}

fn from_hex(text: &str) -> Vec<u8> {
    hex_decode(text).expect("test vector is valid hex")
}

fn hex(bytes: &[u8]) -> String {
    hex_encode(bytes)
}

const SUNSCREEN: &[u8] = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

// ---------------------------------------------------------------------------
// AES (FIPS 197)
// ---------------------------------------------------------------------------

#[test]
fn aes128_fips197() {
    let key = from_hex("000102030405060708090a0b0c0d0e0f");
    let plaintext: [u8; 16] = from_hex("00112233445566778899aabbccddeeff")
        .try_into()
        .unwrap();
    let cipher = Aes::new(&key).unwrap();
    assert_eq!(cipher.rounds(), 10);
    let ciphertext = cipher.encrypt_block(&plaintext);
    assert_eq!(hex(&ciphertext), "69c4e0d86a7b0430d8cdb78070b4c55a");
    assert_eq!(cipher.decrypt_block(&ciphertext), plaintext);
}

#[test]
fn aes192_fips197() {
    let key = from_hex("000102030405060708090a0b0c0d0e0f1011121314151617");
    let plaintext: [u8; 16] = from_hex("00112233445566778899aabbccddeeff")
        .try_into()
        .unwrap();
    let cipher = Aes::new(&key).unwrap();
    assert_eq!(cipher.rounds(), 12);
    let ciphertext = cipher.encrypt_block(&plaintext);
    assert_eq!(hex(&ciphertext), "dda97ca4864cdfe06eaf70a0ec0d7191");
    assert_eq!(cipher.decrypt_block(&ciphertext), plaintext);
}

#[test]
fn aes256_fips197() {
    let key = from_hex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");
    let plaintext: [u8; 16] = from_hex("00112233445566778899aabbccddeeff")
        .try_into()
        .unwrap();
    let cipher = Aes::new(&key).unwrap();
    assert_eq!(cipher.rounds(), 14);
    let ciphertext = cipher.encrypt_block(&plaintext);
    assert_eq!(hex(&ciphertext), "8ea2b7ca516745bfeafc49904b496089");
    assert_eq!(cipher.decrypt_block(&ciphertext), plaintext);
}

#[test]
fn aes_decrypts_arbitrary_blocks() {
    for key_len in [16, 24, 32] {
        let key: Vec<u8> = (0..key_len).map(|i| i as u8).collect();
        let cipher = Aes::new(&key).unwrap();
        for seed in 0..8u8 {
            let block = [seed; 16];
            let encrypted = cipher.encrypt_block(&block);
            assert_ne!(encrypted, block);
            assert_eq!(cipher.decrypt_block(&encrypted), block);
        }
    }
}

#[test]
fn aes_rejects_bad_key_length() {
    for len in [0, 15, 17, 31, 33] {
        let key = vec![0u8; len];
        assert_eq!(Aes::new(&key).err(), Some(CryptoError::InvalidLength));
    }
}

// ---------------------------------------------------------------------------
// AES-GCM
// ---------------------------------------------------------------------------

fn gcm_encrypt(key: &str, nonce: &str, aad: &str, plaintext: &str) -> (String, String) {
    let aead = AesGcm::new(&from_hex(key)).unwrap();
    let sealed = aead
        .encrypt(&from_hex(nonce), &from_hex(aad), &from_hex(plaintext))
        .unwrap();
    let (ciphertext, tag) = sealed.split_at(sealed.len() - 16);
    (hex(ciphertext), hex(tag))
}

#[test]
fn gcm_spec_case_2() {
    let (ciphertext, tag) = gcm_encrypt(
        "00000000000000000000000000000000",
        "000000000000000000000000",
        "",
        "",
    );
    assert_eq!(ciphertext, "");
    assert_eq!(tag, "58e2fccefa7e3061367f1d57a4e7455a");
}

#[test]
fn gcm_spec_case_3() {
    let (ciphertext, tag) = gcm_encrypt(
        "00000000000000000000000000000000",
        "000000000000000000000000",
        "",
        "00000000000000000000000000000000",
    );
    assert_eq!(ciphertext, "0388dace60b6a392f328c2b971b2fe78");
    assert_eq!(tag, "ab6e47d42cec13bdf53a67b21257bddf");
}

#[test]
fn gcm_spec_case_4() {
    let (ciphertext, tag) = gcm_encrypt(
        "feffe9928665731c6d6a8f9467308308",
        "cafebabefacedbaddecaf888",
        "",
        "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72\
         1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255",
    );
    assert_eq!(
        ciphertext,
        "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e\
         21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091473f5985"
    );
    assert_eq!(tag, "4d5c2af327cd64a62cf35abd2ba6fab4");
}

#[test]
fn gcm_spec_case_5() {
    let (ciphertext, tag) = gcm_encrypt(
        "feffe9928665731c6d6a8f9467308308",
        "cafebabefacedbaddecaf888",
        "feedfacedeadbeeffeedfacedeadbeefabaddad2",
        "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72\
         1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
    );
    assert_eq!(
        ciphertext,
        "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e\
         21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091"
    );
    assert_eq!(tag, "5bc94fbc3221a5db94fae95ae7121a47");
}

#[test]
fn gcm_spec_case_6() {
    let (ciphertext, tag) = gcm_encrypt(
        "feffe9928665731c6d6a8f9467308308",
        "9313225df88406e555909c5aff5269aa6a7a9538534f7da1e4c303d2a318a728\
         c3c0c95156809539fcf0e2429a6b525416aedbf5a0de6a57a637b39b",
        "feedfacedeadbeeffeedfacedeadbeefabaddad2",
        "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72\
         1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
    );
    assert_eq!(
        ciphertext,
        "8ce24998625615b603a033aca13fb894be9112a5c3a211a8ba262a3cca7e2ca7\
         01e4a9a4fba43c90ccdcb281d48c7c6fd62875d2aca417034c34aee5"
    );
    assert_eq!(tag, "619cc5aefffe0bfa462af43c1699d050");
}

struct GcmVector {
    key: &'static str,
    nonce: &'static str,
    aad: &'static str,
    plaintext: &'static str,
    ciphertext: &'static str,
    tag: &'static str,
}

const CAVP_GCM: &[GcmVector] = &[
    GcmVector {
        key: "83f9d97d4ab759fddcc3ef54a0e2a8ec",
        nonce: "cf",
        aad: "6dd49eaeb4103dac8f97e3234946dd2d",
        plaintext: "77e6329cf9424f71c808df9170bfd298",
        ciphertext: "50de86a7a92a8a5ea33db5696b96cd77",
        tag: "aa181e84bc8b4bf5a68927c409d422cb",
    },
    GcmVector {
        key: "c939cc13397c1d37de6ae0e1cb7c423c",
        nonce: "b3d8cc017cbb89b39e0f67e2",
        aad: "24825602bd12a984e0092d3e448eda5f",
        plaintext: "c3b3c41f113a31b73d9a5cd432103069",
        ciphertext: "93fe7d9e9bfd10348a5606e5cafa7354",
        tag: "0032a1dc85f1c9786925a2e71d8272dd",
    },
    GcmVector {
        key: "bb4635d766dd0e4a7019d1724c736e1f2c016af9e29e7d3aa2c0de23e780af26",
        nonce: "ab",
        aad: "0f85c7dbeb674b7a70c35125d3619350",
        plaintext: "d05ce878d94662d1520b184b4bef3c45",
        ciphertext: "51baa26a6a719c1600645ff3bfdfa53b",
        tag: "6bd54e5184eb300934b392c32b7c1a6e",
    },
    GcmVector {
        key: "92e11dcdaa866f5ce790fd24501f92509aacf4cb8b1339d50c9c1240935dd08b",
        nonce: "ac93a1a6145299bde902f21a",
        aad: "1e0889016f67601c8ebea4943bc23ad6",
        plaintext: "2d71bcfa914e4ac045b2aa60955fad24",
        ciphertext: "8995ae2e6df3dbf96fac7b7137bae67f",
        tag: "eca5aa77d51d4a0a14d9c51e1da474ab",
    },
];

#[test]
fn gcm_cavp_vectors() {
    for vector in CAVP_GCM {
        let aead = AesGcm::new(&from_hex(vector.key)).unwrap();
        let nonce = from_hex(vector.nonce);
        let aad = from_hex(vector.aad);
        let mut buffer = from_hex(vector.plaintext);
        let tag = aead.encrypt_in_place(&nonce, &aad, &mut buffer).unwrap();
        assert_eq!(hex(&buffer), vector.ciphertext);
        assert_eq!(hex(&tag), vector.tag);

        let mut opened = buffer;
        aead.decrypt_in_place(&nonce, &aad, &mut opened, &tag)
            .unwrap();
        assert_eq!(hex(&opened), vector.plaintext);
    }
}

#[test]
fn gcm_detects_tag_tampering() {
    let aead = AesGcm::new(&[0u8; 16]).unwrap();
    let sealed = aead.encrypt(&[1u8; 12], b"aad", b"secret").unwrap();
    let mut tampered = sealed.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    assert_eq!(
        aead.decrypt(&[1u8; 12], b"aad", &tampered).err(),
        Some(CryptoError::AuthenticationFailed)
    );

    let mut buffer = b"secret".to_vec();
    let tag = aead
        .encrypt_in_place(&[1u8; 12], b"aad", &mut buffer)
        .unwrap();
    let ciphertext = buffer.clone();
    let mut bad_tag = tag;
    bad_tag[0] ^= 1;
    assert_eq!(
        aead.decrypt_in_place(&[1u8; 12], b"aad", &mut buffer, &bad_tag)
            .err(),
        Some(CryptoError::AuthenticationFailed)
    );
    assert_eq!(buffer, ciphertext, "failed decryption must not modify data");
}

#[test]
fn gcm_rejects_aad_mismatch() {
    let aead = AesGcm::new(&[2u8; 32]).unwrap();
    let sealed = aead.encrypt(&[3u8; 12], b"correct", b"data").unwrap();
    assert_eq!(
        aead.decrypt(&[3u8; 12], b"wrong", &sealed).err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn gcm_rejects_invalid_nonce_and_tag_lengths() {
    let aead = AesGcm::new(&[0u8; 16]).unwrap();
    assert!(matches!(
        aead.encrypt(b"", b"", b"data"),
        Err(CryptoError::InvalidInput(_))
    ));
    let sealed = aead.encrypt(&[0u8; 12], b"", b"data").unwrap();
    let mut buffer = b"data".to_vec();
    assert_eq!(
        aead.decrypt_in_place(&[0u8; 12], b"", &mut buffer, &sealed[..15])
            .err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        aead.decrypt(&[0u8; 12], b"", &sealed[..8]).err(),
        Some(CryptoError::InvalidLength)
    );
    // Arbitrary non-96-bit nonces are accepted.
    for nonce_len in [1, 8, 13, 64, 128] {
        let nonce = vec![7u8; nonce_len];
        let sealed = aead.encrypt(&nonce, b"aad", b"data").unwrap();
        assert_eq!(aead.decrypt(&nonce, b"aad", &sealed).unwrap(), b"data");
    }
}

#[test]
fn gcm_rejects_bad_key_length() {
    for length in [0, 8, 15, 17, 23, 25, 31, 33] {
        let key = vec![0u8; length];
        assert_eq!(AesGcm::new(&key).err(), Some(CryptoError::InvalidLength));
    }
}

// ---------------------------------------------------------------------------
// BLAKE2b and Argon2id
// ---------------------------------------------------------------------------

#[test]
fn blake2b_rfc7693() {
    assert_eq!(
        hex(&blake2b512(b"abc")),
        "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d1\
         7d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
    );
    assert_eq!(
        hex(&blake2b512(b"")),
        "786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419\
         d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce"
    );
    assert_eq!(blake2b(b"abc", 20).unwrap().len(), 20);
    assert!(blake2b(b"abc", 0).is_err());
    assert!(blake2b(b"abc", 65).is_err());
}

#[test]
fn argon2id_rfc9106_vector() {
    let params = Argon2Params {
        memory_kib: 32,
        iterations: 3,
        parallelism: 4,
        output_len: 32,
    };
    let tag = argon2id_raw(&[1u8; 32], &[2u8; 16], &[3u8; 8], &[4u8; 12], &params).unwrap();
    assert_eq!(
        hex(&tag),
        "0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659"
    );
}

#[test]
fn argon2id_hash_and_verify() {
    let salt = [7u8; 16];
    let encoded = argon2id_hash(b"correct horse", &salt, 64, 3, 2, 32).unwrap();
    assert!(encoded.starts_with("$argon2id$v=19$m=64,t=3,p=2$"));
    assert_eq!(
        encoded,
        argon2id_hash(b"correct horse", &salt, 64, 3, 2, 32).unwrap()
    );
    argon2id_verify(&encoded, b"correct horse").unwrap();
    assert_eq!(
        argon2id_verify(&encoded, b"wrong horse").err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn argon2id_rejects_malformed_encodings() {
    for bad in [
        "",
        "argon2id$v=19$m=32,t=3,p=1$c2FsdA$AAAA",
        "$argon2i$v=19$m=32,t=3,p=1$c2FsdA$AAAA",
        "$argon2id$v=16$m=32,t=3,p=1$c2FsdA$AAAA",
        "$argon2id$v=19$m=32,t=3$c2FsdA$AAAA",
        "$argon2id$v=19$m=32,x=1,t=3,p=1$c2FsdA$AAAA",
        "$argon2id$v=19$m=32,t=3,p=1$c2FsdA$AAAA$extra",
        "$argon2id$v=19$m=32,t=3,p=1$c2FsdA",
    ] {
        assert!(
            argon2id_verify(bad, b"password").is_err(),
            "accepted {bad:?}"
        );
    }
}

#[test]
fn argon2id_rejects_invalid_parameters() {
    let salt = [0u8; 16];
    assert!(argon2id_hash(b"pw", &salt, 4, 1, 1, 32).is_err());
    assert!(argon2id_hash(b"pw", &salt, 32, 0, 1, 32).is_err());
    assert!(argon2id_hash(b"pw", &salt, 32, 1, 0, 32).is_err());
    assert!(argon2id_hash(b"pw", &[0u8; 7], 32, 1, 1, 32).is_err());
    assert!(argon2id_hash(b"pw", &salt, 32, 1, 1, 3).is_err());
    assert!(argon2id_hash(b"pw", &salt, 1 << 21, 1, 1, 32).is_err());
}

// ---------------------------------------------------------------------------
// XChaCha20-Poly1305 (draft-irtf-cfrg-xchacha-03)
// ---------------------------------------------------------------------------

#[test]
fn hchacha20_draft_vector() {
    let key: Vec<u8> = (0..32).collect();
    let nonce = from_hex("000000090000004a0000000031415927");
    assert_eq!(
        hex(&hchacha20(&key, &nonce).unwrap()),
        "82413b4227b27bfed30e42508a877d73a0f9e4d58a74a853c12ec41326d3ecdc"
    );
    assert_eq!(
        hchacha20(&key, &[0u8; 15]).err(),
        Some(CryptoError::InvalidLength)
    );
}

#[test]
fn xchacha20poly1305_draft_vector() {
    let key = from_hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
    let nonce = from_hex("404142434445464748494a4b4c4d4e4f5051525354555657");
    let aad = from_hex("50515253c0c1c2c3c4c5c6c7");
    let aead = XChaCha20Poly1305::new(&key).unwrap();
    let sealed = aead.encrypt(&nonce, &aad, SUNSCREEN).unwrap();
    let (ciphertext, tag) = sealed.split_at(sealed.len() - 16);
    assert_eq!(
        hex(ciphertext),
        "bd6d179d3e83d43b9576579493c0e939572a1700252bfaccbed2902c21396cbb\
         731c7f1b0b4aa6440bf3a82f4eda7e39ae64c6708c54c216cb96b72e1213b452\
         2f8c9ba40db5d945b11b69b982c1bb9e3f3fac2bc369488f76b2383565d3fff9\
         21f9664c97637da9768812f615c68b13b52e"
    );
    assert_eq!(hex(tag), "c0875924c1c7987947deafd8780acf49");
    assert_eq!(aead.decrypt(&nonce, &aad, &sealed).unwrap(), SUNSCREEN);
}

#[test]
fn xchacha_rejects_bad_nonce_and_tampering() {
    assert_eq!(
        XChaCha20Poly1305::new(&[0u8; 31]).err(),
        Some(CryptoError::InvalidLength)
    );
    let aead = XChaCha20Poly1305::new(&[0u8; 32]).unwrap();
    assert_eq!(
        aead.encrypt(&[0u8; 23], b"", b"x").err(),
        Some(CryptoError::InvalidLength)
    );
    let mut sealed = aead.encrypt(&[0u8; 24], b"aad", b"data").unwrap();
    let last = sealed.len() - 1;
    sealed[last] ^= 1;
    assert_eq!(
        aead.decrypt(&[0u8; 24], b"aad", &sealed).err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

// ---------------------------------------------------------------------------
// HKDF-SHA-512
// ---------------------------------------------------------------------------

#[test]
fn hkdf_sha512_reference_vector() {
    let salt = b"salt";
    let ikm = b"input key material";
    let info = b"context";

    let prk = hkdf_sha512_extract(salt, ikm);
    assert_eq!(
        hex(&prk),
        "eb21b2c6b482ecc6346d064dc40ee40f96e8ef106d511617ab01ef7415443882\
         3d40e47ab56d99cedfc803b14d398541fdf15a103fbb72707cc449a1c88b1cdb"
    );
    let okm = hkdf_sha512_expand(&prk, info, 100).unwrap();
    assert_eq!(
        hex(&okm),
        "0d91dde5b192629286a8a248069d686f5f88514fa6f0489c148f614dfae98309\
         24b874f1d1c5de322428235486e7f47e2f4cc768641431387d2fe6a86682f938\
         9ec9ce8dab0c448810cc7a1b43d86d27d323890a18686442d02cfed30b6b35f8\
         8018744c"
    );
    assert_eq!(hkdf_sha512(salt, ikm, info, 100).unwrap(), okm);

    let prk = hkdf_sha512_extract(b"", b"");
    assert_eq!(
        hex(&prk),
        "b936cee86c9f87aa5d3c6f2e84cb5a4239a5fe50480a6ec66b70ab5b1f4ac673\
         0c6c515421b327ec1d69402e53dfb49ad7381eb067b338fd7b0cb22247225d47"
    );
    assert_eq!(
        hex(&hkdf_sha512_expand(&prk, b"", 42).unwrap()),
        "9d73c98e791e80ebe5b4cb45693aa32fdd44b5fa3edab3ec82f9d0f4d66905e2\
         215ad0d4ac20fe570da5"
    );
}

#[test]
fn hkdf_sha512_length_limits() {
    let prk = [0u8; 64];
    assert!(hkdf_sha512_expand(&prk, b"", 0).is_err());
    assert!(hkdf_sha512_expand(&prk, b"", 255 * 64 + 1).is_err());
    assert_eq!(
        hkdf_sha512_expand(&prk, b"", 255 * 64).unwrap().len(),
        255 * 64
    );
}

// ---------------------------------------------------------------------------
// Constant-time smoke tests
// ---------------------------------------------------------------------------

#[test]
fn aes_timing_smoke_test() {
    // Smoke test only: it cannot prove constant-time behaviour, it only
    // catches gross timing differences between very different keys.
    let block = [0x5au8; 16];
    let cipher_a = Aes::new(&[0x00; 16]).unwrap();
    let cipher_b = Aes::new(&[0xff; 16]).unwrap();
    let time_a = best_of(5, || {
        for _ in 0..50 {
            black_box(cipher_a.encrypt_block(black_box(&block)));
        }
    });
    let time_b = best_of(5, || {
        for _ in 0..50 {
            black_box(cipher_b.encrypt_block(black_box(&block)));
        }
    });
    assert_similar_timing(time_a, time_b);
}

#[test]
fn p256_timing_smoke_test() {
    // Smoke test only, with a deliberately loose bound.
    let key_a = from_hex("0000000000000000000000000000000000000000000000000000000000000001");
    let key_b = from_hex("c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721");
    let message = b"timing smoke test";
    let time_a = best_of(3, || {
        for _ in 0..2 {
            black_box(ecdsa_p256_sign(&key_a, message).unwrap());
        }
    });
    let time_b = best_of(3, || {
        for _ in 0..2 {
            black_box(ecdsa_p256_sign(&key_b, message).unwrap());
        }
    });
    assert_similar_timing(time_a, time_b);
}

// ---------------------------------------------------------------------------
// GCM truncated tags
// ---------------------------------------------------------------------------

#[test]
fn gcm_truncated_tag_roundtrip() {
    let aead = AesGcm::new(&[0u8; 16]).unwrap();
    let nonce = [9u8; 12];
    let full = aead.encrypt(&nonce, b"aad", b"data").unwrap();
    for tag_len in 12..=16 {
        let sealed = aead
            .encrypt_with_tag_len(&nonce, b"aad", b"data", tag_len)
            .unwrap();
        assert_eq!(sealed.len(), 4 + tag_len);
        assert_eq!(
            aead.decrypt_with_tag_len(&nonce, b"aad", &sealed, tag_len)
                .unwrap(),
            b"data"
        );
        assert_eq!(&sealed[4..], &full[4..4 + tag_len]);
    }
}

#[test]
fn gcm_rejects_short_tag_lengths() {
    let aead = AesGcm::new(&[0u8; 16]).unwrap();
    for tag_len in [0, 1, 8, 11, 17, 32] {
        assert_eq!(
            aead.encrypt_with_tag_len(&[0u8; 12], b"", b"x", tag_len)
                .err(),
            Some(CryptoError::InvalidLength)
        );
        assert_eq!(
            aead.decrypt_with_tag_len(&[0u8; 12], b"", &[0u8; 32], tag_len)
                .err(),
            Some(CryptoError::InvalidLength)
        );
    }
}

#[test]
fn gcm_truncated_tag_detects_tampering() {
    let aead = AesGcm::new(&[1u8; 32]).unwrap();
    let nonce = [2u8; 12];
    for tag_len in 12..=16 {
        let mut sealed = aead
            .encrypt_with_tag_len(&nonce, b"aad", b"secret", tag_len)
            .unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert_eq!(
            aead.decrypt_with_tag_len(&nonce, b"aad", &sealed, tag_len)
                .err(),
            Some(CryptoError::AuthenticationFailed)
        );
    }
}

#[test]
fn gcm_truncated_tag_requires_exact_tag_length() {
    let aead = AesGcm::new(&[0u8; 16]).unwrap();
    let mut buffer = b"x".to_vec();
    assert_eq!(
        aead.decrypt_in_place_with_tag_len(&[0u8; 12], b"", &mut buffer, &[0u8; 11], 12)
            .err(),
        Some(CryptoError::InvalidLength)
    );
}
