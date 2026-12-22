//! PBKDF2-HMAC-SHA-256 (RFC 2898 / PKCS #5).

use super::hmac::hmac_sha256;

/// Derives `output_len` bytes from `password` and `salt`.
///
/// `iterations` must be at least one; a zero value yields an empty result.
pub(crate) fn pbkdf2_hmac_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    output_len: usize,
) -> Vec<u8> {
    const HASH_LEN: usize = 32;
    if iterations == 0 || output_len == 0 {
        return Vec::new();
    }

    let blocks = output_len.div_ceil(HASH_LEN);
    let mut output = Vec::with_capacity(blocks * HASH_LEN);
    for block in 1..=blocks {
        let index = u32::try_from(block).unwrap_or(u32::MAX);
        let mut message = Vec::with_capacity(salt.len() + 4);
        message.extend_from_slice(salt);
        message.extend_from_slice(&index.to_be_bytes());

        let mut u = hmac_sha256(password, &message);
        let mut accumulator = u;
        for _ in 1..iterations {
            u = hmac_sha256(password, &u);
            for (acc, byte) in accumulator.iter_mut().zip(u) {
                *acc ^= byte;
            }
        }
        output.extend_from_slice(&accumulator);
    }
    output.truncate(output_len);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::sha256::hex;

    #[test]
    fn rfc7914_pbkdf2_sha256_vectors() {
        // Well-known PBKDF2-HMAC-SHA256 test vectors (RFC 7914 section 11
        // publishes the same construction; these are the standard values).
        assert_eq!(
            hex(&pbkdf2_hmac_sha256(b"passwd", b"salt", 1, 64)),
            "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc\
             49ca9cccf179b645991664b39d77ef317c71b845b1e30bd509112041d3a19783"
        );
        assert_eq!(
            hex(&pbkdf2_hmac_sha256(b"Password", b"NaCl", 80_000, 64)),
            "4ddcd8f60b98be21830cee5ef22701f9641a4418d04c0414aeff08876b34ab56\
             a1d425a1225833549adb841b51c9b3176a272bdebba1d078478f62b397f33c8d"
        );
    }

    #[test]
    fn short_vectors() {
        assert_eq!(
            hex(&pbkdf2_hmac_sha256(b"password", b"salt", 1, 32)),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        assert_eq!(
            hex(&pbkdf2_hmac_sha256(b"password", b"salt", 2, 32)),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
        assert_eq!(
            hex(&pbkdf2_hmac_sha256(b"password", b"salt", 4096, 32)),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );
        // A 20-byte request truncates the 32-byte block.
        assert_eq!(
            hex(&pbkdf2_hmac_sha256(b"password", b"salt", 1, 20)),
            "120fb6cffcf8b32c43e7225256c4f837a86548c9"
        );
        assert!(pbkdf2_hmac_sha256(b"p", b"s", 0, 32).is_empty());
    }
}
