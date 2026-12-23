//! Best-effort Ctrl-C detection while `\watch` runs.
//!
//! [`arm`] puts an interactive terminal into non-canonical, no-signal mode so
//! that Ctrl-C arrives as a byte instead of terminating the process. The
//! original terminal settings are restored when the guard is dropped. When
//! standard input is not a terminal, or `stty` is unavailable, `arm` returns
//! `None` and `\watch` relies on its count limit.

use std::io::{self, IsTerminal, Read};
use std::process::Command;

/// Saved terminal settings for the duration of a `\watch`.
#[derive(Debug)]
pub struct InterruptGuard {
    saved: String,
    armed: bool,
}

impl InterruptGuard {
    /// Checks whether the user pressed Ctrl-C (or `q`) since the last check.
    ///
    /// Reads at most one byte without blocking.
    pub fn triggered(&mut self) -> bool {
        if !self.armed {
            return false;
        }
        let mut byte = [0u8; 1];
        match io::stdin().read(&mut byte) {
            Ok(1) => is_interrupt_byte(byte[0]),
            _ => false,
        }
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = Command::new("stty").arg(&self.saved).status();
        }
    }
}

/// Arms Ctrl-C detection for the current terminal, if possible.
#[must_use]
pub fn arm() -> Option<InterruptGuard> {
    if !io::stdin().is_terminal() {
        return None;
    }
    let saved = Command::new("stty").arg("-g").output().ok()?;
    if !saved.status.success() {
        return None;
    }
    let saved = String::from_utf8_lossy(&saved.stdout).trim().to_owned();
    if saved.is_empty() {
        return None;
    }
    let status = Command::new("stty")
        .args(["-icanon", "-isig", "-echo", "min", "0", "time", "0"])
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    Some(InterruptGuard { saved, armed: true })
}

/// Whether `byte` means "stop watching".
#[must_use]
pub fn is_interrupt_byte(byte: u8) -> bool {
    byte == 3 || byte == b'q' || byte == b'Q'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_c_and_q_interrupt() {
        assert!(is_interrupt_byte(3));
        assert!(is_interrupt_byte(b'q'));
        assert!(is_interrupt_byte(b'Q'));
        assert!(!is_interrupt_byte(b'x'));
        assert!(!is_interrupt_byte(b'\n'));
    }
}
