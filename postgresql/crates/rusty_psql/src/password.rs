//! Password prompting.
//!
//! The prompt tries to turn off terminal echo through [`EchoControl`]. The
//! only implementation, [`SttyEcho`], shells out to `stty`, which exists on
//! Unix-like systems; when it is unavailable the prompt still works but the
//! typed password is echoed, and a warning is printed first.

use std::io::{self, BufRead, Write};

use crate::catalog::{quote_identifier, quote_literal};

/// Turns terminal echo off and back on around a password prompt.
pub trait EchoControl {
    /// Disables echo for the terminal being read.
    fn disable(&mut self) -> io::Result<()>;
    /// Restores echo.
    fn enable(&mut self) -> io::Result<()>;
}

/// Terminal echo control implemented with the external `stty` program.
///
/// On systems without `stty` the calls fail and the caller falls back to
/// echoed input.
#[derive(Clone, Copy, Debug, Default)]
pub struct SttyEcho;

impl EchoControl for SttyEcho {
    fn disable(&mut self) -> io::Result<()> {
        stty(&["-echo"])
    }

    fn enable(&mut self) -> io::Result<()> {
        stty(&["echo"])
    }
}

fn stty(arguments: &[&str]) -> io::Result<()> {
    let status = std::process::Command::new("stty")
        .args(arguments)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("stty exited with {status}")))
    }
}

/// What the connection loop should do about a password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordAction {
    /// Try to connect with what we have.
    Connect,
    /// Ask the user for a password, then retry.
    Prompt,
    /// Authentication failed after a prompt; give up.
    Fail,
}

/// Decides the next password step after a connection attempt.
///
/// A password is requested at most once per connection attempt, even if a
/// password supplied up front turned out to be wrong.
#[must_use]
pub fn next_password_action(prompted: bool, auth_failed: bool) -> PasswordAction {
    match (auth_failed, prompted) {
        (false, _) => PasswordAction::Connect,
        (true, false) => PasswordAction::Prompt,
        (true, true) => PasswordAction::Fail,
    }
}

/// Reads a password from `reader`, writing the prompt to `writer`.
///
/// When `echo` is supplied its `disable`/`enable` methods bracket the read.
/// If echo cannot be disabled a warning is written and the line is read
/// normally. The returned password has its trailing line terminator removed.
///
/// # Errors
///
/// Returns an error when the reader fails or reaches end of input before a
/// complete line is read.
pub fn prompt_password(
    reader: &mut dyn BufRead,
    writer: &mut dyn Write,
    echo: Option<&mut dyn EchoControl>,
) -> io::Result<String> {
    prompt_password_labeled(reader, writer, echo, "Password")
}

/// Reads a password with a custom prompt label.
///
/// Behaves like [`prompt_password`] but writes `label` instead of
/// `Password`.
///
/// # Errors
///
/// Returns an error when the reader fails or reaches end of input before a
/// complete line is read.
pub fn prompt_password_labeled(
    reader: &mut dyn BufRead,
    writer: &mut dyn Write,
    mut echo: Option<&mut dyn EchoControl>,
    label: &str,
) -> io::Result<String> {
    write!(writer, "{label}: ")?;
    writer.flush()?;

    let mut echo_disabled = false;
    if let Some(control) = echo.as_mut() {
        match control.disable() {
            Ok(()) => echo_disabled = true,
            Err(error) => {
                writeln!(writer, "\nwarning: could not disable echo: {error}")?;
                writer.flush()?;
            }
        }
    }

    let mut line = String::new();
    let read = reader.read_line(&mut line);

    if echo_disabled {
        if let Some(control) = echo.as_mut() {
            let _ = control.enable();
        }
        writeln!(writer)?;
        writer.flush()?;
    }

    let read = read?;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "no password supplied",
        ));
    }
    Ok(line.trim_end_matches(['\n', '\r']).to_owned())
}

/// Checks the two entries of a password-change prompt.
///
/// # Errors
///
/// Returns a message when the password is empty or the entries differ.
pub fn validate_password_pair(first: &str, second: &str) -> Result<(), &'static str> {
    if first.is_empty() {
        Err("password must not be empty")
    } else if first != second {
        Err("passwords do not match")
    } else {
        Ok(())
    }
}

/// Builds the statement that changes `role`'s password.
#[must_use]
pub fn alter_role_password_sql(role: &str, password: &str) -> String {
    format!(
        "ALTER ROLE {} PASSWORD {}",
        quote_identifier(role),
        quote_literal(password)
    )
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[derive(Debug, Default)]
    struct FakeEcho {
        disabled: usize,
        enabled: usize,
        fail_disable: bool,
    }

    impl EchoControl for FakeEcho {
        fn disable(&mut self) -> io::Result<()> {
            self.disabled += 1;
            if self.fail_disable {
                Err(io::Error::other("no tty"))
            } else {
                Ok(())
            }
        }

        fn enable(&mut self) -> io::Result<()> {
            self.enabled += 1;
            Ok(())
        }
    }

    #[test]
    fn reads_password_and_restores_echo() {
        let mut reader = Cursor::new(b"secret\n".to_vec());
        let mut writer = Vec::new();
        let mut echo = FakeEcho::default();
        let password = prompt_password(&mut reader, &mut writer, Some(&mut echo)).unwrap();
        assert_eq!(password, "secret");
        assert_eq!(echo.disabled, 1);
        assert_eq!(echo.enabled, 1);
        assert_eq!(String::from_utf8(writer).unwrap(), "Password: \n");
    }

    #[test]
    fn warns_when_echo_cannot_be_disabled() {
        let mut reader = Cursor::new(b"secret\n".to_vec());
        let mut writer = Vec::new();
        let mut echo = FakeEcho {
            fail_disable: true,
            ..FakeEcho::default()
        };
        let password = prompt_password(&mut reader, &mut writer, Some(&mut echo)).unwrap();
        assert_eq!(password, "secret");
        assert_eq!(echo.disabled, 1);
        assert_eq!(echo.enabled, 0);
        let output = String::from_utf8(writer).unwrap();
        assert!(
            output.contains("warning: could not disable echo"),
            "{output}"
        );
    }

    #[test]
    fn eof_is_an_error() {
        let mut reader = Cursor::new(Vec::new());
        let mut writer = Vec::new();
        let error = prompt_password(&mut reader, &mut writer, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn strips_carriage_return() {
        let mut reader = Cursor::new(b"secret\r\n".to_vec());
        let mut writer = Vec::new();
        assert_eq!(
            prompt_password(&mut reader, &mut writer, None).unwrap(),
            "secret"
        );
    }

    #[test]
    fn labelled_prompt_uses_the_given_text() {
        let mut reader = Cursor::new(b"secret\n".to_vec());
        let mut writer = Vec::new();
        let password =
            prompt_password_labeled(&mut reader, &mut writer, None, "Enter new password").unwrap();
        assert_eq!(password, "secret");
        assert_eq!(String::from_utf8(writer).unwrap(), "Enter new password: ");
    }

    #[test]
    fn password_pairs_are_validated() {
        assert_eq!(validate_password_pair("abc", "abc"), Ok(()));
        assert_eq!(
            validate_password_pair("abc", "abd"),
            Err("passwords do not match")
        );
        assert_eq!(
            validate_password_pair("", ""),
            Err("password must not be empty")
        );
    }

    #[test]
    fn alter_role_statement_is_quoted() {
        assert_eq!(
            alter_role_password_sql("weird\"role", "it's"),
            "ALTER ROLE \"weird\"\"role\" PASSWORD 'it''s'"
        );
    }

    #[test]
    fn decision_prompts_at_most_once() {
        assert_eq!(next_password_action(false, false), PasswordAction::Connect);
        assert_eq!(next_password_action(false, true), PasswordAction::Prompt);
        assert_eq!(next_password_action(true, true), PasswordAction::Fail);
    }
}
