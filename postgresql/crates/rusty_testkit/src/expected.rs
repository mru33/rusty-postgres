//! Expected-file resolution for `pg_regress` corpora.
//!
//! Upstream keeps expected output in `expected/<test>.out`, optionally
//! redirecting a test to a platform-specific file through `resultmap`:
//!
//! ```text
//! float4:out:.*-.*-cygwin.*=float4-misrounded-input.out
//! ```
//!
//! The middle field is a file type (`out`, `sql`, ...), the pattern is a
//! limited regular expression matched against the platform triplet (implicit
//! `^`, supporting only `.` and `.*` as metacharacters, exactly like
//! `pg_regress`), and the last field is the replacement file name.
//!
//! In addition to resultmap entries, pg_regress accepts numbered alternatives
//! `<test>_0.out` ... `<test>_9.out`; those are considered as well.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// One `resultmap` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultmapEntry {
    /// Test name the entry applies to.
    pub test: String,
    /// File type, normally `out`.
    pub file_type: String,
    /// Platform pattern.
    pub pattern: String,
    /// Replacement file name, relative to the expected directory.
    pub substitute: String,
}

/// Parse `resultmap` text.
///
/// Blank lines and `#` comments are ignored. Each remaining line must have the
/// form `test:type:pattern=substitute`.
pub fn parse_resultmap(text: &str) -> Result<Vec<ResultmapEntry>, ExpectedError> {
    let mut entries = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((test, rest)) = line.split_once(':') else {
            return Err(ExpectedError::new(
                line_number,
                format!("expected test:type:pattern=file, found: {line}"),
            ));
        };
        let Some((file_type, rest)) = rest.split_once(':') else {
            return Err(ExpectedError::new(
                line_number,
                format!("missing file type in: {line}"),
            ));
        };
        let Some((pattern, substitute)) = rest.split_once('=') else {
            return Err(ExpectedError::new(
                line_number,
                format!("missing `=` in: {line}"),
            ));
        };
        if test.is_empty() || file_type.is_empty() || pattern.is_empty() || substitute.is_empty() {
            return Err(ExpectedError::new(
                line_number,
                format!("empty field in: {line}"),
            ));
        }
        entries.push(ResultmapEntry {
            test: test.to_string(),
            file_type: file_type.to_string(),
            pattern: pattern.to_string(),
            substitute: substitute.to_string(),
        });
    }
    Ok(entries)
}

/// Match a platform string against a resultmap pattern.
///
/// This mirrors `pg_regress`'s `string_matches_pattern`: an implicit `^`, and
/// only `.` (any character) and `.*` (any sequence) are special.
pub fn platform_matches(platform: &str, pattern: &str) -> bool {
    matches_from(platform.as_bytes(), pattern.as_bytes())
}

fn matches_from(text: &[u8], pattern: &[u8]) -> bool {
    if text.is_empty() {
        let mut rest = pattern;
        while rest.starts_with(b".*") {
            rest = &rest[2..];
        }
        return rest.is_empty();
    }
    if pattern.is_empty() {
        return true;
    }
    if pattern.starts_with(b".*") {
        let rest = &pattern[2..];
        if rest.is_empty() {
            return true;
        }
        for start in 0..=text.len() {
            if matches_from(&text[start..], rest) {
                return true;
            }
        }
        return false;
    }
    if pattern[0] == b'.' || pattern[0] == text[0] {
        return matches_from(&text[1..], &pattern[1..]);
    }
    false
}

/// Resolves expected files for tests, honoring resultmap and numbered
/// alternatives.
#[derive(Debug, Clone)]
pub struct ExpectedResolver {
    expected_dir: PathBuf,
    platform: String,
    entries: Vec<ResultmapEntry>,
}

impl ExpectedResolver {
    /// Create a resolver for `expected_dir` on `platform`.
    pub fn new(expected_dir: impl Into<PathBuf>, platform: impl Into<String>) -> Self {
        Self {
            expected_dir: expected_dir.into(),
            platform: platform.into(),
            entries: Vec::new(),
        }
    }

    /// Install parsed resultmap entries.
    pub fn with_entries(mut self, entries: Vec<ResultmapEntry>) -> Self {
        self.entries = entries;
        self
    }

    /// Install resultmap entries from text.
    pub fn with_resultmap(mut self, text: &str) -> Result<Self, ExpectedError> {
        self.entries = parse_resultmap(text)?;
        Ok(self)
    }

    /// Read `<inputdir>/resultmap` when it exists.
    pub fn load_from_inputdir(mut self, inputdir: &Path) -> std::io::Result<Self> {
        let path = inputdir.join("resultmap");
        match fs::read_to_string(&path) {
            Ok(text) => {
                self.entries = parse_resultmap(&text)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                Ok(self)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(self),
            Err(error) => Err(error),
        }
    }

    /// The expected directory.
    pub fn expected_dir(&self) -> &Path {
        &self.expected_dir
    }

    /// The platform used for resultmap matching.
    pub fn platform(&self) -> &str {
        &self.platform
    }

    /// Last matching resultmap substitute for `test` and `file_type`.
    ///
    /// Later entries win, matching pg_regress.
    pub fn substitute(&self, test: &str, file_type: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|entry| {
                entry.test == test
                    && entry.file_type == file_type
                    && platform_matches(&self.platform, &entry.pattern)
            })
            .map(|entry| entry.substitute.as_str())
    }

    /// Candidate expected files for `test`, in preference order.
    ///
    /// The primary (resultmap-mapped or default) file comes first, then the
    /// canonical file, then existing numbered alternatives. When nothing
    /// exists the primary path is still returned so the caller can report it.
    pub fn candidates(&self, test: &str) -> Vec<PathBuf> {
        let canonical = self.expected_dir.join(format!("{test}.out"));
        let primary = match self.substitute(test, "out") {
            Some(substitute) => self.expected_dir.join(substitute),
            None => canonical.clone(),
        };
        let mut candidates = vec![primary.clone()];
        if primary != canonical {
            candidates.push(canonical.clone());
        }
        for base in [&primary, &canonical] {
            for index in 0..=9 {
                if let Some(alternative) = alternative_name(base, index) {
                    if alternative.exists() && !candidates.contains(&alternative) {
                        candidates.push(alternative);
                    }
                }
            }
        }
        if candidates.iter().any(|path| path.exists()) {
            candidates.retain(|path| path.exists());
        } else {
            candidates.truncate(1);
        }
        candidates
    }
}

fn alternative_name(path: &Path, index: u32) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_string_lossy();
    let extension = path.extension()?.to_string_lossy();
    Some(path.with_file_name(format!("{stem}_{index}.{extension}")))
}

/// A malformed `resultmap` entry, with its 1-based line number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedError {
    /// 1-based line number.
    pub line: usize,
    /// Human-readable description.
    pub message: String,
}

impl ExpectedError {
    fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for ExpectedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "resultmap line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ExpectedError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn parses_resultmap_entries() {
        let entries =
            parse_resultmap("# comment\n\nfloat4:out:.*-.*-cygwin.*=float4-misrounded-input.out\n")
                .expect("parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].test, "float4");
        assert_eq!(entries[0].file_type, "out");
        assert_eq!(entries[0].substitute, "float4-misrounded-input.out");
    }

    #[test]
    fn rejects_malformed_resultmap() {
        let error = parse_resultmap("nonsense\n").expect_err("invalid");
        assert_eq!(error.line, 1);
        assert!(error.to_string().contains("resultmap line 1"));
    }

    #[test]
    fn limited_pattern_matching() {
        assert!(platform_matches("x86_64-pc-linux-gnu", ".*-.*-linux.*"));
        assert!(platform_matches("x86_64-pc-cygwin", ".*-.*-cygwin.*"));
        assert!(!platform_matches("x86_64-pc-linux-gnu", ".*-.*-cygwin.*"));
        assert!(platform_matches("abc", "a.c"));
        assert!(!platform_matches("abc", "a.d"));
        assert!(platform_matches("abc", ".*"));
    }

    #[test]
    fn last_matching_resultmap_entry_wins() {
        let resolver = ExpectedResolver::new("/expected", "x86_64-pc-linux-gnu")
            .with_resultmap("t:out:.*=first.out\nt:out:.*-linux.*=second.out\nt:out:.*=third.out\n")
            .expect("resultmap");
        assert_eq!(resolver.substitute("t", "out"), Some("third.out"));
    }

    #[test]
    fn non_matching_resultmap_entry_is_ignored() {
        let resolver = ExpectedResolver::new("/expected", "x86_64-pc-linux-gnu")
            .with_resultmap("t:out:.*-cygwin.*=alt.out\n")
            .expect("resultmap");
        assert_eq!(resolver.substitute("t", "out"), None);
    }

    #[test]
    fn file_type_is_part_of_the_key() {
        let resolver = ExpectedResolver::new("/expected", "linux")
            .with_resultmap("t:sql:.*=alt.sql\nt:out:.*=alt.out\n")
            .expect("resultmap");
        assert_eq!(resolver.substitute("t", "sql"), Some("alt.sql"));
        assert_eq!(resolver.substitute("t", "out"), Some("alt.out"));
    }

    #[test]
    fn candidate_resolution_prefers_resultmap_then_canonical() {
        let dir = temp_dir("candidates");
        fs::write(dir.join("t.out"), "canonical").expect("write");
        fs::write(dir.join("t_alt.out"), "alt").expect("write");
        fs::write(dir.join("t_0.out"), "zero").expect("write");
        let resolver = ExpectedResolver::new(&dir, "linux")
            .with_resultmap("t:out:.*=t_alt.out\n")
            .expect("resultmap");
        let candidates = resolver.candidates("t");
        assert_eq!(candidates[0], dir.join("t_alt.out"));
        assert!(candidates.contains(&dir.join("t.out")));
        assert!(candidates.contains(&dir.join("t_0.out")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_expected_file_still_returns_primary() {
        let resolver = ExpectedResolver::new("/nowhere", "linux");
        assert_eq!(
            resolver.candidates("absent"),
            vec![PathBuf::from("/nowhere/absent.out")]
        );
    }

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusty_testkit_expected_{label}_{}_{unique}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }
}
