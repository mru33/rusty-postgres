//! Rendering of query results.
//!
//! Output formats are aligned (the default, with padded columns), unaligned
//! (`|`-separated), CSV (RFC 4180 quoting), HTML, Markdown (GitHub-flavoured
//! pipe tables) and expanded (`\x`, one field per line). The default `NULL`
//! representation is the empty string, exactly like psql's default
//! `\pset null`; set `null=NULL` to show something else.
//!
//! In aligned mode the border style controls the framing: `0` has no rules,
//! `1` has the header rule and column separators, and `2` draws a complete
//! box. A title, when set, is centred above the table.
//!
//! The row-count footer follows `footer` for aligned, unaligned, expanded and
//! Markdown output when tuples-only mode is off. CSV never includes the
//! footer. HTML uses psql's `<p>(N rows)<br />` footer form.

use std::fmt::Write as _;

use rusty_client::QueryResult;

use crate::pager::PagerMode;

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
    /// An HTML table.
    Html,
    /// A GitHub-flavoured Markdown pipe table.
    Markdown,
    /// One field per line, grouped by record (`\x`).
    Expanded,
}

impl OutputFormat {
    /// Parses a `\pset format` value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "aligned" => Some(Self::Aligned),
            "unaligned" => Some(Self::Unaligned),
            "csv" => Some(Self::Csv),
            "html" => Some(Self::Html),
            "markdown" | "md" => Some(Self::Markdown),
            "expanded" => Some(Self::Expanded),
            _ => None,
        }
    }

    /// The name used by `\pset`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Aligned => "aligned",
            Self::Unaligned => "unaligned",
            Self::Csv => "csv",
            Self::Html => "html",
            Self::Markdown => "markdown",
            Self::Expanded => "expanded",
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
    /// When output is sent through a pager.
    pub pager: PagerMode,
    /// Text used for SQL `NULL`.
    pub null: String,
    /// Whether the row-count footer is shown.
    pub footer: bool,
    /// Aligned-mode border style: `0`, `1` or `2`.
    pub border: i32,
    /// Optional title printed above a table.
    pub title: Option<String>,
    /// Field separator for unaligned output; `None` means `|`.
    pub field_separator: Option<String>,
    /// Record separator for unaligned output; `None` means a newline.
    pub record_separator: Option<String>,
}

impl Default for PrintSettings {
    fn default() -> Self {
        Self {
            format: OutputFormat::Aligned,
            tuples_only: false,
            quiet: false,
            pager: PagerMode::Off,
            null: String::new(),
            footer: true,
            border: 1,
            title: None,
            field_separator: None,
            record_separator: None,
        }
    }
}

impl PrintSettings {
    /// Applies a `-P key=value` or `\pset key value` setting.
    ///
    /// Recognised keys are `pager`, `format`, `null`, `footer`, `border`,
    /// `title`, `tuples_only` and `expanded`. Boolean values accept
    /// `on`/`off`, `true`/`false`, `yes`/`no` and `1`/`0`.
    ///
    /// # Errors
    ///
    /// Returns a message for an unknown key, an unknown format name or an
    /// invalid boolean or border.
    pub fn apply(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "pager" => self.pager = PagerMode::parse(value)?,
            "format" => {
                self.format = OutputFormat::parse(value)
                    .ok_or_else(|| format!("unknown output format \"{value}\""))?;
            }
            "null" => self.null = value.to_owned(),
            "footer" => self.footer = parse_bool(value)?,
            "border" => {
                self.border = value
                    .parse()
                    .map_err(|_| format!("invalid border value \"{value}\""))?;
            }
            "title" => {
                self.title = if value.is_empty() {
                    None
                } else {
                    Some(value.to_owned())
                };
            }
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

    /// Returns the current value of a `\pset` setting.
    ///
    /// # Errors
    ///
    /// Returns a message for an unknown key.
    pub fn get(&self, key: &str) -> Result<String, String> {
        match key {
            "pager" => Ok(self.pager.name().to_owned()),
            "format" => Ok(self.format.name().to_owned()),
            "null" => Ok(self.null.clone()),
            "footer" => Ok(if self.footer { "on" } else { "off" }.to_owned()),
            "border" => Ok(self.border.to_string()),
            "title" => Ok(self.title.clone().unwrap_or_default()),
            "tuples_only" | "t" => Ok(if self.tuples_only { "on" } else { "off" }.to_owned()),
            "expanded" | "x" => Ok(if self.format == OutputFormat::Expanded {
                "on"
            } else {
                "off"
            }
            .to_owned()),
            other => Err(format!("unknown pset option \"{other}\"")),
        }
    }

    /// A multi-line summary used by `\pset` with no arguments.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "Output format is {}.", self.format.name());
        let _ = writeln!(out, "Border style is {}.", self.border);
        let _ = writeln!(
            out,
            "Tuples only is {}.",
            if self.tuples_only { "on" } else { "off" }
        );
        let _ = writeln!(out, "Null display is \"{}\".", self.null);
        let _ = writeln!(
            out,
            "Title is {}.",
            self.title.as_deref().unwrap_or("unset")
        );
        let _ = writeln!(out, "Pager is {}.", self.pager.name());
        out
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
        OutputFormat::Html => render_html(result, &headers, &rows, settings),
        OutputFormat::Markdown => render_markdown(&headers, &rows, settings),
        OutputFormat::Expanded => render_expanded(&headers, &rows, settings),
    }
}

/// Formats an elapsed time the way psql's `\timing` does.
#[must_use]
pub fn format_timing(elapsed: std::time::Duration) -> String {
    format!("Time: {:.3} ms", elapsed.as_secs_f64() * 1000.0)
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

    let border = settings.border.clamp(0, 2);
    let numeric: Vec<bool> = result
        .columns
        .iter()
        .map(|column| is_numeric_oid(column.type_oid))
        .collect();
    let mut body = String::new();

    if border == 0 {
        if !settings.tuples_only {
            body.push_str(&aligned_line(headers, &widths, &numeric, true, " ", None));
        }
        for row in rows {
            body.push_str(&aligned_line(row, &widths, &numeric, false, " ", None));
        }
    } else {
        if border == 2 {
            body.push_str(&box_rule(&widths));
        }
        if !settings.tuples_only {
            body.push_str(&aligned_line(
                headers,
                &widths,
                &numeric,
                true,
                "|",
                Some(if border == 2 { '|' } else { ' ' }),
            ));
            if border == 2 {
                body.push_str(&box_rule(&widths));
            } else {
                for (index, width) in widths.iter().enumerate() {
                    body.push_str(&"-".repeat(width + 2));
                    if index + 1 < widths.len() {
                        body.push('+');
                    }
                }
                body.push('\n');
            }
        }
        for row in rows {
            body.push_str(&aligned_line(
                row,
                &widths,
                &numeric,
                false,
                "|",
                Some(if border == 2 { '|' } else { ' ' }),
            ));
        }
        if border == 2 {
            body.push_str(&box_rule(&widths));
        }
    }

    let mut out = String::new();
    if let Some(title) = &settings.title {
        let width = body
            .lines()
            .map(display_width)
            .max()
            .unwrap_or_else(|| display_width(title));
        let _ = writeln!(out, "{}", center(title, width));
    }
    out.push_str(&body);
    push_footer(&mut out, result.row_count(), settings);
    out
}

/// Renders one aligned row.
///
/// `edge` is the character placed before the first and after the last cell;
/// `None` means no outer padding.
fn aligned_line(
    cells: &[String],
    widths: &[usize],
    numeric: &[bool],
    header: bool,
    separator: &str,
    edge: Option<char>,
) -> String {
    let mut line = String::new();
    if edge == Some('|') {
        line.push('|');
    }
    let last = cells.len().saturating_sub(1);
    for (index, cell) in cells.iter().enumerate() {
        let right_aligned = numeric.get(index).copied().unwrap_or(false);
        let padded = if header {
            center(cell, widths[index])
        } else if right_aligned {
            pad_left(cell, widths[index])
        } else {
            pad_right(cell, widths[index])
        };
        if index > 0 {
            line.push_str(separator);
        }
        let is_last = index == last;
        match edge {
            Some('|') => {
                let _ = write!(line, " {padded} ");
            }
            // The final data column is not padded: psql leaves no trailing
            // blanks, but keeps numeric values right-aligned.
            Some(_) if is_last && !header => {
                line.push(' ');
                if right_aligned {
                    line.push_str(&pad_left(cell, widths[index]));
                } else {
                    line.push_str(cell);
                }
            }
            Some(_) => {
                let _ = write!(line, " {padded} ");
            }
            None if is_last && !header => {
                if right_aligned {
                    line.push_str(&pad_left(cell, widths[index]));
                } else {
                    line.push_str(cell);
                }
            }
            None => line.push_str(&padded),
        }
    }
    if edge == Some('|') {
        line.push('|');
    }
    line.push('\n');
    line
}

fn box_rule(widths: &[usize]) -> String {
    let mut line = String::new();
    line.push('+');
    for width in widths {
        line.push_str(&"-".repeat(width + 2));
        line.push('+');
    }
    line.push('\n');
    line
}

fn render_unaligned(headers: &[String], rows: &[Vec<String>], settings: &PrintSettings) -> String {
    let field = settings.field_separator.as_deref().unwrap_or("|");
    let record = settings.record_separator.as_deref().unwrap_or("\n");
    let mut out = String::new();
    if let Some(title) = &settings.title {
        let _ = writeln!(out, "{title}");
    }
    if !settings.tuples_only {
        out.push_str(&headers.join(field));
        out.push_str(record);
    }
    for row in rows {
        out.push_str(&row.join(field));
        out.push_str(record);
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

fn render_html(
    result: &QueryResult,
    headers: &[String],
    rows: &[Vec<String>],
    settings: &PrintSettings,
) -> String {
    let numeric: Vec<bool> = result
        .columns
        .iter()
        .map(|column| is_numeric_oid(column.type_oid))
        .collect();
    let border = settings.border.clamp(0, 2);
    let mut out = format!("<table border=\"{border}\">\n");
    if let Some(title) = &settings.title {
        let _ = writeln!(out, "  <caption>{}</caption>", html_escape(title));
    }
    if !settings.tuples_only {
        out.push_str("  <tr>\n");
        for header in headers {
            let _ = writeln!(out, "    <th align=\"center\">{}</th>", html_escape(header));
        }
        out.push_str("  </tr>\n");
    }
    for row in rows {
        out.push_str("  <tr valign=\"top\">\n");
        for (index, value) in row.iter().enumerate() {
            let align = if numeric.get(index).copied().unwrap_or(false) {
                "right"
            } else {
                "left"
            };
            let escaped = html_escape(value);
            let cell = if escaped.is_empty() {
                "&nbsp; ".to_owned()
            } else {
                escaped
            };
            let _ = writeln!(out, "    <td align=\"{align}\">{cell}</td>");
        }
        out.push_str("  </tr>\n");
    }
    out.push_str("</table>\n");
    if settings.footer && !settings.tuples_only {
        let plural = if rows.len() == 1 { "" } else { "s" };
        let _ = writeln!(out, "<p>({} row{plural})<br />", rows.len());
        out.push_str("</p>\n");
    }
    out
}

fn render_markdown(headers: &[String], rows: &[Vec<String>], settings: &PrintSettings) -> String {
    let mut out = String::new();
    if let Some(title) = &settings.title {
        let _ = writeln!(out, "### {title}");
    }
    if !settings.tuples_only {
        out.push('|');
        for header in headers {
            let _ = write!(out, " {} |", markdown_cell(header));
        }
        out.push('\n');
        out.push('|');
        for _ in headers {
            out.push_str(" --- |");
        }
        out.push('\n');
    }
    for row in rows {
        out.push('|');
        for value in row {
            let _ = write!(out, " {} |", markdown_cell(value));
        }
        out.push('\n');
    }
    push_footer(&mut out, rows.len(), settings);
    out
}

fn markdown_cell(text: &str) -> String {
    text.replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace('\n', "<br>")
        .replace('\r', "<br>")
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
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
    if let Some(title) = &settings.title {
        let _ = writeln!(out, "{title}");
    }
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
            " name  | n  \n-------+----\n alice |  1\n bob   | 22\n(2 rows)\n"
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
        assert_eq!(text, " x \n---\n \n(1 row)\n");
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
    fn border_zero_has_no_rules() {
        let result = result(
            vec![column("a", 25), column("b", 25)],
            &[&[Some("1"), Some("22")]],
        );
        let mut options = settings(OutputFormat::Aligned);
        options.border = 0;
        assert_eq!(render(&result, &options), "a b \n1 22\n(1 row)\n");
    }

    #[test]
    fn border_two_draws_a_box() {
        let result = result(
            vec![column("a", 25), column("b", 25)],
            &[&[Some("1"), Some("22")]],
        );
        let mut options = settings(OutputFormat::Aligned);
        options.border = 2;
        assert_eq!(
            render(&result, &options),
            "+---+----+\n| a | b  |\n+---+----+\n| 1 | 22 |\n+---+----+\n(1 row)\n"
        );
    }

    #[test]
    fn title_is_centred_above_the_table() {
        let result = result(vec![column("abcde", 25)], &[&[Some("1")]]);
        let mut options = settings(OutputFormat::Aligned);
        options.title = Some("T".to_owned());
        let text = render(&result, &options);
        assert!(text.starts_with("   T   \n abcde \n"), "{text}");
    }

    #[test]
    fn html_output_is_a_table() {
        let result = result(
            vec![column("a", 25), column("b", 23)],
            &[&[Some("<x>"), Some("1")]],
        );
        assert_eq!(
            render(&result, &settings(OutputFormat::Html)),
            "<table border=\"1\">\n  <tr>\n    <th align=\"center\">a</th>\n    \
             <th align=\"center\">b</th>\n  </tr>\n  <tr valign=\"top\">\n    \
             <td align=\"left\">&lt;x&gt;</td>\n    <td align=\"right\">1</td>\n  \
             </tr>\n</table>\n<p>(1 row)<br />\n</p>\n"
        );
    }

    #[test]
    fn html_title_and_tuples_only() {
        let result = result(vec![column("a", 25)], &[&[Some("&")]]);
        let mut options = settings(OutputFormat::Html);
        options.title = Some("T".to_owned());
        options.tuples_only = true;
        assert_eq!(
            render(&result, &options),
            "<table border=\"1\">\n  <caption>T</caption>\n  <tr valign=\"top\">\n    <td align=\"left\">&amp;</td>\n  </tr>\n</table>\n"
        );
    }

    #[test]
    fn html_empty_cells_use_psql_placeholder() {
        let result = result(vec![column("a", 25)], &[&[None]]);
        assert_eq!(
            render(&result, &settings(OutputFormat::Html)),
            "<table border=\"1\">\n  <tr>\n    <th align=\"center\">a</th>\n  </tr>\n  \
             <tr valign=\"top\">\n    <td align=\"left\">&nbsp; </td>\n  </tr>\n</table>\n\
             <p>(1 row)<br />\n</p>\n"
        );
    }

    #[test]
    fn markdown_output_is_a_pipe_table() {
        let result = result(
            vec![column("a", 25), column("n", 23)],
            &[&[Some("x|y"), Some("1")], &[Some("line\nbreak"), Some("2")]],
        );
        assert_eq!(
            render(&result, &settings(OutputFormat::Markdown)),
            "| a | n |\n| --- | --- |\n| x\\|y | 1 |\n| line<br>break | 2 |\n(2 rows)\n"
        );
    }

    #[test]
    fn markdown_respects_title_tuples_only_and_footer() {
        let result = result(vec![column("a", 25)], &[&[Some("x")]]);
        let mut options = settings(OutputFormat::Markdown);
        options.title = Some("T".to_owned());
        options.tuples_only = true;
        assert_eq!(render(&result, &options), "### T\n| x |\n");
        let mut options = settings(OutputFormat::Markdown);
        options.footer = false;
        assert_eq!(
            render(&result, &options),
            "| a |\n| --- |\n| x |\n"
        );
    }

    #[test]
    fn unaligned_separators_are_configurable() {
        let result = result(
            vec![column("a", 25), column("b", 25)],
            &[&[Some("x"), Some("y")]],
        );
        let mut options = settings(OutputFormat::Unaligned);
        options.field_separator = Some("\0".to_owned());
        options.record_separator = Some("\0".to_owned());
        assert_eq!(render(&result, &options), "a\0b\0x\0y\0(1 row)\n");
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
        assert_eq!(options.pager, PagerMode::Off);
        options.apply("format", "csv").unwrap();
        assert_eq!(options.format, OutputFormat::Csv);
        options.apply("null", "NULL").unwrap();
        assert_eq!(options.null, "NULL");
        options.apply("footer", "off").unwrap();
        assert!(!options.footer);
        options.apply("border", "2").unwrap();
        assert_eq!(options.border, 2);
        options.apply("title", "hello").unwrap();
        assert_eq!(options.title.as_deref(), Some("hello"));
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
        assert!(options.apply("border", "wide").is_err());
    }

    #[test]
    fn get_and_summary_report_settings() {
        let mut options = PrintSettings::default();
        options.apply("format", "unaligned").unwrap();
        options.apply("border", "0").unwrap();
        options.apply("null", "NULL").unwrap();
        assert_eq!(options.get("format").unwrap(), "unaligned");
        assert_eq!(options.get("border").unwrap(), "0");
        assert_eq!(options.get("null").unwrap(), "NULL");
        assert!(options.get("nope").is_err());
        let summary = options.summary();
        assert!(summary.contains("Output format is unaligned."));
        assert!(summary.contains("Border style is 0."));
        assert!(summary.contains("Null display is \"NULL\"."));
    }

    #[test]
    fn timing_line_has_three_decimals() {
        assert_eq!(
            format_timing(std::time::Duration::from_micros(1234)),
            "Time: 1.234 ms"
        );
        assert_eq!(
            format_timing(std::time::Duration::from_millis(20)),
            "Time: 20.000 ms"
        );
    }
}
