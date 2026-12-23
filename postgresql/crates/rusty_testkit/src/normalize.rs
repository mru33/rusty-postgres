//! Output normalization shared by both servers in a differential run.
//!
//! The same pipeline is applied to our server's output and to stock
//! PostgreSQL's output (and to the checked-in expected files), so that
//! inherently unstable text such as timings and temporary schema names does
//! not produce spurious diffs.
//!
//! Rules, applied line by line after CRLF normalization:
//!
//! * lines starting with `LOCATION: ` are dropped;
//! * `pg_temp_<digits>` becomes `pg_temp_N`;
//! * configured absolute paths (corpus, expected, actual, root, ...) are
//!   replaced with placeholders such as `<CORPUS>`;
//! * `Time: ...`, `Planning Time: ...` and `Execution Time: ...` values become
//!   `Time: <TIME>`, `Planning Time: <TIME>`, `Execution Time: <TIME>`;
//! * `duration: <number> ms` becomes `duration: <TIME> ms`;
//! * `actual time=<a>..<b>` becomes `actual time=<TIME>..<TIME>`;
//! * server and client version banners (`PostgreSQL 18.7 (...) on ...`,
//!   `psql (18.7 ...)`) become `PostgreSQL <VERSION>` / `psql (<VERSION>)`;
//! * trailing whitespace is preserved (psql aligns columns with it).
//!
//! Normalized output always ends with a single newline unless it is empty.

/// Placeholder substituted for timing values.
pub const TIME_PLACEHOLDER: &str = "<TIME>";
/// Placeholder substituted for server/client version strings.
pub const VERSION_PLACEHOLDER: &str = "<VERSION>";

/// A normalization pipeline with a configurable set of path replacements.
///
/// Path mappings are matched longest-first, so mapping the corpus directory
/// before the workspace root works regardless of insertion order.
#[derive(Debug, Clone, Default)]
pub struct Normalizer {
    paths: Vec<(String, String)>,
}

impl Normalizer {
    /// Create a normalizer with no path mappings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a path mapping, returning the normalizer for chaining.
    pub fn with_path(mut self, path: impl Into<String>, placeholder: impl Into<String>) -> Self {
        self.add_path(path, placeholder);
        self
    }

    /// Add a path mapping.
    ///
    /// Empty paths are ignored. Re-adding the same path replaces nothing but
    /// is harmless; duplicates are collapsed.
    pub fn add_path(&mut self, path: impl Into<String>, placeholder: impl Into<String>) {
        let path = path.into();
        if path.is_empty() {
            return;
        }
        self.paths.push((path, placeholder.into()));
        self.paths
            .sort_by_key(|entry| std::cmp::Reverse(entry.0.len()));
        self.paths.dedup_by(|a, b| a.0 == b.0);
    }

    /// Normalize `input` using this pipeline.
    pub fn normalize(&self, input: &str) -> String {
        normalize_with_paths(input, &self.paths)
    }
}

/// Normalize `input` without any path mappings.
pub fn normalize(input: &str) -> String {
    normalize_with_paths(input, &[])
}

fn normalize_with_paths(input: &str, paths: &[(String, String)]) -> String {
    let unified = input.replace("\r\n", "\n");
    let mut lines: Vec<String> = Vec::new();
    for line in unified.lines() {
        if let Some(line) = normalize_line(line, paths) {
            lines.push(line);
        }
    }
    if lines.is_empty() {
        String::new()
    } else {
        let mut out = lines.join("\n");
        out.push('\n');
        out
    }
}

fn normalize_line(line: &str, paths: &[(String, String)]) -> Option<String> {
    if line.starts_with("LOCATION: ") {
        return None;
    }
    let mut line = line.to_string();
    for (from, to) in paths {
        if line.contains(from.as_str()) {
            line = line.replace(from.as_str(), to.as_str());
        }
    }
    let line = replace_pg_temp(&line);
    let line = replace_timings(&line);
    let line = replace_version(&line);
    Some(line)
}

fn replace_pg_temp(input: &str) -> String {
    const NEEDLE: &str = "pg_temp_";
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(NEEDLE) {
        let after = pos + NEEDLE.len();
        out.push_str(&rest[..after]);
        let digits = rest[after..]
            .chars()
            .take_while(char::is_ascii_digit)
            .count();
        if digits > 0 {
            out.push('N');
        }
        rest = &rest[after + digits..];
    }
    out.push_str(rest);
    out
}

fn replace_timings(line: &str) -> String {
    let mut line = line.to_string();
    for prefix in ["Planning Time: ", "Execution Time: ", "Time: "] {
        if line.starts_with(prefix) {
            line = format!("{prefix}{TIME_PLACEHOLDER}");
            break;
        }
    }
    let line = replace_number_after(&line, "duration: ");
    replace_actual_time(&line)
}

/// Replace the version in `PostgreSQL ...` and `psql (...)` banners.
fn replace_version(line: &str) -> String {
    if let Some(rest) = line.strip_prefix("PostgreSQL ") {
        if rest.starts_with(|c: char| c.is_ascii_digit()) {
            if let Some(index) = rest.find(" on ") {
                return format!("PostgreSQL {VERSION_PLACEHOLDER}{}", &rest[index..]);
            }
            let end = rest.find(' ').unwrap_or(rest.len());
            return format!("PostgreSQL {VERSION_PLACEHOLDER}{}", &rest[end..]);
        }
        return line.to_string();
    }
    if let Some(rest) = line.strip_prefix("psql (") {
        if rest.starts_with(|c: char| c.is_ascii_digit()) {
            return format!("psql ({VERSION_PLACEHOLDER})");
        }
    }
    line.to_string()
}

/// Parse a non-negative decimal number: digits, optionally followed by one
/// `.` and more digits. Stops before `..` so `actual time=1..2` works.
fn split_number(input: &str) -> Option<(&str, &str)> {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    Some((&input[..i], &input[i..]))
}

fn replace_number_after(input: &str, needle: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(needle) {
        let end = pos + needle.len();
        out.push_str(&rest[..end]);
        let after = &rest[end..];
        match split_number(after) {
            Some((_, tail)) => {
                out.push_str(TIME_PLACEHOLDER);
                rest = tail;
            }
            None => {
                out.push_str(after);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

fn replace_actual_time(input: &str) -> String {
    const NEEDLE: &str = "actual time=";
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(NEEDLE) {
        let end = pos + NEEDLE.len();
        out.push_str(&rest[..end]);
        let after = &rest[end..];
        let Some((_, tail)) = split_number(after) else {
            out.push_str(after);
            return out;
        };
        let Some(second) = tail.strip_prefix("..") else {
            out.push_str(after);
            return out;
        };
        let Some((_, tail)) = split_number(second) else {
            out.push_str(after);
            return out;
        };
        out.push_str(TIME_PLACEHOLDER);
        out.push_str("..");
        out.push_str(TIME_PLACEHOLDER);
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_location_lines() {
        let input = "ERROR: boom\nLOCATION: exec.c:123\nDETAIL: nope\n";
        assert_eq!(normalize(input), "ERROR: boom\nDETAIL: nope\n");
    }

    #[test]
    fn replaces_temp_schema_names() {
        let input = "schema pg_temp_3 and pg_temp_42 but not pg_temp_x\n";
        assert_eq!(
            normalize(input),
            "schema pg_temp_N and pg_temp_N but not pg_temp_x\n"
        );
    }

    #[test]
    fn replaces_configured_paths_longest_first() {
        let mut n = Normalizer::new();
        n.add_path("/home/user", "<ROOT>");
        n.add_path("/home/user/project/corpus", "<CORPUS>");
        let input = "open /home/user/project/corpus/a.sql failed under /home/user\n";
        assert_eq!(
            n.normalize(input),
            "open <CORPUS>/a.sql failed under <ROOT>\n"
        );
    }

    #[test]
    fn replaces_plain_time() {
        assert_eq!(normalize("Time: 12.345 ms\n"), "Time: <TIME>\n");
    }

    #[test]
    fn replaces_planning_and_execution_time() {
        let input = "Planning Time: 0.011 ms\nExecution Time: 9.9 ms\n";
        assert_eq!(
            normalize(input),
            "Planning Time: <TIME>\nExecution Time: <TIME>\n"
        );
    }

    #[test]
    fn replaces_duration() {
        let input = "duration: 123 ms\nduration: 0.5 ms\n";
        assert_eq!(
            normalize(input),
            "duration: <TIME> ms\nduration: <TIME> ms\n"
        );
    }

    #[test]
    fn replaces_actual_time() {
        let input = "Seq Scan (actual time=0.012..0.345 rows=10 loops=1)\n";
        assert_eq!(
            normalize(input),
            "Seq Scan (actual time=<TIME>..<TIME> rows=10 loops=1)\n"
        );
    }

    #[test]
    fn replaces_version_banners() {
        assert_eq!(
            normalize("PostgreSQL 18.7 (Debian 18.7-1) on x86_64-pc-linux-gnu, compiled by gcc\n"),
            "PostgreSQL <VERSION> on x86_64-pc-linux-gnu, compiled by gcc\n"
        );
        assert_eq!(
            normalize("psql (18.7 (Debian 18.7-1))\n"),
            "psql (<VERSION>)\n"
        );
        assert_eq!(
            normalize("PostgreSQL is a database\n"),
            "PostgreSQL is a database\n"
        );
    }

    #[test]
    fn preserves_trailing_whitespace() {
        assert_eq!(normalize("a  \nb\t\n"), "a  \nb\t\n");
    }

    #[test]
    fn normalizes_crlf() {
        assert_eq!(normalize("a\r\nb\r\n"), "a\nb\n");
    }

    #[test]
    fn applies_every_rule_in_order() {
        let mut n = Normalizer::new();
        n.add_path("/tmp/root", "<ROOT>");
        let input = concat!(
            "LOCATION: file.c:1\r\n",
            "SET search_path = pg_temp_7, public;   \r\n",
            "Time: 3.14 ms\r\n",
            "duration: 7 ms\r\n",
            "actual time=1.0..2.0 rows=0 loops=0\r\n",
            "path /tmp/root/expected/x.out\r\n",
        );
        assert_eq!(
            n.normalize(input),
            concat!(
                "SET search_path = pg_temp_N, public;   \n",
                "Time: <TIME>\n",
                "duration: <TIME> ms\n",
                "actual time=<TIME>..<TIME> rows=0 loops=0\n",
                "path <ROOT>/expected/x.out\n",
            )
        );
    }

    #[test]
    fn empty_input_stays_empty() {
        assert_eq!(normalize(""), "");
        assert_eq!(normalize("\n\n"), "\n\n");
    }

    #[test]
    fn missing_final_newline_is_added() {
        assert_eq!(normalize("a\nb"), "a\nb\n");
    }

    #[test]
    fn preserves_blank_lines_between_content() {
        assert_eq!(normalize("a\n\nb\n"), "a\n\nb\n");
    }
}
