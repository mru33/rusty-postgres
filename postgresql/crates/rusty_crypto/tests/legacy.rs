//! SHA-1, AES modes, CMAC, Blowfish/bcrypt, scrypt and unified verifier tests.

use rusty_crypto::{
    Blowfish, CryptoError, Padding, PasswordHash, Sha1, aes_cbc_decrypt, aes_cbc_encrypt,
    aes_cfb128_decrypt, aes_cfb128_encrypt, aes_cmac, aes_ctr, aes_ofb, argon2id_hash, bcrypt_hash,
    bcrypt_verify, hex_decode, hex_encode, hmac_sha1, pbkdf2_hmac_sha1, scrypt, scrypt_hash,
    scrypt_verify,
};

fn from_hex(text: &str) -> Vec<u8> {
    hex_decode(text).expect("test vector is valid hex")
}

fn hex(bytes: &[u8]) -> String {
    hex_encode(bytes)
}

fn fixed<const N: usize>(text: &str) -> [u8; N] {
    let bytes = from_hex(text);
    let mut out = [0u8; N];
    out.copy_from_slice(&bytes);
    out
}

// ---------------------------------------------------------------------------
// SHA-1 / HMAC-SHA1 / PBKDF2-SHA1 (legacy)
// ---------------------------------------------------------------------------

#[test]
fn sha1_fips180_vectors() {
    assert_eq!(
        hex(&Sha1::digest(b"")),
        "da39a3ee5e6b4b0d3255bfef95601890afd80709"
    );
    assert_eq!(
        hex(&Sha1::digest(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(
        hex(&Sha1::digest(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
    );
}

#[test]
fn sha1_million_a_and_streaming() {
    let million = vec![b'a'; 1_000_000];
    assert_eq!(
        hex(&Sha1::digest(&million)),
        "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
    );
    let data: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
    let expected = Sha1::digest(&data);
    for chunk_size in [1, 7, 63, 64, 65] {
        let mut hasher = Sha1::new();
        for chunk in data.chunks(chunk_size) {
            hasher.update(chunk);
        }
        assert_eq!(hasher.finalize(), expected, "chunk size {chunk_size}");
    }
}

#[test]
fn hmac_sha1_rfc2202_cases_1_to_4() {
    assert_eq!(
        hex(&hmac_sha1(&[0x0b; 20], b"Hi There")),
        "b617318655057264e28bc0b6fb378c8ef146be00"
    );
    assert_eq!(
        hex(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
        "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
    );
    assert_eq!(
        hex(&hmac_sha1(&[0xaa; 20], &[0xdd; 50])),
        "125d7342b9ac11cd91a39af48aa17b4f63f175d3"
    );
    let key: Vec<u8> = (1..=25).collect();
    assert_eq!(
        hex(&hmac_sha1(&key, &[0xcd; 50])),
        "4c9007f4026250c6bc8414f9bf50c86c2d7235da"
    );
}

#[test]
fn hmac_sha1_rfc2202_cases_5_to_7() {
    // Case 5 is published truncated to 96 bits.
    assert_eq!(
        hex(&hmac_sha1(&[0x0c; 20], b"Test With Truncation")[..12]),
        "4c1a03424b55e07fe7f27be1"
    );
    assert_eq!(
        hex(&hmac_sha1(
            &[0xaa; 80],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "aa4ae5e15272d00e95705637ce8a3b55ed402112"
    );
    let data = b"Test Using Larger Than Block-Size Key and Larger Than One Block-Size Data";
    assert_eq!(
        hex(&hmac_sha1(&[0xaa; 80], data)),
        "e8e99d0f45237d786d6bbaa7965c7808bbff1a91"
    );
}

#[test]
fn pbkdf2_hmac_sha1_rfc6070() {
    assert_eq!(
        hex(&pbkdf2_hmac_sha1(b"password", b"salt", 1, 20).unwrap()),
        "0c60c80f961f0e71f3a9b524af6012062fe037a6"
    );
    assert_eq!(
        hex(&pbkdf2_hmac_sha1(b"password", b"salt", 2, 20).unwrap()),
        "ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957"
    );
    assert_eq!(
        hex(&pbkdf2_hmac_sha1(b"password", b"salt", 4096, 20).unwrap()),
        "4b007901b765489abead49d926f721d065a429c1"
    );
    assert_eq!(
        hex(&pbkdf2_hmac_sha1(
            b"passwordPASSWORDpassword",
            b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
            4096,
            25
        )
        .unwrap()),
        "3d2eec4fe41c849b80c8d83662c0e44a8b291a964cf2f07038"
    );
    assert_eq!(
        hex(&pbkdf2_hmac_sha1(b"pass\0word", b"sa\0lt", 4096, 16).unwrap()),
        "56fa6aa75548099dcc37d7f03425e0c3"
    );
}

// ---------------------------------------------------------------------------
// AES modes (NIST SP 800-38A, AES-128)
// ---------------------------------------------------------------------------

const MODE_KEY: &str = "2b7e151628aed2a6abf7158809cf4f3c";
const MODE_IV: &str = "000102030405060708090a0b0c0d0e0f";
const MODE_PLAINTEXT: &str = "6bc1bee22e409f96e93d7e117393172a\
ae2d8a571e03ac9c9eb76fac45af8e51\
30c81c46a35ce411e5fbc1191a0a52ef\
f69f2445df4f9b17ad2b417be66c3710";

#[test]
fn aes_cbc_sp800_38a() {
    let key = from_hex(MODE_KEY);
    let iv = from_hex(MODE_IV);
    let plaintext = from_hex(MODE_PLAINTEXT);
    let ciphertext = aes_cbc_encrypt(&key, &iv, &plaintext, Padding::None).unwrap();
    assert_eq!(
        hex(&ciphertext),
        "7649abac8119b246cee98e9b12e9197d\
         5086cb9b507219ee95db113a917678b2\
         73bed6b8e3c1743b7116e69e22229516\
         3ff1caa1681fac09120eca307586e1a7"
    );
    assert_eq!(
        aes_cbc_decrypt(&key, &iv, &ciphertext, Padding::None).unwrap(),
        plaintext
    );
}

#[test]
fn aes_ctr_sp800_38a() {
    let key = from_hex(MODE_KEY);
    let counter = from_hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff");
    let plaintext = from_hex(MODE_PLAINTEXT);
    let ciphertext = aes_ctr(&key, &counter, &plaintext).unwrap();
    assert_eq!(
        hex(&ciphertext),
        "874d6191b620e3261bef6864990db6ce\
         9806f66b7970fdff8617187bb9fffdff\
         5ae4df3edbd5d35e5b4f09020db03eab\
         1e031dda2fbe03d1792170a0f3009cee"
    );
    assert_eq!(aes_ctr(&key, &counter, &ciphertext).unwrap(), plaintext);
}

#[test]
fn aes_cfb128_sp800_38a() {
    let key = from_hex(MODE_KEY);
    let iv = from_hex(MODE_IV);
    let plaintext = from_hex(MODE_PLAINTEXT);
    let ciphertext = aes_cfb128_encrypt(&key, &iv, &plaintext).unwrap();
    assert_eq!(
        hex(&ciphertext),
        "3b3fd92eb72dad20333449f8e83cfb4a\
         c8a64537a0b3a93fcde3cdad9f1ce58b\
         26751f67a3cbb140b1808cf187a4f4df\
         c04b05357c5d1c0eeac4c66f9ff7f2e6"
    );
    assert_eq!(
        aes_cfb128_decrypt(&key, &iv, &ciphertext).unwrap(),
        plaintext
    );
}

#[test]
fn aes_ofb_sp800_38a() {
    let key = from_hex(MODE_KEY);
    let iv = from_hex(MODE_IV);
    let plaintext = from_hex(MODE_PLAINTEXT);
    let ciphertext = aes_ofb(&key, &iv, &plaintext).unwrap();
    assert_eq!(
        hex(&ciphertext),
        "3b3fd92eb72dad20333449f8e83cfb4a\
         7789508d16918f03f53c52dac54ed825\
         9740051e9c5fecf64344f7a82260edcc\
         304c6528f659c77866a510d9c1d6ae5e"
    );
    assert_eq!(aes_ofb(&key, &iv, &ciphertext).unwrap(), plaintext);
}

#[test]
fn aes_cbc_pkcs7_roundtrip() {
    let key = [0x42u8; 32];
    let iv = [0x24u8; 16];
    for length in 0..48 {
        let plaintext = vec![0x5au8; length];
        let encrypted = aes_cbc_encrypt(&key, &iv, &plaintext, Padding::Pkcs7).unwrap();
        assert_eq!(encrypted.len() % 16, 0);
        assert!(encrypted.len() > plaintext.len());
        assert_eq!(
            aes_cbc_decrypt(&key, &iv, &encrypted, Padding::Pkcs7).unwrap(),
            plaintext
        );
    }
}

#[test]
fn aes_cbc_rejects_bad_padding() {
    let key = [1u8; 16];
    let iv = [2u8; 16];
    let mut encrypted = aes_cbc_encrypt(&key, &iv, b"hello world", Padding::Pkcs7).unwrap();
    let last = encrypted.len() - 1;
    encrypted[last] ^= 0xff;
    assert!(matches!(
        aes_cbc_decrypt(&key, &iv, &encrypted, Padding::Pkcs7),
        Err(CryptoError::InvalidInput(_))
    ));
    assert!(matches!(
        aes_cbc_decrypt(&key, &iv, &[], Padding::Pkcs7),
        Err(CryptoError::InvalidInput(_))
    ));
}

#[test]
fn aes_cbc_no_padding_requires_block_multiple() {
    let key = [1u8; 16];
    let iv = [2u8; 16];
    assert_eq!(
        aes_cbc_encrypt(&key, &iv, b"short", Padding::None).err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        aes_cbc_decrypt(&key, &iv, &[0u8; 15], Padding::None).err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        aes_cbc_encrypt(&key, &iv, b"exactly16bytes!!", Padding::None)
            .unwrap()
            .len(),
        16
    );
}

#[test]
fn aes_modes_reject_bad_iv() {
    let key = [1u8; 16];
    assert_eq!(
        aes_cbc_encrypt(&key, &[0u8; 15], b"", Padding::Pkcs7).err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        aes_ctr(&key, &[0u8; 17], b"x").err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        aes_cfb128_encrypt(&key, &[0u8; 8], b"x").err(),
        Some(CryptoError::InvalidLength)
    );
    assert_eq!(
        aes_ofb(&key, &[0u8; 0], b"x").err(),
        Some(CryptoError::InvalidLength)
    );
}

// ---------------------------------------------------------------------------
// AES-CMAC (RFC 4493)
// ---------------------------------------------------------------------------

#[test]
fn aes_cmac_rfc4493() {
    let key = from_hex(MODE_KEY);
    let m0 = from_hex("6bc1bee22e409f96e93d7e117393172a");
    let m1 = from_hex(
        "6bc1bee22e409f96e93d7e117393172a\
         ae2d8a571e03ac9c9eb76fac45af8e51\
         30c81c46a35ce411",
    );
    let m2 = from_hex(
        "6bc1bee22e409f96e93d7e117393172a\
         ae2d8a571e03ac9c9eb76fac45af8e51\
         30c81c46a35ce411e5fbc1191a0a52ef\
         f69f2445df4f9b17ad2b417be66c3710",
    );
    assert_eq!(
        hex(&aes_cmac(&key, b"").unwrap()),
        "bb1d6929e95937287fa37d129b756746"
    );
    assert_eq!(
        hex(&aes_cmac(&key, &m0).unwrap()),
        "070a16b46b4d4144f79bdd9dd04a287c"
    );
    assert_eq!(
        hex(&aes_cmac(&key, &m1).unwrap()),
        "dfa66747de9ae63030ca32611497c827"
    );
    assert_eq!(
        hex(&aes_cmac(&key, &m2).unwrap()),
        "51f0bebf7e3b9d92fc49741779363cfe"
    );
}

// ---------------------------------------------------------------------------
// Blowfish and bcrypt
// ---------------------------------------------------------------------------

#[test]
fn blowfish_known_vectors() {
    let cases = [
        ("0000000000000000", "0000000000000000", "4ef997456198dd78"),
        ("ffffffffffffffff", "ffffffffffffffff", "51866fd5b85ecb8a"),
        ("3000000000000000", "1000000000000001", "7d856f9a613063f2"),
    ];
    for (key, plaintext, ciphertext) in cases {
        let cipher = Blowfish::new(&from_hex(key)).unwrap();
        let block = fixed::<8>(plaintext);
        let encrypted = cipher.encrypt_block(&block);
        assert_eq!(hex(&encrypted), ciphertext);
        assert_eq!(cipher.decrypt_block(&encrypted), block);
    }
}

#[test]
fn bcrypt_known_hashes() {
    let salt: [u8; 16] = fixed("71d79f8218a39259a7a29aabb2dbafc3");
    assert_eq!(
        bcrypt_hash(b"password", 4, &salt).unwrap(),
        "$2b$04$abcdefghijklmnopqrstuughE8Ev8uGFaUgY2cNEySvxngrb/Jzdm"
    );
    bcrypt_verify(
        "$2b$04$abcdefghijklmnopqrstuughE8Ev8uGFaUgY2cNEySvxngrb/Jzdm",
        b"password",
    )
    .unwrap();
    bcrypt_verify(
        "$2b$05$zyxwvutsrqponmlkjihgeekSEtsr5CgH5.57ZxTI/8sGxcKe1El52",
        b"correct horse battery staple",
    )
    .unwrap();
}

#[test]
fn bcrypt_wrong_password() {
    assert_eq!(
        bcrypt_verify(
            "$2b$04$abcdefghijklmnopqrstuughE8Ev8uGFaUgY2cNEySvxngrb/Jzdm",
            b"Password"
        )
        .err(),
        Some(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn bcrypt_rejects_bad_format() {
    for bad in [
        "",
        "$2a$04$abcdefghijklmnopqrstuughE8Ev8uGFaUgY2cNEySvxngrb/Jzdm",
        "$2b$03$abcdefghijklmnopqrstuughE8Ev8uGFaUgY2cNEySvxngrb/Jzdm",
        "$2b$04$abcdefghijklmnopqrstuughE8Ev8uGFaUgY2cNEySvxngrb/Jzd",
        "$2b$04$!bcdefghijklmnopqrstuughE8Ev8uGFaUgY2cNEySvxngrb/Jzdm",
    ] {
        assert!(matches!(
            bcrypt_verify(bad, b"password"),
            Err(CryptoError::InvalidInput(_))
        ));
    }
    assert!(bcrypt_hash(b"pw", 3, &[0u8; 16]).is_err());
    assert!(bcrypt_hash(b"pw", 32, &[0u8; 16]).is_err());
}

#[test]
fn bcrypt_truncates_at_72_bytes() {
    let salt = [0x11u8; 16];
    let hash = bcrypt_hash(&[b'a'; 80], 4, &salt).unwrap();
    bcrypt_verify(&hash, &[b'a'; 80]).unwrap();
    bcrypt_verify(&hash, &[b'a'; 100]).unwrap();
    assert!(bcrypt_verify(&hash, &[b'a'; 71]).is_err());
    assert!(bcrypt_verify(&hash, &[b'b'; 80]).is_err());
}

// ---------------------------------------------------------------------------
// scrypt (RFC 7914)
// ---------------------------------------------------------------------------

#[test]
fn scrypt_rfc7914_vectors() {
    assert_eq!(
        hex(&scrypt(b"", b"", 16, 1, 1, 64).unwrap()),
        "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442\
         fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906"
    );
    assert_eq!(
        hex(&scrypt(b"password", b"NaCl", 1024, 8, 16, 64).unwrap()),
        "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b373162\
         2eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640"
    );
    assert_eq!(
        hex(&scrypt(b"pleaseletmein", b"SodiumChloride", 16384, 8, 1, 64).unwrap()),
        "7023bdcb3afd7348461c06cd81fd38ebfda8fbba904f8e3ea9b543f6545da1f2\
         d5432955613f0fcf62d49705242a9af9e61e85dc0d651e40dfcf017b45575887"
    );
}

#[test]
fn scrypt_rejects_bad_parameters() {
    assert!(scrypt(b"p", b"s", 1, 1, 1, 32).is_err());
    assert!(scrypt(b"p", b"s", 15, 1, 1, 32).is_err());
    assert!(scrypt(b"p", b"s", 16, 0, 1, 32).is_err());
    assert!(scrypt(b"p", b"s", 16, 1, 0, 32).is_err());
    assert!(scrypt(b"p", b"s", 16, 1, 1, 0).is_err());
    assert!(scrypt(b"p", b"s", 1 << 20, 64, 1, 32).is_err());
}

#[test]
fn scrypt_hash_and_verify() {
    let encoded = scrypt_hash(b"password", b"salt", 16, 1, 1, 32).unwrap();
    assert!(encoded.starts_with("$scrypt$ln=4,r=1,p=1$"));
    scrypt_verify(&encoded, b"password").unwrap();
    assert_eq!(
        scrypt_verify(&encoded, b"wrong").err(),
        Some(CryptoError::AuthenticationFailed)
    );
    assert!(scrypt_verify("$scrypt$ln=4,r=1$c2FsdA$AAAA", b"password").is_err());
}

// ---------------------------------------------------------------------------
// Unified password-hash verifier
// ---------------------------------------------------------------------------

#[test]
fn password_hash_dispatch() {
    let argon = argon2id_hash(b"pw", &[3u8; 16], 32, 1, 1, 32).unwrap();
    let bcrypt = bcrypt_hash(b"pw", 4, &[4u8; 16]).unwrap();
    let scrypt = scrypt_hash(b"pw", b"saltsalt", 16, 1, 1, 32).unwrap();

    assert!(matches!(
        PasswordHash::parse(&argon),
        Ok(PasswordHash::Argon2id(_))
    ));
    assert!(matches!(
        PasswordHash::parse(&bcrypt),
        Ok(PasswordHash::Bcrypt(_))
    ));
    assert!(matches!(
        PasswordHash::parse(&scrypt),
        Ok(PasswordHash::Scrypt(_))
    ));

    for encoded in [&argon, &bcrypt, &scrypt] {
        let parsed = PasswordHash::parse(encoded).unwrap();
        parsed.verify(b"pw").unwrap();
        assert_eq!(
            parsed.verify(b"nope").err(),
            Some(CryptoError::AuthenticationFailed),
            "wrong password for {encoded}"
        );
    }
}

#[test]
fn password_hash_rejects_unknown_prefix() {
    for bad in ["", "plain", "$md5$deadbeef", "$2a$04$abc"] {
        assert!(PasswordHash::parse(bad).is_err(), "accepted {bad:?}");
    }
}
