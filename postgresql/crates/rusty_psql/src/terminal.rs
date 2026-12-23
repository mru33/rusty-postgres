//! Terminal abstraction for the line editor.
//!
//! [`Terminal`] exposes key input and text output. [`SttyTerminal`] is the real
//! implementation: it puts the terminal in raw mode with `stty`, restores the
//! saved settings when dropped (including during a panic unwind), and is
//! disabled automatically when standard input or output is not a TTY or
//! `TERM=dumb`. [`TestTerminal`] decodes keys from an in-memory byte string and
//! captures everything written, so editor and decoder tests need no TTY.

use std::collections::VecDeque;
use std::io::{self, IsTerminal, Read, Write};
use std::process::Command;

use crate::lineedit::Key;

/// Key input and text output for the editor.
pub trait Terminal {
    /// Reads one key, or `None` at end of input.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when reading fails or the input is not valid
    /// UTF-8.
    fn read_key(&mut self) -> io::Result<Option<Key>>;

    /// Writes text to the terminal.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when writing fails.
    fn write(&mut self, text: &str) -> io::Result<()>;

    /// Flushes pending output.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when flushing fails.
    fn flush(&mut self) -> io::Result<()>;

    /// Releases the terminal to an external program, restoring cooked mode.
    ///
    /// The default does nothing.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the terminal mode cannot be restored.
    fn suspend(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Re-enters the editor's terminal mode after [`Terminal::suspend`].
    ///
    /// The default does nothing.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the terminal mode cannot be changed.
    fn resume(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Decodes frontend bytes into key events.
#[derive(Debug)]
struct KeyReader<R: Read> {
    reader: R,
    pending: VecDeque<Key>,
}

impl<R: Read> KeyReader<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            pending: VecDeque::new(),
        }
    }

    fn read_key(&mut self) -> io::Result<Option<Key>> {
        if let Some(key) = self.pending.pop_front() {
            return Ok(Some(key));
        }
        let Some(byte) = self.read_byte()? else {
            return Ok(None);
        };
        self.decode_byte(byte)
    }

    fn read_byte(&mut self) -> io::Result<Option<u8>> {
        let mut byte = [0u8; 1];
        match self.reader.read(&mut byte)? {
            0 => Ok(None),
            _ => Ok(Some(byte[0])),
        }
    }

    fn decode_byte(&mut self, byte: u8) -> io::Result<Option<Key>> {
        match byte {
            0x1b => self.decode_escape(),
            0x0d | 0x0a => Ok(Some(Key::Enter)),
            0x7f | 0x08 => Ok(Some(Key::Backspace)),
            0x09 => Ok(Some(Key::Tab)),
            byte if byte < 0x20 => Ok(Some(control_key(byte))),
            byte if byte < 0x80 => Ok(Some(Key::Char(char::from(byte)))),
            byte => self.decode_utf8(byte),
        }
    }

    fn decode_utf8(&mut self, first: u8) -> io::Result<Option<Key>> {
        let width = match first {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid UTF-8 leading byte",
                ));
            }
        };
        let mut bytes = vec![first];
        for _ in 1..width {
            let Some(byte) = self.read_byte()? else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated UTF-8 sequence",
                ));
            };
            bytes.push(byte);
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8"))?;
        let ch = text
            .chars()
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty UTF-8 sequence"))?;
        Ok(Some(Key::Char(ch)))
    }

    fn decode_escape(&mut self) -> io::Result<Option<Key>> {
        let Some(byte) = self.read_byte()? else {
            return Ok(Some(Key::Escape));
        };
        match byte {
            b'[' | b'O' => self.decode_csi(),
            b'b' | b'f' | b'd' | b't' => {
                self.pending.push_back(Key::Char(char::from(byte)));
                Ok(Some(Key::Escape))
            }
            other => {
                let key = self.decode_byte(other)?;
                if let Some(key) = key {
                    self.pending.push_back(key);
                }
                Ok(Some(Key::Escape))
            }
        }
    }

    fn decode_csi(&mut self) -> io::Result<Option<Key>> {
        let mut parameters = Vec::new();
        let final_byte = loop {
            let Some(byte) = self.read_byte()? else {
                return Ok(Some(Key::Escape));
            };
            parameters.push(byte);
            if (0x40..=0x7e).contains(&byte) {
                break byte;
            }
        };
        let body = &parameters[..parameters.len() - 1];
        let key = match final_byte {
            b'A' => Key::Up,
            b'B' => Key::Down,
            b'C' if body == b"1;5" => {
                self.pending.push_back(Key::Char('f'));
                Key::Escape
            }
            b'D' if body == b"1;5" => {
                self.pending.push_back(Key::Char('b'));
                Key::Escape
            }
            b'C' => Key::Right,
            b'D' => Key::Left,
            b'H' => Key::Home,
            b'F' => Key::End,
            b'~' => match body {
                b"3" => Key::Delete,
                b"1" | b"7" => Key::Home,
                b"4" | b"8" => Key::End,
                _ => Key::Escape,
            },
            _ => Key::Escape,
        };
        Ok(Some(key))
    }
}

fn control_key(byte: u8) -> Key {
    match byte {
        0 => Key::Ctrl('@'),
        1..=26 => Key::Ctrl(char::from(b'a' + byte - 1)),
        28 => Key::Ctrl('\\'),
        29 => Key::Ctrl(']'),
        30 => Key::Ctrl('^'),
        31 => Key::Ctrl('_'),
        _ => Key::Ctrl('?'),
    }
}

/// Whether interactive line editing should be used.
///
/// Editing requires both standard input and output to be terminals, a
/// `TERM` other than `dumb`, and no explicit `--no-readline`.
#[must_use]
pub fn editing_enabled(
    stdin_is_terminal: bool,
    stdout_is_terminal: bool,
    term: Option<&str>,
    no_readline: bool,
) -> bool {
    !no_readline && stdin_is_terminal && stdout_is_terminal && term != Some("dumb")
}

/// The real terminal, in raw mode.
///
/// Construct with [`SttyTerminal::open`] and keep it alive for the editing
/// session. Dropping it restores the terminal settings saved at construction.
pub struct SttyTerminal {
    keys: KeyReader<io::Stdin>,
    saved: String,
}

impl SttyTerminal {
    /// Puts the terminal in raw mode, or returns `None` when line editing
    /// should be disabled.
    ///
    /// Editing is disabled when stdin or stdout is not a terminal, when
    /// `TERM=dumb`, or when `stty` is unavailable.
    ///
    /// # Errors
    ///
    /// Returns an I/O error only when `stty` cannot be executed at all.
    pub fn open() -> io::Result<Option<Self>> {
        let term = std::env::var("TERM").ok();
        if !editing_enabled(
            io::stdin().is_terminal(),
            io::stdout().is_terminal(),
            term.as_deref(),
            false,
        ) {
            return Ok(None);
        }
        let saved = Command::new("stty").arg("-g").output()?;
        if !saved.status.success() {
            return Ok(None);
        }
        let saved = String::from_utf8_lossy(&saved.stdout).trim().to_owned();
        if saved.is_empty() {
            return Ok(None);
        }
        let status = Command::new("stty").args(["raw", "-echo"]).status()?;
        if !status.success() {
            return Ok(None);
        }
        Ok(Some(Self {
            keys: KeyReader::new(io::stdin()),
            saved,
        }))
    }
}

impl Drop for SttyTerminal {
    fn drop(&mut self) {
        let _ = Command::new("stty").arg(&self.saved).status();
    }
}

impl Terminal for SttyTerminal {
    fn read_key(&mut self) -> io::Result<Option<Key>> {
        self.keys.read_key()
    }

    fn write(&mut self, text: &str) -> io::Result<()> {
        let mut stdout = io::stdout();
        stdout.write_all(text.replace('\n', "\r\n").as_bytes())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }

    fn suspend(&mut self) -> io::Result<()> {
        let status = Command::new("stty").arg(&self.saved).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("stty exited with {status}")))
        }
    }

    fn resume(&mut self) -> io::Result<()> {
        let status = Command::new("stty").args(["raw", "-echo"]).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("stty exited with {status}")))
        }
    }
}

/// An in-memory terminal for tests.
#[derive(Debug)]
pub struct TestTerminal {
    keys: KeyReader<io::Cursor<Vec<u8>>>,
    output: Vec<u8>,
}

impl TestTerminal {
    /// Creates a terminal that reads `input` and starts with empty output.
    #[must_use]
    pub fn new(input: &[u8]) -> Self {
        Self {
            keys: KeyReader::new(io::Cursor::new(input.to_vec())),
            output: Vec::new(),
        }
    }

    /// Everything written so far, as bytes.
    #[must_use]
    pub fn output_bytes(&self) -> &[u8] {
        &self.output
    }

    /// Everything written so far, as text.
    #[must_use]
    pub fn output(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }
}

impl Terminal for TestTerminal {
    fn read_key(&mut self) -> io::Result<Option<Key>> {
        self.keys.read_key()
    }

    fn write(&mut self, text: &str) -> io::Result<()> {
        self.output.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A [`Read`] adapter that turns terminal keys into lines of text.
///
/// It is used in editor mode when `\copy ... FROM stdin` needs to read data
/// lines directly from the terminal. Characters are echoed, Backspace edits
/// the current line, Enter ends it, and Ctrl-C or Ctrl-D on an empty line ends
/// the input.
pub struct TerminalInput<'a> {
    terminal: &'a mut dyn Terminal,
    line: Vec<u8>,
    consumed: usize,
    eof: bool,
}

impl<'a> TerminalInput<'a> {
    /// Wraps `terminal`.
    pub fn new(terminal: &'a mut dyn Terminal) -> Self {
        Self {
            terminal,
            line: Vec::new(),
            consumed: 0,
            eof: false,
        }
    }
}

impl io::Read for TerminalInput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.consumed >= self.line.len() {
            if self.eof {
                return Ok(0);
            }
            self.line.clear();
            self.consumed = 0;
            loop {
                match self.terminal.read_key()? {
                    None => {
                        self.eof = true;
                        break;
                    }
                    Some(Key::Enter) => {
                        self.line.push(b'\n');
                        break;
                    }
                    Some(Key::Char(ch)) => {
                        let mut bytes = [0u8; 4];
                        let text = ch.encode_utf8(&mut bytes);
                        self.line.extend_from_slice(text.as_bytes());
                        self.terminal.write(text)?;
                        self.terminal.flush()?;
                    }
                    Some(Key::Backspace) => {
                        if !self.line.is_empty() {
                            while let Some(last) = self.line.last() {
                                let continuation = last & 0xc0 == 0x80;
                                self.line.pop();
                                if !continuation {
                                    break;
                                }
                            }
                            self.terminal.write("\u{8} \u{8}")?;
                            self.terminal.flush()?;
                        }
                    }
                    Some(Key::Ctrl('c')) => {
                        self.eof = true;
                        break;
                    }
                    Some(Key::Ctrl('d')) if self.line.is_empty() => {
                        self.eof = true;
                        break;
                    }
                    Some(_) => {}
                }
            }
            if self.line.is_empty() && self.eof {
                return Ok(0);
            }
        }
        let available = &self.line[self.consumed..];
        let count = available.len().min(buf.len());
        buf[..count].copy_from_slice(&available[..count]);
        self.consumed += count;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<Key> {
        let mut terminal = TestTerminal::new(bytes);
        let mut keys = Vec::new();
        while let Some(key) = terminal.read_key().unwrap() {
            keys.push(key);
        }
        keys
    }

    #[test]
    fn decodes_plain_characters() {
        assert_eq!(keys(b"ab"), vec![Key::Char('a'), Key::Char('b')]);
    }

    #[test]
    fn decodes_utf8_characters() {
        assert_eq!(
            keys("é日🚀".as_bytes()),
            vec![Key::Char('é'), Key::Char('日'), Key::Char('🚀')]
        );
    }

    #[test]
    fn decodes_control_keys() {
        assert_eq!(
            keys(&[0x0d, 0x7f, 0x09, 0x03, 0x01, 0x1a]),
            vec![
                Key::Enter,
                Key::Backspace,
                Key::Tab,
                Key::Ctrl('c'),
                Key::Ctrl('a'),
                Key::Ctrl('z')
            ]
        );
    }

    #[test]
    fn decodes_arrow_keys() {
        assert_eq!(
            keys(b"\x1b[A\x1b[B\x1b[C\x1b[D"),
            vec![Key::Up, Key::Down, Key::Right, Key::Left]
        );
    }

    #[test]
    fn decodes_home_end_and_delete() {
        assert_eq!(
            keys(b"\x1b[H\x1b[F\x1b[3~"),
            vec![Key::Home, Key::End, Key::Delete]
        );
        assert_eq!(keys(b"\x1b[1~\x1b[4~"), vec![Key::Home, Key::End]);
    }

    #[test]
    fn decodes_alt_sequences_as_escape_plus_character() {
        assert_eq!(
            keys(b"\x1bb\x1bf"),
            vec![Key::Escape, Key::Char('b'), Key::Escape, Key::Char('f')]
        );
    }

    #[test]
    fn decodes_ctrl_arrows_as_word_movement() {
        assert_eq!(
            keys(b"\x1b[1;5D\x1b[1;5C"),
            vec![Key::Escape, Key::Char('b'), Key::Escape, Key::Char('f')]
        );
    }

    #[test]
    fn lone_escape_is_reported() {
        assert_eq!(keys(b"\x1b"), vec![Key::Escape]);
    }

    #[test]
    fn invalid_utf8_is_an_error() {
        let mut terminal = TestTerminal::new(&[0xff]);
        assert!(terminal.read_key().is_err());
    }

    #[test]
    fn editing_requires_a_tty_and_a_usable_term() {
        assert!(editing_enabled(true, true, Some("xterm"), false));
        assert!(editing_enabled(true, true, None, false));
        assert!(!editing_enabled(false, true, Some("xterm"), false));
        assert!(!editing_enabled(true, false, Some("xterm"), false));
        assert!(!editing_enabled(true, true, Some("dumb"), false));
        assert!(!editing_enabled(true, true, Some("xterm"), true));
    }

    #[test]
    fn captures_output() {
        let mut terminal = TestTerminal::new(b"");
        terminal.write("hello\n").unwrap();
        terminal.flush().unwrap();
        assert_eq!(terminal.output(), "hello\n");
        assert_eq!(terminal.output_bytes(), b"hello\n");
    }

    #[test]
    fn eof_returns_none() {
        let mut terminal = TestTerminal::new(b"");
        assert_eq!(terminal.read_key().unwrap(), None);
    }

    #[test]
    fn terminal_input_reads_lines() {
        use std::io::{BufRead, BufReader};

        let mut terminal = TestTerminal::new(b"hello\nworld\n");
        let mut input = BufReader::new(TerminalInput::new(&mut terminal));
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        assert_eq!(line, "hello\n");
        line.clear();
        input.read_line(&mut line).unwrap();
        assert_eq!(line, "world\n");
        line.clear();
        assert_eq!(input.read_line(&mut line).unwrap(), 0);
    }

    #[test]
    fn terminal_input_handles_backspace_and_ctrl_d() {
        use std::io::{BufRead, BufReader};

        let mut terminal = TestTerminal::new(b"ab\x7fc\n\x04");
        let mut input = BufReader::new(TerminalInput::new(&mut terminal));
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        assert_eq!(line, "ac\n");
        line.clear();
        assert_eq!(input.read_line(&mut line).unwrap(), 0);
    }
}
