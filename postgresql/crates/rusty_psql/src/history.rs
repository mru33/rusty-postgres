//! History file support.
//!
//! Interactive input is appended to `~/.psql_history` (or `PSQL_HISTORY`).
//! [`History`] reads the file at start-up, keeps at most a configured number
//! of entries and persists them when the session ends. There is no history
//! recall without the line editor, which uses the same entries.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Number of history entries kept when no other limit is configured.
pub const DEFAULT_HISTORY_MAX: usize = 500;

/// Returns the history path from `PSQL_HISTORY`, or `~/.psql_history` from
/// the first of `HOME` and `USERPROFILE` that `env` reports.
#[must_use]
pub fn default_history_path<F>(env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(path) = env("PSQL_HISTORY").filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(path));
    }
    env("HOME")
        .or_else(|| env("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(|home| Path::new(&home).join(".psql_history"))
}

/// In-memory history with a maximum length.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    entries: Vec<String>,
    max: usize,
}

impl History {
    /// Creates an empty history holding at most `max` entries.
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            entries: Vec::new(),
            max: max.max(1),
        }
    }

    /// Reads `path`, keeping the last `max` entries.
    ///
    /// A missing file is an empty history.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the file exists but cannot be read.
    pub fn load(path: &Path, max: usize) -> io::Result<Self> {
        let mut history = Self::new(max);
        match fs::read_to_string(path) {
            Ok(contents) => {
                let lines: Vec<String> = contents.lines().map(str::to_owned).collect();
                let start = lines.len().saturating_sub(history.max);
                history.entries = lines[start..].to_vec();
                Ok(history)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(history),
            Err(error) => Err(error),
        }
    }

    /// The stored entries, oldest first.
    #[must_use]
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Replaces the entries, applying the length limit.
    pub fn set_entries(&mut self, entries: Vec<String>) {
        self.entries = entries;
        self.trim();
    }

    /// The configured maximum.
    #[must_use]
    pub fn max(&self) -> usize {
        self.max
    }

    /// Appends one line, ignoring blanks and immediate duplicates.
    pub fn push(&mut self, line: &str) {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            return;
        }
        if self.entries.last().map(String::as_str) == Some(line) {
            return;
        }
        self.entries.push(line.to_owned());
        self.trim();
    }

    /// Writes all entries to `path`, replacing its contents.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the file cannot be opened or written.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        for entry in &self.entries {
            writeln!(file, "{entry}")?;
        }
        Ok(())
    }

    fn trim(&mut self) {
        if self.entries.len() > self.max {
            let excess = self.entries.len() - self.max;
            self.entries.drain(..excess);
        }
    }
}

/// Appends one line to a history file, creating it if needed.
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
    fn history_path_honours_psql_history() {
        let env = |name: &str| match name {
            "PSQL_HISTORY" => Some("/tmp/custom.hist".to_owned()),
            "HOME" => Some("/home/alice".to_owned()),
            _ => None,
        };
        assert_eq!(
            default_history_path(env),
            Some(PathBuf::from("/tmp/custom.hist"))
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

    #[test]
    fn history_round_trips_through_a_file() {
        let path = temp_path("roundtrip");
        let _ = fs::remove_file(&path);
        let mut history = History::new(10);
        history.push("SELECT 1;");
        history.push("SELECT 2;");
        history.save(&path).unwrap();

        let loaded = History::load(&path, 10).unwrap();
        assert_eq!(
            loaded.entries(),
            &["SELECT 1;".to_owned(), "SELECT 2;".to_owned()]
        );
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn history_respects_the_max_length() {
        let path = temp_path("max");
        let _ = fs::remove_file(&path);
        let mut history = History::new(2);
        history.push("one");
        history.push("two");
        history.push("three");
        assert_eq!(history.entries(), &["two".to_owned(), "three".to_owned()]);
        history.save(&path).unwrap();
        let loaded = History::load(&path, 2).unwrap();
        assert_eq!(loaded.entries(), &["two".to_owned(), "three".to_owned()]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn loading_keeps_only_the_last_entries() {
        let path = temp_path("loadmax");
        let _ = fs::remove_file(&path);
        fs::write(&path, "a\nb\nc\n").unwrap();
        let history = History::load(&path, 1).unwrap();
        assert_eq!(history.entries(), &["c".to_owned()]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pushing_skips_blank_and_duplicate_lines() {
        let mut history = History::new(10);
        history.push("a");
        history.push("a");
        history.push("  ");
        history.push("b\n");
        assert_eq!(history.entries(), &["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn missing_history_file_loads_empty() {
        let path = temp_path("missing");
        let _ = fs::remove_file(&path);
        let history = History::load(&path, 5).unwrap();
        assert!(history.entries().is_empty());
    }
}
