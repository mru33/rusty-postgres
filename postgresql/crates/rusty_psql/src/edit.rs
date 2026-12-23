//! Editor invocation for `\e`.
//!
//! The editor comes from `PSQL_EDITOR`, then `EDITOR`, then `VISUAL`, and
//! finally defaults to `vi`. The file name is shell-quoted so paths with
//! spaces work.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// Returns a fresh temporary SQL file path for `\e`.
#[must_use]
pub fn temp_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "rusty_psql_edit_{}_{}.sql",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Chooses the editor command from the environment.
#[must_use]
pub fn editor_from<F>(env: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    ["PSQL_EDITOR", "EDITOR", "VISUAL"]
        .iter()
        .find_map(|name| env(name).filter(|value| !value.trim().is_empty()))
        .unwrap_or_else(|| "vi".to_owned())
}

/// Builds the shell command that opens `file`, optionally at `line`.
#[must_use]
pub fn editor_command<F>(env: F, file: &Path, line: Option<u32>) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let editor = editor_from(env);
    let file = shell_quote(&file.to_string_lossy());
    match line {
        Some(line) => format!("{editor} +{line} {file}"),
        None => format!("{editor} {file}"),
    }
}

/// Quotes one argument for the platform shell.
#[must_use]
pub fn shell_quote(value: &str) -> String {
    if cfg!(windows) {
        format!("\"{}\"", value.replace('"', "\\\""))
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_precedence() {
        let env = |name: &str| match name {
            "PSQL_EDITOR" => Some("nano".to_owned()),
            "EDITOR" => Some("emacs".to_owned()),
            _ => None,
        };
        assert_eq!(editor_from(env), "nano");
    }

    #[test]
    fn editor_falls_back_to_vi() {
        assert_eq!(editor_from(|_| None), "vi");
        assert_eq!(
            editor_from(|name| (name == "EDITOR").then(|| "  ".to_owned())),
            "vi"
        );
    }

    #[test]
    fn command_includes_line_and_quotes_the_file() {
        let env = |_: &str| Some("vim".to_owned());
        assert_eq!(
            editor_command(env, Path::new("/tmp/my file.sql"), Some(12)),
            "vim +12 '/tmp/my file.sql'"
        );
        assert_eq!(
            editor_command(env, Path::new("/tmp/x.sql"), None),
            "vim '/tmp/x.sql'"
        );
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        if !cfg!(windows) {
            assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        }
    }

    #[test]
    fn temp_paths_are_unique() {
        assert_ne!(temp_path(), temp_path());
    }
}
