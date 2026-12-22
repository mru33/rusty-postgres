//! Best-effort history file support.
//!
//! Interactive input lines are appended to `~/.psql_history`. The file is
//! never read back: this terminal has no line editing, so there is no history
//! recall with the arrow keys.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Returns `~/.psql_history` from the first of `HOME` and `USERPROFILE` that
/// `env` reports.
#[must_use]
pub fn default_history_path<F>(env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    env("HOME")
        .or_else(|| env("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(|home| Path::new(&home).join(".psql_history"))
}

/// Appends one line to the history file, creating it if needed.
///
/// Blank lines are ignored. The line's own line terminators are removed
/// first.
///
/// # Errors
///
/// Returns the underlying I/O error when the file cannot be opened or written.
pub fn append_history(path: &Path, line: &str) -> io::Result<()> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.trim().is_empty() {
        return Ok(());
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rusty_psql_{}_{}.hist", std::process::id(), name))
    }

    #[test]
    fn history_path_prefers_home() {
        let env = |name: &str| match name {
            "HOME" => Some("/home/alice".to_owned()),
            "USERPROFILE" => Some("C:/Users/alice".to_owned()),
            _ => None,
        };
        assert_eq!(
            default_history_path(env),
            Some(PathBuf::from("/home/alice/.psql_history"))
        );
    }

    #[test]
    fn history_path_falls_back_to_userprofile() {
        let env = |name: &str| match name {
            "USERPROFILE" => Some("C:/Users/alice".to_owned()),
            _ => None,
        };
        assert_eq!(
            default_history_path(env),
            Some(PathBuf::from("C:/Users/alice/.psql_history"))
        );
    }

    #[test]
    fn history_path_is_none_without_home() {
        assert_eq!(default_history_path(|_| None), None);
    }

    #[test]
    fn appends_lines_and_skips_blanks() {
        let path = temp_path("append");
        let _ = fs::remove_file(&path);
        append_history(&path, "SELECT 1;\n").unwrap();
        append_history(&path, "   \n").unwrap();
        append_history(&path, "SELECT 2;").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "SELECT 1;\nSELECT 2;\n");
        fs::remove_file(&path).unwrap();
    }
}
