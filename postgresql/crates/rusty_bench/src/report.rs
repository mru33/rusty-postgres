//! Deterministic output rendering: text tables, JSON and CSV.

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
