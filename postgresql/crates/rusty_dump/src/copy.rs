//! Row serialization for `COPY ... FROM stdin` and `INSERT`.
//!
//! The COPY text format is the PostgreSQL default: columns are separated by
//! tabs, rows end with a newline, SQL NULL is `\N`, and backslash, newline,
//! carriage return, tab, backspace, form feed and vertical tab are escaped
//! with a backslash sequence.

use crate::quote::write_literal;

/// Appends one COPY text field, or `\N` for SQL NULL.
pub fn write_copy_field(out: &mut Vec<u8>, value: Option<&[u8]>) {
    let Some(value) = value else {
        out.extend_from_slice(b"\\N");
        return;
    };
    for &byte in value {
        match byte {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            0x0b => out.extend_from_slice(b"\\v"),
            _ => out.push(byte),
        }
    }
}

/// Appends one COPY text row.
pub fn write_copy_row(out: &mut Vec<u8>, row: &[Option<Vec<u8>>]) {
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.push(b'\t');
        }
        write_copy_field(out, value.as_deref());
    }
    out.push(b'\n');
}

/// Reverses [`write_copy_field`], returning `None` for `\N`.
///
/// # Errors
///
/// Returns an error string for an unknown escape sequence or a trailing
/// backslash.
pub fn unescape_copy_field(field: &[u8]) -> Result<Option<Vec<u8>>, String> {
    if field == b"\\N" {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(field.len());
    let mut index = 0;
    while index < field.len() {
        let byte = field[index];
        index += 1;
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let escape = *field
            .get(index)
            .ok_or_else(|| "trailing backslash".to_owned())?;
        index += 1;
        out.push(match escape {
            b'\\' => b'\\',
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'b' => 0x08,
            b'f' => 0x0c,
            b'v' => 0x0b,
            other => return Err(format!("unknown escape \\{}", char::from(other))),
        });
    }
    Ok(Some(out))
}

/// Splits COPY text data into rows of optional fields.
///
/// # Errors
///
/// Returns an error for a malformed escape sequence.
pub fn parse_copy_data(data: &[u8]) -> Result<Vec<Vec<Option<Vec<u8>>>>, String> {
    let mut rows = Vec::new();
    let mut lines: Vec<&[u8]> = data.split(|&byte| byte == b'\n').collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    for line in lines {
        let mut row = Vec::new();
        for field in line.split(|&byte| byte == b'\t') {
            row.push(unescape_copy_field(field)?);
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Appends one `INSERT` statement for `row`.
///
/// `columns` is `None` for `--inserts` and the column list for
/// `--column-inserts`. `type_oids` comes from the result description and
/// decides which values can be written unquoted.
pub fn write_insert(
    out: &mut Vec<u8>,
    table: &str,
    columns: Option<&[String]>,
    row: &[Option<Vec<u8>>],
    type_oids: &[i32],
    on_conflict_do_nothing: bool,
) {
    write_insert_header(out, table, columns);
    out.extend_from_slice(b" VALUES (");
    write_insert_row_values(out, row, type_oids);
    out.push(b')');
    write_insert_footer(out, on_conflict_do_nothing);
}

/// Appends one multi-row `INSERT` statement for `rows`.
///
/// All rows share the statement's table, column list and conflict clause, so
/// they must have the same width. An empty slice writes nothing.
pub fn write_insert_rows(
    out: &mut Vec<u8>,
    table: &str,
    columns: Option<&[String]>,
    rows: &[Vec<Option<Vec<u8>>>],
    type_oids: &[i32],
    on_conflict_do_nothing: bool,
) {
    if rows.is_empty() {
        return;
    }
    write_insert_header(out, table, columns);
    out.extend_from_slice(b" VALUES ");
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(b", ");
        }
        out.push(b'(');
        write_insert_row_values(out, row, type_oids);
        out.push(b')');
    }
    write_insert_footer(out, on_conflict_do_nothing);
}

fn write_insert_header(out: &mut Vec<u8>, table: &str, columns: Option<&[String]>) {
    out.extend_from_slice(b"INSERT INTO ");
    out.extend_from_slice(table.as_bytes());
    if let Some(columns) = columns {
        out.extend_from_slice(b" (");
        for (index, column) in columns.iter().enumerate() {
            if index > 0 {
                out.extend_from_slice(b", ");
            }
            out.extend_from_slice(column.as_bytes());
        }
        out.push(b')');
    }
}

fn write_insert_row_values(out: &mut Vec<u8>, row: &[Option<Vec<u8>>], type_oids: &[i32]) {
    for (index, value) in row.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(b", ");
        }
        let oid = type_oids.get(index).copied().unwrap_or(0);
        match value {
            None => out.extend_from_slice(b"NULL"),
            Some(value) => write_insert_value(out, value, oid),
        }
    }
}

fn write_insert_footer(out: &mut Vec<u8>, on_conflict_do_nothing: bool) {
    if on_conflict_do_nothing {
        out.extend_from_slice(b" ON CONFLICT DO NOTHING");
    }
    out.extend_from_slice(b";\n");
}

/// Appends one typed value for an `INSERT`.
fn write_insert_value(out: &mut Vec<u8>, value: &[u8], type_oid: i32) {
    match type_oid {
        BOOL_OID if value == b"t" => out.extend_from_slice(b"true"),
        BOOL_OID if value == b"f" => out.extend_from_slice(b"false"),
        INT2_OID | INT4_OID | INT8_OID | OID_OID | FLOAT4_OID | FLOAT8_OID | NUMERIC_OID
            if is_numeric_literal(value) =>
        {
            out.extend_from_slice(value);
        }
        _ => write_literal(out, value),
    }
}

/// Whether COPY text for a numeric type is safe to emit without quotes.
fn is_numeric_literal(value: &[u8]) -> bool {
    if value.is_empty() {
        return false;
    }
    let mut digits = false;
    for &byte in value {
        match byte {
            b'0'..=b'9' => digits = true,
            b'+' | b'-' | b'.' | b'e' | b'E' => {}
            _ => return false,
        }
    }
    digits
}

const BOOL_OID: i32 = 16;
const INT8_OID: i32 = 20;
const INT2_OID: i32 = 21;
const INT4_OID: i32 = 23;
const OID_OID: i32 = 26;
const FLOAT4_OID: i32 = 700;
const FLOAT8_OID: i32 = 701;
const NUMERIC_OID: i32 = 1700;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_is_backslash_n() {
        let mut out = Vec::new();
        write_copy_field(&mut out, None);
        assert_eq!(out, b"\\N");
    }

    #[test]
    fn special_bytes_are_escaped() {
        let mut out = Vec::new();
        write_copy_field(&mut out, Some(b"a\tb\nc\rd\\e"));
        assert_eq!(out, b"a\\tb\\nc\\rd\\\\e");
    }

    #[test]
    fn control_characters_use_short_escapes() {
        let mut out = Vec::new();
        write_copy_field(&mut out, Some(&[0x08, 0x0c, 0x0b]));
        assert_eq!(out, b"\\b\\f\\v");
    }

    #[test]
    fn copy_roundtrip() {
        let row = vec![
            Some(b"plain".to_vec()),
            None,
            Some(b"tab\tnewline\nslash\\".to_vec()),
        ];
        let mut out = Vec::new();
        write_copy_row(&mut out, &row);
        let parsed = parse_copy_data(&out).unwrap();
        assert_eq!(parsed, vec![row]);
    }

    #[test]
    fn copy_roundtrip_empty_string_field() {
        let row = vec![Some(Vec::new())];
        let mut out = Vec::new();
        write_copy_row(&mut out, &row);
        assert_eq!(out, b"\n");
        assert_eq!(parse_copy_data(&out).unwrap(), vec![row]);
    }

    #[test]
    fn unescape_rejects_bad_escapes() {
        assert!(unescape_copy_field(b"\\q").is_err());
        assert!(unescape_copy_field(b"\\").is_err());
    }

    #[test]
    fn inserts_quote_text_and_leave_numbers_bare() {
        let row = vec![
            Some(b"42".to_vec()),
            Some(b"o'brien".to_vec()),
            None,
            Some(b"t".to_vec()),
        ];
        let mut out = Vec::new();
        write_insert(
            &mut out,
            "\"public\".\"t\"",
            None,
            &row,
            &[INT4_OID, 25, 25, BOOL_OID],
            false,
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "INSERT INTO \"public\".\"t\" VALUES (42, 'o''brien', NULL, true);\n"
        );
    }

    #[test]
    fn column_inserts_name_the_columns() {
        let columns = vec!["\"a\"".to_owned(), "\"b\"".to_owned()];
        let mut out = Vec::new();
        write_insert(
            &mut out,
            "\"t\"",
            Some(&columns),
            &[Some(b"1".to_vec()), Some(b"x".to_vec())],
            &[INT4_OID, 25],
            true,
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "INSERT INTO \"t\" (\"a\", \"b\") VALUES (1, 'x') ON CONFLICT DO NOTHING;\n"
        );
    }

    #[test]
    fn multi_row_inserts_share_one_statement() {
        let rows = vec![
            vec![Some(b"1".to_vec()), Some(b"a".to_vec())],
            vec![None, Some(b"b".to_vec())],
        ];
        let mut out = Vec::new();
        write_insert_rows(&mut out, "\"t\"", None, &rows, &[INT4_OID, 25], false);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "INSERT INTO \"t\" VALUES (1, 'a'), (NULL, 'b');\n"
        );
    }

    #[test]
    fn empty_multi_row_insert_writes_nothing() {
        let mut out = Vec::new();
        write_insert_rows(&mut out, "\"t\"", None, &[], &[], true);
        assert!(out.is_empty());
    }

    #[test]
    fn inserts_preserve_non_ascii_bytes() {
        let mut out = Vec::new();
        write_insert(
            &mut out,
            "\"t\"",
            None,
            &[Some("héllo".as_bytes().to_vec())],
            &[25],
            false,
        );
        assert_eq!(out, "INSERT INTO \"t\" VALUES ('héllo');\n".as_bytes());
    }

    #[test]
    fn nan_is_quoted() {
        let mut out = Vec::new();
        write_insert(
            &mut out,
            "\"t\"",
            None,
            &[Some(b"NaN".to_vec())],
            &[FLOAT8_OID],
            false,
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "INSERT INTO \"t\" VALUES ('NaN');\n"
        );
    }
}
