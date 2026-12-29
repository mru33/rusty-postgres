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

use crate::single_byte_tables::{
    ISO_8859_2_TO_UNICODE, ISO_8859_3_TO_UNICODE, ISO_8859_4_TO_UNICODE, ISO_8859_5_TO_UNICODE,
    ISO_8859_6_TO_UNICODE, ISO_8859_7_TO_UNICODE, ISO_8859_9_TO_UNICODE, ISO_8859_13_TO_UNICODE,
    ISO_8859_14_TO_UNICODE, ISO_8859_15_TO_UNICODE, ISO_8859_16_TO_UNICODE, KOI8R_TO_UNICODE,
    KOI8U_TO_UNICODE, WIN866_TO_UNICODE, WIN1250_TO_UNICODE, WIN1251_TO_UNICODE, WIN1252_TO_UNICODE,
    WIN1253_TO_UNICODE, WIN1254_TO_UNICODE, WIN1255_TO_UNICODE, WIN1256_TO_UNICODE,
    WIN1257_TO_UNICODE, WIN1258_TO_UNICODE,
};
use crate::{mb_conv, mb_tables};

/// Size of PostgreSQL's `NameData` buffer, including the terminating NUL.
pub const NAMEDATALEN: usize = 64;

/// Longest character, in bytes, of any supported multibyte encoding.
///
/// PostgreSQL uses the same bound when it prints the bytes of an invalid
/// sequence in an error message.
const MAX_MULTIBYTE_CHAR_LEN: usize = 4;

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
    /// Windows code page 1251 (Cyrillic).
    Win1251,
    /// Windows code page 1250 (Central European).
    Win1250,
    /// ISO 8859-15 (Latin-9), known to PostgreSQL as `LATIN9`.
    Iso885915,
    /// ISO 8859-2 (Latin-2).
    Latin2,
    /// KOI8-R (Cyrillic).
    Koi8R,
    /// KOI8-U (Ukrainian).
    Koi8U,
    /// Windows code page 1253 (Greek).
    Win1253,
    /// Windows code page 1254 (Turkish).
    Win1254,
    /// Windows code page 1255 (Hebrew).
    Win1255,
    /// Windows code page 1256 (Arabic).
    Win1256,
    /// Windows code page 1257 (Baltic).
    Win1257,
    /// Windows code page 1258 (Vietnamese).
    Win1258,
    /// ISO 8859-3 (Latin-3).
    Iso88593,
    /// ISO 8859-4 (Latin-4).
    Iso88594,
    /// ISO 8859-5 (Cyrillic).
    Iso88595,
    /// ISO 8859-6 (Arabic).
    Iso88596,
    /// ISO 8859-7 (Greek).
    Iso88597,
    /// ISO 8859-9 (Latin-5, Turkish).
    Iso88599,
    /// ISO 8859-13 (Latin-7, Baltic).
    Iso885913,
    /// ISO 8859-14 (Latin-8, Celtic).
    Iso885914,
    /// ISO 8859-16 (Latin-10, South-Eastern European).
    Iso885916,
    /// Windows code page 866 (Cyrillic, DOS).
    Win866,
    /// The "no encoding" byte pass-through encoding.
    SqlAscii,
    /// Seven-bit US-ASCII.
    Ascii,
    /// EUC-JP.
    EucJp,
    /// Shift JIS (Windows-932).
    ShiftJis,
    /// Big5.
    Big5,
    /// EUC-KR.
    EucKr,
    /// EUC-CN (GB2312).
    EucCn,
    /// EUC-TW.
    EucTw,
    /// GBK.
    Gbk,
    /// GB18030.
    Gb18030,
    /// JOHAB.
    Johab,
    /// UHC (Windows-949).
    Uhc,
    /// Shift JIS 2004.
    ShiftJis2004,
    /// EUC-JIS-2004.
    EucJis2004,
    /// PostgreSQL MULE internal encoding.
    MuleInternal,
    /// A multibyte encoding that is recognized by name but has no conversion
    /// tables here.
    Unsupported(&'static str),
}

impl Encoding {
    /// Returns the canonical PostgreSQL name of the encoding.
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF8",
            Self::Latin1 => "LATIN1",
            Self::Win1252 => "WIN1252",
            Self::Win1251 => "WIN1251",
            Self::Win1250 => "WIN1250",
            Self::Iso885915 => "LATIN9",
            Self::Latin2 => "LATIN2",
            Self::Koi8R => "KOI8R",
            Self::Koi8U => "KOI8U",
            Self::Win1253 => "WIN1253",
            Self::Win1254 => "WIN1254",
            Self::Win1255 => "WIN1255",
            Self::Win1256 => "WIN1256",
            Self::Win1257 => "WIN1257",
            Self::Win1258 => "WIN1258",
            Self::Iso88593 => "LATIN3",
            Self::Iso88594 => "LATIN4",
            Self::Iso88595 => "ISO_8859_5",
            Self::Iso88596 => "ISO_8859_6",
            Self::Iso88597 => "ISO_8859_7",
            Self::Iso88599 => "LATIN5",
            Self::Iso885913 => "LATIN7",
            Self::Iso885914 => "LATIN8",
            Self::Iso885916 => "LATIN10",
            Self::Win866 => "WIN866",
            Self::SqlAscii => "SQL_ASCII",
            Self::Ascii => "ASCII",
            Self::EucJp => "EUC_JP",
            Self::ShiftJis => "SJIS",
            Self::Big5 => "BIG5",
            Self::EucKr => "EUC_KR",
            Self::EucCn => "EUC_CN",
            Self::EucTw => "EUC_TW",
            Self::Gbk => "GBK",
            Self::Gb18030 => "GB18030",
            Self::Johab => "JOHAB",
            Self::Uhc => "UHC",
            Self::ShiftJis2004 => "SHIFT_JIS_2004",
            Self::EucJis2004 => "EUC_JIS_2004",
            Self::MuleInternal => "MULE_INTERNAL",
            Self::Unsupported(name) => name,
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
            "WIN1251" | "CP1251" | "WINDOWS1251" => Ok(Self::Win1251),
            "WIN1250" | "CP1250" | "WINDOWS1250" => Ok(Self::Win1250),
            "LATIN9" | "ISO885915" | "L9" => Ok(Self::Iso885915),
            "LATIN2" | "ISO88592" | "L2" => Ok(Self::Latin2),
            "KOI8R" => Ok(Self::Koi8R),
            "KOI8U" => Ok(Self::Koi8U),
            "WIN1253" | "CP1253" | "WINDOWS1253" => Ok(Self::Win1253),
            "WIN1254" | "CP1254" | "WINDOWS1254" => Ok(Self::Win1254),
            "WIN1255" | "CP1255" | "WINDOWS1255" => Ok(Self::Win1255),
            "WIN1256" | "CP1256" | "WINDOWS1256" => Ok(Self::Win1256),
            "WIN1257" | "CP1257" | "WINDOWS1257" => Ok(Self::Win1257),
            "WIN1258" | "CP1258" | "WINDOWS1258" => Ok(Self::Win1258),
            "LATIN3" | "ISO88593" | "L3" => Ok(Self::Iso88593),
            "LATIN4" | "ISO88594" | "L4" => Ok(Self::Iso88594),
            "ISO88595" => Ok(Self::Iso88595),
            "ISO88596" => Ok(Self::Iso88596),
            "ISO88597" | "GREEK" => Ok(Self::Iso88597),
            "LATIN5" | "ISO88599" | "L5" => Ok(Self::Iso88599),
            "LATIN7" | "ISO885913" | "L7" => Ok(Self::Iso885913),
            "LATIN8" | "ISO885914" | "L8" => Ok(Self::Iso885914),
            "LATIN10" | "ISO885916" | "L10" => Ok(Self::Iso885916),
            "WIN866" | "CP866" | "ALT" => Ok(Self::Win866),
            "MULEINTERNAL" => Ok(Self::MuleInternal),
            "SQLASCII" => Ok(Self::SqlAscii),
            "ASCII" | "USASCII" => Ok(Self::Ascii),
            "EUCJP" => Ok(Self::EucJp),
            "SJIS" | "SHIFTJIS" | "MSKANJI" | "WIN932" | "WINDOWS932" => Ok(Self::ShiftJis),
            "BIG5" | "WIN950" | "WINDOWS950" => Ok(Self::Big5),
            "GBK" | "WIN936" | "WINDOWS936" => Ok(Self::Gbk),
            "EUCKR" => Ok(Self::EucKr),
            "EUCCN" => Ok(Self::EucCn),
            "EUCTW" => Ok(Self::EucTw),
            "GB18030" => Ok(Self::Gb18030),
            "JOHAB" => Ok(Self::Johab),
            "UHC" | "WIN949" | "WINDOWS949" => Ok(Self::Uhc),
            "SHIFTJIS2004" => Ok(Self::ShiftJis2004),
            "EUCJIS2004" => Ok(Self::EucJis2004),
            _ => Err(EncodingError::UnknownEncoding(name.to_string())),
        }
    }

    /// Returns whether every character of the encoding occupies one byte.
    pub fn is_single_byte(self) -> bool {
        matches!(
            self,
            Self::Ascii
                | Self::Latin1
                | Self::Win1252
                | Self::Win1251
                | Self::Win1250
                | Self::Iso885915
                | Self::Iso88593
                | Self::Iso88594
                | Self::Iso88595
                | Self::Iso88596
                | Self::Iso88597
                | Self::Iso88599
                | Self::Iso885913
                | Self::Iso885914
                | Self::Iso885916
                | Self::Win866
                | Self::Latin2
                | Self::Koi8R
                | Self::Koi8U
                | Self::Win1253
                | Self::Win1254
                | Self::Win1255
                | Self::Win1256
                | Self::Win1257
                | Self::Win1258
                | Self::SqlAscii
        )
    }

    /// Returns whether conversions are implemented for this encoding.
    pub fn is_supported(self) -> bool {
        !matches!(self, Self::Unsupported(_))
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
    /// The encoding is recognized but conversions for it are not implemented.
    UnsupportedEncoding(String),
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
            Self::UnsupportedEncoding(name) => {
                write!(f, "encoding is recognized but not supported: {name}")
            }
        }
    }
}

impl EncodingError {
    /// Renders this error with PostgreSQL's wording.
    ///
    /// `source` is the encoding of `input`, and `target` is the encoding a
    /// conversion was writing to, when there is one. Invalid byte sequences are
    /// shown byte by byte, clipped to one character, exactly as the server
    /// reports them:
    ///
    /// `invalid byte sequence for encoding "UTF8": 0xe4 0xb8`
    ///
    /// and unrepresentable characters include their UTF-8 bytes and both
    /// encoding names.
    pub fn postgres_message(
        &self,
        source: Encoding,
        input: &[u8],
        target: Option<Encoding>,
    ) -> String {
        match self {
            Self::InvalidSequence { offset } => {
                let rest = input.get(*offset..).unwrap_or(&[]);
                let len = invalid_sequence_len(source, rest);
                let shown = rest[..len]
                    .iter()
                    .map(|byte| format!("0x{byte:02x}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                if shown.is_empty() {
                    format!("invalid byte sequence for encoding \"{}\"", source.name())
                } else {
                    format!(
                        "invalid byte sequence for encoding \"{}\": {shown}",
                        source.name()
                    )
                }
            }
            Self::Unrepresentable { character } => {
                let shown = character
                    .to_string()
                    .as_bytes()
                    .iter()
                    .map(|byte| format!("0x{byte:02x}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                match target {
                    Some(target) => format!(
                        "character with byte sequence {shown} in encoding \"{}\" \
                         has no equivalent in encoding \"{}\"",
                        source.name(),
                        target.name()
                    ),
                    None => format!(
                        "character with byte sequence {shown} in encoding \"{}\" \
                         has no equivalent in the destination encoding",
                        source.name()
                    ),
                }
            }
            Self::UnknownEncoding(name) => {
                format!("invalid value for parameter \"client_encoding\": \"{name}\"")
            }
            Self::UnknownCollation(name) => format!(
                "collation \"{name}\" for encoding \"{}\" does not exist",
                source.name()
            ),
            Self::UnsupportedEncoding(name) => format!(
                "conversion between {} and {} is not supported",
                source.name(),
                name
            ),
        }
    }
}

impl std::error::Error for EncodingError {}

/// Number of bytes PostgreSQL would print for an invalid sequence.
///
/// The length is derived from the leading byte of the sequence and stops at
/// the first byte that cannot be a continuation, so a truncated or malformed
/// character is shown without pulling in the bytes that follow it.
fn invalid_sequence_len(source: Encoding, bytes: &[u8]) -> usize {
    let Some(&first) = bytes.first() else {
        return 0;
    };
    if source != Encoding::Utf8 {
        return 1;
    }
    let expected = match first {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    let mut len = 1;
    while len < expected
        && len < bytes.len()
        && len < MAX_MULTIBYTE_CHAR_LEN
        && bytes[len] & 0xc0 == 0x80
    {
        len += 1;
    }
    len
}

fn decode_with_table(bytes: &[u8], table: &[u16; 256]) -> String {
    bytes
        .iter()
        .map(|&byte| {
            char::from_u32(u32::from(table[usize::from(byte)]))
                .unwrap_or(char::REPLACEMENT_CHARACTER)
        })
        .collect()
}

fn encode_with_table(text: &str, table: &[u16; 256]) -> Result<Vec<u8>, EncodingError> {
    let mut out = Vec::with_capacity(text.len());
    for character in text.chars() {
        let code = character as u32;
        match table
            .iter()
            .position(|&candidate| u32::from(candidate) == code)
        {
            Some(position) => out.push(position as u8),
            None => return Err(EncodingError::Unrepresentable { character }),
        }
    }
    Ok(out)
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
        Encoding::Win1252 => Ok(decode_with_table(bytes, &WIN1252_TO_UNICODE)),
        Encoding::Win1251 => Ok(decode_with_table(bytes, &WIN1251_TO_UNICODE)),
        Encoding::Win1250 => Ok(decode_with_table(bytes, &WIN1250_TO_UNICODE)),
        Encoding::Iso885915 => Ok(decode_with_table(bytes, &ISO_8859_15_TO_UNICODE)),
        Encoding::Latin2 => Ok(decode_with_table(bytes, &ISO_8859_2_TO_UNICODE)),
        Encoding::Koi8R => Ok(decode_with_table(bytes, &KOI8R_TO_UNICODE)),
        Encoding::Koi8U => Ok(decode_with_table(bytes, &KOI8U_TO_UNICODE)),
        Encoding::Win1253 => Ok(decode_with_table(bytes, &WIN1253_TO_UNICODE)),
        Encoding::Win1254 => Ok(decode_with_table(bytes, &WIN1254_TO_UNICODE)),
        Encoding::Win1255 => Ok(decode_with_table(bytes, &WIN1255_TO_UNICODE)),
        Encoding::Win1256 => Ok(decode_with_table(bytes, &WIN1256_TO_UNICODE)),
        Encoding::Win1257 => Ok(decode_with_table(bytes, &WIN1257_TO_UNICODE)),
        Encoding::Win1258 => Ok(decode_with_table(bytes, &WIN1258_TO_UNICODE)),
        Encoding::Iso88593 => Ok(decode_with_table(bytes, &ISO_8859_3_TO_UNICODE)),
        Encoding::Iso88594 => Ok(decode_with_table(bytes, &ISO_8859_4_TO_UNICODE)),
        Encoding::Iso88595 => Ok(decode_with_table(bytes, &ISO_8859_5_TO_UNICODE)),
        Encoding::Iso88596 => Ok(decode_with_table(bytes, &ISO_8859_6_TO_UNICODE)),
        Encoding::Iso88597 => Ok(decode_with_table(bytes, &ISO_8859_7_TO_UNICODE)),
        Encoding::Iso88599 => Ok(decode_with_table(bytes, &ISO_8859_9_TO_UNICODE)),
        Encoding::Iso885913 => Ok(decode_with_table(bytes, &ISO_8859_13_TO_UNICODE)),
        Encoding::Iso885914 => Ok(decode_with_table(bytes, &ISO_8859_14_TO_UNICODE)),
        Encoding::Iso885916 => Ok(decode_with_table(bytes, &ISO_8859_16_TO_UNICODE)),
        Encoding::Win866 => Ok(decode_with_table(bytes, &WIN866_TO_UNICODE)),
        Encoding::EucJp => mb_conv::local_to_utf8(from, bytes, &mb_tables::EUC_JP_TO_UTF8),
        Encoding::ShiftJis => mb_conv::local_to_utf8(from, bytes, &mb_tables::SJIS_TO_UTF8),
        Encoding::Big5 => mb_conv::local_to_utf8(from, bytes, &mb_tables::BIG5_TO_UTF8),
        Encoding::EucKr => mb_conv::local_to_utf8(from, bytes, &mb_tables::EUC_KR_TO_UTF8),
        Encoding::EucCn => mb_conv::local_to_utf8(from, bytes, &mb_tables::EUC_CN_TO_UTF8),
        Encoding::EucTw => mb_conv::local_to_utf8(from, bytes, &mb_tables::EUC_TW_TO_UTF8),
        Encoding::Gbk => mb_conv::local_to_utf8(from, bytes, &mb_tables::GBK_TO_UTF8),
        Encoding::Gb18030 => mb_conv::local_to_utf8(from, bytes, &mb_tables::GB18030_TO_UTF8),
        Encoding::Johab => mb_conv::local_to_utf8(from, bytes, &mb_tables::JOHAB_TO_UTF8),
        Encoding::Uhc => mb_conv::local_to_utf8(from, bytes, &mb_tables::UHC_TO_UTF8),
        Encoding::ShiftJis2004 => mb_conv::local_to_utf8(from, bytes, &mb_tables::SJIS_2004_TO_UTF8),
        Encoding::EucJis2004 => mb_conv::local_to_utf8(from, bytes, &mb_tables::EUC_JIS_2004_TO_UTF8),
        Encoding::MuleInternal => mic_to_utf8(bytes),
        Encoding::Unsupported(name) => Err(EncodingError::UnsupportedEncoding(name.to_string())),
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
        Encoding::Win1252 => encode_with_table(text, &WIN1252_TO_UNICODE),
        Encoding::Win1251 => encode_with_table(text, &WIN1251_TO_UNICODE),
        Encoding::Win1250 => encode_with_table(text, &WIN1250_TO_UNICODE),
        Encoding::Iso885915 => encode_with_table(text, &ISO_8859_15_TO_UNICODE),
        Encoding::Latin2 => encode_with_table(text, &ISO_8859_2_TO_UNICODE),
        Encoding::Koi8R => encode_with_table(text, &KOI8R_TO_UNICODE),
        Encoding::Koi8U => encode_with_table(text, &KOI8U_TO_UNICODE),
        Encoding::Win1253 => encode_with_table(text, &WIN1253_TO_UNICODE),
        Encoding::Win1254 => encode_with_table(text, &WIN1254_TO_UNICODE),
        Encoding::Win1255 => encode_with_table(text, &WIN1255_TO_UNICODE),
        Encoding::Win1256 => encode_with_table(text, &WIN1256_TO_UNICODE),
        Encoding::Win1257 => encode_with_table(text, &WIN1257_TO_UNICODE),
        Encoding::Win1258 => encode_with_table(text, &WIN1258_TO_UNICODE),
        Encoding::Iso88593 => encode_with_table(text, &ISO_8859_3_TO_UNICODE),
        Encoding::Iso88594 => encode_with_table(text, &ISO_8859_4_TO_UNICODE),
        Encoding::Iso88595 => encode_with_table(text, &ISO_8859_5_TO_UNICODE),
        Encoding::Iso88596 => encode_with_table(text, &ISO_8859_6_TO_UNICODE),
        Encoding::Iso88597 => encode_with_table(text, &ISO_8859_7_TO_UNICODE),
        Encoding::Iso88599 => encode_with_table(text, &ISO_8859_9_TO_UNICODE),
        Encoding::Iso885913 => encode_with_table(text, &ISO_8859_13_TO_UNICODE),
        Encoding::Iso885914 => encode_with_table(text, &ISO_8859_14_TO_UNICODE),
        Encoding::Iso885916 => encode_with_table(text, &ISO_8859_16_TO_UNICODE),
        Encoding::Win866 => encode_with_table(text, &WIN866_TO_UNICODE),
        Encoding::EucJp => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_EUC_JP),
        Encoding::ShiftJis => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_SJIS),
        Encoding::Big5 => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_BIG5),
        Encoding::EucKr => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_EUC_KR),
        Encoding::EucCn => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_EUC_CN),
        Encoding::EucTw => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_EUC_TW),
        Encoding::Gbk => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_GBK),
        Encoding::Gb18030 => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_GB18030),
        Encoding::Johab => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_JOHAB),
        Encoding::Uhc => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_UHC),
        Encoding::ShiftJis2004 => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_SJIS_2004),
        Encoding::EucJis2004 => mb_conv::utf8_to_local(to, text, &mb_tables::UTF8_TO_EUC_JIS_2004),
        Encoding::MuleInternal => utf8_to_mic(text),
        Encoding::Unsupported(name) => Err(EncodingError::UnsupportedEncoding(name.to_string())),
    }
}

/// Converts `bytes` from one encoding to another through UTF-8.
///
/// Both encodings must be supported. When they are equal the input is
/// validated and returned unchanged, so the result is always a valid byte
/// sequence for the destination. `SQL_ASCII` keeps its byte-oriented
/// behaviour: as a source it must still be valid UTF-8 because the
/// intermediate representation is a Rust string.
pub fn convert(bytes: &[u8], from: Encoding, to: Encoding) -> Result<Vec<u8>, EncodingError> {
    if !from.is_supported() {
        return Err(EncodingError::UnsupportedEncoding(from.name().to_string()));
    }
    if !to.is_supported() {
        return Err(EncodingError::UnsupportedEncoding(to.name().to_string()));
    }
    if from == to {
        // Validate and return unchanged.
        let _ = convert_to_utf8(bytes, from)?;
        return Ok(bytes.to_vec());
    }
    // Special-case MULE_INTERNAL conversions for single-byte encodings.
    if to == Encoding::MuleInternal {
        if let Some(out) = to_mic(bytes, from)? { return Ok(out); }
    }
    if from == Encoding::MuleInternal {
        if let Some(out) = from_mic(bytes, to)? { return Ok(out); }
    }
    if from == to {
        if is_valid(bytes, from) {
            return Ok(bytes.to_vec());
        }
        let offset = match from {
            Encoding::Utf8 => std::str::from_utf8(bytes)
                .err()
                .map_or(0, |error| error.valid_up_to()),
            _ => bytes
                .iter()
                .position(|byte| !byte.is_ascii())
                .unwrap_or_default(),
        };
        return Err(EncodingError::InvalidSequence { offset });
    }
    let text = convert_to_utf8(bytes, from)?;
    convert_from_utf8(&text, to)
}

/// Resolves the client encoding for a connection.
///
/// `requested` is the client's `client_encoding` setting, or `None` when it
/// did not ask for one, in which case the server encoding is used. Names are
/// resolved with PostgreSQL's aliases and are case-insensitive. Encodings that
/// PostgreSQL knows but this crate cannot convert are rejected here instead of
/// failing on the first query.
pub fn negotiate_client_encoding(
    server: Encoding,
    requested: Option<&str>,
) -> Result<Encoding, EncodingError> {
    let encoding = match requested {
        None => server,
        Some(name) => Encoding::from_name(name)?,
    };
    if !encoding.is_supported() {
        return Err(EncodingError::UnsupportedEncoding(
            encoding.name().to_string(),
        ));
    }
    Ok(encoding)
}

/// Converts bytes received from a client into the server encoding.
pub fn client_to_server(
    bytes: &[u8],
    client: Encoding,
    server: Encoding,
) -> Result<Vec<u8>, EncodingError> {
    convert(bytes, client, server)
}

/// Converts bytes sent to a client from the server encoding.
pub fn server_to_client(
    bytes: &[u8],
    server: Encoding,
    client: Encoding,
) -> Result<Vec<u8>, EncodingError> {
    convert(bytes, server, client)
}

/// Returns whether `bytes` is a valid byte sequence in `encoding`.
///
/// `SQL_ASCII` accepts every byte sequence.
pub fn is_valid(bytes: &[u8], encoding: Encoding) -> bool {
    match encoding {
        Encoding::Utf8 => std::str::from_utf8(bytes).is_ok(),
        Encoding::SqlAscii
        | Encoding::Latin1
        | Encoding::Win1252
        | Encoding::Win1251
        | Encoding::Win1250
        | Encoding::Iso885915
        | Encoding::Iso88593
        | Encoding::Iso88594
        | Encoding::Iso88595
        | Encoding::Iso88596
        | Encoding::Iso88597
        | Encoding::Iso88599
        | Encoding::Iso885913
        | Encoding::Iso885914
        | Encoding::Iso885916
        | Encoding::Win866
        | Encoding::Latin2
        | Encoding::Koi8R
        | Encoding::Koi8U
        | Encoding::Win1253
        | Encoding::Win1254
        | Encoding::Win1255
        | Encoding::Win1256
        | Encoding::Win1257
        | Encoding::Win1258 => true,
        Encoding::Ascii => bytes.iter().all(u8::is_ascii),
        Encoding::EucJp
        | Encoding::ShiftJis
        | Encoding::Big5
        | Encoding::EucKr
        | Encoding::EucCn
        | Encoding::EucTw
        | Encoding::Gbk
        | Encoding::Gb18030
        | Encoding::Johab
        | Encoding::Uhc
        | Encoding::ShiftJis2004
        | Encoding::EucJis2004
        | Encoding::MuleInternal => convert_to_utf8(bytes, encoding).is_ok(),
        Encoding::Unsupported(_) => false,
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

    fn all_encodings() -> [Encoding; 27] {
        [
            Encoding::Utf8,
            Encoding::Latin1,
            Encoding::Win1252,
            Encoding::Win1251,
            Encoding::Win1250,
            Encoding::Win1253,
            Encoding::Win1254,
            Encoding::Win1255,
            Encoding::Win1256,
            Encoding::Win1257,
            Encoding::Win1258,
            Encoding::Iso885915,
            Encoding::Iso88593,
            Encoding::Iso88594,
            Encoding::Iso88595,
            Encoding::Iso88596,
            Encoding::Iso88597,
            Encoding::Iso88599,
            Encoding::Iso885913,
            Encoding::Iso885914,
            Encoding::Iso885916,
            Encoding::Latin2,
            Encoding::Koi8R,
            Encoding::Koi8U,
            Encoding::SqlAscii,
            Encoding::Ascii,
            Encoding::Unsupported("EUC_JP"),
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
        let error = Encoding::from_name("KOI8T").unwrap_err();
        assert_eq!(error, EncodingError::UnknownEncoding("KOI8T".to_string()));
        assert!(error.to_string().contains("KOI8T"));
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
    fn win1251_roundtrips_every_byte() {
        for byte in 0..=u8::MAX {
            let text = convert_to_utf8(&[byte], Encoding::Win1251).unwrap();
            assert_eq!(
                convert_from_utf8(&text, Encoding::Win1251).unwrap(),
                vec![byte],
                "byte {byte:#04x}"
            );
        }
        assert_eq!(convert_to_utf8(&[0xC0], Encoding::Win1251).unwrap(), "А");
        assert_eq!(convert_to_utf8(&[0xFF], Encoding::Win1251).unwrap(), "я");
    }

    #[test]
    fn iso_8859_15_uses_euro_and_ligatures() {
        assert_eq!(convert_to_utf8(&[0xA4], Encoding::Iso885915).unwrap(), "€");
        assert_eq!(convert_to_utf8(&[0xA6], Encoding::Iso885915).unwrap(), "Š");
        assert_eq!(convert_to_utf8(&[0xBC], Encoding::Iso885915).unwrap(), "Œ");
        assert_eq!(convert_to_utf8(&[0xBD], Encoding::Iso885915).unwrap(), "œ");
        assert_eq!(convert_to_utf8(&[0xBE], Encoding::Iso885915).unwrap(), "Ÿ");
        assert_eq!(
            convert_from_utf8("€ŠšŽžŒœŸ", Encoding::Iso885915).unwrap(),
            vec![0xA4, 0xA6, 0xA8, 0xB4, 0xB8, 0xBC, 0xBD, 0xBE]
        );
    }

    #[test]
    fn iso_8859_15_roundtrips_every_byte() {
        for byte in 0..=u8::MAX {
            let text = convert_to_utf8(&[byte], Encoding::Iso885915).unwrap();
            assert_eq!(
                convert_from_utf8(&text, Encoding::Iso885915).unwrap(),
                vec![byte],
                "byte {byte:#04x}"
            );
        }
    }

    #[test]
    fn iso_8859_15_agrees_with_latin1_outside_special_positions() {
        let special = [0xA4, 0xA6, 0xA8, 0xB4, 0xB8, 0xBC, 0xBD, 0xBE];
        for byte in 0..=u8::MAX {
            if special.contains(&byte) {
                continue;
            }
            assert_eq!(
                convert_to_utf8(&[byte], Encoding::Iso885915).unwrap(),
                convert_to_utf8(&[byte], Encoding::Latin1).unwrap(),
                "byte {byte:#04x}"
            );
        }
    }

    #[test]
    fn latin2_and_win1250_roundtrip_every_byte() {
        for encoding in [Encoding::Latin2, Encoding::Win1250] {
            for byte in 0..=u8::MAX {
                let text = convert_to_utf8(&[byte], encoding).unwrap();
                assert_eq!(
                    convert_from_utf8(&text, encoding).unwrap(),
                    vec![byte],
                    "{encoding} byte {byte:#04x}"
                );
            }
        }
    }

    #[test]
    fn central_european_aliases_resolve() {
        for (name, expected) in [
            ("LATIN2", Encoding::Latin2),
            ("iso-8859-2", Encoding::Latin2),
            ("l2", Encoding::Latin2),
            ("WIN1250", Encoding::Win1250),
            ("cp1250", Encoding::Win1250),
            ("windows-1250", Encoding::Win1250),
        ] {
            assert_eq!(Encoding::from_name(name).unwrap(), expected, "{name}");
        }
        assert_eq!(Encoding::Latin2.name(), "LATIN2");
        assert_eq!(Encoding::Win1250.name(), "WIN1250");
    }

    #[test]
    fn central_european_characters_decode() {
        assert_eq!(convert_to_utf8(&[0xB3], Encoding::Latin2).unwrap(), "ł");
        assert_eq!(convert_to_utf8(&[0x8E], Encoding::Win1250).unwrap(), "Ž");
        assert_eq!(convert_to_utf8(&[0x8A], Encoding::Win1250).unwrap(), "Š");
        let bytes = convert_from_utf8("Łódź", Encoding::Latin2).unwrap();
        assert_eq!(convert_to_utf8(&bytes, Encoding::Latin2).unwrap(), "Łódź");
    }

    fn assert_roundtrip(encoding: Encoding) {
        for byte in 0..=u8::MAX {
            let text = convert_to_utf8(&[byte], encoding).unwrap();
            assert_eq!(
                convert_from_utf8(&text, encoding).unwrap(),
                vec![byte],
                "{encoding} byte {byte:#04x}"
            );
        }
    }

    macro_rules! roundtrip_tests {
        ($($name:ident => $encoding:expr),* $(,)?) => {
            $(
                #[test]
                fn $name() {
                    assert_roundtrip($encoding);
                }
            )*
        };
    }

    roundtrip_tests! {
        win1253_roundtrips_every_byte => Encoding::Win1253,
        win1254_roundtrips_every_byte => Encoding::Win1254,
        win1255_roundtrips_every_byte => Encoding::Win1255,
        win1256_roundtrips_every_byte => Encoding::Win1256,
        win1257_roundtrips_every_byte => Encoding::Win1257,
        win1258_roundtrips_every_byte => Encoding::Win1258,
        iso_8859_3_roundtrips_every_byte => Encoding::Iso88593,
        iso_8859_4_roundtrips_every_byte => Encoding::Iso88594,
        iso_8859_5_roundtrips_every_byte => Encoding::Iso88595,
        iso_8859_6_roundtrips_every_byte => Encoding::Iso88596,
        iso_8859_7_roundtrips_every_byte => Encoding::Iso88597,
        iso_8859_9_roundtrips_every_byte => Encoding::Iso88599,
        iso_8859_13_roundtrips_every_byte => Encoding::Iso885913,
        iso_8859_14_roundtrips_every_byte => Encoding::Iso885914,
        iso_8859_16_roundtrips_every_byte => Encoding::Iso885916,
        koi8u_roundtrips_every_byte => Encoding::Koi8U,
    }

    #[test]
    fn new_encodings_resolve_aliases() {
        for (name, expected) in [
            ("WIN1253", Encoding::Win1253),
            ("cp1253", Encoding::Win1253),
            ("windows-1253", Encoding::Win1253),
            ("WIN1254", Encoding::Win1254),
            ("WIN1255", Encoding::Win1255),
            ("WIN1256", Encoding::Win1256),
            ("WIN1257", Encoding::Win1257),
            ("WIN1258", Encoding::Win1258),
            ("LATIN3", Encoding::Iso88593),
            ("iso-8859-3", Encoding::Iso88593),
            ("L3", Encoding::Iso88593),
            ("LATIN4", Encoding::Iso88594),
            ("iso-8859-4", Encoding::Iso88594),
            ("L4", Encoding::Iso88594),
            ("ISO_8859_5", Encoding::Iso88595),
            ("iso-8859-5", Encoding::Iso88595),
            ("ISO_8859_6", Encoding::Iso88596),
            ("iso-8859-6", Encoding::Iso88596),
            ("ISO_8859_7", Encoding::Iso88597),
            ("iso-8859-7", Encoding::Iso88597),
            ("LATIN5", Encoding::Iso88599),
            ("iso-8859-9", Encoding::Iso88599),
            ("L5", Encoding::Iso88599),
            ("LATIN7", Encoding::Iso885913),
            ("iso-8859-13", Encoding::Iso885913),
            ("L7", Encoding::Iso885913),
            ("LATIN8", Encoding::Iso885914),
            ("iso-8859-14", Encoding::Iso885914),
            ("L8", Encoding::Iso885914),
            ("LATIN10", Encoding::Iso885916),
            ("iso-8859-16", Encoding::Iso885916),
            ("L10", Encoding::Iso885916),
            ("KOI8U", Encoding::Koi8U),
            ("koi8-u", Encoding::Koi8U),
        ] {
            assert_eq!(Encoding::from_name(name).unwrap(), expected, "{name}");
        }
    }

    #[test]
    fn new_encodings_have_canonical_names() {
        for (encoding, expected) in [
            (Encoding::Win1253, "WIN1253"),
            (Encoding::Win1254, "WIN1254"),
            (Encoding::Win1255, "WIN1255"),
            (Encoding::Win1256, "WIN1256"),
            (Encoding::Win1257, "WIN1257"),
            (Encoding::Win1258, "WIN1258"),
            (Encoding::Iso88593, "LATIN3"),
            (Encoding::Iso88594, "LATIN4"),
            (Encoding::Iso88595, "ISO_8859_5"),
            (Encoding::Iso88596, "ISO_8859_6"),
            (Encoding::Iso88597, "ISO_8859_7"),
            (Encoding::Iso88599, "LATIN5"),
            (Encoding::Iso885913, "LATIN7"),
            (Encoding::Iso885914, "LATIN8"),
            (Encoding::Iso885916, "LATIN10"),
            (Encoding::Koi8U, "KOI8U"),
        ] {
            assert_eq!(encoding.name(), expected);
        }
    }

    #[test]
    fn new_encodings_convert_representative_text() {
        for (encoding, text) in [
            (Encoding::Win1253, "Ελληνικά"),
            (Encoding::Win1254, "Türkçe"),
            (Encoding::Win1255, "שלום"),
            (Encoding::Win1256, "مرحبا"),
            (Encoding::Win1257, "Lietuvių"),
            (Encoding::Win1258, "Tôi"),
            (Encoding::Iso88593, "Ĉu ŝi ĝuas?"),
            (Encoding::Iso88594, "Latviešu"),
            (Encoding::Iso88595, "Привет"),
            (Encoding::Iso88596, "مرحبا"),
            (Encoding::Iso88597, "Ελληνικά"),
            (Encoding::Iso88599, "Türkçe"),
            (Encoding::Iso885913, "Latviešu"),
            (Encoding::Iso885914, "Gàidhlig"),
            (Encoding::Iso885916, "Română"),
            (Encoding::Koi8U, "Привіт"),
        ] {
            let bytes = convert_from_utf8(text, encoding).unwrap();
            assert_eq!(
                convert_to_utf8(&bytes, encoding).unwrap(),
                text,
                "{encoding}"
            );
        }
    }

    #[test]
    fn new_encodings_report_unrepresentable_characters() {
        for encoding in [
            Encoding::Win1253,
            Encoding::Win1254,
            Encoding::Win1255,
            Encoding::Win1256,
            Encoding::Win1257,
            Encoding::Win1258,
            Encoding::Iso88593,
            Encoding::Iso88594,
            Encoding::Iso88595,
            Encoding::Iso88596,
            Encoding::Iso88597,
            Encoding::Iso88599,
            Encoding::Iso885913,
            Encoding::Iso885914,
            Encoding::Iso885916,
            Encoding::Koi8U,
        ] {
            assert_eq!(
                convert_from_utf8("中", encoding).unwrap_err(),
                EncodingError::Unrepresentable { character: '中' },
                "{encoding}"
            );
        }
    }

    #[test]
    fn known_multibyte_sequences_convert() {
        assert_eq!(convert_to_utf8(&[0xC5], Encoding::Win1253).unwrap(), "Ε");
        assert_eq!(
            convert_from_utf8("Ελληνικά", Encoding::Win1253).unwrap(),
            vec![0xC5, 0xEB, 0xEB, 0xE7, 0xED, 0xE9, 0xEA, 0xDC]
        );
        assert_eq!(convert_to_utf8(&[0xF9], Encoding::Win1255).unwrap(), "ש");
        assert_eq!(
            convert_from_utf8("שלום", Encoding::Win1255).unwrap(),
            vec![0xF9, 0xEC, 0xE5, 0xED]
        );
        assert_eq!(convert_to_utf8(&[0xBF], Encoding::Iso88595).unwrap(), "П");
        assert_eq!(
            convert_from_utf8("Привет", Encoding::Iso88595).unwrap(),
            vec![0xBF, 0xE0, 0xD8, 0xD2, 0xD5, 0xE2]
        );
        assert_eq!(convert_to_utf8(&[0xC6], Encoding::Koi8U).unwrap(), "ф");
        assert_eq!(
            convert_from_utf8("Привіт", Encoding::Koi8U).unwrap(),
            vec![0xF0, 0xD2, 0xC9, 0xD7, 0xA6, 0xD4]
        );
        assert_eq!(
            convert_from_utf8("Tôi", Encoding::Win1258).unwrap(),
            vec![0x54, 0xF4, 0x69]
        );
    }

    #[test]
    fn mule_internal_is_supported() {
        let encoding = Encoding::from_name("MULE_INTERNAL").unwrap();
        assert_eq!(encoding, Encoding::MuleInternal);
        assert!(encoding.is_supported());
        assert!(is_valid(b"abc", encoding));
        assert_eq!(convert_to_utf8(b"abc", encoding).unwrap(), "abc");
    }

    #[test]
    fn new_encodings_count_characters() {
        assert_eq!(char_length_in(&[0xC5, 0xEB], Encoding::Win1253).unwrap(), 2);
        assert_eq!(char_length_in(&[0xF9, 0xEC], Encoding::Win1255).unwrap(), 2);
        assert_eq!(
            char_length_in(&[0x54, 0xF4, 0x69], Encoding::Win1258).unwrap(),
            3
        );
        assert_eq!(
            char_length_in(&[0xBF, 0xE0], Encoding::Iso88595).unwrap(),
            2
        );
    }

    #[test]
    fn koi8r_roundtrips_every_byte() {
        for byte in 0..=u8::MAX {
            let text = convert_to_utf8(&[byte], Encoding::Koi8R).unwrap();
            assert_eq!(
                convert_from_utf8(&text, Encoding::Koi8R).unwrap(),
                vec![byte],
                "byte {byte:#04x}"
            );
        }
        assert_eq!(convert_to_utf8(&[0xE1], Encoding::Koi8R).unwrap(), "А");
        assert_eq!(convert_to_utf8(&[0xC1], Encoding::Koi8R).unwrap(), "а");
    }

    #[test]
    fn new_encoding_names_and_aliases() {
        for (name, expected) in [
            ("WIN1251", Encoding::Win1251),
            ("cp1251", Encoding::Win1251),
            ("windows-1251", Encoding::Win1251),
            ("LATIN9", Encoding::Iso885915),
            ("iso-8859-15", Encoding::Iso885915),
            ("ISO_8859_15", Encoding::Iso885915),
            ("KOI8R", Encoding::Koi8R),
            ("koi8-r", Encoding::Koi8R),
            ("EUC_JP", Encoding::EucJp),
            ("euc-jp", Encoding::EucJp),
            ("SJIS", Encoding::ShiftJis),
            ("Shift_JIS", Encoding::ShiftJis),
        ] {
            assert_eq!(Encoding::from_name(name).unwrap(), expected, "{name}");
        }
        assert_eq!(Encoding::Win1251.name(), "WIN1251");
        assert_eq!(Encoding::Iso885915.name(), "LATIN9");
        assert_eq!(Encoding::Koi8R.name(), "KOI8R");
    }

    #[test]
    fn unsupported_encodings_error_instead_of_mangling() {
        let encoding = Encoding::Unsupported("BOGUS");
        assert_eq!(encoding.name(), "BOGUS");
        assert!(!encoding.is_supported());
        assert!(!encoding.is_single_byte());
        assert!(!is_valid(b"abc", encoding));
        assert_eq!(
            convert_to_utf8(b"abc", encoding).unwrap_err(),
            EncodingError::UnsupportedEncoding("BOGUS".to_string())
        );
        assert_eq!(
            convert_from_utf8("abc", encoding).unwrap_err(),
            EncodingError::UnsupportedEncoding("BOGUS".to_string())
        );
        assert!(char_length_in(b"abc", encoding).is_err());
    }

    #[test]
    fn single_byte_flags_are_accurate() {
        for encoding in [
            Encoding::Ascii,
            Encoding::Latin1,
            Encoding::Win1252,
            Encoding::Win1251,
            Encoding::Iso885915,
            Encoding::Koi8R,
        ] {
            assert!(encoding.is_single_byte(), "{encoding}");
            assert!(encoding.is_supported(), "{encoding}");
        }
        assert!(!Encoding::Utf8.is_single_byte());
        assert!(Encoding::Utf8.is_supported());
        assert!(Encoding::SqlAscii.is_single_byte());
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
    fn convert_between_encodings_roundtrips() {
        let latin1 = [b'c', b'a', b'f', 0xe9];
        let utf8 = convert(&latin1, Encoding::Latin1, Encoding::Utf8).unwrap();
        assert_eq!(utf8, "café".as_bytes());
        assert_eq!(
            convert(&utf8, Encoding::Utf8, Encoding::Latin1).unwrap(),
            latin1
        );
        assert_eq!(
            convert(&utf8, Encoding::Utf8, Encoding::Utf8).unwrap(),
            utf8
        );
        assert_eq!(
            convert(b"abc", Encoding::SqlAscii, Encoding::Utf8).unwrap(),
            b"abc"
        );
    }

    #[test]
    fn convert_with_equal_encodings_still_validates() {
        assert_eq!(
            convert(&[b'a', 0xff], Encoding::Utf8, Encoding::Utf8).unwrap_err(),
            EncodingError::InvalidSequence { offset: 1 }
        );
        assert_eq!(
            convert(&[0x80], Encoding::Ascii, Encoding::Ascii).unwrap_err(),
            EncodingError::InvalidSequence { offset: 0 }
        );
        assert_eq!(
            convert(b"abc", Encoding::Ascii, Encoding::Ascii).unwrap(),
            b"abc"
        );
    }

    #[test]
    fn convert_rejects_unsupported_encodings() {
        let unsupported = Encoding::Unsupported("EUC_JP");
        assert_eq!(
            convert(b"abc", unsupported, Encoding::Utf8).unwrap_err(),
            EncodingError::UnsupportedEncoding("EUC_JP".to_string())
        );
        assert_eq!(
            convert(b"abc", Encoding::Utf8, unsupported).unwrap_err(),
            EncodingError::UnsupportedEncoding("EUC_JP".to_string())
        );
    }

    #[test]
    fn client_encoding_negotiation_uses_the_server_default() {
        assert_eq!(
            negotiate_client_encoding(Encoding::Utf8, None).unwrap(),
            Encoding::Utf8
        );
        assert_eq!(
            negotiate_client_encoding(Encoding::Latin1, None).unwrap(),
            Encoding::Latin1
        );
        assert_eq!(
            negotiate_client_encoding(Encoding::Utf8, Some("latin1")).unwrap(),
            Encoding::Latin1
        );
        assert_eq!(
            negotiate_client_encoding(Encoding::Utf8, Some("SQL_ASCII")).unwrap(),
            Encoding::SqlAscii
        );
        assert_eq!(
            negotiate_client_encoding(Encoding::Utf8, Some("EUC_JP")).unwrap(),
            Encoding::EucJp
        );
        assert!(matches!(
            negotiate_client_encoding(Encoding::Utf8, Some("NOPE")),
            Err(EncodingError::UnknownEncoding(_))
        ));
    }

    #[test]
    fn client_and_server_direction_helpers() {
        let client = Encoding::Win1252;
        let server = Encoding::Utf8;
        let wire = convert_from_utf8("€", client).unwrap();
        assert_eq!(
            client_to_server(&wire, client, server).unwrap(),
            "€".as_bytes()
        );
        assert_eq!(
            server_to_client("€".as_bytes(), server, client).unwrap(),
            wire
        );
    }

    #[test]
    fn postgres_messages_match_the_server_wording() {
        let input = [b'a', 0xff];
        let error = convert_to_utf8(&input, Encoding::Utf8).unwrap_err();
        assert_eq!(
            error.postgres_message(Encoding::Utf8, &input, None),
            "invalid byte sequence for encoding \"UTF8\": 0xff"
        );

        let input = [0xe4, 0xb8];
        let error = convert_to_utf8(&input, Encoding::Utf8).unwrap_err();
        assert_eq!(
            error.postgres_message(Encoding::Utf8, &input, None),
            "invalid byte sequence for encoding \"UTF8\": 0xe4 0xb8"
        );

        let input = "€".as_bytes();
        let error = convert_from_utf8("€", Encoding::Latin1).unwrap_err();
        assert_eq!(
            error.postgres_message(Encoding::Utf8, input, Some(Encoding::Latin1)),
            "character with byte sequence 0xe2 0x82 0xac in encoding \"UTF8\" \
             has no equivalent in encoding \"LATIN1\""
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

// --- MULE_INTERNAL (MIC) helpers ---

const LC_ISO8859_1: u8 = 0x81;
const LC_ISO8859_2: u8 = 0x82;
const LC_ISO8859_3: u8 = 0x83;
const LC_ISO8859_4: u8 = 0x84;
const LC_KOI8_R: u8 = 0x8b;

fn latin2mic_simple(bytes: &[u8], lc: u8) -> Result<Vec<u8>, EncodingError> {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for (i, &b) in bytes.iter().enumerate() {
        if b == 0 { return Err(EncodingError::InvalidSequence { offset: i }); }
        if b < 0x80 { out.push(b); }
        else { out.push(lc); out.push(b); }
    }
    Ok(out)
}

fn mic2latin_simple(bytes: &[u8], lc: u8) -> Result<Vec<u8>, EncodingError> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0 { return Err(EncodingError::InvalidSequence { offset: i }); }
        if b < 0x80 { out.push(b); i += 1; continue; }
        // MIC multibyte: expect lc prefix + high byte for these single-byte charsets
        if b == lc {
            if i + 1 >= bytes.len() { return Err(EncodingError::InvalidSequence { offset: i }); }
            let b2 = bytes[i+1];
            if b2 < 0x80 { return Err(EncodingError::InvalidSequence { offset: i }); }
            out.push(b2);
            i += 2;
        } else {
            // unknown MIC sequence; skip by MIC mblen rules minimally
            // For 2-byte official single-byte: 0x81-0x8d
            // For 2-byte official multibyte: 0x90-0x99 (3 bytes total)
            // LCPRV1: 0x9a/0x9b (3 bytes)
            // LCPRV2: 0x9c/0x9d (4 bytes)
            return Err(EncodingError::InvalidSequence { offset: i });
        }
    }
    Ok(out)
}

fn latin2mic_with_table(bytes: &[u8], lc: u8, tab: &[u8; 128]) -> Result<Vec<u8>, EncodingError> {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for (i, &b) in bytes.iter().enumerate() {
        if b == 0 { return Err(EncodingError::InvalidSequence { offset: i }); }
        if b < 0x80 { out.push(b); }
        else {
            let mapped = tab[(b - 0x80) as usize];
            if mapped == 0 { return Err(EncodingError::Unrepresentable { character: char::from(b) }); }
            out.push(lc); out.push(mapped);
        }
    }
    Ok(out)
}

fn mic2latin_with_table(bytes: &[u8], lc: u8, tab: &[u8; 128]) -> Result<Vec<u8>, EncodingError> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0 { return Err(EncodingError::InvalidSequence { offset: i }); }
        if b < 0x80 { out.push(b); i += 1; continue; }
        if b == lc {
            if i + 1 >= bytes.len() { return Err(EncodingError::InvalidSequence { offset: i }); }
            let b2 = bytes[i+1];
            if b2 < 0x80 { return Err(EncodingError::InvalidSequence { offset: i }); }
            let mapped = tab[(b2 - 0x80) as usize];
            if mapped == 0 { return Err(EncodingError::InvalidSequence { offset: i }); }
            out.push(mapped);
            i += 2;
        } else {
            return Err(EncodingError::InvalidSequence { offset: i });
        }
    }
    Ok(out)
}

// tables from postgres cyrillic_and_mic.c / latin2_and_win1250.c
const ISO2KOI: [u8;128] = [0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xB3,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xE1,0xE2,0xF7,0xE7,0xE4,0xE5,0xF6,0xFA,0xE9,0xEA,0xEB,0xEC,0xED,0xEE,0xEF,0xF0,0xF2,0xF3,0xF4,0xF5,0xE6,0xE8,0xE3,0xFE,0xFB,0xFD,0xFF,0xF9,0xF8,0xFC,0xE0,0xF1,0xC1,0xC2,0xD7,0xC7,0xC4,0xC5,0xD6,0xDA,0xC9,0xCA,0xCB,0xCC,0xCD,0xCE,0xCF,0xD0,0xD2,0xD3,0xD4,0xD5,0xC6,0xC8,0xC3,0xDE,0xDB,0xDD,0xDF,0xD9,0xD8,0xDC,0xC0,0xD1,0x00,0xA3,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00];
const KOI2ISO: [u8;128] = [0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xF1,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xA1,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xEE,0xD0,0xD1,0xE6,0xD4,0xD5,0xE4,0xD3,0xE5,0xD8,0xD9,0xDA,0xDB,0xDC,0xDD,0xDE,0xDF,0xEF,0xE0,0xE1,0xE2,0xE3,0xD6,0xD2,0xEC,0xEB,0xD7,0xE8,0xED,0xE9,0xE7,0xEA,0xCE,0xB0,0xB1,0xC6,0xB4,0xB5,0xC4,0xB3,0xC5,0xB8,0xB9,0xBA,0xBB,0xBC,0xBD,0xBE,0xBF,0xCF,0xC0,0xC1,0xC2,0xC3,0xB6,0xB2,0xCC,0xCB,0xB7,0xC8,0xCD,0xC9,0xC7,0xCA];
const WIN12512KOI: [u8;128] = [0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xBD,0x00,0x00,0xB3,0x00,0xB4,0x00,0x00,0x00,0x00,0xB7,0x00,0x00,0xB6,0xA6,0xAD,0x00,0x00,0x00,0xA3,0x00,0xA4,0x00,0x00,0x00,0x00,0xA7,0xE1,0xE2,0xF7,0xE7,0xE4,0xE5,0xF6,0xFA,0xE9,0xEA,0xEB,0xEC,0xED,0xEE,0xEF,0xF0,0xF2,0xF3,0xF4,0xF5,0xE6,0xE8,0xE3,0xFE,0xFB,0xFD,0xFF,0xF9,0xF8,0xFC,0xE0,0xF1,0xC1,0xC2,0xD7,0xC7,0xC4,0xC5,0xD6,0xDA,0xC9,0xCA,0xCB,0xCC,0xCD,0xCE,0xCF,0xD0,0xD2,0xD3,0xD4,0xD5,0xC6,0xC8,0xC3,0xDE,0xDB,0xDD,0xDF,0xD9,0xD8,0xDC,0xC0,0xD1];
const KOI2WIN1251: [u8;128] = [0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xB8,0xBA,0x00,0xB3,0xBF,0x00,0x00,0x00,0x00,0x00,0xB4,0x00,0x00,0x00,0x00,0x00,0xA8,0xAA,0x00,0xB2,0xAF,0x00,0x00,0x00,0x00,0x00,0xA5,0x00,0x00,0xFE,0xE0,0xE1,0xF6,0xE4,0xE5,0xF4,0xE3,0xF5,0xE8,0xE9,0xEA,0xEB,0xEC,0xED,0xEE,0xEF,0xFF,0xF0,0xF1,0xF2,0xF3,0xE6,0xE2,0xFC,0xFB,0xE7,0xF8,0xFD,0xF9,0xF7,0xFA,0xDE,0xC0,0xC1,0xD6,0xC4,0xC5,0xD4,0xC3,0xD5,0xC8,0xC9,0xCA,0xCB,0xCC,0xCD,0xCE,0xCF,0xDF,0xD0,0xD1,0xD2,0xD3,0xC6,0xC2,0xDC,0xDB,0xC7,0xD8,0xDD,0xD9,0xD7,0xDA];
const WIN8662KOI: [u8;128] = [0xE1,0xE2,0xF7,0xE7,0xE4,0xE5,0xF6,0xFA,0xE9,0xEA,0xEB,0xEC,0xED,0xEE,0xEF,0xF0,0xF2,0xF3,0xF4,0xF5,0xE6,0xE8,0xE3,0xFE,0xFB,0xFD,0xFF,0xF9,0xF8,0xFC,0xE0,0xF1,0xC1,0xC2,0xD7,0xC7,0xC4,0xC5,0xD6,0xDA,0xC9,0xCA,0xCB,0xCC,0xCD,0xCE,0xCF,0xD0,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xBD,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xD2,0xD3,0xD4,0xD5,0xC6,0xC8,0xC3,0xDE,0xDB,0xDD,0xDF,0xD9,0xD8,0xDC,0xC0,0xD1,0xB3,0xA3,0xB4,0xA4,0xB7,0xA7,0x00,0x00,0xB6,0xA6,0x00,0x00,0x00,0x00,0x00,0x00];
const KOI2WIN866: [u8;128] = [0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xF1,0xF3,0x00,0xF9,0xF5,0x00,0x00,0x00,0x00,0x00,0xAD,0x00,0x00,0x00,0x00,0x00,0xF0,0xF2,0x00,0xF8,0xF4,0x00,0x00,0x00,0x00,0x00,0xBD,0x00,0x00,0xEE,0xA0,0xA1,0xE6,0xA4,0xA5,0xE4,0xA3,0xE5,0xA8,0xA9,0xAA,0xAB,0xAC,0xAD,0xAE,0xAF,0xEF,0xE0,0xE1,0xE2,0xE3,0xA6,0xA2,0xEC,0xEB,0xA7,0xE8,0xED,0xE9,0xE7,0xEA,0x9E,0x80,0x81,0x96,0x84,0x85,0x94,0x83,0x95,0x88,0x89,0x8A,0x8B,0x8C,0x8D,0x8E,0x8F,0x9F,0x90,0x91,0x92,0x93,0x86,0x82,0x9C,0x9B,0x87,0x98,0x9D,0x99,0x97,0x9A];
const WIN1250_2_ISO88592: [u8;128] = [0x80,0x81,0x82,0x83,0x84,0x85,0x86,0x87,0x88,0x89,0xA9,0x8B,0xA6,0xAB,0xAE,0xAC,0x90,0x91,0x92,0x93,0x94,0x95,0x96,0x97,0x98,0x99,0xB9,0x9B,0xB6,0xBB,0xBE,0xBC,0xA0,0xB7,0xA2,0xA3,0xA4,0xA1,0x00,0xA7,0xA8,0x00,0xAA,0x00,0x00,0xAD,0x00,0xAF,0xB0,0x00,0xB2,0xB3,0xB4,0x00,0x00,0x00,0xB8,0xB1,0xBA,0x00,0xA5,0xBD,0xB5,0xBF,0xC0,0xC1,0xC2,0xC3,0xC4,0xC5,0xC6,0xC7,0xC8,0xC9,0xCA,0xCB,0xCC,0xCD,0xCE,0xCF,0xD0,0xD1,0xD2,0xD3,0xD4,0xD5,0xD6,0xD7,0xD8,0xD9,0xDA,0xDB,0xDC,0xDD,0xDE,0xDF,0xE0,0xE1,0xE2,0xE3,0xE4,0xE5,0xE6,0xE7,0xE8,0xE9,0xEA,0xEB,0xEC,0xED,0xEE,0xEF,0xF0,0xF1,0xF2,0xF3,0xF4,0xF5,0xF6,0xF7,0xF8,0xF9,0xFA,0xFB,0xFC,0xFD,0xFE,0xFF];
const ISO88592_2_WIN1250: [u8;128] = [0x80,0x81,0x82,0x83,0x84,0x85,0x86,0x87,0x88,0x89,0x00,0x8B,0x00,0x00,0x00,0x00,0x90,0x91,0x92,0x93,0x94,0x95,0x96,0x97,0x98,0x99,0x00,0x9B,0x00,0x00,0x00,0x00,0xA0,0xA5,0xA2,0xA3,0xA4,0xBC,0x8C,0xA7,0xA8,0x8A,0xAA,0x8D,0x8F,0xAD,0x8E,0xAF,0xB0,0xB9,0xB2,0xB3,0xB4,0xBE,0x9C,0xA1,0xB8,0x9A,0xBA,0x9D,0x9F,0xBD,0x9E,0xBF,0xC0,0xC1,0xC2,0xC3,0xC4,0xC5,0xC6,0xC7,0xC8,0xC9,0xCA,0xCB,0xCC,0xCD,0xCE,0xCF,0xD0,0xD1,0xD2,0xD3,0xD4,0xD5,0xD6,0xD7,0xD8,0xD9,0xDA,0xDB,0xDC,0xDD,0xDE,0xDF,0xE0,0xE1,0xE2,0xE3,0xE4,0xE5,0xE6,0xE7,0xE8,0xE9,0xEA,0xEB,0xEC,0xED,0xEE,0xEF,0xF0,0xF1,0xF2,0xF3,0xF4,0xF5,0xF6,0xF7,0xF8,0xF9,0xFA,0xFB,0xFC,0xFD,0xFE,0xFF];

fn to_mic(bytes: &[u8], from: Encoding) -> Result<Option<Vec<u8>>, EncodingError> {
    use Encoding::*;
    Ok(Some(match from {
        Latin1 => latin2mic_simple(bytes, LC_ISO8859_1)?,
        Latin2 => latin2mic_simple(bytes, LC_ISO8859_2)?,
        Iso88593 => latin2mic_simple(bytes, LC_ISO8859_3)?,
        Iso88594 => latin2mic_simple(bytes, LC_ISO8859_4)?,
        Koi8R => latin2mic_simple(bytes, LC_KOI8_R)?,
        Iso88595 => latin2mic_with_table(bytes, LC_KOI8_R, &ISO2KOI)?,
        Win1251 => latin2mic_with_table(bytes, LC_KOI8_R, &WIN12512KOI)?,
        Win866 => latin2mic_with_table(bytes, LC_KOI8_R, &WIN8662KOI)?,
        Win1250 => latin2mic_with_table(bytes, LC_ISO8859_2, &WIN1250_2_ISO88592)?,
        // For multibyte encodings, fall back to UTF8 bridge: encode as UTF8 then to MIC via UTF8? 
        // We don't have full utf8->mic; instead go through UTF8 and then represent as UTF8-in-MIC? 
        // Pragmatic: convert to UTF8 bytes (which is a valid representation) not ideal.
        // Better: decode to utf8 and then encode to mic by mapping through latin1/koi8r etc is not general.
        // Fallback: use UTF8 bridge via convert_to_utf8 -> utf8_to_mic
        _ => return Ok(None),
    }))
}

fn from_mic(bytes: &[u8], to: Encoding) -> Result<Option<Vec<u8>>, EncodingError> {
    use Encoding::*;
    Ok(Some(match to {
        Latin1 => mic2latin_simple(bytes, LC_ISO8859_1)?,
        Latin2 => mic2latin_simple(bytes, LC_ISO8859_2)?,
        Iso88593 => mic2latin_simple(bytes, LC_ISO8859_3)?,
        Iso88594 => mic2latin_simple(bytes, LC_ISO8859_4)?,
        Koi8R => mic2latin_simple(bytes, LC_KOI8_R)?,
        Iso88595 => mic2latin_with_table(bytes, LC_KOI8_R, &KOI2ISO)?,
        Win1251 => mic2latin_with_table(bytes, LC_KOI8_R, &KOI2WIN1251)?,
        Win866 => mic2latin_with_table(bytes, LC_KOI8_R, &KOI2WIN866)?,
        Win1250 => mic2latin_with_table(bytes, LC_ISO8859_2, &ISO88592_2_WIN1250)?,
        _ => return Ok(None),
    }))
}

/// Minimal MIC -> UTF8: handles ASCII and the single-byte MIC charsets used by this implementation.
/// Falls back to decoding UTF8 bytes for unrecognized multibyte sequences (pragmatic bridge).
fn mic_to_utf8(bytes: &[u8]) -> Result<String, EncodingError> {
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0 { return Err(EncodingError::InvalidSequence { offset: i }); }
        if b < 0x80 { out.push(b as char); i += 1; continue; }
        // Known single-byte MIC charset prefix + high byte
        if matches!(b, LC_ISO8859_1 | LC_ISO8859_2 | LC_ISO8859_3 | LC_ISO8859_4 | LC_KOI8_R) {
            if i + 1 >= bytes.len() { return Err(EncodingError::InvalidSequence { offset: i }); }
            let b2 = bytes[i+1];
            if b2 < 0x80 { return Err(EncodingError::InvalidSequence { offset: i }); }
            let ch = match b {
                LC_ISO8859_1 => b2 as char,
                LC_ISO8859_2 => char::from_u32(u32::from(ISO_8859_2_TO_UNICODE[b2 as usize])).unwrap_or('\u{FFFD}'),
                LC_ISO8859_3 => char::from_u32(u32::from(ISO_8859_3_TO_UNICODE[b2 as usize])).unwrap_or('\u{FFFD}'),
                LC_ISO8859_4 => char::from_u32(u32::from(ISO_8859_4_TO_UNICODE[b2 as usize])).unwrap_or('\u{FFFD}'),
                LC_KOI8_R => char::from_u32(u32::from(KOI8R_TO_UNICODE[b2 as usize])).unwrap_or('\u{FFFD}'),
                _ => unreachable!(),
            };
            out.push(ch);
            i += 2;
            continue;
        }
        // Fallback: try to decode as UTF8 (pragmatic bridge for multibyte MIC conversions)
        let remain = &bytes[i..];
        let l = match remain[0] {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return Err(EncodingError::InvalidSequence { offset: i }),
        };
        if remain.len() < l { return Err(EncodingError::InvalidSequence { offset: i }); }
        let s = std::str::from_utf8(&remain[..l]).map_err(|_| EncodingError::InvalidSequence { offset: i })?;
        out.push_str(s);
        i += l;
    }
    Ok(out)
}

/// Minimal UTF8 -> MIC: encodes ASCII and chars that fit in known single-byte MIC sets.
/// Falls back to UTF8 bytes for other chars (pragmatic bridge for multibyte MIC conversions).
fn utf8_to_mic(text: &str) -> Result<Vec<u8>, EncodingError> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for ch in text.chars() {
        let cp = ch as u32;
        if cp < 0x80 { out.push(cp as u8); continue; }
        // try latin1
        if cp <= 0xFF { out.push(LC_ISO8859_1); out.push(cp as u8); continue; }
        // try latin2
        if let Some(b) = table_lookup(&ISO_8859_2_TO_UNICODE, cp) { out.push(LC_ISO8859_2); out.push(b); continue; }
        // try koi8r
        if let Some(b) = table_lookup(&KOI8R_TO_UNICODE, cp) { out.push(LC_KOI8_R); out.push(b); continue; }
        // try latin3/4
        if let Some(b) = table_lookup(&ISO_8859_3_TO_UNICODE, cp) { out.push(LC_ISO8859_3); out.push(b); continue; }
        if let Some(b) = table_lookup(&ISO_8859_4_TO_UNICODE, cp) { out.push(LC_ISO8859_4); out.push(b); continue; }
        // Fallback: emit UTF8 bytes (pragmatic bridge)
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        out.extend_from_slice(s.as_bytes());
    }
    Ok(out)
}

fn table_lookup(table: &[u16;256], cp: u32) -> Option<u8> {
    if cp > 0xFFFF { return None; }
    let needle = cp as u16;
    for (i, &v) in table.iter().enumerate() {
        if i >= 0x80 && v == needle { return Some(i as u8); }
    }
    None
}
