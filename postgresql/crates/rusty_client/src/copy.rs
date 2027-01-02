//! COPY helpers: the binary wire format and COPY option clauses.

use crate::ClientError;
use crate::protocol::CopyFormat;

/// Signature at the start of a binary COPY stream.
pub const BINARY_COPY_SIGNATURE: &[u8; 11] = b"PGCOPY\n\xff\r\n\0";

/// Options appended to a `COPY` statement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopyOptions {
    /// Wire/statement format.
    pub format: CopyFormat,
    /// Request a frozen snapshot (`FREEZE`).
    pub freeze: bool,
    /// Whether the first row is a header (`HEADER`).
    pub header: bool,
    /// Column delimiter, usually one character.
    pub delimiter: Option<char>,
    /// String representing SQL `NULL`.
    pub null: Option<String>,
    /// Quote character.
    pub quote: Option<char>,
    /// Escape character.
    pub escape: Option<char>,
    /// Client encoding name.
    pub encoding: Option<String>,
}

impl CopyOptions {
    /// Renders the `WITH (...)` clause for these options, independently of
    /// the server's `standard_conforming_strings` setting.
    pub fn to_sql_clause(&self) -> String {
        let mut parts = vec![match self.format {
            CopyFormat::Text => "FORMAT text".to_owned(),
            CopyFormat::Csv => "FORMAT csv".to_owned(),
            CopyFormat::Binary => "FORMAT binary".to_owned(),
        }];
        if self.freeze {
            parts.push("FREEZE".to_owned());
        }
        if self.header {
            parts.push("HEADER".to_owned());
        }
        if let Some(delimiter) = self.delimiter {
            parts.push(format!(
                "DELIMITER {}",
                quote_literal(&delimiter.to_string())
            ));
        }
        if let Some(null) = &self.null {
            parts.push(format!("NULL {}", quote_literal(null)));
        }
        if let Some(quote) = self.quote {
            parts.push(format!("QUOTE {}", quote_literal(&quote.to_string())));
        }
        if let Some(escape) = self.escape {
            parts.push(format!("ESCAPE {}", quote_literal(&escape.to_string())));
        }
        if let Some(encoding) = &self.encoding {
            parts.push(format!("ENCODING {}", quote_literal(encoding)));
        }
        format!("WITH ({})", parts.join(", "))
    }
}

fn quote_literal(value: &str) -> String {
    if value.contains(['\\', '\0']) {
        let value = value
            .replace('\\', "\\\\")
            .replace('\0', "\\000")
            .replace('\'', "''");
        format!("E'{value}'")
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}

fn push_char(out: &mut Vec<u8>, character: char) {
    let mut buffer = [0u8; 4];
    out.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
}

fn text_delimiter(options: &CopyOptions) -> Result<u8, ClientError> {
    let delimiter = options.delimiter.unwrap_or('\t');
    u8::try_from(delimiter).map_err(|_| {
        ClientError::Unsupported("text COPY requires a single-byte delimiter".to_owned())
    })
}

fn csv_specials(options: &CopyOptions) -> Result<(u8, u8, u8), ClientError> {
    let delimiter = u8::try_from(options.delimiter.unwrap_or(','))
        .map_err(|_| ClientError::Unsupported("CSV requires a single-byte delimiter".to_owned()))?;
    let quote = u8::try_from(options.quote.unwrap_or('"'))
        .map_err(|_| ClientError::Unsupported("CSV requires a single-byte quote".to_owned()))?;
    let escape = match options.escape {
        Some(escape) => u8::try_from(escape).map_err(|_| {
            ClientError::Unsupported("CSV requires a single-byte escape".to_owned())
        })?,
        None => quote,
    };
    Ok((delimiter, quote, escape))
}

fn escape_text_field(value: &str, delimiter: char, out: &mut Vec<u8>) {
    for character in value.chars() {
        match character {
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            '\u{08}' => out.extend_from_slice(b"\\b"),
            '\u{0c}' => out.extend_from_slice(b"\\f"),
            '\u{0b}' => out.extend_from_slice(b"\\v"),
            character if character == delimiter => {
                out.push(b'\\');
                push_char(out, character);
            }
            character => push_char(out, character),
        }
    }
}

fn unescape_text_field(raw: &[u8]) -> Result<String, ClientError> {
    let mut out = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        if raw[index] != b'\\' {
            out.push(raw[index]);
            index += 1;
            continue;
        }
        index += 1;
        let Some(&escaped) = raw.get(index) else {
            // A trailing backslash is kept as-is rather than losing data.
            out.push(b'\\');
            break;
        };
        index += 1;
        match escaped {
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(10),
            b'r' => out.push(13),
            b't' => out.push(9),
            b'v' => out.push(11),
            b'0'..=b'7' => {
                let mut value = u32::from(escaped - b'0');
                let mut digits = 1;
                while digits < 3 {
                    match raw.get(index) {
                        Some(&digit @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(digit - b'0');
                            index += 1;
                            digits += 1;
                        }
                        _ => break,
                    }
                }
                out.push((value & 0xff) as u8);
            }
            b'x' => {
                let mut value = 0u32;
                let mut digits = 0;
                while digits < 2 {
                    match raw.get(index).and_then(|byte| (*byte as char).to_digit(16)) {
                        Some(digit) => {
                            value = value * 16 + digit;
                            index += 1;
                            digits += 1;
                        }
                        None => break,
                    }
                }
                if digits == 0 {
                    out.push(b'x');
                } else {
                    out.push((value & 0xff) as u8);
                }
            }
            escaped => out.push(escaped),
        }
    }
    String::from_utf8(out)
        .map_err(|_| ClientError::Protocol("COPY text field is not valid UTF-8".to_owned()))
}

/// Encodes one row in PostgreSQL text COPY format, including the newline.
///
/// The delimiter comes from [`CopyOptions::delimiter`] (tab by default) and
/// the NULL marker from [`CopyOptions::null`] (`\N` by default).
pub fn encode_copy_text_row(values: &[Option<&str>], options: &CopyOptions) -> Vec<u8> {
    let delimiter = options.delimiter.unwrap_or('\t');
    let null = options.null.as_deref().unwrap_or("\\N");
    let mut out = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            push_char(&mut out, delimiter);
        }
        match value {
            None => out.extend_from_slice(null.as_bytes()),
            Some(value) => escape_text_field(value, delimiter, &mut out),
        }
    }
    out.push(b'\n');
    out
}

/// Decodes one text COPY row, without its trailing newline.
pub fn decode_copy_text_row(
    line: &[u8],
    options: &CopyOptions,
) -> Result<Vec<Option<String>>, ClientError> {
    let delimiter = text_delimiter(options)?;
    let null = options.null.as_deref().unwrap_or("\\N").as_bytes();
    let mut fields = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < line.len() {
        match line[index] {
            b'\\' => index += 2,
            byte if byte == delimiter => {
                fields.push(decode_text_field(&line[start..index], null)?);
                index += 1;
                start = index;
            }
            _ => index += 1,
        }
    }
    fields.push(decode_text_field(&line[start..], null)?);
    Ok(fields)
}

fn decode_text_field(raw: &[u8], null: &[u8]) -> Result<Option<String>, ClientError> {
    if raw == null {
        Ok(None)
    } else {
        unescape_text_field(raw).map(Some)
    }
}

/// Encodes rows as a text COPY stream.
pub fn encode_copy_text(rows: &[Vec<Option<&str>>], options: &CopyOptions) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        out.extend_from_slice(&encode_copy_text_row(row, options));
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnding {
    Lf,
    Cr,
    CrLf,
}

fn record_terminator(
    data: &[u8],
    index: usize,
    previous: &mut Option<LineEnding>,
) -> Result<usize, ClientError> {
    let (ending, length) = match (data[index], *previous) {
        (b'\n', None | Some(LineEnding::Lf)) => (LineEnding::Lf, 1),
        (b'\r', Some(LineEnding::Cr)) => (LineEnding::Cr, 1),
        (b'\r', None | Some(LineEnding::CrLf)) if data.get(index + 1) == Some(&b'\n') => {
            (LineEnding::CrLf, 2)
        }
        (b'\r', None) => (LineEnding::Cr, 1),
        _ => {
            return Err(ClientError::Protocol(
                "inconsistent COPY record line endings".to_owned(),
            ));
        }
    };
    *previous = Some(ending);
    Ok(length)
}

/// Decodes a text COPY stream into rows.
///
/// LF, CR and CRLF record terminators are supported, but a stream must use
/// one style consistently. When [`CopyOptions::header`] is set the first row
/// is discarded.
pub fn decode_copy_text(
    data: &[u8],
    options: &CopyOptions,
) -> Result<Vec<Vec<Option<String>>>, ClientError> {
    let mut rows = Vec::new();
    let mut start = 0;
    let mut index = 0;
    let mut row_number = 0;
    let mut line_ending = None;
    while index < data.len() {
        match data[index] {
            b'\\' => index = (index + 2).min(data.len()),
            b'\r' | b'\n' => {
                let length = record_terminator(data, index, &mut line_ending)?;
                if row_number != 0 || !options.header {
                    rows.push(decode_copy_text_row(&data[start..index], options)?);
                }
                row_number += 1;
                index += length;
                start = index;
            }
            _ => index += 1,
        }
    }
    if start < data.len() && (row_number != 0 || !options.header) {
        rows.push(decode_copy_text_row(&data[start..], options)?);
    }
    Ok(rows)
}

/// Encodes one row in PostgreSQL CSV COPY format, including the newline.
///
/// The delimiter, quote and escape characters come from [`CopyOptions`]
/// (comma and double quote by default); the NULL marker is written unquoted.
/// A single-column `\.` value is quoted to avoid ending COPY input.
pub fn encode_copy_csv_row(values: &[Option<&str>], options: &CopyOptions) -> Vec<u8> {
    let delimiter = options.delimiter.unwrap_or(',');
    let quote = options.quote.unwrap_or('"');
    let escape = options.escape.unwrap_or(quote);
    let null = options.null.as_deref().unwrap_or("");
    let mut out = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            push_char(&mut out, delimiter);
        }
        let Some(value) = value else {
            out.extend_from_slice(null.as_bytes());
            continue;
        };
        let value: &str = value;
        let needs_quotes = value.is_empty()
            || value == null
            || (values.len() == 1 && value == "\\.")
            || value.chars().any(|character| {
                character == delimiter
                    || character == quote
                    || character == '\n'
                    || character == '\r'
            });
        if !needs_quotes {
            out.extend_from_slice(value.as_bytes());
            continue;
        }
        push_char(&mut out, quote);
        for character in value.chars() {
            if character == quote {
                if escape == quote {
                    push_char(&mut out, quote);
                } else {
                    push_char(&mut out, escape);
                }
            } else if character == escape {
                push_char(&mut out, escape);
            }
            push_char(&mut out, character);
        }
        push_char(&mut out, quote);
    }
    out.push(b'\n');
    out
}

/// Encodes rows as a CSV COPY stream.
pub fn encode_copy_csv(rows: &[Vec<Option<&str>>], options: &CopyOptions) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        out.extend_from_slice(&encode_copy_csv_row(row, options));
    }
    out
}

fn finish_csv_field(
    bytes: Vec<u8>,
    quoted: bool,
    null: &[u8],
) -> Result<Option<String>, ClientError> {
    if !quoted && bytes == null {
        return Ok(None);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| ClientError::Protocol("CSV field is not valid UTF-8".to_owned()))
}

/// Decodes a CSV COPY stream into rows.
///
/// Fields may mix quoted and unquoted segments. Quoted segments may contain
/// delimiters, escaped quotes or escape characters, and embedded newlines. An
/// escape before any other character is preserved. An entirely unquoted field
/// equal to the NULL marker decodes to `None`; a quoted empty field decodes to
/// an empty string. LF, CR and CRLF record terminators are supported, but a
/// stream must use one style consistently. When [`CopyOptions::header`] is set
/// the first row is discarded.
pub fn decode_copy_csv(
    data: &[u8],
    options: &CopyOptions,
) -> Result<Vec<Vec<Option<String>>>, ClientError> {
    let (delimiter, quote, escape) = csv_specials(options)?;
    let null = options.null.as_deref().unwrap_or("").as_bytes().to_vec();
    let mut rows = Vec::new();
    let mut row: Vec<Option<String>> = Vec::new();
    let mut field = Vec::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut field_started = false;
    let mut line_ending = None;
    let mut index = 0;
    while index < data.len() {
        let byte = data[index];
        if in_quotes {
            if byte == escape
                && escape != quote
                && let Some(&next) = data.get(index + 1)
                && (next == escape || next == quote)
            {
                field.push(next);
                index += 2;
            } else if byte == quote {
                if escape == quote && data.get(index + 1) == Some(&quote) {
                    field.push(quote);
                    index += 2;
                } else {
                    in_quotes = false;
                    index += 1;
                }
            } else {
                field.push(byte);
                index += 1;
            }
        } else if byte == quote {
            in_quotes = true;
            quoted = true;
            field_started = true;
            index += 1;
        } else if byte == delimiter {
            row.push(finish_csv_field(std::mem::take(&mut field), quoted, &null)?);
            quoted = false;
            field_started = false;
            index += 1;
        } else if matches!(byte, b'\r' | b'\n') {
            let length = record_terminator(data, index, &mut line_ending)?;
            row.push(finish_csv_field(std::mem::take(&mut field), quoted, &null)?);
            quoted = false;
            field_started = false;
            rows.push(std::mem::take(&mut row));
            index += length;
        } else {
            field.push(byte);
            field_started = true;
            index += 1;
        }
    }
    if in_quotes {
        return Err(ClientError::Protocol(
            "unterminated quoted CSV field".to_owned(),
        ));
    }
    if field_started || !field.is_empty() || !row.is_empty() {
        row.push(finish_csv_field(field, quoted, &null)?);
        rows.push(row);
    }
    if options.header && !rows.is_empty() {
        rows.remove(0);
    }
    Ok(rows)
}

/// Result of a binary `COPY ... TO STDOUT`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BinaryCopyResult {
    /// Command tag such as `COPY 3`.
    pub command_tag: Option<String>,
    /// Decoded rows; each field is raw binary data or SQL `NULL`.
    pub rows: Vec<Vec<Option<Vec<u8>>>>,
}

/// Encodes rows as a binary COPY stream.
///
/// Each field is a raw binary value; the caller is responsible for matching the
/// column types. `None` is SQL `NULL`.
pub fn encode_binary_copy(rows: &[Vec<Option<Vec<u8>>>]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(BINARY_COPY_SIGNATURE);
    out.extend_from_slice(&0i32.to_be_bytes());
    out.extend_from_slice(&0i32.to_be_bytes());
    for row in rows {
        let count = i16::try_from(row.len()).unwrap_or(i16::MAX);
        out.extend_from_slice(&count.to_be_bytes());
        for field in &row[..count as usize] {
            match field {
                Some(bytes) => {
                    let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
                    out.extend_from_slice(&len.to_be_bytes());
                    out.extend_from_slice(&bytes[..len as usize]);
                }
                None => out.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
    }
    out.extend_from_slice(&(-1i16).to_be_bytes());
    out
}

/// Decodes a binary COPY stream into rows.
pub fn decode_binary_copy(data: &[u8]) -> Result<Vec<Vec<Option<Vec<u8>>>>, ClientError> {
    let mut cursor = Cursor::new(data);
    if cursor.take(BINARY_COPY_SIGNATURE.len())? != BINARY_COPY_SIGNATURE.as_slice() {
        return Err(ClientError::Protocol(
            "binary COPY stream has an invalid signature".to_owned(),
        ));
    }
    let flags = cursor.i32()?;
    if (flags as u32) & 0xffff_0000 != 0 {
        return Err(ClientError::Protocol(format!(
            "binary COPY stream has unsupported critical flags {flags:#010x}"
        )));
    }
    let extension_len = cursor.i32()?;
    if extension_len < 0 {
        return Err(ClientError::Protocol(
            "binary COPY extension length is negative".to_owned(),
        ));
    }
    cursor.take(extension_len as usize)?;

    let mut rows = Vec::new();
    loop {
        let count = cursor.i16()?;
        if count == -1 {
            if !cursor.is_empty() {
                return Err(ClientError::Protocol(
                    "trailing bytes after binary COPY trailer".to_owned(),
                ));
            }
            return Ok(rows);
        }
        if count < -1 {
            return Err(ClientError::Protocol(format!(
                "invalid binary COPY field count {count}"
            )));
        }
        let mut row = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let len = cursor.i32()?;
            match len {
                -1 => row.push(None),
                len if len < -1 => {
                    return Err(ClientError::Protocol(format!(
                        "invalid binary COPY field length {len}"
                    )));
                }
                len => row.push(Some(cursor.take(len as usize)?.to_vec())),
            }
        }
        rows.push(row);
    }
}

struct Cursor<'a> {
    data: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ClientError> {
        if self.data.len() < len {
            return Err(ClientError::Protocol(
                "truncated binary COPY stream".to_owned(),
            ));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    fn i16(&mut self) -> Result<i16, ClientError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| ClientError::Protocol("truncated i16".to_owned()))?;
        Ok(i16::from_be_bytes(bytes))
    }

    fn i32(&mut self) -> Result<i32, ClientError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ClientError::Protocol("truncated i32".to_owned()))?;
        Ok(i32::from_be_bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_copy_roundtrip() {
        let rows = vec![
            vec![Some(vec![0, 0, 0, 42]), None, Some(b"hi".to_vec())],
            vec![],
            vec![None],
        ];
        let encoded = encode_binary_copy(&rows);
        assert!(encoded.starts_with(BINARY_COPY_SIGNATURE));
        assert_eq!(decode_binary_copy(&encoded).unwrap(), rows);
    }

    #[test]
    fn binary_copy_header_and_trailer_layout() {
        let encoded = encode_binary_copy(&[vec![Some(vec![1, 2])]]);
        let expected: &[u8] = &[
            b'P', b'G', b'C', b'O', b'P', b'Y', b'\n', 0xff, b'\r', b'\n', 0, // signature
            0, 0, 0, 0, // flags
            0, 0, 0, 0, // extension length
            0, 1, // one field
            0, 0, 0, 2, 1, 2, // length and payload
            0xff, 0xff, // trailer
        ];
        assert_eq!(encoded, expected);
    }

    #[test]
    fn binary_copy_rejects_bad_streams() {
        let mut bad_signature = encode_binary_copy(&[]);
        bad_signature[0] = b'X';
        assert!(decode_binary_copy(&bad_signature).is_err());

        let mut trailing = encode_binary_copy(&[]);
        trailing.push(0);
        assert!(decode_binary_copy(&trailing).is_err());

        assert!(decode_binary_copy(&[]).is_err());

        let truncated = &encode_binary_copy(&[vec![Some(vec![1, 2, 3])]])[..20];
        assert!(decode_binary_copy(truncated).is_err());
    }

    #[test]
    fn copy_option_clause() {
        let options = CopyOptions {
            format: CopyFormat::Csv,
            freeze: true,
            header: true,
            delimiter: Some(';'),
            null: Some("\\N".to_owned()),
            quote: Some('\''),
            escape: Some('\\'),
            encoding: Some("UTF8".to_owned()),
        };
        assert_eq!(
            options.to_sql_clause(),
            "WITH (FORMAT csv, FREEZE, HEADER, DELIMITER ';', NULL E'\\\\N', QUOTE '''', ESCAPE E'\\\\', ENCODING 'UTF8')"
        );
        assert_eq!(CopyOptions::default().to_sql_clause(), "WITH (FORMAT text)");
        assert_eq!(
            CopyOptions {
                format: CopyFormat::Binary,
                ..CopyOptions::default()
            }
            .to_sql_clause(),
            "WITH (FORMAT binary)"
        );
    }

    #[test]
    fn copy_option_literals_escape_backslashes_quotes_and_nuls() {
        assert_eq!(quote_literal("a'bc"), "'a''bc'");
        assert_eq!(quote_literal("\\'\\N"), "E'\\\\''\\\\N'");
        assert_eq!(quote_literal("x\0y"), "E'x\\000y'");
    }

    #[test]
    fn text_rows_escape_and_roundtrip() {
        let values = [Some("a\tb"), None, Some("x\\y\nz")];
        let encoded = encode_copy_text_row(&values, &CopyOptions::default());
        assert_eq!(encoded, b"a\\tb\t\\N\tx\\\\y\\nz\n");
        assert_eq!(
            decode_copy_text_row(&encoded[..encoded.len() - 1], &CopyOptions::default()).unwrap(),
            vec![Some("a\tb".to_owned()), None, Some("x\\y\nz".to_owned())]
        );
    }

    #[test]
    fn text_null_differs_from_empty_string() {
        let values = [None, Some("")];
        let encoded = encode_copy_text_row(&values, &CopyOptions::default());
        assert_eq!(encoded, b"\\N\t\n");
        assert_eq!(
            decode_copy_text_row(b"\\N\t", &CopyOptions::default()).unwrap(),
            vec![None, Some(String::new())]
        );
    }

    #[test]
    fn text_decodes_octal_and_hex_escapes() {
        assert_eq!(
            decode_copy_text_row(b"\\101\\x42\\q", &CopyOptions::default()).unwrap(),
            vec![Some("ABq".to_owned())]
        );
    }

    #[test]
    fn text_custom_delimiter_and_null_marker() {
        let options = CopyOptions {
            delimiter: Some(';'),
            null: Some("NULL".to_owned()),
            ..CopyOptions::default()
        };
        let values = [Some("a;b"), None, Some("x")];
        let encoded = encode_copy_text_row(&values, &options);
        assert_eq!(encoded, b"a\\;b;NULL;x\n");
        assert_eq!(
            decode_copy_text_row(&encoded[..encoded.len() - 1], &options).unwrap(),
            vec![Some("a;b".to_owned()), None, Some("x".to_owned())]
        );
    }

    #[test]
    fn text_stream_roundtrip_with_header() {
        let options = CopyOptions {
            header: true,
            ..CopyOptions::default()
        };
        let rows = vec![
            vec![Some("id"), Some("name")],
            vec![Some("1"), Some("alice")],
            vec![None, Some("")],
        ];
        let encoded = encode_copy_text(&rows, &options);
        let expected: Vec<Vec<Option<String>>> = rows[1..]
            .iter()
            .map(|row| row.iter().map(|value| value.map(str::to_owned)).collect())
            .collect();
        assert_eq!(decode_copy_text(&encoded, &options).unwrap(), expected);
    }

    #[test]
    fn text_stream_supports_postgres_record_terminators() {
        let options = CopyOptions::default();
        let expected = vec![
            vec![Some("1".to_owned()), Some("first".to_owned())],
            vec![Some("2".to_owned()), Some("second".to_owned())],
        ];
        for input in [
            b"1\tfirst\n2\tsecond\n".as_slice(),
            b"1\tfirst\r2\tsecond\r".as_slice(),
            b"1\tfirst\r\n2\tsecond\r\n".as_slice(),
        ] {
            assert_eq!(decode_copy_text(input, &options).unwrap(), expected);
        }
        assert_eq!(
            decode_copy_text(b"1\tfirst\\\nsecond\n", &options).unwrap(),
            vec![vec![Some("1".to_owned()), Some("first\nsecond".to_owned())]]
        );
        assert!(decode_copy_text(b"1\tfirst\n2\tsecond\r", &options).is_err());
    }

    #[test]
    fn csv_rows_quote_specials() {
        let values = [Some("hello, world"), Some("say \"hi\""), None, Some("")];
        let encoded = encode_copy_csv_row(&values, &CopyOptions::default());
        assert_eq!(encoded, b"\"hello, world\",\"say \"\"hi\"\"\",,\"\"\n");
        assert_eq!(
            decode_copy_csv(&encoded, &CopyOptions::default()).unwrap(),
            vec![vec![
                Some("hello, world".to_owned()),
                Some("say \"hi\"".to_owned()),
                None,
                Some(String::new()),
            ]]
        );
    }

    #[test]
    fn csv_quotes_single_column_end_marker() {
        let options = CopyOptions::default();
        assert_eq!(encode_copy_csv_row(&[Some("\\.")], &options), b"\"\\.\"\n");
        assert_eq!(
            encode_copy_csv_row(&[Some("\\."), Some("value")], &options),
            b"\\.,value\n"
        );
        let custom = CopyOptions {
            quote: Some('\''),
            escape: Some('\\'),
            ..options
        };
        assert_eq!(encode_copy_csv_row(&[Some("\\.")], &custom), b"'\\\\.'\n");
    }

    #[test]
    fn csv_handles_embedded_newlines_and_quotes() {
        let rows = vec![vec![Some("line1\nline2"), Some("a\rb")], vec![Some("tail")]];
        let encoded = encode_copy_csv(&rows, &CopyOptions::default());
        let expected: Vec<Vec<Option<String>>> = rows
            .iter()
            .map(|row| row.iter().map(|value| value.map(str::to_owned)).collect())
            .collect();
        assert_eq!(
            decode_copy_csv(&encoded, &CopyOptions::default()).unwrap(),
            expected
        );
    }

    #[test]
    fn csv_custom_delimiter_quote_and_escape() {
        let options = CopyOptions {
            delimiter: Some(';'),
            quote: Some('\''),
            escape: Some('\\'),
            ..CopyOptions::default()
        };
        let values = [Some("a;b'c\\d")];
        let encoded = encode_copy_csv_row(&values, &options);
        assert_eq!(encoded, b"'a;b\\'c\\\\d'\n");
        assert_eq!(
            decode_copy_csv(&encoded, &options).unwrap(),
            vec![vec![Some("a;b'c\\d".to_owned())]]
        );
    }

    #[test]
    fn csv_preserves_escape_before_non_special_characters() {
        let options = CopyOptions {
            escape: Some('!'),
            ..CopyOptions::default()
        };
        let data = b"\"a!zb\",\"a!\"b\",\"a!!b\",\"a!,b\",\"line!\nnext\"\n";
        assert_eq!(
            decode_copy_csv(data, &options).unwrap(),
            vec![vec![
                Some("a!zb".to_owned()),
                Some("a\"b".to_owned()),
                Some("a!b".to_owned()),
                Some("a!,b".to_owned()),
                Some("line!\nnext".to_owned()),
            ]]
        );
    }

    #[test]
    fn csv_supports_quotes_within_unquoted_field_segments() {
        let options = CopyOptions {
            null: Some("NULL".to_owned()),
            ..CopyOptions::default()
        };
        let input = b"ab\"c,d\"ef,N\"UL\"L,NULL,a\"\"b,ab\"q\"\"r\"z,pre\"line\nbreak\"post\n";
        assert_eq!(
            decode_copy_csv(input, &options).unwrap(),
            vec![vec![
                Some("abc,def".to_owned()),
                Some("NULL".to_owned()),
                None,
                Some("ab".to_owned()),
                Some("abq\"rz".to_owned()),
                Some("preline\nbreakpost".to_owned()),
            ]]
        );
    }

    #[test]
    fn csv_supports_postgres_record_terminators() {
        let options = CopyOptions::default();
        let expected = vec![
            vec![Some("1".to_owned()), Some("first".to_owned())],
            vec![Some("2".to_owned()), Some("second".to_owned())],
        ];
        for input in [
            b"1,first\n2,second\n".as_slice(),
            b"1,first\r2,second\r".as_slice(),
            b"1,first\r\n2,second\r\n".as_slice(),
        ] {
            assert_eq!(decode_copy_csv(input, &options).unwrap(), expected);
        }
        assert_eq!(
            decode_copy_csv(b"1,\"first\r\nsecond\"\r2,end\r", &options).unwrap(),
            vec![
                vec![Some("1".to_owned()), Some("first\r\nsecond".to_owned())],
                vec![Some("2".to_owned()), Some("end".to_owned())],
            ]
        );
        assert!(decode_copy_csv(b"1,first\n2,second\r", &options).is_err());
    }

    #[test]
    fn csv_header_is_skipped_and_null_marker_honoured() {
        let options = CopyOptions {
            header: true,
            null: Some("NULL".to_owned()),
            ..CopyOptions::default()
        };
        let data = b"id,value\n1,NULL\n2,\n";
        assert_eq!(
            decode_copy_csv(data, &options).unwrap(),
            vec![
                vec![Some("1".to_owned()), None],
                vec![Some("2".to_owned()), Some(String::new())],
            ]
        );
    }

    #[test]
    fn csv_rejects_unterminated_quote() {
        assert!(decode_copy_csv(b"\"abc", &CopyOptions::default()).is_err());
    }
}
