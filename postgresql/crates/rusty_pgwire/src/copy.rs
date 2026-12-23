//! COPY subprotocol helpers: bounded streaming and row framing.
//!
//! `CopyData`, `CopyDone` and `CopyFail` use the same tags in both directions,
//! so [`CopyWriter`] and [`CopyReader`] work for a client feeding `COPY FROM
//! STDIN` and for a client draining `COPY TO STDOUT`.

use std::io::{Read, Write};

use crate::frontend::{PasswordMode, read_frontend_message_with};
use crate::util::{frame, push_cstr};
use crate::{FrontendMessage, PgWireError};

/// Default bound for the [`CopyWriter`] internal buffer: 64 KiB.
pub const DEFAULT_COPY_BUFFER_SIZE: usize = 64 * 1024;

/// Signature that starts a binary COPY stream.
pub const COPY_BINARY_SIGNATURE: &[u8] = b"PGCOPY\n\xff\r\n\0";

/// One message read by [`CopyReader`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyChunk {
    /// A `CopyData` payload.
    Data(Vec<u8>),
    /// The peer finished with `CopyDone`.
    Done,
    /// The peer aborted with `CopyFail` and this reason.
    Fail(String),
}

/// Writes COPY payload as `CopyData` messages through a bounded buffer.
///
/// Data is accumulated until `max_buffer` bytes are pending, then a
/// `CopyData` message is written with [`Write::write_all`]. That call blocks
/// when the peer stops reading, which applies backpressure while keeping
/// memory use bounded by `max_buffer` plus one message header.
#[derive(Debug)]
pub struct CopyWriter<W: Write> {
    inner: W,
    buffer: Vec<u8>,
    max_buffer: usize,
    finished: bool,
}

impl<W: Write> CopyWriter<W> {
    /// Creates a writer with an explicit buffer bound.
    ///
    /// A bound of zero is treated as one byte.
    pub fn new(inner: W, max_buffer: usize) -> Self {
        let max_buffer = max_buffer.max(1);
        Self {
            inner,
            buffer: Vec::with_capacity(max_buffer.min(DEFAULT_COPY_BUFFER_SIZE)),
            max_buffer,
            finished: false,
        }
    }

    /// Creates a writer with [`DEFAULT_COPY_BUFFER_SIZE`].
    pub fn with_default_buffer(inner: W) -> Self {
        Self::new(inner, DEFAULT_COPY_BUFFER_SIZE)
    }

    /// Appends payload bytes, flushing full `CopyData` messages as needed.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] after the stream finished, and
    /// [`PgWireError::Io`] when writing to the sink fails.
    pub fn write_data(&mut self, mut data: &[u8]) -> Result<(), PgWireError> {
        if self.finished {
            return Err(PgWireError::Protocol("COPY stream already finished"));
        }
        while !data.is_empty() {
            let space = self.max_buffer - self.buffer.len();
            if space == 0 {
                self.flush_buffer()?;
                continue;
            }
            let take = space.min(data.len());
            self.buffer.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buffer.len() == self.max_buffer {
                self.flush_buffer()?;
            }
        }
        Ok(())
    }

    /// Writes one row in PostgreSQL text COPY format.
    ///
    /// Fields are tab-separated, `None` is `\N`, and backslash, tab, newline
    /// and carriage return are escaped.
    ///
    /// # Errors
    ///
    /// Same as [`CopyWriter::write_data`].
    pub fn write_text_row(&mut self, values: &[Option<&str>]) -> Result<(), PgWireError> {
        self.write_data(&copy_text_row(values))
    }

    /// Writes one row in PostgreSQL CSV COPY format.
    ///
    /// Fields are comma-separated, `None` is an empty unquoted field, and
    /// fields containing a comma, quote or line break are quoted.
    ///
    /// # Errors
    ///
    /// Same as [`CopyWriter::write_data`].
    pub fn write_csv_row(&mut self, values: &[Option<&str>]) -> Result<(), PgWireError> {
        self.write_data(&copy_csv_row(values))
    }

    /// Writes one row in the binary COPY row format.
    ///
    /// The binary header ([`copy_binary_header`]) and trailer
    /// ([`copy_binary_trailer`]) are written by the caller.
    ///
    /// # Errors
    ///
    /// Same as [`CopyWriter::write_data`].
    pub fn write_binary_row(&mut self, values: &[Option<&[u8]>]) -> Result<(), PgWireError> {
        self.write_data(&copy_binary_row(values))
    }

    /// Flushes buffered payload and the underlying sink.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Io`] when the sink fails.
    pub fn flush(&mut self) -> Result<(), PgWireError> {
        self.flush_buffer()?;
        self.inner.flush()?;
        Ok(())
    }

    /// Flushes remaining payload, sends `CopyDone`, and returns the sink.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Io`] when the sink fails.
    pub fn finish(mut self) -> Result<W, PgWireError> {
        self.flush_buffer()?;
        self.inner.write_all(&frame(b'c', &[]))?;
        self.inner.flush()?;
        self.finished = true;
        Ok(self.inner)
    }

    /// Discards buffered payload, sends `CopyFail` with `reason`, and returns
    /// the sink.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Io`] when the sink fails.
    pub fn fail(mut self, reason: &str) -> Result<W, PgWireError> {
        self.buffer.clear();
        let mut payload = Vec::new();
        push_cstr(&mut payload, reason);
        self.inner.write_all(&frame(b'f', &payload))?;
        self.inner.flush()?;
        self.finished = true;
        Ok(self.inner)
    }

    fn flush_buffer(&mut self) -> Result<(), PgWireError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        self.inner.write_all(&frame(b'd', &self.buffer))?;
        self.buffer.clear();
        Ok(())
    }
}

/// Reads COPY messages with a bounded message size.
#[derive(Debug)]
pub struct CopyReader<R: Read> {
    inner: R,
    max_message_len: usize,
    finished: bool,
}

impl<R: Read> CopyReader<R> {
    /// Creates a reader with an explicit maximum message length.
    pub fn new(inner: R, max_message_len: usize) -> Self {
        Self {
            inner,
            max_message_len,
            finished: false,
        }
    }

    /// Reads the next COPY message.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::TooLarge`] for an oversized message,
    /// [`PgWireError::Protocol`] for a non-COPY message or a call after the
    /// stream finished, and [`PgWireError::Io`] for I/O failures.
    pub fn next_chunk(&mut self) -> Result<CopyChunk, PgWireError> {
        if self.finished {
            return Err(PgWireError::Protocol("COPY stream already finished"));
        }
        let message = read_frontend_message_with(
            &mut self.inner,
            self.max_message_len,
            PasswordMode::Password,
        )?;
        match message {
            FrontendMessage::CopyData(data) => Ok(CopyChunk::Data(data)),
            FrontendMessage::CopyDone => {
                self.finished = true;
                Ok(CopyChunk::Done)
            }
            FrontendMessage::CopyFail(reason) => {
                self.finished = true;
                Ok(CopyChunk::Fail(reason))
            }
            _ => Err(PgWireError::Protocol(
                "unexpected message during COPY operation",
            )),
        }
    }

    /// Returns `true` after `CopyDone` or `CopyFail`.
    pub fn is_finished(&self) -> bool {
        self.finished
    }
}

/// Encodes one row in PostgreSQL text COPY format, including the newline.
pub fn copy_text_row(values: &[Option<&str>]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(b'\t');
        }
        match value {
            None => out.extend_from_slice(b"\\N"),
            Some(value) => {
                for byte in value.bytes() {
                    match byte {
                        b'\\' => out.extend_from_slice(b"\\\\"),
                        b'\t' => out.extend_from_slice(b"\\t"),
                        b'\n' => out.extend_from_slice(b"\\n"),
                        b'\r' => out.extend_from_slice(b"\\r"),
                        other => out.push(other),
                    }
                }
            }
        }
    }
    out.push(b'\n');
    out
}

/// Encodes one row in PostgreSQL CSV COPY format, including the newline.
pub fn copy_csv_row(values: &[Option<&str>]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        let Some(value) = value else {
            continue;
        };
        let needs_quotes = value
            .bytes()
            .any(|byte| matches!(byte, b',' | b'"' | b'\n' | b'\r'));
        if needs_quotes {
            out.push(b'"');
            for byte in value.bytes() {
                if byte == b'"' {
                    out.push(b'"');
                }
                out.push(byte);
            }
            out.push(b'"');
        } else {
            out.extend_from_slice(value.as_bytes());
        }
    }
    out.push(b'\n');
    out
}

/// Encodes the binary COPY header with `flags` and an extension field.
///
/// Pass flags `0` and an empty extension for the common case.
pub fn copy_binary_header(flags: i32, extension: &[u8]) -> Vec<u8> {
    let extension = if extension.len() > i32::MAX as usize {
        &extension[..i32::MAX as usize]
    } else {
        extension
    };
    let mut out = Vec::with_capacity(COPY_BINARY_SIGNATURE.len() + 8 + extension.len());
    out.extend_from_slice(COPY_BINARY_SIGNATURE);
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(extension.len() as i32).to_be_bytes());
    out.extend_from_slice(extension);
    out
}

/// Encodes one binary COPY row.
///
/// `None` is a SQL `NULL`. At most [`i16::MAX`] fields are encoded.
pub fn copy_binary_row(values: &[Option<&[u8]>]) -> Vec<u8> {
    let count = values.len().min(i16::MAX as usize);
    let mut out = Vec::new();
    out.extend_from_slice(&(count as i16).to_be_bytes());
    for value in &values[..count] {
        match value {
            None => out.extend_from_slice(&(-1i32).to_be_bytes()),
            Some(bytes) => {
                let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(&bytes[..len as usize]);
            }
        }
    }
    out
}

/// Encodes the binary COPY trailer.
pub fn copy_binary_trailer() -> Vec<u8> {
    (-1i16).to_be_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_rows_escape_special_bytes() {
        assert_eq!(
            copy_text_row(&[Some("a\tb"), None, Some("c\\d\ne\r")]),
            b"a\\tb\t\\N\tc\\\\d\\ne\\r\n"
        );
        assert_eq!(copy_text_row(&[]), b"\n");
    }

    #[test]
    fn csv_rows_quote_when_needed() {
        assert_eq!(
            copy_csv_row(&[Some("plain"), None, Some("a,b"), Some("say \"hi\"")]),
            b"plain,,\"a,b\",\"say \"\"hi\"\"\"\n"
        );
        assert_eq!(copy_csv_row(&[Some("line\nbreak")]), b"\"line\nbreak\"\n");
    }

    #[test]
    fn binary_rows_and_trailer() {
        assert_eq!(
            copy_binary_header(0, &[]),
            b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0"
        );
        assert_eq!(
            copy_binary_row(&[Some(b"ab"), None]),
            b"\0\x02\0\0\0\x02ab\xff\xff\xff\xff"
        );
        assert_eq!(copy_binary_trailer(), b"\xff\xff");
    }

    #[test]
    fn copy_writer_respects_buffer_bound() {
        let mut writer = CopyWriter::new(Vec::new(), 4);
        writer.write_data(b"abcdef").unwrap();
        let out = writer.finish().unwrap();
        assert_eq!(out, b"d\0\0\0\x08abcdd\0\0\0\x06efc\0\0\0\x04".to_vec());
    }

    #[test]
    fn copy_writer_flushes_large_chunks_in_bounded_slices() {
        let mut writer = CopyWriter::new(Vec::new(), 3);
        writer.write_data(b"1234567").unwrap();
        let out = writer.finish().unwrap();
        assert_eq!(
            out,
            b"d\0\0\0\x07123d\0\0\0\x07456d\0\0\0\x057c\0\0\0\x04".to_vec()
        );
    }

    #[test]
    fn copy_writer_fail_discards_buffer() {
        let mut writer = CopyWriter::new(Vec::new(), 16);
        writer.write_data(b"partial").unwrap();
        let out = writer.fail("boom").unwrap();
        assert_eq!(out, b"f\0\0\0\x09boom\0".to_vec());
    }

    #[test]
    fn copy_reader_reads_data_then_done() {
        let stream = [
            &frame(b'd', b"hello")[..],
            &frame(b'd', b" world")[..],
            &frame(b'c', &[])[..],
        ]
        .concat();
        let mut reader = CopyReader::new(stream.as_slice(), 1024);
        assert_eq!(
            reader.next_chunk().unwrap(),
            CopyChunk::Data(b"hello".to_vec())
        );
        assert_eq!(
            reader.next_chunk().unwrap(),
            CopyChunk::Data(b" world".to_vec())
        );
        assert_eq!(reader.next_chunk().unwrap(), CopyChunk::Done);
        assert!(reader.is_finished());
        assert!(matches!(reader.next_chunk(), Err(PgWireError::Protocol(_))));
    }

    #[test]
    fn copy_reader_reports_failure() {
        let stream = frame(b'f', b"client aborted\0");
        let mut reader = CopyReader::new(stream.as_slice(), 1024);
        assert_eq!(
            reader.next_chunk().unwrap(),
            CopyChunk::Fail("client aborted".to_owned())
        );
        assert!(reader.is_finished());
    }

    #[test]
    fn copy_reader_rejects_oversized_and_foreign_messages() {
        let mut oversized = vec![b'd'];
        oversized.extend_from_slice(&1000i32.to_be_bytes());
        let mut reader = CopyReader::new(oversized.as_slice(), 16);
        assert!(matches!(
            reader.next_chunk(),
            Err(PgWireError::TooLarge { .. })
        ));

        let foreign = frame(b'Q', b"SELECT 1\0");
        let mut reader = CopyReader::new(foreign.as_slice(), 1024);
        assert!(matches!(reader.next_chunk(), Err(PgWireError::Protocol(_))));
    }
}
