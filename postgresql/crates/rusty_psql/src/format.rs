//! Rendering of query results.
//!
//! Four output formats are supported: aligned (the default, with padded
//! columns), unaligned (`|`-separated), CSV (RFC 4180 quoting) and expanded
//! (`\x`, one field per line). The default `NULL` representation is the empty
//! string, exactly like psql's default `\pset null`; use
//! [`PrintSettings::apply`] with `null=NULL` to show something else.
//!
//! The row-count footer is printed for aligned, unaligned and expanded output
//! when it is enabled and tuples-only mode is off. CSV output never includes
//! the footer so that it stays machine-readable.

use std::fmt::Write as _;

use rusty_client::QueryResult;

/// How query results are laid out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputFormat {
    /// Padded columns with a header and a separator line.
    #[default]
    Aligned,
    /// Columns separated by `|` with no padding.
    Unaligned,
    /// Comma-separated values with RFC 4180 quoting.
    Csv,
    /// One field per line, grouped by record (`\x`).
    Expanded,
}

impl OutputFormat {
    /// Parses a `\pset format` value.
    fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "aligned" => Some(Self::Aligned),
            "unaligned" => Some(Self::Unaligned),
            "csv" => Some(Self::Csv),
            "expanded" => Some(Self::Expanded),
            _ => None,
        }
    }
}

/// Display options for query results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrintSettings {
    /// Layout of result tables.
    pub format: OutputFormat,
    /// Show only rows, without headers or footers.
    pub tuples_only: bool,
    /// Suppress command tags and informational messages.
    pub quiet: bool,
    /// Whether output is sent through a pager (accepted for compatibility;
    /// this terminal never pages).
    pub pager: bool,
    /// Text used for SQL `NULL`.
    pub null: String,
    /// Whether the row-count footer is shown.
    pub footer: bool,
}

impl Default for PrintSettings {
    fn default() -> Self {
        Self {
            format: OutputFormat::Aligned,
            tuples_only: false,
            quiet: false,
            pager: true,
            null: String::new(),
            footer: true,
        }
    }
}

impl PrintSettings {
    /// Applies a `-P key=value` or `\pset key value` setting.
    ///
    /// Recognised keys are `pager`, `format`, `null`, `footer`, `tuples_only`
    /// and `expanded`. Boolean values accept `on`/`off`, `true`/`false`,
    /// `yes`/`no` and `1`/`0`.
    ///
    /// # Errors
    ///
    /// Returns a message for an unknown key, an unknown format name or an
    /// invalid boolean.
    pub fn apply(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "pager" => self.pager = parse_bool(value)?,
            "format" => {
                self.format = OutputFormat::parse(value)
                    .ok_or_else(|| format!("unknown output format \"{value}\""))?;
            }
            "null" => self.null = value.to_owned(),
            "footer" => self.footer = parse_bool(value)?,
            "tuples_only" | "t" => self.tuples_only = parse_bool(value)?,
            "expanded" | "x" => {
                self.format = if parse_bool(value)? {
                    OutputFormat::Expanded
                } else {
                    OutputFormat::Aligned
                };
            }
            other => return Err(format!("unknown pset option \"{other}\"")),
        }
        Ok(())
    }
}

fn parse_bool(value: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(format!("invalid boolean value \"{value}\"")),
    }
}

/// Renders one query result.
///
/// Results without columns (command tags such as `CREATE TABLE`) render as an
/// empty string; the caller prints their command tag.
#[must_use]
pub fn render(result: &QueryResult, settings: &PrintSettings) -> String {
    if result.columns.is_empty() {
        return String::new();
    }
    let headers: Vec<String> = result
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let rows: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|value| match value {
                    Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                    None => settings.null.clone(),
                })
                .collect()
        })
        .collect();

    match settings.format {
        OutputFormat::Aligned => render_aligned(result, &headers, &rows, settings),
        OutputFormat::Unaligned => render_unaligned(&headers, &rows, settings),
        OutputFormat::Csv => render_csv(&headers, &rows, settings),
        OutputFormat::Expanded => render_expanded(&headers, &rows, settings),
    }
}

fn render_aligned(
    result: &QueryResult,
    headers: &[String],
    rows: &[Vec<String>],
    settings: &PrintSettings,
) -> String {
    let widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(index, header)| {
            rows.iter()
                .map(|row| display_width(&row[index]))
                .chain(std::iter::once(display_width(header)))
                .max()
                .unwrap_or(0)
        })
        .collect();

    let mut out = String::new();
    if !settings.tuples_only {
        for (index, header) in headers.iter().enumerate() {
            let _ = write!(out, " {} ", center(header, widths[index]));
            if index + 1 < headers.len() {
                out.push('|');
            }
        }
        out.push('\n');
        for (index, width) in widths.iter().enumerate() {
            out.push_str(&"-".repeat(width + 2));
            if index + 1 < widths.len() {
                out.push('+');
            }
        }
        out.push('\n');
    }

    for row in rows {
        for (index, value) in row.iter().enumerate() {
            let numeric = is_numeric_oid(result.columns[index].type_oid);
            let cell = if numeric {
                pad_left(value, widths[index])
            } else {
                pad_right(value, widths[index])
            };
            let _ = write!(out, " {cell} ");
            if index + 1 < row.len() {
                out.push('|');
            }
        }
        out.push('\n');
    }
    push_footer(&mut out, result.row_count(), settings);
    out
}

fn render_unaligned(headers: &[String], rows: &[Vec<String>], settings: &PrintSettings) -> String {
    let mut out = String::new();
    if !settings.tuples_only {
        out.push_str(&headers.join("|"));
        out.push('\n');
    }
    for row in rows {
        out.push_str(&row.join("|"));
        out.push('\n');
    }
    push_footer(&mut out, rows.len(), settings);
    out
}

fn render_csv(headers: &[String], rows: &[Vec<String>], settings: &PrintSettings) -> String {
    let mut out = String::new();
    if !settings.tuples_only {
        out.push_str(&csv_line(headers));
    }
    for row in rows {
        out.push_str(&csv_line(row));
    }
    out
}

fn render_expanded(headers: &[String], rows: &[Vec<String>], settings: &PrintSettings) -> String {
    let name_width = headers
        .iter()
        .map(|header| display_width(header))
        .max()
        .unwrap_or(0);
    let value_width = rows
        .iter()
        .flat_map(|row| row.iter())
        .map(|value| display_width(value))
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (index, row) in rows.iter().enumerate() {
        let marker = format!("-[ RECORD {} ]", index + 1);
        let target = (name_width + 3 + value_width).max(marker.len());
        let _ = writeln!(out, "{marker}{}", "-".repeat(target - marker.len()));
        for (column, value) in row.iter().enumerate() {
            let _ = writeln!(
                out,
                "{} | {}",
                pad_right(&headers[column], name_width),
                value
            );
        }
    }
    push_footer(&mut out, rows.len(), settings);
    out
}

fn push_footer(out: &mut String, rows: usize, settings: &PrintSettings) {
    if settings.footer && !settings.tuples_only {
        let plural = if rows == 1 { "" } else { "s" };
        let _ = writeln!(out, "({rows} row{plural})");
    }
}

fn csv_line(fields: &[String]) -> String {
    let mut line = String::new();
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            line.push(',');
        }
        if field.contains([',', '"', '\n', '\r']) {
            line.push('"');
            line.push_str(&field.replace('"', "\"\""));
            line.push('"');
        } else {
            line.push_str(field);
        }
    }
    line.push('\n');
    line
}

/// Approximate display width: one column per Unicode scalar value.
///
/// Double-width East Asian characters are counted as one; this is a
/// deliberate simplification of psql's `wcwidth`-based calculation.
fn display_width(text: &str) -> usize {
    text.chars().count()
}

fn center(text: &str, width: usize) -> String {
    let len = display_width(text);
    let left = width.saturating_sub(len) / 2;
    let right = width.saturating_sub(len + left);
    format!("{}{}{}", " ".repeat(left), text, " ".repeat(right))
}

fn pad_left(text: &str, width: usize) -> String {
    let padding = width.saturating_sub(display_width(text));
    format!("{}{text}", " ".repeat(padding))
}

fn pad_right(text: &str, width: usize) -> String {
    let padding = width.saturating_sub(display_width(text));
    format!("{text}{}", " ".repeat(padding))
}

/// Whether a type OID is one psql right-aligns in aligned output.
fn is_numeric_oid(oid: i32) -> bool {
    matches!(oid, 20 | 21 | 23 | 26 | 700 | 701 | 790 | 1700)
}

#[cfg(test)]
mod tests {
    use rusty_client::Column;

    use super::*;

    fn column(name: &str, type_oid: i32) -> Column {
        Column {
            name: name.to_owned(),
            type_oid,
            format: 0,
        }
    }

    fn result(columns: Vec<Column>, rows: &[&[Option<&str>]]) -> QueryResult {
        QueryResult {
            command_tag: Some(format!("SELECT {}", rows.len())),
            columns,
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|value| value.map(|text| text.as_bytes().to_vec()))
                        .collect()
                })
                .collect(),
        }
    }

    fn settings(format: OutputFormat) -> PrintSettings {
        PrintSettings {
            format,
            ..PrintSettings::default()
        }
    }

    #[test]
    fn aligned_pads_columns_and_prints_footer() {
        let result = result(
            vec![column("name", 25), column("n", 23)],
            &[&[Some("alice"), Some("1")], &[Some("bob"), Some("22")]],
        );
        let text = render(&result, &settings(OutputFormat::Aligned));
        assert_eq!(
            text,
            " name  | n  \n-------+----\n alice |  1 \n bob   | 22 \n(2 rows)\n"
        );
    }

    #[test]
    fn aligned_singular_footer() {
        let result = result(vec![column("x", 25)], &[&[Some("1")]]);
        let text = render(&result, &settings(OutputFormat::Aligned));
        assert!(text.ends_with("(1 row)\n"), "{text}");
    }

    #[test]
    fn aligned_zero_rows_still_prints_header() {
        let result = result(vec![column("x", 25)], &[]);
        let text = render(&result, &settings(OutputFormat::Aligned));
        assert_eq!(text, " x \n---\n(0 rows)\n");
    }

    #[test]
    fn aligned_null_is_empty_by_default() {
        let result = result(vec![column("x", 25)], &[&[None]]);
        let text = render(&result, &settings(OutputFormat::Aligned));
        assert_eq!(text, " x \n---\n   \n(1 row)\n");
    }

    #[test]
    fn null_text_is_configurable() {
        let result = result(vec![column("x", 25)], &[&[None]]);
        let mut options = settings(OutputFormat::Unaligned);
        options.null = "NULL".to_owned();
        assert_eq!(render(&result, &options), "x\nNULL\n(1 row)\n");
    }

    #[test]
    fn unaligned_uses_pipe_separator() {
        let result = result(
            vec![column("a", 25), column("b", 23)],
            &[&[Some("x"), Some("1")]],
        );
        assert_eq!(
            render(&result, &settings(OutputFormat::Unaligned)),
            "a|b\nx|1\n(1 row)\n"
        );
    }

    #[test]
    fn tuples_only_removes_header_and_footer() {
        let result = result(vec![column("a", 25)], &[&[Some("x")]]);
        let mut options = settings(OutputFormat::Unaligned);
        options.tuples_only = true;
        assert_eq!(render(&result, &options), "x\n");
    }

    #[test]
    fn csv_quotes_special_fields() {
        let result = result(
            vec![column("a", 25), column("b", 25), column("c", 25)],
            &[&[Some("x,y"), Some("he said \"hi\""), Some("line\nbreak")]],
        );
        assert_eq!(
            render(&result, &settings(OutputFormat::Csv)),
            "a,b,c\n\"x,y\",\"he said \"\"hi\"\"\",\"line\nbreak\"\n"
        );
    }

    #[test]
    fn csv_null_is_an_empty_field() {
        let result = result(
            vec![column("a", 25), column("b", 25)],
            &[&[None, Some("1")]],
        );
        assert_eq!(render(&result, &settings(OutputFormat::Csv)), "a,b\n,1\n");
    }

    #[test]
    fn csv_has_no_footer() {
        let result = result(vec![column("a", 25)], &[&[Some("1")]]);
        assert_eq!(render(&result, &settings(OutputFormat::Csv)), "a\n1\n");
    }

    #[test]
    fn expanded_prints_records() {
        let result = result(
            vec![column("id", 23), column("name", 25)],
            &[&[Some("1"), Some("alice")]],
        );
        assert_eq!(
            render(&result, &settings(OutputFormat::Expanded)),
            "-[ RECORD 1 ]\nid   | 1\nname | alice\n(1 row)\n"
        );
    }

    #[test]
    fn expanded_extends_header_to_value_width() {
        let result = result(vec![column("id", 23)], &[&[Some("0123456789abcdef")]]);
        let text = render(&result, &settings(OutputFormat::Expanded));
        assert!(text.starts_with("-[ RECORD 1 ]-----"), "{text}");
    }

    #[test]
    fn command_tag_only_result_renders_empty() {
        let result = QueryResult {
            command_tag: Some("CREATE TABLE".to_owned()),
            columns: Vec::new(),
            rows: Vec::new(),
        };
        assert_eq!(render(&result, &PrintSettings::default()), "");
    }

    #[test]
    fn apply_known_settings() {
        let mut options = PrintSettings::default();
        options.apply("pager", "off").unwrap();
        assert!(!options.pager);
        options.apply("format", "csv").unwrap();
        assert_eq!(options.format, OutputFormat::Csv);
        options.apply("null", "NULL").unwrap();
        assert_eq!(options.null, "NULL");
        options.apply("footer", "off").unwrap();
        assert!(!options.footer);
        options.apply("t", "on").unwrap();
        assert!(options.tuples_only);
        options.apply("x", "on").unwrap();
        assert_eq!(options.format, OutputFormat::Expanded);
        options.apply("x", "off").unwrap();
        assert_eq!(options.format, OutputFormat::Aligned);
    }

    #[test]
    fn apply_rejects_bad_values() {
        let mut options = PrintSettings::default();
        assert!(options.apply("nope", "1").is_err());
        assert!(options.apply("format", "wide").is_err());
        assert!(options.apply("pager", "maybe").is_err());
    }
}
