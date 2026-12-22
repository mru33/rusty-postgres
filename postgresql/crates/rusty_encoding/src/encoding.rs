//! Character encodings supported by the server, and their conversion to and
//! from UTF-8.
//!
//! # SQL_ASCII
//!
//! `SQL_ASCII` is not really a character encoding: the server performs no
//! conversion and treats text as an opaque byte string. This crate keeps that
//! behaviour at the byte level:
//!
//! - [`convert_from_utf8`] to `SQL_ASCII` returns the UTF-8 bytes unchanged.
//! - [`is_valid`] for `SQL_ASCII` accepts every byte sequence.
//! - [`char_length_in`] for `SQL_ASCII` counts bytes, because a byte is a
//!   character when no encoding is imposed.
//!
//! [`convert_to_utf8`] has to produce a Rust [`String`], which can only hold
//! valid UTF-8. It therefore validates the input and reports the first invalid
//! offset as [`EncodingError::InvalidSequence`]; it never substitutes
//! replacement characters (`String::from_utf8_lossy` is not used). Valid input
//! round-trips byte for byte through [`convert_to_utf8`] and
//! [`convert_from_utf8`].

use std::fmt;

/// Size of PostgreSQL's `NameData` buffer, including the terminating NUL.
pub const NAMEDATALEN: usize = 64;

/// Maximum number of bytes stored in a PostgreSQL identifier.
pub const MAX_IDENTIFIER_BYTES: usize = NAMEDATALEN - 1;

/// A character encoding understood by the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    /// UTF-8, the server's internal encoding.
    Utf8,
    /// ISO 8859-1 (Latin-1).
    Latin1,
    /// Windows code page 1252.
    Win1252,
    /// The "no encoding" byte pass-through encoding.
    SqlAscii,
    /// Seven-bit US-ASCII.
    Ascii,
}

impl Encoding {
    /// Returns the canonical PostgreSQL name of the encoding.
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF8",
            Self::Latin1 => "LATIN1",
            Self::Win1252 => "WIN1252",
            Self::SqlAscii => "SQL_ASCII",
            Self::Ascii => "ASCII",
        }
    }

    /// Resolves a PostgreSQL encoding name or alias, ignoring case and the
    /// separators `-`, `_` and space.
    pub fn from_name(name: &str) -> Result<Self, EncodingError> {
        let normalized: String = name
            .chars()
            .filter(|c| !matches!(c, '-' | '_' | ' '))
            .map(|c| c.to_ascii_uppercase())
            .collect();
        match normalized.as_str() {
            "UTF8" | "UNICODE" => Ok(Self::Utf8),
            "LATIN1" | "ISO88591" | "L1" | "CP819" => Ok(Self::Latin1),
            "WIN1252" | "CP1252" | "WINDOWS1252" => Ok(Self::Win1252),
            "SQLASCII" => Ok(Self::SqlAscii),
            "ASCII" | "USASCII" => Ok(Self::Ascii),
            _ => Err(EncodingError::UnknownEncoding(name.to_string())),
        }
    }

    /// Returns whether every character of the encoding occupies one byte.
    pub fn is_single_byte(self) -> bool {
        !matches!(self, Self::Utf8)
    }
}

impl fmt::Display for Encoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// An error produced by encoding, decoding or collation lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodingError {
    /// The input is not a valid byte sequence for the encoding. `offset` is the
    /// byte offset of the first invalid byte.
    InvalidSequence {
        /// Byte offset of the first invalid byte.
        offset: usize,
    },
    /// A character has no representation in the target encoding.
    Unrepresentable {
        /// The character that could not be represented.
        character: char,
    },
    /// The encoding name is not known.
    UnknownEncoding(String),
    /// The collation name is not known.
    UnknownCollation(String),
}

impl fmt::Display for EncodingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSequence { offset } => {
                write!(f, "invalid byte sequence at offset {offset}")
            }
            Self::Unrepresentable { character } => {
                write!(
                    f,
                    "character {character:?} is not representable in the target encoding"
                )
            }
            Self::UnknownEncoding(name) => write!(f, "unknown encoding: {name}"),
            Self::UnknownCollation(name) => write!(f, "unknown collation: {name}"),
        }
    }
}

impl std::error::Error for EncodingError {}

/// Windows-1252 byte to Unicode code point table.
///
/// The five undefined positions of code page 1252 (`0x81`, `0x8D`, `0x8F`,
/// `0x90`, `0x9D`) map to the C1 control code points of the same value, as in
/// the Unicode Consortium's mapping, so every byte has a distinct mapping and
/// the conversion round-trips for all 256 byte values.
const WIN1252_TO_UNICODE: [u16; 256] = [
    0x0000, 0x0001, 0x0002, 0x0003, 0x0004, 0x0005, 0x0006, 0x0007, 0x0008, 0x0009, 0x000A, 0x000B,
    0x000C, 0x000D, 0x000E, 0x000F, 0x0010, 0x0011, 0x0012, 0x0013, 0x0014, 0x0015, 0x0016, 0x0017,
    0x0018, 0x0019, 0x001A, 0x001B, 0x001C, 0x001D, 0x001E, 0x001F, 0x0020, 0x0021, 0x0022, 0x0023,
    0x0024, 0x0025, 0x0026, 0x0027, 0x0028, 0x0029, 0x002A, 0x002B, 0x002C, 0x002D, 0x002E, 0x002F,
    0x0030, 0x0031, 0x0032, 0x0033, 0x0034, 0x0035, 0x0036, 0x0037, 0x0038, 0x0039, 0x003A, 0x003B,
    0x003C, 0x003D, 0x003E, 0x003F, 0x0040, 0x0041, 0x0042, 0x0043, 0x0044, 0x0045, 0x0046, 0x0047,
    0x0048, 0x0049, 0x004A, 0x004B, 0x004C, 0x004D, 0x004E, 0x004F, 0x0050, 0x0051, 0x0052, 0x0053,
    0x0054, 0x0055, 0x0056, 0x0057, 0x0058, 0x0059, 0x005A, 0x005B, 0x005C, 0x005D, 0x005E, 0x005F,
    0x0060, 0x0061, 0x0062, 0x0063, 0x0064, 0x0065, 0x0066, 0x0067, 0x0068, 0x0069, 0x006A, 0x006B,
    0x006C, 0x006D, 0x006E, 0x006F, 0x0070, 0x0071, 0x0072, 0x0073, 0x0074, 0x0075, 0x0076, 0x0077,
    0x0078, 0x0079, 0x007A, 0x007B, 0x007C, 0x007D, 0x007E, 0x007F, 0x20AC, 0x0081, 0x201A, 0x0192,
    0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D, 0x017D, 0x008F,
    0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A,
    0x0153, 0x009D, 0x017E, 0x0178, 0x00A0, 0x00A1, 0x00A2, 0x00A3, 0x00A4, 0x00A5, 0x00A6, 0x00A7,
    0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF, 0x00B0, 0x00B1, 0x00B2, 0x00B3,
    0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x00BA, 0x00BB, 0x00BC, 0x00BD, 0x00BE, 0x00BF,
    0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7, 0x00C8, 0x00C9, 0x00CA, 0x00CB,
    0x00CC, 0x00CD, 0x00CE, 0x00CF, 0x00D0, 0x00D1, 0x00D2, 0x00D3, 0x00D4, 0x00D5, 0x00D6, 0x00D7,
    0x00D8, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x00DD, 0x00DE, 0x00DF, 0x00E0, 0x00E1, 0x00E2, 0x00E3,
    0x00E4, 0x00E5, 0x00E6, 0x00E7, 0x00E8, 0x00E9, 0x00EA, 0x00EB, 0x00EC, 0x00ED, 0x00EE, 0x00EF,
    0x00F0, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7, 0x00F8, 0x00F9, 0x00FA, 0x00FB,
    0x00FC, 0x00FD, 0x00FE, 0x00FF,
];

fn win1252_decode(byte: u8) -> char {
    char::from_u32(u32::from(WIN1252_TO_UNICODE[usize::from(byte)]))
        .unwrap_or(char::REPLACEMENT_CHARACTER)
}

fn win1252_encode(character: char) -> Option<u8> {
    let code = character as u32;
    WIN1252_TO_UNICODE
        .iter()
        .position(|&candidate| u32::from(candidate) == code)
        .map(|position| position as u8)
}

/// Decodes `bytes` from `from` into a UTF-8 string.
///
/// For `SQL_ASCII` the bytes are passed through when they are valid UTF-8; see
/// the [module documentation](self) for the byte-oriented design.
pub fn convert_to_utf8(bytes: &[u8], from: Encoding) -> Result<String, EncodingError> {
    match from {
        Encoding::Utf8 | Encoding::SqlAscii => std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|error| EncodingError::InvalidSequence {
                offset: error.valid_up_to(),
            }),
        Encoding::Ascii => {
            for (offset, &byte) in bytes.iter().enumerate() {
                if !byte.is_ascii() {
                    return Err(EncodingError::InvalidSequence { offset });
                }
            }
            Ok(bytes.iter().map(|&byte| char::from(byte)).collect())
        }
        Encoding::Latin1 => Ok(bytes.iter().map(|&byte| char::from(byte)).collect()),
        Encoding::Win1252 => Ok(bytes.iter().map(|&byte| win1252_decode(byte)).collect()),
    }
}

/// Encodes the UTF-8 string `text` into `to`.
///
/// For `SQL_ASCII` the UTF-8 bytes are passed through unchanged; see the
/// [module documentation](self).
pub fn convert_from_utf8(text: &str, to: Encoding) -> Result<Vec<u8>, EncodingError> {
    match to {
        Encoding::Utf8 | Encoding::SqlAscii => Ok(text.as_bytes().to_vec()),
        Encoding::Ascii => {
            let mut out = Vec::with_capacity(text.len());
            for character in text.chars() {
                if !character.is_ascii() {
                    return Err(EncodingError::Unrepresentable { character });
                }
                out.push(character as u8);
            }
            Ok(out)
        }
        Encoding::Latin1 => {
            let mut out = Vec::with_capacity(text.len());
            for character in text.chars() {
                let code = character as u32;
                if code > 0xFF {
                    return Err(EncodingError::Unrepresentable { character });
                }
                out.push(code as u8);
            }
            Ok(out)
        }
        Encoding::Win1252 => {
            let mut out = Vec::with_capacity(text.len());
            for character in text.chars() {
                match win1252_encode(character) {
                    Some(byte) => out.push(byte),
                    None => return Err(EncodingError::Unrepresentable { character }),
                }
            }
            Ok(out)
        }
    }
}

/// Returns whether `bytes` is a valid byte sequence in `encoding`.
///
/// `SQL_ASCII` accepts every byte sequence.
pub fn is_valid(bytes: &[u8], encoding: Encoding) -> bool {
    match encoding {
        Encoding::Utf8 => std::str::from_utf8(bytes).is_ok(),
        Encoding::SqlAscii | Encoding::Latin1 | Encoding::Win1252 => true,
        Encoding::Ascii => bytes.iter().all(u8::is_ascii),
    }
}

/// Returns the number of characters in `text`.
pub fn char_length(text: &str) -> usize {
    text.chars().count()
}

/// Returns the number of bytes in the UTF-8 representation of `text`.
pub fn octet_length(text: &str) -> usize {
    text.len()
}

/// Returns the number of characters in `bytes` interpreted as `encoding`.
///
/// `SQL_ASCII` counts bytes, since it imposes no character boundaries.
pub fn char_length_in(bytes: &[u8], encoding: Encoding) -> Result<usize, EncodingError> {
    if encoding == Encoding::SqlAscii {
        return Ok(bytes.len());
    }
    convert_to_utf8(bytes, encoding).map(|text| text.chars().count())
}

/// Clips `text` to at most `max_bytes` bytes without splitting a character.
///
/// This is the string equivalent of PostgreSQL's `pg_mbcliplen`: the result is
/// the longest prefix whose encoded length does not exceed `max_bytes` and
/// which ends on a character boundary.
pub fn clip_to_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Clips `text` to at most `max_chars` characters.
///
/// This is the string equivalent of PostgreSQL's `pg_mbcharcliplen`.
pub fn clip_to_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// Truncates an identifier to [`MAX_IDENTIFIER_BYTES`] bytes on a character
/// boundary, as PostgreSQL does when storing names in `NameData`.
pub fn truncate_identifier(identifier: &str) -> &str {
    clip_to_bytes(identifier, MAX_IDENTIFIER_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_encodings() -> [Encoding; 5] {
        [
            Encoding::Utf8,
            Encoding::Latin1,
            Encoding::Win1252,
            Encoding::SqlAscii,
            Encoding::Ascii,
        ]
    }

    #[test]
    fn names_and_aliases_resolve() {
        for (name, expected) in [
            ("UTF8", Encoding::Utf8),
            ("utf-8", Encoding::Utf8),
            ("Unicode", Encoding::Utf8),
            ("LATIN1", Encoding::Latin1),
            ("iso-8859-1", Encoding::Latin1),
            ("l1", Encoding::Latin1),
            ("WIN1252", Encoding::Win1252),
            ("cp1252", Encoding::Win1252),
            ("SQL_ASCII", Encoding::SqlAscii),
            ("sqlascii", Encoding::SqlAscii),
            ("ASCII", Encoding::Ascii),
            ("us-ascii", Encoding::Ascii),
        ] {
            assert_eq!(Encoding::from_name(name).unwrap(), expected, "{name}");
            assert_eq!(expected.name(), Encoding::from_name(name).unwrap().name());
        }
    }

    #[test]
    fn unknown_encoding_is_reported() {
        let error = Encoding::from_name("KOI8R").unwrap_err();
        assert_eq!(error, EncodingError::UnknownEncoding("KOI8R".to_string()));
        assert!(error.to_string().contains("KOI8R"));
    }

    #[test]
    fn ascii_roundtrips() {
        let bytes = b"Hello, world!\n\t";
        let text = convert_to_utf8(bytes, Encoding::Ascii).unwrap();
        assert_eq!(text, "Hello, world!\n\t");
        assert_eq!(convert_from_utf8(&text, Encoding::Ascii).unwrap(), bytes);
    }

    #[test]
    fn latin1_roundtrips_every_byte() {
        for byte in 0..=u8::MAX {
            let text = convert_to_utf8(&[byte], Encoding::Latin1).unwrap();
            assert_eq!(text.chars().next(), Some(char::from(byte)));
            assert_eq!(
                convert_from_utf8(&text, Encoding::Latin1).unwrap(),
                vec![byte]
            );
        }
    }

    #[test]
    fn win1252_roundtrips_every_byte() {
        for byte in 0..=u8::MAX {
            let text = convert_to_utf8(&[byte], Encoding::Win1252).unwrap();
            assert_eq!(
                convert_from_utf8(&text, Encoding::Win1252).unwrap(),
                vec![byte],
                "byte {byte:#04x}"
            );
        }
    }

    #[test]
    fn win1252_uses_windows_characters() {
        assert_eq!(convert_to_utf8(&[0x80], Encoding::Win1252).unwrap(), "€");
        assert_eq!(convert_to_utf8(&[0x9F], Encoding::Win1252).unwrap(), "Ÿ");
        assert_eq!(convert_to_utf8(&[0x93], Encoding::Win1252).unwrap(), "“");
        assert_eq!(
            convert_from_utf8("€Ÿ“", Encoding::Win1252).unwrap(),
            vec![0x80, 0x9F, 0x93]
        );
    }

    #[test]
    fn invalid_utf8_reports_offset() {
        assert_eq!(
            convert_to_utf8(&[b'a', 0xFF, b'b'], Encoding::Utf8).unwrap_err(),
            EncodingError::InvalidSequence { offset: 1 }
        );
        assert_eq!(
            convert_to_utf8(&[b'a', 0xC3], Encoding::Utf8).unwrap_err(),
            EncodingError::InvalidSequence { offset: 1 }
        );
        assert_eq!(
            convert_to_utf8(&[0x61, 0xC3, 0xA9, 0xFF], Encoding::Utf8).unwrap_err(),
            EncodingError::InvalidSequence { offset: 3 }
        );
    }

    #[test]
    fn invalid_ascii_reports_offset() {
        assert_eq!(
            convert_to_utf8(b"abc\x80", Encoding::Ascii).unwrap_err(),
            EncodingError::InvalidSequence { offset: 3 }
        );
    }

    #[test]
    fn unrepresentable_characters_are_reported() {
        assert_eq!(
            convert_from_utf8("€", Encoding::Latin1).unwrap_err(),
            EncodingError::Unrepresentable { character: '€' }
        );
        assert_eq!(
            convert_from_utf8("é", Encoding::Ascii).unwrap_err(),
            EncodingError::Unrepresentable { character: 'é' }
        );
        assert_eq!(
            convert_from_utf8("Ā", Encoding::Win1252).unwrap_err(),
            EncodingError::Unrepresentable { character: 'Ā' }
        );
    }

    #[test]
    fn sql_ascii_passes_bytes_through() {
        let text = "café 中";
        let bytes = convert_from_utf8(text, Encoding::SqlAscii).unwrap();
        assert_eq!(bytes, text.as_bytes());
        assert_eq!(convert_to_utf8(&bytes, Encoding::SqlAscii).unwrap(), text);
    }

    #[test]
    fn sql_ascii_accepts_anything_but_string_output_needs_utf8() {
        let bytes = [0xFF, 0xFE, 0x00];
        assert!(is_valid(&bytes, Encoding::SqlAscii));
        assert_eq!(
            convert_to_utf8(&bytes, Encoding::SqlAscii).unwrap_err(),
            EncodingError::InvalidSequence { offset: 0 }
        );
    }

    #[test]
    fn validity_depends_on_encoding() {
        let bytes = [b'a', 0xE9];
        assert!(!is_valid(&bytes, Encoding::Utf8));
        assert!(is_valid(&bytes, Encoding::Latin1));
        assert!(is_valid(&bytes, Encoding::Win1252));
        assert!(is_valid(&bytes, Encoding::SqlAscii));
        assert!(!is_valid(&bytes, Encoding::Ascii));
        assert!(is_valid(b"abc", Encoding::Ascii));
    }

    #[test]
    fn lengths_are_counted_in_chars_and_bytes() {
        let text = "café中";
        assert_eq!(char_length(text), 5);
        assert_eq!(octet_length(text), 8);
    }

    #[test]
    fn char_length_in_uses_the_encoding() {
        assert_eq!(char_length_in(b"caf\xe9", Encoding::Latin1).unwrap(), 4);
        assert_eq!(char_length_in(b"caf\xc3\xa9", Encoding::Utf8).unwrap(), 4);
        assert_eq!(char_length_in(b"abc\xff", Encoding::SqlAscii).unwrap(), 4);
        assert!(char_length_in(b"\xff", Encoding::Utf8).is_err());
    }

    #[test]
    fn clip_to_bytes_stops_on_character_boundary() {
        let text = "aé中😀";
        assert_eq!(text.len(), 10);
        assert_eq!(clip_to_bytes(text, 10), text);
        assert_eq!(clip_to_bytes(text, 100), text);
        assert_eq!(clip_to_bytes(text, 4), "aé");
        assert_eq!(clip_to_bytes(text, 5), "aé");
        assert_eq!(clip_to_bytes(text, 6), "aé中");
        assert_eq!(clip_to_bytes(text, 0), "");
    }

    #[test]
    fn clip_to_chars_counts_characters() {
        let text = "aé中😀";
        assert_eq!(clip_to_chars(text, 0), "");
        assert_eq!(clip_to_chars(text, 1), "a");
        assert_eq!(clip_to_chars(text, 3), "aé中");
        assert_eq!(clip_to_chars(text, 4), text);
        assert_eq!(clip_to_chars(text, 99), text);
    }

    #[test]
    fn identifier_truncation_respects_boundaries() {
        let name = format!("{}é{}", "a".repeat(61), "b");
        assert_eq!(name.len(), 64);
        let truncated = truncate_identifier(&name);
        assert_eq!(truncated.len(), 63);
        assert!(truncated.ends_with('é'));
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    #[test]
    fn short_identifiers_are_unchanged() {
        let name = "a".repeat(63);
        assert_eq!(truncate_identifier(&name), name);
        assert_eq!(truncate_identifier("orders"), "orders");
    }

    #[test]
    fn errors_display_usefully() {
        assert!(
            EncodingError::InvalidSequence { offset: 7 }
                .to_string()
                .contains('7')
        );
        assert!(
            EncodingError::UnknownCollation("nope".into())
                .to_string()
                .contains("nope")
        );
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut state = 0x1234_5678_9ABC_DEF0_u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };
        for _ in 0..512 {
            let len = (next() % 65) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            for encoding in all_encodings() {
                let _ = is_valid(&bytes, encoding);
                let _ = char_length_in(&bytes, encoding);
                if let Ok(text) = convert_to_utf8(&bytes, encoding) {
                    let _ = char_length(&text);
                    let _ = octet_length(&text);
                    let _ = clip_to_bytes(&text, (next() % 16) as usize);
                    let _ = clip_to_chars(&text, (next() % 16) as usize);
                    let _ = truncate_identifier(&text);
                    let back = convert_from_utf8(&text, encoding).unwrap();
                    assert_eq!(back, bytes, "roundtrip failed for {encoding}");
                }
            }
        }
    }

    #[test]
    fn random_text_conversions_roundtrip() {
        let pool = ['a', 'Z', '0', ' ', 'é', '€', '中', '😀', 'ß', '\u{0}', 'İ'];
        let mut state = 0xDEAD_BEEF_CAFE_BABE_u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };
        for _ in 0..256 {
            let len = (next() % 12) as usize;
            let text: String = (0..len)
                .map(|_| pool[(next() as usize) % pool.len()])
                .collect();
            for encoding in all_encodings() {
                if let Ok(bytes) = convert_from_utf8(&text, encoding) {
                    assert_eq!(convert_to_utf8(&bytes, encoding).unwrap(), text);
                }
            }
        }
    }
}
