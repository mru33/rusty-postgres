//! Deterministic property tests: AEAD round-trips and tamper detection,
//! streaming hashes, KDF length/prefix invariants and encoding round-trips.

use rusty_crypto::{
    AesGcm, ChaCha20Poly1305, Sha256, base64_decode, base64_encode, hex_decode, hex_encode,
    hkdf_sha256_expand, hkdf_sha256_extract, hmac_sha256, pbkdf2_hmac_sha256,
};

/// Small deterministic xorshift generator: reproducible input without a
/// dependency on the OS random source.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn fill(&mut self, buffer: &mut [u8]) {
        for chunk in buffer.chunks_mut(8) {
            let word = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        self.fill(&mut out);
        out
    }
}

#[test]
fn chacha20poly1305_roundtrip_and_tamper_detection() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let key = rng.bytes(32);
    let aead = ChaCha20Poly1305::new(&key).unwrap();
    for len in [0usize, 1, 15, 16, 17, 63, 64, 65, 255, 1024] {
        let nonce = rng.bytes(12);
        let aad = rng.bytes(len % 23);
        let plaintext = rng.bytes(len);
        let sealed = aead.encrypt(&nonce, &aad, &plaintext).unwrap();
        assert_eq!(sealed.len(), plaintext.len() + 16);
        assert_eq!(aead.decrypt(&nonce, &aad, &sealed).unwrap(), plaintext);

        let mut tampered = sealed.clone();
        let index = (rng.next_u64() as usize) % tampered.len();
        tampered[index] ^= 1 << (rng.next_u64() % 8);
        assert!(aead.decrypt(&nonce, &aad, &tampered).is_err());
        assert!(aead.decrypt(&nonce, b"different aad", &sealed).is_err());
    }
}

#[test]
fn aes_gcm_roundtrip_and_tamper_detection() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for key_len in [16usize, 32] {
        let key = rng.bytes(key_len);
        let aead = AesGcm::new(&key).unwrap();
        for len in [0usize, 1, 16, 17, 100, 4096] {
            let nonce = rng.bytes(12);
            let plaintext = rng.bytes(len);
            let sealed = aead.encrypt(&nonce, b"aad", &plaintext).unwrap();
            assert_eq!(aead.decrypt(&nonce, b"aad", &sealed).unwrap(), plaintext);
            let mut tampered = sealed.clone();
            tampered[0] ^= 0x80;
            assert!(aead.decrypt(&nonce, b"aad", &tampered).is_err());
        }
    }
}

#[test]
fn sha256_streaming_matches_one_shot() {
    let mut rng = Rng(0xdead_beef_cafe_f00d);
    for len in [0usize, 1, 55, 56, 63, 64, 65, 127, 128, 1000, 10_000] {
        let data = rng.bytes(len);
        let expected = Sha256::digest(&data);
        let mut hasher = Sha256::new();
        let mut offset = 0;
        while offset < data.len() {
            let chunk = 1 + (rng.next_u64() as usize) % 37;
            let end = (offset + chunk).min(data.len());
            hasher.update(&data[offset..end]);
            offset = end;
        }
        assert_eq!(hasher.finalize(), expected);
    }
}

#[test]
fn hmac_is_deterministic_and_key_sensitive() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let data = rng.bytes(300);
    let key_a = rng.bytes(32);
    let key_b = rng.bytes(32);
    assert_eq!(hmac_sha256(&key_a, &data), hmac_sha256(&key_a, &data));
    assert_ne!(hmac_sha256(&key_a, &data), hmac_sha256(&key_b, &data));
}

#[test]
fn pbkdf2_is_deterministic_and_length_exact() {
    let salt = b"property-test-salt";
    for len in [1usize, 16, 32, 48, 64, 100] {
        let a = pbkdf2_hmac_sha256(b"password", salt, 1000, len).unwrap();
        let b = pbkdf2_hmac_sha256(b"password", salt, 1000, len).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.len(), len);
    }
    assert_ne!(
        pbkdf2_hmac_sha256(b"password", salt, 1000, 32).unwrap(),
        pbkdf2_hmac_sha256(b"password", salt, 1001, 32).unwrap()
    );
}

#[test]
fn hkdf_expand_is_prefix_consistent() {
    let prk = hkdf_sha256_extract(b"salt", b"input key material");
    let long = hkdf_sha256_expand(&prk, b"info", 96).unwrap();
    for len in [1usize, 16, 32, 48, 96] {
        let short = hkdf_sha256_expand(&prk, b"info", len).unwrap();
        assert_eq!(short, long[..len]);
    }
}

#[test]
fn encoding_roundtrips() {
    let mut rng = Rng(0xfeed_face_0000_1111);
    for len in [0usize, 1, 2, 3, 4, 31, 32, 255] {
        let data = rng.bytes(len);
        assert_eq!(base64_decode(&base64_encode(&data)).unwrap(), data);
        assert_eq!(hex_decode(&hex_encode(&data)).unwrap(), data);
    }
}
