//! Pager selection and shell filters.
//!
//! `\pset pager` accepts `off`, `on` and `always`. Paging happens only when the
//! mode allows it and query output is not redirected with `\o`. The pager
//! command comes from `$PAGER` and falls back to `more`.

use std::io::{self, Write};
use std::process::{Command, Stdio};

/// When query output should be sent to the pager.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PagerMode {
    /// Never page.
    #[default]
    Off,
    /// Page only when standard output is a terminal.
    On,
    /// Always page, even when output is redirected.
    Always,
}

impl PagerMode {
    /// Parses a `\pset pager` value.
    ///
    /// # Errors
    ///
    /// Returns a message for anything but `off`, `on` or `always` (and their
    /// boolean synonyms).
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "off" | "false" | "no" | "0" => Ok(Self::Off),
            "on" | "true" | "yes" | "1" => Ok(Self::On),
            "always" => Ok(Self::Always),
            _ => Err(format!("invalid pager value \"{value}\"")),
        }
    }

    /// The name shown by `\pset pager`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Always => "always",
        }
    }
}

/// Whether output should go through the pager.
#[must_use]
pub fn should_page(mode: PagerMode, stdout_is_terminal: bool, redirected: bool) -> bool {
    if redirected {
        return false;
    }
    match mode {
        PagerMode::Off => false,
        PagerMode::On => stdout_is_terminal,
        PagerMode::Always => true,
    }
}

/// The pager command: `$PSQL_PAGER`, then `$PAGER`, then `more`.
#[must_use]
pub fn pager_command<F>(env: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    ["PSQL_PAGER", "PAGER"]
        .iter()
        .find_map(|name| env(name).filter(|command| !command.trim().is_empty()))
        .unwrap_or_else(|| "more".to_owned())
}

/// Feeds `input` to a shell command and waits for it.
///
/// Used both for the pager and for `\g |command`.
///
/// # Errors
///
/// Returns an I/O error when the shell cannot be started or `input` cannot be
/// written to it.
pub fn run_filter(input: &str, command: &str) -> io::Result<()> {
    let mut child = shell(command).stdin(Stdio::piped()).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes())?;
    }
    child.wait()?;
    Ok(())
}

/// Sends `text` to the configured pager.
///
/// # Errors
///
/// Returns an I/O error when the pager cannot be started or written to.
pub fn run_pager(text: &str, command: &str) -> io::Result<()> {
    run_filter(text, command)
}

fn shell(command: &str) -> Command {
    if cfg!(windows) {
        let mut shell = Command::new("cmd");
        shell.arg("/C").arg(command);
        shell
    } else {
        let mut shell = Command::new("sh");
        shell.arg("-c").arg(command);
        shell
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pager_values() {
        assert_eq!(PagerMode::parse("off").unwrap(), PagerMode::Off);
        assert_eq!(PagerMode::parse("ON").unwrap(), PagerMode::On);
        assert_eq!(PagerMode::parse("always").unwrap(), PagerMode::Always);
        assert_eq!(PagerMode::parse("false").unwrap(), PagerMode::Off);
        assert!(PagerMode::parse("sometimes").is_err());
    }

    #[test]
    fn names_round_trip() {
        for mode in [PagerMode::Off, PagerMode::On, PagerMode::Always] {
            assert_eq!(PagerMode::parse(mode.name()).unwrap(), mode);
        }
    }

    #[test]
    fn paging_respects_terminal_and_redirection() {
        assert!(!should_page(PagerMode::Off, true, false));
        assert!(should_page(PagerMode::On, true, false));
        assert!(!should_page(PagerMode::On, false, false));
        assert!(should_page(PagerMode::Always, false, false));
        assert!(!should_page(PagerMode::Always, true, true));
    }

    #[test]
    fn pager_command_prefers_the_environment() {
        let with_pager = |name: &str| (name == "PAGER").then(|| "less -R".to_owned());
        assert_eq!(pager_command(with_pager), "less -R");
        assert_eq!(pager_command(|_| None), "more");
        let empty = |name: &str| (name == "PAGER").then(String::new);
        assert_eq!(pager_command(empty), "more");
    }

    #[test]
    fn psql_pager_wins_over_pager() {
        let env = |name: &str| match name {
            "PSQL_PAGER" => Some("psql-pager".to_owned()),
            "PAGER" => Some("generic-pager".to_owned()),
            _ => None,
        };
        assert_eq!(pager_command(env), "psql-pager");
    }
}
