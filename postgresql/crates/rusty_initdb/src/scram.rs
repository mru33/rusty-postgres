//! SCRAM-SHA-256 verifier generation using only the standard library.
//!
//! The server stores `SCRAM-SHA-256$<iterations>:<salt>$<stored key>:<server
//! key>` in the catalog, exactly the shape PostgreSQL uses for
//! `pg_authid.rolpassword`. Producing it needs SHA-256, HMAC-SHA-256,
//! PBKDF2-HMAC-SHA-256 and base64; all four are implemented here so that the
//! workspace stays free of third-party runtime crates.

/// Number of PBKDF2 iterations used for a new verifier.
pub const SCRAM_ITERATIONS: u32 = 4096;
/// The SCRAM mechanism name.
pub const SCRAM_MECHANISM: &str = "SCRAM-SHA-256";

const BLOCK_SIZE: usize = 64;

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const INITIAL_STATE: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// Computes the SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = INITIAL_STATE;
    let mut chunks = data.chunks_exact(BLOCK_SIZE);
    for block in &mut chunks {
        compress(
            &mut state,
            block.try_into().expect("chunks_exact yields 64 bytes"),
        );
    }
    let remainder = chunks.remainder();
    let mut tail = [0u8; 2 * BLOCK_SIZE];
    tail[..remainder.len()].copy_from_slice(remainder);
    tail[remainder.len()] = 0x80;
    let tail_len = if remainder.len() < 56 {
        BLOCK_SIZE
    } else {
        2 * BLOCK_SIZE
    };
    let bit_len = (data.len() as u64).wrapping_mul(8);
    tail[tail_len - 8..tail_len].copy_from_slice(&bit_len.to_be_bytes());
    for block in tail[..tail_len].chunks_exact(BLOCK_SIZE) {
        compress(
            &mut state,
            block.try_into().expect("chunks_exact yields 64 bytes"),
        );
    }
    let mut digest = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut schedule = [0u32; 64];
    for (index, chunk) in block.chunks_exact(4).enumerate() {
        schedule[index] = u32::from_be_bytes(chunk.try_into().expect("four-byte slice"));
    }
    for index in 16..64 {
        let s0 = schedule[index - 15].rotate_right(7)
            ^ schedule[index - 15].rotate_right(18)
            ^ (schedule[index - 15] >> 3);
        let s1 = schedule[index - 2].rotate_right(17)
            ^ schedule[index - 2].rotate_right(19)
            ^ (schedule[index - 2] >> 10);
        schedule[index] = schedule[index - 16]
            .wrapping_add(s0)
            .wrapping_add(schedule[index - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for (round, word) in schedule.iter().enumerate() {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[round])
            .wrapping_add(*word);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot = slot.wrapping_add(value);
    }
}

/// Computes HMAC-SHA-256 with `key` over `data`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut padded_key = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        padded_key[..32].copy_from_slice(&sha256(key));
    } else {
        padded_key[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(BLOCK_SIZE + data.len());
    inner.extend(padded_key.iter().map(|byte| byte ^ 0x36));
    inner.extend_from_slice(data);
    let inner_digest = sha256(&inner);
    let mut outer = Vec::with_capacity(BLOCK_SIZE + 32);
    outer.extend(padded_key.iter().map(|byte| byte ^ 0x5c));
    outer.extend_from_slice(&inner_digest);
    sha256(&outer)
}

/// Fills `output` with PBKDF2-HMAC-SHA-256 derived key material.
///
/// # Panics
///
/// Panics when `iterations` is zero.
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, output: &mut [u8]) {
    assert!(iterations > 0, "PBKDF2 needs at least one iteration");
    for (block_index, chunk) in output.chunks_mut(32).enumerate() {
        let mut message = Vec::with_capacity(salt.len() + 4);
        message.extend_from_slice(salt);
        message.extend_from_slice(&((block_index as u32) + 1).to_be_bytes());
        let mut u = hmac_sha256(password, &message);
        let mut accumulator = u;
        for _ in 1..iterations {
            u = hmac_sha256(password, &u);
            for (accumulated, next) in accumulator.iter_mut().zip(u.iter()) {
                *accumulated ^= next;
            }
        }
        chunk.copy_from_slice(&accumulator[..chunk.len()]);
    }
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes bytes as standard base64 with `=` padding.
pub fn base64_encode(data: &[u8]) -> String {
    let mut output = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let bytes = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let index = ((bytes[0] as u32) << 16) | ((bytes[1] as u32) << 8) | bytes[2] as u32;
        output.push(BASE64_ALPHABET[(index >> 18) as usize & 0x3F] as char);
        output.push(BASE64_ALPHABET[(index >> 12) as usize & 0x3F] as char);
        if chunk.len() > 1 {
            output.push(BASE64_ALPHABET[(index >> 6) as usize & 0x3F] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(BASE64_ALPHABET[index as usize & 0x3F] as char);
        } else {
            output.push('=');
        }
    }
    output
}

/// Builds a `SCRAM-SHA-256$...` password verifier.
///
/// # Panics
///
/// Panics when `salt` is empty or `iterations` is zero.
pub fn generate_verifier(password: &str, salt: &[u8], iterations: u32) -> String {
    assert!(!salt.is_empty(), "SCRAM salt must not be empty");
    let mut salted_password = [0u8; 32];
    pbkdf2_hmac_sha256(password.as_bytes(), salt, iterations, &mut salted_password);
    let client_key = hmac_sha256(&salted_password, b"Client Key");
    let stored_key = sha256(&client_key);
    let server_key = hmac_sha256(&salted_password, b"Server Key");
    format!(
        "{SCRAM_MECHANISM}${iterations}:{}${}:{}",
        base64_encode(salt),
        base64_encode(&stored_key),
        base64_encode(&server_key)
    )
}

/// Returns a fresh 16-byte random salt.
///
/// On Unix the bytes come from `/dev/urandom`. If that file cannot be read the
/// salt is derived from the current time, the process id and their SHA-256
/// digest, which keeps generated clusters distinct but is not suitable as a
/// substitute for a random source.
pub fn random_salt() -> [u8; 16] {
    let mut salt = [0u8; 16];
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut urandom) = std::fs::File::open("/dev/urandom")
            && urandom.read_exact(&mut salt).is_ok()
        {
            return salt;
        }
    }
    let mut material = Vec::new();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    material.extend_from_slice(&nanos.to_le_bytes());
    material.extend_from_slice(&std::process::id().to_le_bytes());
    salt.copy_from_slice(&sha256(&material)[..16]);
    salt
}

#[cfg(test)]
mod tests {
    use super::{
        SCRAM_ITERATIONS, base64_encode, generate_verifier, hmac_sha256, pbkdf2_hmac_sha256,
        random_salt, sha256,
    };

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256_handles_a_multi_block_message() {
        let digest = sha256(&[b'a'; 1000]);
        assert_eq!(digest.len(), 32);
        // The digest is stable across calls and independent of the input
        // buffer's address.
        assert_eq!(digest, sha256(&[b'a'; 1000]));
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        assert_eq!(
            hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn pbkdf2_matches_known_vectors() {
        let mut first = [0u8; 32];
        pbkdf2_hmac_sha256(b"password", b"salt", 1, &mut first);
        assert_eq!(
            hex(&first),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        let mut second = [0u8; 32];
        pbkdf2_hmac_sha256(b"password", b"salt", 2, &mut second);
        assert_eq!(
            hex(&second),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn verifier_has_the_postgresql_shape() {
        let verifier = generate_verifier("correct horse", b"0123456789abcdef", SCRAM_ITERATIONS);
        let rest = verifier
            .strip_prefix("SCRAM-SHA-256$")
            .expect("mechanism prefix");
        let (parameters, keys) = rest.split_once('$').expect("parameters section");
        let (iterations, salt) = parameters.split_once(':').expect("iterations and salt");
        let (stored, server) = keys.split_once(':').expect("stored and server keys");
        assert_eq!(iterations, "4096");
        assert_eq!(salt, base64_encode(b"0123456789abcdef"));
        assert_eq!(stored.len(), 44);
        assert_eq!(server.len(), 44);
    }

    #[test]
    fn verifier_is_deterministic_for_the_same_inputs() {
        let first = generate_verifier("secret", b"salt", SCRAM_ITERATIONS);
        let second = generate_verifier("secret", b"salt", SCRAM_ITERATIONS);
        let other = generate_verifier("secret", b"other", SCRAM_ITERATIONS);
        assert_eq!(first, second);
        assert_ne!(first, other);
    }

    #[test]
    fn random_salts_differ() {
        let first = random_salt();
        let second = random_salt();
        assert_eq!(first.len(), 16);
        assert_ne!(first, second);
    }
}
