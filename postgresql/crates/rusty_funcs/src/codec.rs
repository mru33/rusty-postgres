//! Small standard-library codecs used by the text functions: MD5, base64,
//! hexadecimal and PostgreSQL's `bytea` escape format.
//!
//! MD5 is kept for compatibility with PostgreSQL's `md5()` function only; it
//! is not collision resistant and must not be used for security.

use std::fmt::Write as _;

/// The per-round MD5 constants (RFC 1321), `floor(abs(sin(i + 1)) * 2^32)`.
const MD5_T: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// Returns the lowercase hexadecimal MD5 digest of `input`.
pub(crate) fn md5_hex(input: &str) -> String {
    let digest = md5_digest(input.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Computes the 16-byte MD5 digest of `input`.
fn md5_digest(input: &[u8]) -> [u8; 16] {
    let mut message = input.to_vec();
    let bit_length = (input.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_length.to_le_bytes());

    let mut state = [0x6745_2301_u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for block in message.chunks_exact(64) {
        md5_compress(&mut state, block);
    }

    let mut digest = [0_u8; 16];
    for (chunk, word) in digest.chunks_exact_mut(4).zip(state) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    digest
}

/// Runs one MD5 compression round on a 64-byte block.
fn md5_compress(state: &mut [u32; 4], block: &[u8]) {
    let mut words = [0_u32; 16];
    for (index, word) in words.iter_mut().enumerate() {
        let offset = index * 4;
        *word = u32::from_le_bytes([
            block[offset],
            block[offset + 1],
            block[offset + 2],
            block[offset + 3],
        ]);
    }

    let [mut a, mut b, mut c, mut d] = *state;
    for index in 0..64 {
        let (mixed, word, shift) = match index / 16 {
            0 => ((b & c) | (!b & d), index, [7, 12, 17, 22][index % 4]),
            1 => (
                (d & b) | (!d & c),
                (5 * index + 1) % 16,
                [5, 9, 14, 20][index % 4],
            ),
            2 => (b ^ c ^ d, (3 * index + 5) % 16, [4, 11, 16, 23][index % 4]),
            _ => (c ^ (b | !d), (7 * index) % 16, [6, 10, 15, 21][index % 4]),
        };
        let sum = a
            .wrapping_add(mixed)
            .wrapping_add(MD5_T[index])
            .wrapping_add(words[word]);
        a = d;
        d = c;
        c = b;
        b = b.wrapping_add(sum.rotate_left(shift));
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
}

/// The base64 alphabet.
const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes bytes as base64 with padding.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = chunk.get(1).copied().map(u32::from);
        let third = chunk.get(2).copied().map(u32::from);
        let triple = (first << 16) | (second.unwrap_or(0) << 8) | third.unwrap_or(0);
        out.push(char::from(
            BASE64_ALPHABET[((triple >> 18) & 0x3f) as usize],
        ));
        out.push(char::from(
            BASE64_ALPHABET[((triple >> 12) & 0x3f) as usize],
        ));
        out.push(if second.is_some() {
            char::from(BASE64_ALPHABET[((triple >> 6) & 0x3f) as usize])
        } else {
            '='
        });
        out.push(if third.is_some() {
            char::from(BASE64_ALPHABET[(triple & 0x3f) as usize])
        } else {
            '='
        });
    }
    out
}

/// Decodes base64, ignoring ASCII whitespace.
pub(crate) fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut values = Vec::with_capacity(text.len());
    let mut padding = 0;
    for character in text
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
    {
        if character == '=' {
            padding += 1;
            continue;
        }
        if padding > 0 {
            return Err("invalid base64 end sequence".to_owned());
        }
        let value = BASE64_ALPHABET
            .iter()
            .position(|candidate| char::from(*candidate) == character)
            .ok_or_else(|| format!("invalid symbol \"{character}\" found while decoding base64 sequence"))?;
        values.push(value as u8);
    }
    if padding > 2 || (values.len() + padding) % 4 != 0 {
        return Err("invalid base64 end sequence".to_owned());
    }
    // PostgreSQL rejects non-zero bits in the unused tail of a padded group.
    let trailing = match padding {
        1 => values.last().copied().unwrap_or(0) & 0x03,
        2 => values.last().copied().unwrap_or(0) & 0x0f,
        _ => 0,
    };
    if trailing != 0 {
        return Err("invalid base64 end sequence".to_owned());
    }
    let mut out = Vec::with_capacity(values.len() * 3 / 4);
    for chunk in values.chunks(4) {
        let mut triple = 0_u32;
        for (index, value) in chunk.iter().enumerate() {
            triple |= u32::from(*value) << (18 - 6 * index);
        }
        out.push((triple >> 16) as u8);
        if chunk.len() > 2 {
            out.push((triple >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(triple as u8);
        }
    }
    Ok(out)
}

/// Encodes bytes as lowercase hexadecimal.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Decodes hexadecimal, ignoring ASCII whitespace.
pub(crate) fn hex_decode(text: &str) -> Result<Vec<u8>, String> {
    let digits: Vec<u8> = text
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if digits.len() % 2 != 0 {
        return Err("invalid hexadecimal data: odd number of digits".to_owned());
    }
    let mut out = Vec::with_capacity(digits.len() / 2);
    for pair in digits.chunks(2) {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        out.push(high << 4 | low);
    }
    Ok(out)
}

/// Decodes one hexadecimal digit.
fn hex_value(digit: u8) -> Result<u8, String> {
    match digit {
        b'0'..=b'9' => Ok(digit - b'0'),
        b'a'..=b'f' => Ok(digit - b'a' + 10),
        b'A'..=b'F' => Ok(digit - b'A' + 10),
        _ => Err(format!(
            "invalid hexadecimal digit: \"{}\"",
            char::from(digit)
        )),
    }
}

/// Encodes bytes in PostgreSQL's `bytea` escape output format.
pub(crate) fn escape_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in bytes {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(char::from(*byte)),
            _ => {
                let _ = write!(out, "\\{byte:03o}");
            }
        }
    }
    out
}

/// Decodes PostgreSQL's `bytea` escape input format.
pub(crate) fn escape_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            if (character as u32) > 0x7f {
                return Err(format!("invalid bytea escape character: {character:?}"));
            }
            out.push(character as u8);
            continue;
        }
        match characters.next() {
            Some('\\') => out.push(b'\\'),
            Some('n') => out.push(b'\n'),
            Some('r') => out.push(b'\r'),
            Some('t') => out.push(b'\t'),
            Some(first @ '0'..='7') => {
                let second = characters.next().and_then(|digit| digit.to_digit(8));
                let third = characters.next().and_then(|digit| digit.to_digit(8));
                let (Some(second), Some(third)) = (second, third) else {
                    return Err("invalid octal escape in bytea input".to_owned());
                };
                let value = first.to_digit(8).unwrap_or(0) * 64 + second * 8 + third;
                let value = u8::try_from(value)
                    .map_err(|_| format!("invalid octal escape: \\{first}{second}{third}"))?;
                out.push(value);
            }
            Some(other) => return Err(format!("invalid escape sequence: \\{other}")),
            None => return Err("trailing backslash in bytea escape input".to_owned()),
        }
    }
    Ok(out)
}
