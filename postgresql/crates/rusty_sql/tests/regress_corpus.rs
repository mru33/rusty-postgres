//! Parse-only sweep over the upstream PostgreSQL regression SQL corpus.
//!
//! The corpus is not part of this repository. Point `RUSTY_REGRESS_SQL` at the
//! `src/test/regress/sql` directory (or check out the corpus at
//! `<repo>/tmp/postgres-src`) to run the sweep. When it is absent the test is a
//! no-op, so ordinary `cargo test` runs stay hermetic.
//!
//! `PARSE_PASS_RATCHET` records how many files parse cleanly today. It may only
//! be raised: a file that used to parse must keep parsing.

use std::path::{Path, PathBuf};

use rusty_sql::parse_sql;

/// Number of corpus files that must parse cleanly.
const PARSE_PASS_RATCHET: usize = 98;

fn corpus_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RUSTY_REGRESS_SQL") {
        let dir = PathBuf::from(dir);
        if dir.is_dir() {
            return Some(dir);
        }
    }
    let local = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tmp/postgres-src/src/test/regress/sql");
    local.is_dir().then_some(local)
}

/// psql meta-commands that may trail a SQL line. Everything from the command
/// to the end of the line is client input.
const TRAILING_META: &[&str] = &[
    "\\g",
    "\\gset",
    "\\gx",
    "\\gexec",
    "\\crosstabview",
    "\\watch",
    "\\bind",
    "\\sendpipeline",
    "\\flush",
];

/// Turns a `pg_regress` script into plain SQL by removing `psql` client
/// syntax: meta-command lines, trailing meta-commands, escaped semicolons and
/// variable references.
fn strip_meta_commands(sql: &str) -> String {
    let sql = sql.replace("\\;", ";");
    let mut out = String::with_capacity(sql.len());
    for line in sql.lines() {
        if line.trim_start().starts_with('\\') && line.trim() != "\\." {
            out.push('\n');
            continue;
        }
        let mut line = line;
        for meta in TRAILING_META {
            if let Some(index) = line.find(meta)
                && line[..index].ends_with(char::is_whitespace)
            {
                line = line[..index].trim_end();
                out.push_str(&substitute_variables(line));
                // A trailing meta-command terminates the query, so the
                // preceding SQL may omit its semicolon.
                if !line.ends_with(';') {
                    out.push(';');
                }
                out.push('\n');
                line = "";
                break;
            }
        }
        if line.is_empty() {
            continue;
        }
        out.push_str(&substitute_variables(line));
        out.push('\n');
    }
    out
}

/// Replaces `:name`, `:'name'` and `:"name"` psql variables with a placeholder,
/// leaving `::` casts and colons inside quoted strings alone.
fn substitute_variables(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut index = 0;
    let mut quote: Option<char> = None;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(open) = quote {
            out.push(ch);
            index += 1;
            if ch == open {
                if chars.get(index) == Some(&open) {
                    out.push(open);
                    index += 1;
                } else {
                    quote = None;
                }
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            out.push(ch);
            index += 1;
            continue;
        }
        if ch == ':'
            && chars.get(index + 1) != Some(&':')
            && (index == 0 || chars[index - 1] != ':')
        {
            match chars.get(index + 1) {
                Some(&('"' | '\'')) => {
                    let delimiter = chars[index + 1];
                    let mut end = index + 2;
                    while end < chars.len() && chars[end] != delimiter {
                        end += 1;
                    }
                    out.push_str(if delimiter == '\'' {
                        "'psql_var'"
                    } else {
                        "\"psql_var\""
                    });
                    index = (end + 1).min(chars.len());
                    continue;
                }
                Some(&next) if next.is_alphabetic() || next == '_' => {
                    let mut end = index + 1;
                    while end < chars.len() && (chars[end].is_alphanumeric() || chars[end] == '_') {
                        end += 1;
                    }
                    if index > 0 && chars[index - 1].is_ascii_digit() {
                        out.push('0');
                    } else {
                        out.push_str("psql_var");
                    }
                    index = end;
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
        index += 1;
    }
    out
}

#[test]
fn regress_corpus_parses() {
    let Some(dir) = corpus_dir() else {
        eprintln!("regress corpus not found; skipping parse sweep");
        return;
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("read corpus directory")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    files.sort();

    let mut passed = 0;
    let mut failures = Vec::new();
    for path in &files {
        let bytes = std::fs::read(path).expect("read corpus file");
        let sql = String::from_utf8_lossy(&bytes);
        let sql = strip_meta_commands(&sql);
        match parse_sql(&sql) {
            Ok(_) => passed += 1,
            Err(error) => failures.push((path, error)),
        }
    }

    for (path, error) in &failures {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let bytes = std::fs::read(path).expect("read corpus file");
        let sql = strip_meta_commands(&String::from_utf8_lossy(&bytes));
        let line_number = sql[..error.position.min(sql.len())].matches('\n').count() + 1;
        let line = sql.lines().nth(line_number - 1).unwrap_or("").trim();
        eprintln!("FAIL {name}:{line_number}: {error}  | {line}");
    }
    eprintln!("{passed}/{} files parse cleanly", files.len());
    assert!(
        passed >= PARSE_PASS_RATCHET,
        "parse pass count dropped: {passed} < {PARSE_PASS_RATCHET}"
    );
}
