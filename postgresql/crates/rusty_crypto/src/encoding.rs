//! Base64 (RFC 4648) and hexadecimal encodings.

use crate::CryptoError;

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `input` as standard padded base64 (RFC 4648 §4).
///
/// ```
/// use rusty_crypto::base64_encode;
/// assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
/// assert_eq!(base64_encode(b"f"), "Zg==");
/// ```
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(BASE64_ALPHABET[(b0 >> 2) as usize] as char);
        out.push(BASE64_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Decode standard base64 (RFC 4648 §4).
///
/// Padding is optional but, when present, must be correct; `=` may only appear
/// at the end. Whitespace is not accepted. Non-canonical trailing bits (for
/// example `"Zh=="`, which encodes the same byte as `"Zg=="` but with non-zero
/// leftover bits) are rejected.
///
/// Returns [`CryptoError::InvalidInput`] on any malformed input.
pub fn base64_decode(input: &str) -> Result<Vec<u8>, CryptoError> {
    let bytes = input.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b'=' {
        end -= 1;
    }
    let padding = bytes.len() - end;
    if padding > 2 {
        return Err(invalid("too much base64 padding"));
    }
    if end % 4 == 1 {
        return Err(invalid("truncated base64 input"));
    }
    if padding > 0 {
        if bytes.len() % 4 != 0 {
            return Err(invalid("base64 padding requires a multiple of 4 length"));
        }
        if (padding == 1 && end % 4 != 3) || (padding == 2 && end % 4 != 2) {
            return Err(invalid("incorrect base64 padding"));
        }
    }

    let mut out = Vec::with_capacity(end * 3 / 4);
    let mut accumulator: u32 = 0;
    let mut bits = 0u32;
    for &byte in &bytes[..end] {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(invalid("invalid base64 character")),
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
        }
    }
    if bits > 0 && (accumulator & ((1 << bits) - 1)) != 0 {
        return Err(invalid("non-zero trailing bits in base64 input"));
    }
    Ok(out)
}

/// Encode `input` as lowercase hexadecimal.
///
/// ```
/// use rusty_crypto::hex_encode;
/// assert_eq!(hex_encode(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
/// ```
pub fn hex_encode(input: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Decode hexadecimal, accepting upper- or lowercase digits.
///
/// Returns [`CryptoError::InvalidInput`] for an odd number of digits or a
/// non-hex character.
pub fn hex_decode(input: &str) -> Result<Vec<u8>, CryptoError> {
    let bytes = input.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(invalid("odd number of hex digits"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = hex_value(pair[0]).ok_or_else(|| invalid("invalid hex digit"))?;
        let lo = hex_value(pair[1]).ok_or_else(|| invalid("invalid hex digit"))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn invalid(reason: &str) -> CryptoError {
    CryptoError::InvalidInput(reason.to_string())
}
