//! Published test vectors and behavioural tests for `rusty_crypto`.

use rusty_crypto::{
    ChaCha20, ChaCha20Poly1305, CryptoError, Md5, ScramClient, ScramServer, Sha256, Sha512,
    base64_decode, base64_encode, chacha20_block, chacha20_xor, ct_eq, hex_decode, hex_encode,
    hkdf_sha256, hkdf_sha256_expand, hkdf_sha256_extract, hmac_sha256, hmac_sha512,
    parse_scram_sha256_verifier, pbkdf2_hmac_sha256, poly1305, random_bytes, saslprep,
    scram_sha256_client, scram_sha256_keys, scram_sha256_server, scram_sha256_verifier, zeroize,
};

fn from_hex(text: &str) -> Vec<u8> {
    hex_decode(text).expect("test vector is valid hex")
}

fn to_hex(bytes: &[u8]) -> String {
    hex_encode(bytes)
}

fn million_a() -> Vec<u8> {
    vec![b'a'; 1_000_000]
}

// ---------------------------------------------------------------------------
// SHA-256 / SHA-512 / MD5
// ---------------------------------------------------------------------------

#[test]
fn sha256_known_vectors() {
    assert_eq!(
        to_hex(&Sha256::digest(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        to_hex(&Sha256::digest(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        to_hex(&Sha256::digest(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn sha256_million_a() {
    assert_eq!(
        to_hex(&Sha256::digest(&million_a())),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn sha256_streaming_matches_one_shot() {
    let data: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
    let expected = Sha256::digest(&data);
    for chunk_size in [1, 3, 7, 63, 64, 65, 128] {
        let mut hasher = Sha256::new();
        for chunk in data.chunks(chunk_size) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finalize(), expected, "chunk size {chunk_size}");
    }
}

#[test]
fn sha512_known_vectors() {
    assert_eq!(
        to_hex(&Sha512::digest(b"")),
        "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce\
         47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
            .replace(' ', "")
    );
    assert_eq!(
        to_hex(&Sha512::digest(b"abc")),
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
         2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
            .replace(' ', "")
    );
}

#[test]
fn sha512_million_a() {
    assert_eq!(
        to_hex(&Sha512::digest(&million_a())),
        "e718483d0ce769644e2e42c7bc15b4638e1f98b13b2044285632a803afa973eb\
         de0ff244877ea60a4cb0432ce577c31beb009c5c2c49aa2e4eadb217ad8cc09b"
            .replace(' ', "")
    );
}

#[test]
fn sha512_streaming_matches_one_shot() {
    let data: Vec<u8> = (0..400u32).map(|i| (i % 253) as u8).collect();
    let expected = Sha512::digest(&data);
    for chunk_size in [1, 5, 127, 128, 129, 256] {
        let mut hasher = Sha512::new();
        for chunk in data.chunks(chunk_size) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finalize(), expected, "chunk size {chunk_size}");
    }
}

#[test]
fn md5_rfc1321_vectors() {
    let cases: &[(&[u8], &str)] = &[
        (b"", "d41d8cd98f00b204e9800998ecf8427e"),
        (b"a", "0cc175b9c0f1b6a831c399e269772661"),
        (b"abc", "900150983cd24fb0d6963f7d28e17f72"),
        (b"message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
        (
            b"abcdefghijklmnopqrstuvwxyz",
            "c3fcd3d76192e4007dfb496cca67e13b",
        ),
        (
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
            "d174ab98d277d9f5a5611c2c9f419d9f",
        ),
        (
            b"12345678901234567890123456789012345678901234567890123456789012345678901234567890",
            "57edf4a22be3c955ac49da2e2107b67a",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(to_hex(&Md5::digest(input)), *expected);
    }
}

#[test]
fn md5_million_a() {
    assert_eq!(
        to_hex(&Md5::digest(&million_a())),
        "7707d6ae4e027c70eea2a935c2296f21"
    );
}

#[test]
fn md5_streaming_matches_one_shot() {
    let data: Vec<u8> = (0..200u32).map(|i| (i % 249) as u8).collect();
    let expected = Md5::digest(&data);
    let mut hasher = Md5::new();
    for chunk in data.chunks(9) {
        hasher.update(chunk);
    }
    assert_eq!(hasher.finalize(), expected);
}

// ---------------------------------------------------------------------------
// HMAC (RFC 4231)
// ---------------------------------------------------------------------------

#[test]
fn hmac_sha256_rfc4231() {
    assert_eq!(
        to_hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        to_hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(
        to_hex(&hmac_sha256(&[0xaa; 20], &[0xdd; 50])),
        "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
    );
    let key: Vec<u8> = (1..=25).collect();
    assert_eq!(
        to_hex(&hmac_sha256(&key, &[0xcd; 50])),
        "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b"
    );
    assert_eq!(
        to_hex(&hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
    let long_data = b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.";
    assert_eq!(
        to_hex(&hmac_sha256(&[0xaa; 131], long_data)),
        "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"
    );
}

#[test]
fn hmac_sha512_rfc4231() {
    assert_eq!(
        to_hex(&hmac_sha512(&[0x0b; 20], b"Hi There")),
        "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cde\
         daa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854"
            .replace(' ', "")
    );
    assert_eq!(
        to_hex(&hmac_sha512(b"Jefe", b"what do ya want for nothing?")),
        "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea250554\
         9758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
            .replace(' ', "")
    );
    assert_eq!(
        to_hex(&hmac_sha512(&[0xaa; 20], &[0xdd; 50])),
        "fa73b0089d56a284efb0f0756c890be9b1b5dbdd8ee81a3655f83e33b2279d39\
         bf3e848279a722c806b485a47e67c807b946a337bee8942674278859e13292fb"
            .replace(' ', "")
    );
    let key: Vec<u8> = (1..=25).collect();
    assert_eq!(
        to_hex(&hmac_sha512(&key, &[0xcd; 50])),
        "b0ba465637458c6990e5a8c5f61d4af7e576d97ff94b872de76f8050361ee3db\
         a91ca5c11aa25eb4d679275cc5788063a5f19741120c4f2de2adebeb10a298dd"
            .replace(' ', "")
    );
    assert_eq!(
        to_hex(&hmac_sha512(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "80b24263c7c1a3ebb71493c1dd7be8b49b46d1f41b4aeec1121b013783f8f352\
         6b56d037e05f2598bd0fd2215d6a1e5295e64f73f63f0aec8b915a985d786598"
            .replace(' ', "")
    );
}

#[test]
fn hmac_truncated_and_long_key_equivalence() {
    // RFC 4231 case 5, truncated to 128 bits.
    assert_eq!(
        to_hex(&hmac_sha256(&[0x0c; 20], b"Test With Truncation")[..16]),
        "a3b6167473100ee06e0c796c2955552b"
    );
    assert_eq!(
        to_hex(&hmac_sha512(&[0x0c; 20], b"Test With Truncation")[..16]),
        "415fad6271580a531d4179bc891d87a6"
    );
    // A key longer than the block size is equivalent to hashing it first.
    let long_key = [0xaa; 200];
    assert_eq!(
        hmac_sha256(&long_key, b"data"),
        hmac_sha256(&Sha256::digest(&long_key), b"data")
    );
    assert_eq!(
        hmac_sha512(&long_key, b"data"),
        hmac_sha512(&Sha512::digest(&long_key), b"data")
    );
}

// ---------------------------------------------------------------------------
// PBKDF2 (RFC 6070 parameter sets, HMAC-SHA-256)
// ---------------------------------------------------------------------------

#[test]
fn pbkdf2_hmac_sha256_known_vectors() {
    assert_eq!(
        to_hex(&pbkdf2_hmac_sha256(b"password", b"salt", 1, 32).unwrap()),
        "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
    );
    assert_eq!(
        to_hex(&pbkdf2_hmac_sha256(b"password", b"salt", 2, 32).unwrap()),
        "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
    );
    assert_eq!(
        to_hex(&pbkdf2_hmac_sha256(b"password", b"salt", 4096, 32).unwrap()),
        "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
    );
    assert_eq!(
        to_hex(
            &pbkdf2_hmac_sha256(
                b"passwordPASSWORDpassword",
                b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
                4096,
                40
            )
            .unwrap()
        ),
        "348c89dbcbd32b2f32d814b8116e84cf2b17347ebc1800181c4e2a1fb8dd53e1\
         c635518c7dac47e9"
            .replace(' ', "")
    );
    assert_eq!(
        to_hex(&pbkdf2_hmac_sha256(b"pass\0word", b"sa\0lt", 4096, 16).unwrap()),
        "89b69d0516f829893c696226650a8687"
    );
}

#[test]
fn pbkdf2_rejects_invalid_parameters() {
    assert!(matches!(
        pbkdf2_hmac_sha256(b"p", b"s", 0, 32),
        Err(CryptoError::InvalidInput(_))
    ));
    assert!(matches!(
        pbkdf2_hmac_sha256(b"p", b"s", 1, 0),
        Err(CryptoError::InvalidInput(_))
    ));
}

// ---------------------------------------------------------------------------
// HKDF (RFC 5869)
// ---------------------------------------------------------------------------

#[test]
fn hkdf_rfc5869_case1() {
    let ikm = [0x0b; 22];
    let salt = from_hex("000102030405060708090a0b0c");
    let info = from_hex("f0f1f2f3f4f5f6f7f8f9");
    let prk = hkdf_sha256_extract(&salt, &ikm);
    assert_eq!(
        to_hex(&prk),
        "077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5"
    );
    let okm = hkdf_sha256_expand(&prk, &info, 42).unwrap();
    assert_eq!(
        to_hex(&okm),
        "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf\
         34007208d5b887185865"
            .replace(' ', "")
    );
    assert_eq!(hkdf_sha256(&salt, &ikm, &info, 42).unwrap(), okm);
}

#[test]
fn hkdf_rfc5869_case2() {
    let ikm: Vec<u8> = (0..80).collect();
    let salt: Vec<u8> = (96..176).collect();
    let info: Vec<u8> = (176u16..256).map(|b| b as u8).collect();
    let prk = hkdf_sha256_extract(&salt, &ikm);
    assert_eq!(
        to_hex(&prk),
        "06a6b88c5853361a06104c9ceb35b45cef760014904671014a193f40c15fc244"
    );
    let okm = hkdf_sha256_expand(&prk, &info, 82).unwrap();
    assert_eq!(
        to_hex(&okm),
        "b11e398dc80327a1c8e7f78c596a49344f012eda2d4efad8a050cc4c19afa97c\
         59045a99cac7827271cb41c65e590e09da3275600c2f09b8367793a9aca3db71\
         cc30c58179ec3e87c14c01d5c1f3434f1d87"
            .replace(' ', "")
    );
}

#[test]
fn hkdf_rfc5869_case3() {
    let ikm = [0x0b; 22];
    let prk = hkdf_sha256_extract(b"", &ikm);
    assert_eq!(
        to_hex(&prk),
        "19ef24a32c717b167f33a91d6f648bdf96596776afdb6377ac434c1c293ccb04"
    );
    assert_eq!(
        to_hex(&hkdf_sha256_expand(&prk, b"", 42).unwrap()),
        "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d\
         9d201395faa4b61a96c8"
            .replace(' ', "")
    );
}

#[test]
fn hkdf_rejects_invalid_length() {
    let prk = [0u8; 32];
    assert!(hkdf_sha256_expand(&prk, b"", 0).is_err());
    assert!(hkdf_sha256_expand(&prk, b"", 255 * 32 + 1).is_err());
    assert_eq!(
        hkdf_sha256_expand(&prk, b"", 255 * 32).unwrap().len(),
        255 * 32
    );
}

// ---------------------------------------------------------------------------
// ChaCha20 (RFC 8439)
// ---------------------------------------------------------------------------

fn sunscreen() -> &'static [u8] {
    b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it."
}

#[test]
fn chacha20_block_rfc8439() {
    let key: Vec<u8> = (0..32).collect();
    let nonce = from_hex("000000090000004a00000000");
    assert_eq!(
        to_hex(&chacha20_block(&key, &nonce, 1).unwrap()),
        "10f1e7e4d13b5915500fdd1fa32071c4c7d1f4c733c068030422aa9ac3d46c4e\
         d2826446079faa0914c2d705d98b02a2b5129cd1de164eb9cbd083e8a2503c4e"
            .replace(' ', "")
    );
}

#[test]
fn chacha20_encryption_rfc8439() {
    let key: Vec<u8> = (0..32).collect();
    let nonce = from_hex("000000000000004a00000000");
    let ciphertext = chacha20_xor(&key, &nonce, 1, sunscreen()).unwrap();
    assert_eq!(
        to_hex(&ciphertext),
        "6e2e359a2568f98041ba0728dd0d6981e97e7aec1d4360c20a27afccfd9fae0b\
         f91b65c5524733ab8f593dabcd62b3571639d624e65152ab8f530c359f0861d8\
         07ca0dbf500d6a6156a38e088a22b65e52bc514d16ccf806818ce91ab7793736\
         5af90bbf74a35be6b40b8eedf2785e42874d"
            .replace(' ', "")
    );
    assert_eq!(
        chacha20_xor(&key, &nonce, 1, &ciphertext).unwrap(),
        sunscreen()
    );
}

#[test]
fn chacha20_streaming_matches_one_shot() {
    let key = [7u8; 32];
    let nonce = [9u8; 12];
    let data: Vec<u8> = (0..200u32).map(|i| i as u8).collect();
    let one_shot = chacha20_xor(&key, &nonce, 5, &data).unwrap();
    let mut cipher = ChaCha20::new(&key, &nonce, 5).unwrap();
    let mut chunked = data.clone();
    for chunk in chunked.chunks_mut(13) {
        cipher.apply_keystream(chunk);
    }
    assert_eq!(chunked, one_shot);
}

#[test]
fn chacha20_rejects_bad_lengths() {
    assert_eq!(
        ChaCha20::new(&[0u8; 31], &[0u8; 12], 0).err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        ChaCha20::new(&[0u8; 32], &[0u8; 11], 0).err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        chacha20_block(&[0u8; 16], &[0u8; 12], 0).err(),
        Some(CryptoError::InvalidLength)
    );
}

// ---------------------------------------------------------------------------
// Poly1305 (RFC 8439)
// ---------------------------------------------------------------------------

#[test]
fn poly1305_rfc8439() {
    let key = from_hex("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b");
    let tag = poly1305(b"Cryptographic Forum Research Group", &key).unwrap();
    assert_eq!(to_hex(&tag), "a8061dc1305136c6c22b8baf0c0127a9");
}

#[test]
fn poly1305_rejects_bad_key_length() {
    assert_eq!(
        poly1305(b"message", &[0u8; 31]).err(),
        Some(CryptoError::InvalidLength)
    );
}

// ---------------------------------------------------------------------------
// ChaCha20-Poly1305 AEAD (RFC 8439)
// ---------------------------------------------------------------------------

const AEAD_KEY: &str = "808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f";
const AEAD_NONCE: &str = "070000004041424344454647";
const AEAD_AAD: &str = "50515253c0c1c2c3c4c5c6c7";
const AEAD_CIPHERTEXT: &str = "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6\
3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b369\
2ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc3\
ff4def08e4b7a9de576d26586cec64b6116";
const AEAD_TAG: &str = "1ae10b594f09e26a7e902ecbd0600691";

fn aead() -> ChaCha20Poly1305 {
    ChaCha20Poly1305::new(&from_hex(AEAD_KEY)).unwrap()
}

fn aead_nonce() -> Vec<u8> {
    from_hex(AEAD_NONCE)
}

fn aead_aad() -> Vec<u8> {
    from_hex(AEAD_AAD)
}

#[test]
fn chacha20poly1305_rfc8439_encrypt() {
    let sealed = aead()
        .encrypt(&aead_nonce(), &aead_aad(), sunscreen())
        .unwrap();
    let (ciphertext, tag) = sealed.split_at(sealed.len() - 16);
    assert_eq!(to_hex(ciphertext), AEAD_CIPHERTEXT.replace(' ', ""));
    assert_eq!(to_hex(tag), AEAD_TAG);
}

#[test]
fn chacha20poly1305_rfc8439_decrypt() {
    let mut sealed = from_hex(&AEAD_CIPHERTEXT.replace(' ', ""));
    sealed.extend_from_slice(&from_hex(AEAD_TAG));
    assert_eq!(
        aead().decrypt(&aead_nonce(), &aead_aad(), &sealed).unwrap(),
        sunscreen()
    );
}

#[test]
fn chacha20poly1305_in_place_roundtrip() {
    let mut buffer = sunscreen().to_vec();
    let tag = aead()
        .encrypt_in_place(&aead_nonce(), &aead_aad(), &mut buffer)
        .unwrap();
    assert_ne!(buffer, sunscreen());
    aead()
        .decrypt_in_place(&aead_nonce(), &aead_aad(), &mut buffer, &tag)
        .unwrap();
    assert_eq!(buffer, sunscreen());
}

#[test]
fn aead_detects_tag_tampering() {
    let nonce = [1u8; 12];
    let sealed = aead().encrypt(&nonce, b"aad", b"secret").unwrap();
    let mut tampered = sealed.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    assert_eq!(
        aead().decrypt(&nonce, b"aad", &tampered).err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn aead_detects_ciphertext_tampering() {
    let nonce = [2u8; 12];
    let sealed = aead().encrypt(&nonce, b"aad", b"secret").unwrap();
    let mut tampered = sealed.clone();
    tampered[0] ^= 0x80;
    assert_eq!(
        aead().decrypt(&nonce, b"aad", &tampered).err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn aead_rejects_wrong_aad() {
    let nonce = [3u8; 12];
    let sealed = aead().encrypt(&nonce, b"correct", b"secret").unwrap();
    assert_eq!(
        aead().decrypt(&nonce, b"wrong", &sealed).err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn aead_rejects_wrong_nonce() {
    let sealed = aead().encrypt(&[4u8; 12], b"aad", b"secret").unwrap();
    assert_eq!(
        aead().decrypt(&[5u8; 12], b"aad", &sealed).err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn aead_decrypt_failure_leaves_buffer_untouched() {
    let nonce = [6u8; 12];
    let mut buffer = b"secret".to_vec();
    let tag = aead()
        .encrypt_in_place(&nonce, b"aad", &mut buffer)
        .unwrap();
    let ciphertext = buffer.clone();
    let mut bad_tag = tag;
    bad_tag[0] ^= 1;
    assert_eq!(
        aead()
            .decrypt_in_place(&nonce, b"aad", &mut buffer, &bad_tag)
            .err(),
        Some(CryptoError::AuthenticationFailed)
    );
    assert_eq!(buffer, ciphertext);
}

#[test]
fn aead_rejects_invalid_lengths() {
    assert_eq!(
        ChaCha20Poly1305::new(&[0u8; 16]).err(),
        Some(CryptoError::InvalidLength)
    );
    let aead = aead();
    assert_eq!(
        aead.encrypt(&[0u8; 11], b"", b"data").err(),
        Some(CryptoError::InvalidLength)
    );
    let sealed = aead.encrypt(&[0u8; 12], b"", b"data").unwrap();
    let mut buffer = b"data".to_vec();
    assert_eq!(
        aead.decrypt_in_place(&[0u8; 12], b"", &mut buffer, &sealed[..15])
            .err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        aead.decrypt(&[0u8; 11], b"", &sealed).err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        aead.decrypt(&[0u8; 12], b"", &[0u8; 8]).err(),
        Some(CryptoError::InvalidLength)
    );
}

#[test]
fn aead_empty_plaintext_roundtrip() {
    let nonce = [7u8; 12];
    let sealed = aead().encrypt(&nonce, b"", b"").unwrap();
    assert_eq!(sealed.len(), 16);
    assert_eq!(
        aead().decrypt(&nonce, b"", &sealed).unwrap(),
        Vec::<u8>::new()
    );
}

// ---------------------------------------------------------------------------
// Base64 / hex
// ---------------------------------------------------------------------------

#[test]
fn base64_rfc4648_vectors() {
    let cases: &[(&[u8], &str)] = &[
        (b"", ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foob", "Zm9vYg=="),
        (b"fooba", "Zm9vYmE="),
        (b"foobar", "Zm9vYmFy"),
    ];
    for (input, expected) in cases {
        assert_eq!(base64_encode(input), *expected);
        assert_eq!(base64_decode(expected).unwrap(), *input);
    }
}

#[test]
fn base64_roundtrips_binary_data() {
    let data: Vec<u8> = (0..=255u8).collect();
    for len in 0..data.len() {
        let encoded = base64_encode(&data[..len]);
        assert_eq!(base64_decode(&encoded).unwrap(), data[..len]);
    }
}

#[test]
fn base64_rejects_malformed_input() {
    for bad in [
        "Zg=", "Zg===", "Z", "Zg$=", "Zg==Zg==", "Zh==", "Z===", "Zg== ",
    ] {
        assert!(base64_decode(bad).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn hex_roundtrip_and_case() {
    assert_eq!(hex_encode(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
    assert_eq!(
        hex_decode("DEADBEEF").unwrap(),
        vec![0xde, 0xad, 0xbe, 0xef]
    );
    assert_eq!(
        hex_decode("deadbeef").unwrap(),
        vec![0xde, 0xad, 0xbe, 0xef]
    );
    let data: Vec<u8> = (0..=255u8).collect();
    assert_eq!(hex_decode(&hex_encode(&data)).unwrap(), data);
}

#[test]
fn hex_rejects_invalid_input() {
    assert!(hex_decode("abc").is_err());
    assert!(hex_decode("zz").is_err());
    assert!(hex_decode("0g").is_err());
}

// ---------------------------------------------------------------------------
// Constant-time equality, zeroize, randomness
// ---------------------------------------------------------------------------

#[test]
fn ct_eq_semantics() {
    assert!(ct_eq(b"", b""));
    assert!(ct_eq(b"same", b"same"));
    assert!(!ct_eq(b"same", b"diff"));
    assert!(!ct_eq(b"short", b"longer"));
    assert!(!ct_eq(b"a", b"b"));
    let a = [0u8; 64];
    let mut b = a;
    b[63] = 1;
    assert!(!ct_eq(&a, &b), "difference in the last byte must be found");
}

#[test]
fn zeroize_clears_buffer() {
    let mut buffer = [0xffu8; 32];
    zeroize(&mut buffer);
    assert!(buffer.iter().all(|byte| *byte == 0));
    zeroize(&mut []);
}

#[cfg(unix)]
#[test]
fn random_bytes_are_not_constant() {
    let mut first = [0u8; 32];
    random_bytes(&mut first).expect("/dev/urandom is available on unix");
    assert!(first.iter().any(|byte| *byte != 0));
    let mut second = [0u8; 32];
    random_bytes(&mut second).unwrap();
    assert_ne!(first, second);
}

// ---------------------------------------------------------------------------
// SASLprep and SCRAM-SHA-256
// ---------------------------------------------------------------------------

#[test]
fn saslprep_maps_and_rejects() {
    assert_eq!(saslprep("plain ASCII").unwrap(), "plain ASCII");
    assert_eq!(saslprep("a\u{00A0}b").unwrap(), "a b");
    assert_eq!(saslprep("a\u{2007}b").unwrap(), "a b");
    assert_eq!(saslprep("a\u{00AD}b").unwrap(), "ab");
    assert!(saslprep("bell\u{0007}").is_err());
    assert!(saslprep("caf\u{00E9}").is_err());
}

#[test]
fn scram_roundtrip_client_server() {
    let salt = from_hex("0102030405060708090a0b0c0d0e0f10");
    let verifier = scram_sha256_verifier("hunter2", &salt, 4096).unwrap();
    let mut server = ScramServer::new(&verifier, "servernonce").unwrap();
    let mut client = ScramClient::new("alice", "hunter2", "clientnonce").unwrap();

    let client_first = client.client_first();
    assert!(client_first.starts_with("n,,n=alice,r=clientnonce"));
    let server_first = server.handle_client_first(&client_first).unwrap();
    assert!(server_first.starts_with("r=clientnonceservernonce,s="));
    client.handle_server_first(&server_first).unwrap();
    let client_final = client.client_final().unwrap();
    let server_final = server.handle_client_final(&client_final).unwrap();
    client.verify_server_final(&server_final).unwrap();
}

#[test]
fn scram_one_shot_helpers_agree() {
    let salt = from_hex("a0a1a2a3a4a5a6a7a8a9aaabacadaeaf");
    let verifier = scram_sha256_verifier("pencil", &salt, 4096).unwrap();

    let mut server = ScramServer::new(&verifier, "srv-nonce").unwrap();
    let mut client = ScramClient::new("user", "pencil", "cli-nonce").unwrap();
    let client_first = client.client_first();
    let server_first = server.handle_client_first(&client_first).unwrap();
    client.handle_server_first(&server_first).unwrap();
    let client_final = client.client_final().unwrap();
    let server_final = server.handle_client_final(&client_final).unwrap();

    let (first, last) =
        scram_sha256_server(&verifier, "srv-nonce", &client_first, &client_final).unwrap();
    assert_eq!(first, server_first);
    assert_eq!(last, server_final);
    assert_eq!(
        scram_sha256_client(
            "pencil",
            client.client_first_bare(),
            &server_first,
            &server_final
        )
        .unwrap(),
        client_final
    );
}

#[test]
fn scram_matches_reference_implementation() {
    // Reference values computed with Python's hashlib/hmac for the RFC 5802
    // example exchange parameters (SHA-256 instead of the RFC's SHA-1).
    let salt = b"QSXCR+Q6sek8bf92";
    let verifier = scram_sha256_verifier("pencil", salt, 4096).unwrap();
    let mut server = ScramServer::new(&verifier, "3rfcNHYJY1ZVvWVs7j").unwrap();
    let mut client = ScramClient::new("user", "pencil", "fyko+d2lbbFgONRv9qkxdawL").unwrap();

    let client_first = client.client_first();
    let server_first = server.handle_client_first(&client_first).unwrap();
    assert_eq!(
        server_first,
        "r=fyko+d2lbbFgONRv9qkxdawL3rfcNHYJY1ZVvWVs7j,s=UVNYQ1IrUTZzZWs4YmY5Mg==,i=4096"
    );
    client.handle_server_first(&server_first).unwrap();
    let client_final = client.client_final().unwrap();
    assert_eq!(
        client_final,
        "c=biws,r=fyko+d2lbbFgONRv9qkxdawL3rfcNHYJY1ZVvWVs7j,p=imFvw5zP1ncE5crEmw5S7u0YyS64GYKMlwzARRH9x9k="
    );
    let server_final = server.handle_client_final(&client_final).unwrap();
    assert_eq!(
        server_final,
        "v=/UQJRrgO4OI/hXIGIYWLUpR1mFL4me+4IxZKcRu525I="
    );
    client.verify_server_final(&server_final).unwrap();
}

#[test]
fn scram_wrong_password_is_rejected() {
    let verifier = scram_sha256_verifier("correct", b"saltsaltsaltsalt", 4096).unwrap();
    let mut server = ScramServer::new(&verifier, "sn").unwrap();
    let mut client = ScramClient::new("user", "wrong", "cn").unwrap();
    let client_first = client.client_first();
    let server_first = server.handle_client_first(&client_first).unwrap();
    client.handle_server_first(&server_first).unwrap();
    let client_final = client.client_final().unwrap();
    assert_eq!(
        server.handle_client_final(&client_final).err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn scram_client_rejects_bad_server_signature() {
    let verifier = scram_sha256_verifier("pw", b"saltsaltsaltsalt", 4096).unwrap();
    let mut server = ScramServer::new(&verifier, "sn").unwrap();
    let mut client = ScramClient::new("user", "pw", "cn").unwrap();
    let client_first = client.client_first();
    let server_first = server.handle_client_first(&client_first).unwrap();
    client.handle_server_first(&server_first).unwrap();
    let client_final = client.client_final().unwrap();
    let server_final = server.handle_client_final(&client_final).unwrap();

    let mut signature = base64_decode(&server_final[2..]).unwrap();
    signature[0] ^= 1;
    let tampered = format!("v={}", base64_encode(&signature));
    assert_eq!(
        client.verify_server_final(&tampered).err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn scram_rejects_nonce_mismatch() {
    let mut client = ScramClient::new("user", "pw", "clientnonce").unwrap();
    let result = client.handle_server_first("r=othernonce,s=c2FsdA==,i=4096");
    assert!(matches!(result, Err(CryptoError::InvalidInput(_))));
    // A server nonce that is merely equal to the client nonce is also invalid.
    let result = client.handle_server_first("r=clientnonce,s=c2FsdA==,i=4096");
    assert!(matches!(result, Err(CryptoError::InvalidInput(_))));
}

#[test]
fn scram_server_rejects_channel_binding_mismatch() {
    let verifier = scram_sha256_verifier("pw", b"saltsaltsaltsalt", 4096).unwrap();
    let mut server = ScramServer::new(&verifier, "sn").unwrap();
    let mut client = ScramClient::new("user", "pw", "cn").unwrap();
    let server_first = server.handle_client_first(&client.client_first()).unwrap();
    client.handle_server_first(&server_first).unwrap();
    let client_final = client.client_final().unwrap().replace("c=biws", "c=AAAA");
    assert!(matches!(
        server.handle_client_final(&client_final),
        Err(CryptoError::InvalidInput(_))
    ));
}

#[test]
fn scram_verifier_format_roundtrip() {
    let salt = [1u8; 16];
    let verifier = scram_sha256_verifier("pw", &salt, 4096).unwrap();
    assert!(verifier.starts_with("SCRAM-SHA-256$4096:"));
    let parsed = parse_scram_sha256_verifier(&verifier).unwrap();
    assert_eq!(parsed.salt, salt);
    assert_eq!(parsed.iterations, 4096);
    let keys = scram_sha256_keys("pw", &salt, 4096).unwrap();
    assert_eq!(parsed.stored_key, keys.stored_key);
    assert_eq!(parsed.server_key, keys.server_key);
}

#[test]
fn scram_verifier_parse_errors() {
    for bad in [
        "",
        "SCRAM-SHA-1$4096:c2FsdA==$AAAA:BBBB",
        "SCRAM-SHA-256$0:c2FsdA==$AAAA:BBBB",
        "SCRAM-SHA-256$2000000:c2FsdA==$AAAA:BBBB",
        "SCRAM-SHA-256$4096$AAAA:BBBB",
        "SCRAM-SHA-256$abc:c2FsdA==$AAAA:BBBB",
        "SCRAM-SHA-256$4096:c2FsdA==$AAAA",
        "SCRAM-SHA-256$4096:$AAAA:BBBB",
    ] {
        assert!(
            parse_scram_sha256_verifier(bad).is_err(),
            "accepted {bad:?}"
        );
    }
    assert_eq!(
        parse_scram_sha256_verifier("SCRAM-SHA-256$4096:c2FsdA==$AAAA:BBBB").err(),
        Some(CryptoError::InvalidLength)
    );
}

#[test]
fn scram_rejects_invalid_iterations_and_salt() {
    assert!(scram_sha256_keys("p", b"salt", 0).is_err());
    assert!(scram_sha256_keys("p", b"salt", 2_000_000).is_err());
    assert!(scram_sha256_keys("p", b"", 4096).is_err());
}

#[test]
fn scram_rejects_invalid_nonces() {
    assert!(ScramClient::new("u", "p", "").is_err());
    assert!(ScramClient::new("u", "p", "has,comma").is_err());
    let verifier = scram_sha256_verifier("p", b"salt", 4096).unwrap();
    assert!(ScramServer::new(&verifier, "has space").is_err());
}

#[test]
fn scram_username_is_escaped() {
    let client = ScramClient::new("a=b,c", "pw", "nonce").unwrap();
    assert_eq!(client.client_first_bare(), "n=a=3Db=2Cc,r=nonce");
}
