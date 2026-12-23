//! Parsing and SQL generation for `\copy`.
//!
//! `\copy` is the client-side form of `COPY`: the terminal reads or writes the
//! file and moves the data over the connection, while the server executes a
//! `COPY ... FROM STDIN` or `COPY ... TO STDOUT` statement. The parser accepts
//! both the modern parenthesised option list and the older `WITH CSV HEADER`
//! spelling.

use std::io::{self, BufRead};

use crate::catalog::quote_literal;

/// Reads `\copy ... FROM stdin` data up to a line containing only `\.`.
///
/// The terminator line is not included in the returned data. End of input
/// also ends the data, so a script that forgets the terminator still
/// terminates.
///
/// # Errors
///
/// Returns the underlying I/O error when reading fails.
pub fn read_copy_data(input: &mut dyn BufRead) -> io::Result<String> {
    let mut data = String::new();
    loop {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        if line.trim_end_matches(['\r', '\n']) == "\\." {
            break;
        }
        data.push_str(&line);
    }
    Ok(data)
}

/// Whether data flows into the server or out of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyDirection {
    /// Read the file and send it to the server.
    From,
    /// Ask the server for data and write it to the file.
    To,
}

/// Data representation understood by `\copy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyFormat {
    /// PostgreSQL's default text format.
    Text,
    /// Comma-separated values (or another delimiter).
    Csv,
    /// PostgreSQL's binary representation.
    Binary,
}

/// A parsed `\copy` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyCommand {
    /// Target table, possibly schema-qualified and quoted.
    pub table: String,
    /// Optional column list.
    pub columns: Vec<String>,
    /// Direction of the transfer.
    pub direction: CopyDirection,
    /// File name, or `-`/`stdin`/`stdout`.
    pub file: String,
    /// Data format.
    pub format: CopyFormat,
    /// Field delimiter, when one was requested.
    pub delimiter: Option<char>,
    /// Text representing `NULL`, when one was requested.
    pub null: Option<String>,
    /// Whether a CSV header line is present.
    pub header: bool,
}

impl CopyCommand {
    /// Builds the server-side `COPY` statement.
    #[must_use]
    pub fn sql(&self) -> String {
        let mut sql = format!("COPY {}", self.table);
        if !self.columns.is_empty() {
            sql.push_str(" (");
            sql.push_str(&self.columns.join(", "));
            sql.push(')');
        }
        match self.direction {
            CopyDirection::From => sql.push_str(" FROM STDIN"),
            CopyDirection::To => sql.push_str(" TO STDOUT"),
        }
        let mut options = Vec::new();
        match self.format {
            CopyFormat::Csv => options.push("FORMAT csv".to_owned()),
            CopyFormat::Binary => options.push("FORMAT binary".to_owned()),
            CopyFormat::Text => {}
        }
        if let Some(delimiter) = self.delimiter {
            options.push(format!(
                "DELIMITER {}",
                quote_literal(&delimiter.to_string())
            ));
        }
        if let Some(null) = &self.null {
            options.push(format!("NULL {}", quote_literal(null)));
        }
        if self.header {
            options.push("HEADER".to_owned());
        }
        if !options.is_empty() {
            sql.push_str(" WITH (");
            sql.push_str(&options.join(", "));
            sql.push(')');
        }
        sql
    }
}

/// Parses the argument text of a `\copy` meta-command.
///
/// # Errors
///
/// Returns a human-readable message for a missing table, direction or file,
/// an unknown option or an invalid option value.
pub fn parse_copy(arguments: &str) -> Result<CopyCommand, String> {
    let tokens = tokenize(arguments);
    let mut index = 0;
    let table = tokens
        .get(index)
        .ok_or_else(|| "missing table name".to_owned())?
        .clone();
    if table == "(" {
        return Err("COPY of a query is not supported".to_owned());
    }
    index += 1;

    let mut columns = Vec::new();
    if tokens.get(index).map(String::as_str) == Some("(") {
        index += 1;
        loop {
            match tokens.get(index).map(String::as_str) {
                Some(")") => {
                    index += 1;
                    break;
                }
                Some(",") => index += 1,
                Some(column) => {
                    columns.push(column.to_owned());
                    index += 1;
                }
                None => return Err("unterminated column list".to_owned()),
            }
        }
    }

    let direction = match tokens
        .get(index)
        .map(|token| token.to_ascii_lowercase())
        .as_deref()
    {
        Some("from") => CopyDirection::From,
        Some("to") => CopyDirection::To,
        _ => return Err("expected FROM or TO".to_owned()),
    };
    index += 1;

    let file = tokens
        .get(index)
        .ok_or_else(|| "missing file name".to_owned())?
        .clone();
    let file = unquote_file(&file);
    index += 1;

    let mut format = CopyFormat::Text;
    let mut delimiter = None;
    let mut null = None;
    let mut header = false;

    if tokens
        .get(index)
        .map(|token| token.eq_ignore_ascii_case("with"))
        .unwrap_or(false)
    {
        index += 1;
    }
    while let Some(token) = tokens.get(index) {
        match token.as_str() {
            "(" | ")" | "," => {
                index += 1;
                continue;
            }
            _ => {}
        }
        let option = token.to_ascii_lowercase();
        match option.as_str() {
            "format" => {
                index += 1;
                let value = tokens
                    .get(index)
                    .ok_or_else(|| "FORMAT requires a value".to_owned())?;
                format = match value.to_ascii_lowercase().as_str() {
                    "text" => CopyFormat::Text,
                    "csv" => CopyFormat::Csv,
                    "binary" => CopyFormat::Binary,
                    other => return Err(format!("unknown COPY format \"{other}\"")),
                };
            }
            "delimiter" => {
                index += 1;
                let value = tokens
                    .get(index)
                    .ok_or_else(|| "DELIMITER requires a value".to_owned())?;
                delimiter = Some(unescape_char(value)?);
            }
            "null" => {
                index += 1;
                let value = tokens
                    .get(index)
                    .ok_or_else(|| "NULL requires a value".to_owned())?;
                null = Some(value.clone());
            }
            "header" => header = true,
            "csv" => format = CopyFormat::Csv,
            "binary" => format = CopyFormat::Binary,
            "text" => format = CopyFormat::Text,
            other => return Err(format!("unrecognized COPY option \"{other}\"")),
        }
        index += 1;
    }

    Ok(CopyCommand {
        table,
        columns,
        direction,
        file,
        format,
        delimiter,
        null,
        header,
    })
}

/// Splits `\copy` arguments into words, keeping double-quoted identifiers
/// quoted and removing the quotes from single-quoted values.
fn tokenize(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        match quote {
            Some(open) => {
                if ch == open {
                    if open == '"' && chars.get(index + 1) == Some(&'"') {
                        current.push_str("\"\"");
                        index += 2;
                        continue;
                    }
                    if open == '"' {
                        current.push('"');
                    }
                    tokens.push(std::mem::take(&mut current));
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    if ch == '"' {
                        current.push('"');
                    }
                } else if ch.is_whitespace() {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                } else if ch == '(' || ch == ')' || ch == ',' {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                    tokens.push(ch.to_string());
                } else {
                    current.push(ch);
                }
            }
        }
        index += 1;
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn unquote_file(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1].replace("\"\"", "\"")
    } else {
        value.to_owned()
    }
}

fn unescape_char(value: &str) -> Result<char, String> {
    let value = value
        .strip_prefix('E')
        .or_else(|| value.strip_prefix('e'))
        .unwrap_or(value);
    let mut chars = value.chars();
    match (chars.next(), chars.next()) {
        (Some('\\'), Some('t')) => Ok('\t'),
        (Some('\\'), Some('n')) => Ok('\n'),
        (Some('\\'), Some('\\')) => Ok('\\'),
        (Some(ch), None) => Ok(ch),
        _ => Err(format!("invalid delimiter \"{value}\"")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_from() {
        let command = parse_copy("t FROM 'data.tsv'").unwrap();
        assert_eq!(command.table, "t");
        assert_eq!(command.direction, CopyDirection::From);
        assert_eq!(command.file, "data.tsv");
        assert_eq!(command.format, CopyFormat::Text);
        assert!(command.columns.is_empty());
        assert!(!command.header);
    }

    #[test]
    fn parses_columns_and_parenthesised_options() {
        let command = parse_copy(
            "public.t (a, b) TO 'out.csv' WITH (FORMAT csv, HEADER, DELIMITER ';', NULL 'NULL')",
        )
        .unwrap();
        assert_eq!(command.table, "public.t");
        assert_eq!(command.columns, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(command.direction, CopyDirection::To);
        assert_eq!(command.file, "out.csv");
        assert_eq!(command.format, CopyFormat::Csv);
        assert_eq!(command.delimiter, Some(';'));
        assert_eq!(command.null.as_deref(), Some("NULL"));
        assert!(command.header);
    }

    #[test]
    fn parses_old_style_options() {
        let command = parse_copy("t from stdin with csv header").unwrap();
        assert_eq!(command.file, "stdin");
        assert_eq!(command.format, CopyFormat::Csv);
        assert!(command.header);
    }

    #[test]
    fn parses_tab_delimiter_escape() {
        let command = parse_copy("t from 'x' delimiter '\\t'").unwrap();
        assert_eq!(command.delimiter, Some('\t'));
        let command = parse_copy("t from 'x' delimiter E'\\t'").unwrap();
        assert_eq!(command.delimiter, Some('\t'));
    }

    #[test]
    fn keeps_double_quoted_table_names() {
        let command = parse_copy("\"My Table\" from 'x'").unwrap();
        assert_eq!(command.table, "\"My Table\"");
    }

    #[test]
    fn unquotes_double_quoted_file_names() {
        let command = parse_copy("t from \"/tmp/a b.tsv\"").unwrap();
        assert_eq!(command.file, "/tmp/a b.tsv");
        let command = parse_copy("t from \"/tmp/a\"\"b.tsv\"").unwrap();
        assert_eq!(command.file, "/tmp/a\"b.tsv");
    }

    #[test]
    fn parses_empty_null_marker() {
        let command = parse_copy("t from 'x' null ''").unwrap();
        assert_eq!(command.null.as_deref(), Some(""));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_copy("").is_err());
        assert!(parse_copy("t").is_err());
        assert!(parse_copy("t from").is_err());
        assert!(parse_copy("t sideways 'x'").is_err());
        assert!(parse_copy("t from 'x' nope").is_err());
        assert!(parse_copy("t from 'x' format xml").is_err());
        assert!(parse_copy("t from 'x' delimiter 'ab'").is_err());
        assert!(parse_copy("(SELECT 1) to 'x'").is_err());
        assert!(parse_copy("t (a, b from 'x'").is_err());
    }

    #[test]
    fn generates_copy_from_sql() {
        let command =
            parse_copy("t (a, b) FROM 'x' WITH (FORMAT csv, DELIMITER ',', NULL 'N')").unwrap();
        assert_eq!(
            command.sql(),
            "COPY t (a, b) FROM STDIN WITH (FORMAT csv, DELIMITER ',', NULL 'N')"
        );
    }

    #[test]
    fn generates_copy_to_sql() {
        let command = parse_copy("t TO 'x'").unwrap();
        assert_eq!(command.sql(), "COPY t TO STDOUT");
    }

    #[test]
    fn text_format_is_not_named_unless_needed() {
        let command = parse_copy("t FROM 'x' DELIMITER '|'").unwrap();
        assert_eq!(command.sql(), "COPY t FROM STDIN WITH (DELIMITER '|')");
    }

    #[test]
    fn parses_and_generates_binary_copy() {
        let command = parse_copy("t (a) FROM 'x' WITH (FORMAT binary)").unwrap();
        assert_eq!(command.format, CopyFormat::Binary);
        assert_eq!(command.sql(), "COPY t (a) FROM STDIN WITH (FORMAT binary)");
    }

    #[test]
    fn reads_stdin_data_until_the_terminator() {
        let mut input = std::io::Cursor::new(b"1\tone\n2\ttwo\n\\.\nSELECT 1;\n".to_vec());
        assert_eq!(read_copy_data(&mut input).unwrap(), "1\tone\n2\ttwo\n");
        let mut rest = String::new();
        input.read_line(&mut rest).unwrap();
        assert_eq!(rest, "SELECT 1;\n");
    }

    #[test]
    fn stdin_data_ends_at_eof_without_a_terminator() {
        let mut input = std::io::Cursor::new(b"1\tone\n".to_vec());
        assert_eq!(read_copy_data(&mut input).unwrap(), "1\tone\n");
    }

    #[test]
    fn stdin_terminator_accepts_crlf() {
        let mut input = std::io::Cursor::new(b"a\n\\.\r\nb\n".to_vec());
        assert_eq!(read_copy_data(&mut input).unwrap(), "a\n");
    }
}
