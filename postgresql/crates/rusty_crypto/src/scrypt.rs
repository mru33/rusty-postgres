//! scrypt password-based key derivation (RFC 7914).
//!
//! The sequential ROMix construction is used. Parameters are bounded so a
//! hostile encoded hash cannot force unbounded memory: `N` must be a power of
//! two greater than one, `r` and `p` at most 1024, and the ROMix buffer is
//! capped at 1 GiB.
//!
//! Encoded hashes use `$scrypt$ln=<log2 N>,r=<r>,p=<p>$<salt>$<tag>` with
//! unpadded standard base64.

use crate::{CryptoError, base64_decode, base64_encode, ct_eq, pbkdf2_hmac_sha256};

/// Upper bound on the ROMix memory buffer, in bytes.
const MAX_MEMORY: usize = 1 << 30;

fn invalid(reason: &str) -> CryptoError {
    CryptoError::InvalidInput(reason.to_string())
}

fn quarter_round(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[b] ^= x[a].wrapping_add(x[d]).rotate_left(7);
    x[c] ^= x[b].wrapping_add(x[a]).rotate_left(9);
    x[d] ^= x[c].wrapping_add(x[b]).rotate_left(13);
    x[a] ^= x[d].wrapping_add(x[c]).rotate_left(18);
}

fn salsa20_8(block: &mut [u32; 16]) {
    let input = *block;
    for _ in 0..4 {
        quarter_round(block, 0, 4, 8, 12);
        quarter_round(block, 5, 9, 13, 1);
        quarter_round(block, 10, 14, 2, 6);
        quarter_round(block, 15, 3, 7, 11);
        quarter_round(block, 0, 1, 2, 3);
        quarter_round(block, 5, 6, 7, 4);
        quarter_round(block, 10, 11, 8, 9);
        quarter_round(block, 15, 12, 13, 14);
    }
    for (word, original) in block.iter_mut().zip(input.iter()) {
        *word = word.wrapping_add(*original);
    }
}

/// `BlockMix`: `y` and `output` are scratch buffers of `32 * r` words.
fn block_mix(input: &[u32], r: usize, y: &mut [u32], output: &mut [u32]) {
    let mut x = [0u32; 16];
    x.copy_from_slice(&input[(2 * r - 1) * 16..2 * r * 16]);
    for i in 0..2 * r {
        for (word, input_word) in x.iter_mut().zip(input[i * 16..i * 16 + 16].iter()) {
            *word ^= input_word;
        }
        salsa20_8(&mut x);
        y[i * 16..(i + 1) * 16].copy_from_slice(&x);
    }
    for i in 0..r {
        output[i * 16..(i + 1) * 16].copy_from_slice(&y[(2 * i) * 16..(2 * i + 1) * 16]);
        output[(r + i) * 16..(r + i + 1) * 16]
            .copy_from_slice(&y[(2 * i + 1) * 16..(2 * i + 2) * 16]);
    }
}

fn romix(block: &mut [u32], n: usize, r: usize) -> Result<(), CryptoError> {
    let words = 32 * r;
    let total = words
        .checked_mul(n)
        .ok_or_else(|| invalid("scrypt parameters overflow"))?;
    let mut v: Vec<u32> = Vec::new();
    v.try_reserve_exact(total)
        .map_err(|_| invalid("scrypt memory allocation failed"))?;
    v.resize(total, 0);

    let mut x = block.to_vec();
    let mut y = vec![0u32; words];
    let mut scratch = vec![0u32; words];

    for i in 0..n {
        v[i * words..(i + 1) * words].copy_from_slice(&x);
        block_mix(&x, r, &mut scratch, &mut y);
        std::mem::swap(&mut x, &mut y);
    }
    for _ in 0..n {
        let last = (2 * r - 1) * 16;
        let index = ((u64::from(x[last]) | (u64::from(x[last + 1]) << 32)) as usize) % n;
        for (word, other) in x
            .iter_mut()
            .zip(v[index * words..(index + 1) * words].iter())
        {
            *word ^= other;
        }
        block_mix(&x, r, &mut scratch, &mut y);
        std::mem::swap(&mut x, &mut y);
    }
    block.copy_from_slice(&x);
    Ok(())
}

fn validate(n: u32, r: u32, p: u32, output_len: usize) -> Result<(), CryptoError> {
    if n <= 1 || !n.is_power_of_two() {
        return Err(invalid("scrypt N must be a power of two greater than 1"));
    }
    if r == 0 || r > 1024 || p == 0 || p > 1024 || output_len == 0 {
        return Err(invalid("scrypt parameters are out of range"));
    }
    let memory = 128usize
        .checked_mul(r as usize)
        .and_then(|value| value.checked_mul(n as usize))
        .ok_or_else(|| invalid("scrypt parameters overflow"))?;
    if memory > MAX_MEMORY {
        return Err(invalid("scrypt memory requirement exceeds 1 GiB"));
    }
    Ok(())
}

/// Derive `output_len` bytes with scrypt.
///
/// Returns [`CryptoError::InvalidInput`] for invalid parameters (`N` not a
/// power of two greater than one, zero `r`/`p`/length, excessive memory) or
/// [`CryptoError::InvalidLength`] if PBKDF2 rejects the requested length.
pub fn scrypt(
    password: &[u8],
    salt: &[u8],
    n: u32,
    r: u32,
    p: u32,
    output_len: usize,
) -> Result<Vec<u8>, CryptoError> {
    validate(n, r, p, output_len)?;
    let n = n as usize;
    let r = r as usize;
    let p = p as usize;
    let block_len = 128 * r;
    let total = block_len
        .checked_mul(p)
        .ok_or_else(|| invalid("scrypt parameters overflow"))?;

    let mut blocks = pbkdf2_hmac_sha256(password, salt, 1, total)?;
    for chunk in blocks.chunks_mut(block_len) {
        let mut words: Vec<u32> = chunk
            .chunks_exact(4)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            .collect();
        romix(&mut words, n, r)?;
        for (bytes, word) in chunk.chunks_exact_mut(4).zip(words.iter()) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
    }
    pbkdf2_hmac_sha256(password, &blocks, 1, output_len)
}

/// Hash a password with scrypt and return the encoded string.
///
/// See [`scrypt`] for the parameter rules.
pub fn scrypt_hash(
    password: &[u8],
    salt: &[u8],
    n: u32,
    r: u32,
    p: u32,
    output_len: usize,
) -> Result<String, CryptoError> {
    let tag = scrypt(password, salt, n, r, p, output_len)?;
    Ok(format!(
        "$scrypt$ln={},r={},p={}${}${}",
        n.trailing_zeros(),
        r,
        p,
        base64_encode(salt).trim_end_matches('='),
        base64_encode(&tag).trim_end_matches('=')
    ))
}

struct ParsedScrypt {
    n: u32,
    r: u32,
    p: u32,
    salt: Vec<u8>,
    tag: Vec<u8>,
}

fn parse_encoded(encoded: &str) -> Result<ParsedScrypt, CryptoError> {
    let mut parts = encoded.split('$');
    if parts.next() != Some("") || parts.next() != Some("scrypt") {
        return Err(invalid("scrypt hash must start with '$scrypt$'"));
    }
    let params = parts
        .next()
        .ok_or_else(|| invalid("scrypt hash has no parameters"))?;
    let salt = base64_decode(
        parts
            .next()
            .ok_or_else(|| invalid("scrypt hash has no salt"))?,
    )?;
    let tag = base64_decode(
        parts
            .next()
            .ok_or_else(|| invalid("scrypt hash has no tag"))?,
    )?;
    if parts.next().is_some() {
        return Err(invalid("trailing data in scrypt hash"));
    }
    let mut ln = None;
    let mut r = None;
    let mut p = None;
    for item in params.split(',') {
        let (name, value) = item
            .split_once('=')
            .ok_or_else(|| invalid("malformed scrypt parameter"))?;
        let value: u32 = value
            .parse()
            .map_err(|_| invalid("invalid scrypt parameter value"))?;
        match name {
            "ln" => ln = Some(value),
            "r" => r = Some(value),
            "p" => p = Some(value),
            _ => return Err(invalid("unknown scrypt parameter")),
        }
    }
    let ln = ln.ok_or_else(|| invalid("missing scrypt ln parameter"))?;
    if ln >= 32 {
        return Err(invalid("scrypt ln is out of range"));
    }
    Ok(ParsedScrypt {
        n: 1u32 << ln,
        r: r.ok_or_else(|| invalid("missing scrypt r parameter"))?,
        p: p.ok_or_else(|| invalid("missing scrypt p parameter"))?,
        salt,
        tag,
    })
}

/// Verify a password against an encoded scrypt hash.
///
/// Returns [`CryptoError::AuthenticationFailed`] on a mismatch and
/// [`CryptoError::InvalidInput`] for malformed encodings or parameters.
pub fn scrypt_verify(encoded: &str, password: &[u8]) -> Result<(), CryptoError> {
    let parsed = parse_encoded(encoded)?;
    let actual = scrypt(
        password,
        &parsed.salt,
        parsed.n,
        parsed.r,
        parsed.p,
        parsed.tag.len(),
    )?;
    if ct_eq(&actual, &parsed.tag) {
        Ok(())
    } else {
        Err(CryptoError::AuthenticationFailed)
    }
}
