//! Deterministic output rendering: text tables, JSON and CSV.

use crate::BenchError;

/// Formats `value` with exactly `decimals` fractional digits.
///
/// Rounding is half away from zero and uses only IEEE arithmetic, so the same
/// input always produces the same text regardless of locale. Non-finite values
/// render as `null`.
pub fn format_fixed(value: f64, decimals: usize) -> String {
    if !value.is_finite() {
        return "null".to_owned();
    }
    let factor = 10f64.powi(decimals as i32);
    let scaled = (value * factor).round();
    if scaled.abs() >= i128::MAX as f64 {
        return format!("{value:e}");
    }
    let scaled = scaled as i128;
    let sign = if scaled < 0 { "-" } else { "" };
    let abs = scaled.unsigned_abs();
    let unit = 10u128.pow(decimals as u32);
    let whole = abs / unit;
    let fraction = abs % unit;
    if decimals == 0 {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction:0width$}", width = decimals)
    }
}

/// A minimal JSON value used for machine-readable reports.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    /// JSON `null`.
    Null,
    /// A boolean.
    Bool(bool),
    /// A number, already rendered as text so rounding stays deterministic.
    Number(String),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<Json>),
    /// An object with ordered keys.
    Object(Vec<(String, Json)>),
}

impl Json {
    /// An unsigned number.
    pub fn u64(value: u64) -> Self {
        Self::Number(value.to_string())
    }

    /// A signed number.
    pub fn i64(value: i64) -> Self {
        Self::Number(value.to_string())
    }

    /// A floating-point number rounded to `decimals` digits, or `null` when
    /// the value is not finite.
    pub fn f64(value: f64, decimals: usize) -> Self {
        if value.is_finite() {
            Self::Number(format_fixed(value, decimals))
        } else {
            Self::Null
        }
    }

    /// An optional unsigned number.
    pub fn optional_u64(value: Option<u64>) -> Self {
        value.map_or(Self::Null, Self::u64)
    }

    /// A string.
    pub fn string(value: impl Into<String>) -> Self {
        Self::String(value.into())
    }

    /// Renders pretty-printed JSON with two-space indentation.
    pub fn render(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out
    }

    /// Parses JSON text.
    ///
    /// The parser accepts standard JSON (objects, arrays, strings, numbers,
    /// booleans and `null`) and is the inverse of [`Self::render`] for values
    /// this crate produces.
    pub fn parse(input: &str) -> Result<Self, BenchError> {
        let mut parser = JsonParser {
            chars: input.chars().collect(),
            index: 0,
        };
        let value = parser.value()?;
        parser.skip_whitespace();
        if parser.index != parser.chars.len() {
            return Err(parser.error("trailing characters after the value"));
        }
        Ok(value)
    }

    fn write(&self, out: &mut String, indent: usize) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::Number(value) => out.push_str(value),
            Self::String(value) => write_escaped(value, out),
            Self::Array(values) => {
                if values.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push_str("[\n");
                for (index, value) in values.iter().enumerate() {
                    indent_into(out, indent + 1);
                    value.write(out, indent + 1);
                    if index + 1 < values.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                indent_into(out, indent);
                out.push(']');
            }
            Self::Object(entries) => {
                if entries.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push_str("{\n");
                for (index, (key, value)) in entries.iter().enumerate() {
                    indent_into(out, indent + 1);
                    write_escaped(key, out);
                    out.push_str(": ");
                    value.write(out, indent + 1);
                    if index + 1 < entries.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                indent_into(out, indent);
                out.push('}');
            }
        }
    }
}

struct JsonParser {
    chars: Vec<char>,
    index: usize,
}

impl JsonParser {
    fn error(&self, message: impl Into<String>) -> BenchError {
        BenchError::Parse(format!(
            "invalid JSON at character {}: {}",
            self.index,
            message.into()
        ))
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.index).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.index += 1;
        Some(ch)
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.index += 1;
        }
    }

    fn expect(&mut self, expected: char) -> Result<(), BenchError> {
        match self.next() {
            Some(ch) if ch == expected => Ok(()),
            Some(ch) => Err(self.error(format!("expected {expected:?}, found {ch:?}"))),
            None => Err(self.error(format!("expected {expected:?}, found end of input"))),
        }
    }

    fn value(&mut self) -> Result<Json, BenchError> {
        self.skip_whitespace();
        match self.peek() {
            Some('{') => self.object(),
            Some('[') => self.array(),
            Some('"') => Ok(Json::String(self.string()?)),
            Some('t') => {
                self.literal("true")?;
                Ok(Json::Bool(true))
            }
            Some('f') => {
                self.literal("false")?;
                Ok(Json::Bool(false))
            }
            Some('n') => {
                self.literal("null")?;
                Ok(Json::Null)
            }
            Some('-' | '0'..='9') => self.number(),
            Some(ch) => Err(self.error(format!("unexpected {ch:?}"))),
            None => Err(self.error("unexpected end of input")),
        }
    }

    fn literal(&mut self, text: &str) -> Result<(), BenchError> {
        for expected in text.chars() {
            match self.next() {
                Some(ch) if ch == expected => {}
                _ => return Err(self.error(format!("expected {text:?}"))),
            }
        }
        Ok(())
    }

    fn string(&mut self) -> Result<String, BenchError> {
        self.expect('"')?;
        let mut out = String::new();
        loop {
            let ch = self
                .next()
                .ok_or_else(|| self.error("unterminated string"))?;
            match ch {
                '"' => return Ok(out),
                '\\' => {
                    let escape = self
                        .next()
                        .ok_or_else(|| self.error("unterminated escape"))?;
                    match escape {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{0008}'),
                        'f' => out.push('\u{000c}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let first = self.hex4()?;
                            let code = if (0xD800..=0xDBFF).contains(&first) {
                                self.expect('\\')?;
                                self.expect('u')?;
                                let second = self.hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&second) {
                                    return Err(self.error("invalid surrogate pair"));
                                }
                                0x1_0000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                            } else {
                                first
                            };
                            out.push(
                                char::from_u32(code)
                                    .ok_or_else(|| self.error("invalid unicode escape"))?,
                            );
                        }
                        other => {
                            return Err(self.error(format!("invalid escape \\{other}")));
                        }
                    }
                }
                ch if ch < '\u{20}' => {
                    return Err(self.error("unescaped control character in string"));
                }
                ch => out.push(ch),
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, BenchError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let ch = self
                .next()
                .ok_or_else(|| self.error("truncated unicode escape"))?;
            let digit = ch
                .to_digit(16)
                .ok_or_else(|| self.error("invalid unicode escape digit"))?;
            value = value * 16 + digit;
        }
        Ok(value)
    }

    fn number(&mut self) -> Result<Json, BenchError> {
        let start = self.index;
        if self.peek() == Some('-') {
            self.index += 1;
        }
        match self.peek() {
            Some('0') => self.index += 1,
            Some('1'..='9') => {
                while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                    self.index += 1;
                }
            }
            _ => return Err(self.error("expected a digit")),
        }
        if self.peek() == Some('.') {
            self.index += 1;
            if !self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                return Err(self.error("expected a digit after '.'"));
            }
            while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                self.index += 1;
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.index += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.index += 1;
            }
            if !self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                return Err(self.error("expected an exponent digit"));
            }
            while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                self.index += 1;
            }
        }
        Ok(Json::Number(self.chars[start..self.index].iter().collect()))
    }

    fn array(&mut self) -> Result<Json, BenchError> {
        self.expect('[')?;
        let mut values = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(']') {
            self.index += 1;
            return Ok(Json::Array(values));
        }
        loop {
            values.push(self.value()?);
            self.skip_whitespace();
            match self.next() {
                Some(',') => self.skip_whitespace(),
                Some(']') => return Ok(Json::Array(values)),
                Some(ch) => return Err(self.error(format!("expected ',' or ']', found {ch:?}"))),
                None => return Err(self.error("unterminated array")),
            }
        }
    }

    fn object(&mut self) -> Result<Json, BenchError> {
        self.expect('{')?;
        let mut entries = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some('}') {
            self.index += 1;
            return Ok(Json::Object(entries));
        }
        loop {
            self.skip_whitespace();
            let key = self.string()?;
            self.skip_whitespace();
            self.expect(':')?;
            let value = self.value()?;
            entries.push((key, value));
            self.skip_whitespace();
            match self.next() {
                Some(',') => self.skip_whitespace(),
                Some('}') => return Ok(Json::Object(entries)),
                Some(ch) => return Err(self.error(format!("expected ',' or '}}', found {ch:?}"))),
                None => return Err(self.error("unterminated object")),
            }
        }
    }
}

fn indent_into(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push_str("  ");
    }
}

fn write_escaped(value: &str, out: &mut String) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

/// Renders an aligned text table with a header and a separator line.
///
/// Columns are separated by two spaces and left-aligned. Extra cells in a row
/// beyond the header count are ignored.
pub fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let columns = headers.len();
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in rows {
        for (index, cell) in row.iter().take(columns).enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }

    let mut out = String::new();
    push_row(
        &mut out,
        headers.iter().map(|header| header.to_string()),
        &widths,
    );
    let separator: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
    push_row(&mut out, separator.into_iter(), &widths);
    for row in rows {
        push_row(
            &mut out,
            (0..columns).map(|index| row.get(index).cloned().unwrap_or_default()),
            &widths,
        );
    }
    out
}

fn push_row(out: &mut String, cells: impl Iterator<Item = String>, widths: &[usize]) {
    let mut first = true;
    for (index, cell) in cells.enumerate() {
        if !first {
            out.push_str("  ");
        }
        first = false;
        out.push_str(&cell);
        if let Some(width) = widths.get(index) {
            for _ in cell.chars().count()..*width {
                out.push(' ');
            }
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('\n');
}

/// Renders CSV with a header row and `\n` line endings.
pub fn render_csv(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    push_csv_row(&mut out, headers.iter().copied());
    for row in rows {
        push_csv_row(&mut out, row.iter().map(String::as_str));
    }
    out
}

fn push_csv_row<'a>(out: &mut String, fields: impl Iterator<Item = &'a str>) {
    let mut first = true;
    for field in fields {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(&csv_field(field));
    }
    out.push('\n');
}

fn csv_field(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_formatting_rounds_half_away_from_zero() {
        assert_eq!(format_fixed(1.234, 2), "1.23");
        assert_eq!(format_fixed(1.235, 2), "1.24");
        assert_eq!(format_fixed(2.5, 0), "3");
        assert_eq!(format_fixed(-2.5, 0), "-3");
        assert_eq!(format_fixed(0.0, 3), "0.000");
        assert_eq!(format_fixed(-0.125, 2), "-0.13");
        assert_eq!(format_fixed(f64::NAN, 2), "null");
        assert_eq!(format_fixed(f64::INFINITY, 2), "null");
    }

    #[test]
    fn json_renders_nested_values() {
        let value = Json::Object(vec![
            ("name".to_owned(), Json::string("bench")),
            (
                "counts".to_owned(),
                Json::Array(vec![Json::u64(1), Json::u64(2)]),
            ),
            ("ratio".to_owned(), Json::f64(0.5, 3)),
            ("missing".to_owned(), Json::Null),
        ]);
        assert_eq!(
            value.render(),
            "{\n  \"name\": \"bench\",\n  \"counts\": [\n    1,\n    2\n  ],\n  \"ratio\": 0.500,\n  \"missing\": null\n}"
        );
    }

    #[test]
    fn json_escapes_strings() {
        let value = Json::String("a\"b\\c\n\t\u{1}".to_owned());
        assert_eq!(value.render(), "\"a\\\"b\\\\c\\n\\t\\u0001\"");
    }

    #[test]
    fn json_empty_containers() {
        assert_eq!(Json::Array(Vec::new()).render(), "[]");
        assert_eq!(Json::Object(Vec::new()).render(), "{}");
        assert_eq!(Json::Bool(true).render(), "true");
        assert_eq!(Json::i64(-7).render(), "-7");
    }

    #[test]
    fn json_roundtrips_through_the_parser() {
        let value = Json::Object(vec![
            ("name".to_owned(), Json::string("a\"b\\c\n")),
            (
                "numbers".to_owned(),
                Json::Array(vec![Json::u64(1), Json::i64(-2), Json::f64(0.5, 2)]),
            ),
            ("flag".to_owned(), Json::Bool(false)),
            ("nothing".to_owned(), Json::Null),
        ]);
        let text = value.render();
        assert_eq!(Json::parse(&text).unwrap(), value);
    }

    #[test]
    fn json_parser_rejects_corrupt_input() {
        for bad in [
            "",
            "{",
            "[1,]",
            "{\"a\" 1}",
            "true false",
            "\"oops",
            "01",
            "tru",
        ] {
            assert!(
                matches!(Json::parse(bad), Err(BenchError::Parse(_))),
                "{bad:?}"
            );
        }
        assert_eq!(
            Json::parse(" { \"a\" : [ 1 , 2 ] } ").unwrap(),
            Json::Object(vec![(
                "a".to_owned(),
                Json::Array(vec![Json::u64(1), Json::u64(2)])
            )])
        );
    }

    #[test]
    fn json_parses_escapes_and_surrogate_pairs() {
        assert_eq!(Json::parse(r#""a\u0041\n""#).unwrap(), Json::string("aA\n"));
        assert_eq!(
            Json::parse(r#""\ud83d\ude00""#).unwrap(),
            Json::string("\u{1f600}")
        );
        assert!(Json::parse(r#""\ud83d""#).is_err());
    }

    #[test]
    fn table_aligns_columns() {
        let rendered = render_table(
            &["name", "n"],
            &[
                vec!["alice".to_owned(), "1".to_owned()],
                vec!["bob".to_owned(), "22".to_owned()],
            ],
        );
        assert_eq!(rendered, "name   n\n-----  --\nalice  1\nbob    22\n");
    }

    #[test]
    fn table_handles_empty_cells() {
        let rendered = render_table(&["a", "b"], &[vec![String::new(), "x".to_owned()]]);
        assert_eq!(rendered, "a  b\n-  -\n   x\n");
    }

    #[test]
    fn csv_quotes_only_when_needed() {
        let rendered = render_csv(
            &["name", "note"],
            &[
                vec!["alice".to_owned(), "plain".to_owned()],
                vec!["bob".to_owned(), "a,b".to_owned()],
                vec!["carol".to_owned(), "say \"hi\"".to_owned()],
                vec!["dan".to_owned(), "line\nbreak".to_owned()],
            ],
        );
        assert_eq!(
            rendered,
            "name,note\nalice,plain\nbob,\"a,b\"\ncarol,\"say \"\"hi\"\"\"\ndan,\"line\nbreak\"\n"
        );
    }
}
