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
    /// Uses the default CSV delimiter, quote and NULL marker: fields are
    /// comma-separated, `None` is an empty unquoted field, and empty strings
    /// and fields containing a comma, quote or line break are quoted.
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
///
/// Uses the default CSV delimiter, quote and NULL marker. `None` is an
/// unquoted empty field; empty strings and a lone `\.` value are quoted.
pub fn copy_csv_row(values: &[Option<&str>]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        let Some(value) = value else {
            continue;
        };
        let needs_quotes = value.is_empty()
            || (values.len() == 1 && *value == "\\.")
            || value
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

/// Textual COPY format used by [`CopyRowReader`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyTextFormat {
    /// PostgreSQL text COPY: backslash escapes, tab delimiter.
    Text,
    /// PostgreSQL CSV COPY: configurable quoting, comma delimiter by default.
    Csv,
}

/// Configuration for [`CopyRowReader`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyTextOptions {
    /// Field delimiter.
    pub delimiter: u8,
    /// Quote character used by CSV.
    pub quote: u8,
    /// Escape character used by text COPY and inside CSV quotes.
    pub escape: u8,
    /// Byte sequence that represents SQL `NULL` (unquoted in CSV).
    ///
    /// Text COPY compares the raw field before decoding escapes. An empty
    /// marker is supported in both text and CSV formats.
    pub null_marker: Vec<u8>,
    /// Whether the first row is a header to skip.
    pub header: bool,
    /// Maximum bytes buffered for one row before failing.
    pub max_row_len: usize,
}

impl CopyTextOptions {
    /// Options for PostgreSQL text COPY.
    pub fn text() -> Self {
        Self {
            delimiter: b'\t',
            quote: b'"',
            escape: b'\\',
            null_marker: b"\\N".to_vec(),
            header: false,
            max_row_len: crate::frontend::DEFAULT_MAX_MESSAGE_LEN,
        }
    }

    /// Options for PostgreSQL CSV COPY.
    pub fn csv() -> Self {
        Self {
            delimiter: b',',
            quote: b'"',
            escape: b'"',
            null_marker: Vec::new(),
            header: false,
            max_row_len: crate::frontend::DEFAULT_MAX_MESSAGE_LEN,
        }
    }
}

/// Reads COPY rows from a stream of `CopyData` messages.
///
/// Text and CSV data may be split across chunks at any byte, including inside
/// a quoted field, so the reader buffers partial rows up to
/// [`CopyTextOptions::max_row_len`].
#[derive(Debug)]
pub struct CopyRowReader<R: Read> {
    source: CopySource<R>,
    format: CopyTextFormat,
    options: CopyTextOptions,
    header_pending: bool,
}

impl<R: Read> CopyRowReader<R> {
    /// Creates a row reader with an explicit format and options.
    pub fn new(
        inner: R,
        max_message_len: usize,
        format: CopyTextFormat,
        options: CopyTextOptions,
    ) -> Self {
        let header_pending = options.header;
        Self {
            source: CopySource::new(inner, max_message_len),
            format,
            options,
            header_pending,
        }
    }

    /// Creates a text COPY row reader.
    pub fn new_text(inner: R, max_message_len: usize, options: CopyTextOptions) -> Self {
        Self::new(inner, max_message_len, CopyTextFormat::Text, options)
    }

    /// Creates a CSV COPY row reader.
    pub fn new_csv(inner: R, max_message_len: usize, options: CopyTextOptions) -> Self {
        Self::new(inner, max_message_len, CopyTextFormat::Csv, options)
    }

    /// Reads the next row, or `None` after `CopyDone`.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::TooLarge`] when a row exceeds
    /// [`CopyTextOptions::max_row_len`], [`PgWireError::Protocol`] for
    /// malformed COPY data or a client `CopyFail`, and [`PgWireError::Io`]
    /// for I/O failures.
    pub fn next_row(&mut self) -> Result<Option<Vec<Option<Vec<u8>>>>, PgWireError> {
        loop {
            if self.source.is_eof() && self.source.available().is_empty() {
                return Ok(None);
            }
            let eof = self.source.is_eof();
            let parsed = match self.format {
                CopyTextFormat::Text => {
                    parse_text_row(self.source.available(), eof, &self.options)?
                }
                CopyTextFormat::Csv => parse_csv_row(self.source.available(), eof, &self.options)?,
            };
            match parsed {
                RowParse::Row(row, consumed) => {
                    self.source.consume(consumed);
                    if self.header_pending {
                        self.header_pending = false;
                        continue;
                    }
                    return Ok(Some(row));
                }
                RowParse::NeedMore => {
                    let len = self.source.available().len();
                    if len > self.options.max_row_len {
                        return Err(PgWireError::TooLarge {
                            len,
                            max: self.options.max_row_len,
                        });
                    }
                    self.source.fill()?;
                }
            }
        }
    }

    /// Returns `true` once the peer sent `CopyDone`.
    pub fn is_finished(&self) -> bool {
        self.source.is_eof()
    }
}

/// Reads binary COPY rows from a stream of `CopyData` messages.
///
/// Legacy row OIDs are consumed but not returned with the row's fields.
#[derive(Debug)]
pub struct CopyBinaryReader<R: Read> {
    source: CopySource<R>,
    max_row_len: usize,
    header_read: bool,
    finished: bool,
    flags: i32,
}

/// Header flag indicating that each binary COPY row carries an OID.
const COPY_BINARY_FLAG_OIDS: i32 = 0x0001_0000;

impl<R: Read> CopyBinaryReader<R> {
    /// Creates a binary COPY reader.
    ///
    /// `max_row_len` bounds the bytes buffered for one row.
    pub fn new(inner: R, max_message_len: usize, max_row_len: usize) -> Self {
        Self {
            source: CopySource::new(inner, max_message_len),
            max_row_len,
            header_read: false,
            finished: false,
            flags: 0,
        }
    }

    /// Reads the next row, or `None` after the binary trailer.
    ///
    /// The 19-byte signature and flags header is consumed on the first call.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::TooLarge`] when a row exceeds `max_row_len`,
    /// [`PgWireError::Protocol`] for a bad signature, negative counts or
    /// unsupported critical flags, invalid field lengths or truncated data,
    /// and [`PgWireError::Io`] for I/O failures.
    pub fn next_row(&mut self) -> Result<Option<Vec<Option<Vec<u8>>>>, PgWireError> {
        if self.finished {
            return Ok(None);
        }
        if !self.header_read {
            self.ensure(19)?;
            let data = self.source.available();
            if &data[..COPY_BINARY_SIGNATURE.len()] != COPY_BINARY_SIGNATURE {
                return Err(PgWireError::Protocol("invalid binary COPY signature"));
            }
            let flags = i32::from_be_bytes(
                data[11..15]
                    .try_into()
                    .map_err(|_| PgWireError::Protocol("truncated binary COPY header"))?,
            );
            if flags as u32 & 0xffff_0000 & !(COPY_BINARY_FLAG_OIDS as u32) != 0 {
                return Err(PgWireError::Protocol("unsupported binary COPY flags"));
            }
            let extension_len = i32::from_be_bytes(
                data[15..19]
                    .try_into()
                    .map_err(|_| PgWireError::Protocol("truncated binary COPY header"))?,
            );
            if extension_len < 0 {
                return Err(PgWireError::Protocol(
                    "negative binary COPY extension length",
                ));
            }
            let total =
                19usize
                    .checked_add(extension_len as usize)
                    .ok_or(PgWireError::TooLarge {
                        len: usize::MAX,
                        max: self.max_row_len,
                    })?;
            self.ensure(total)?;
            self.source.consume(total);
            self.flags = flags;
            self.header_read = true;
        }

        self.ensure(2)?;
        let count = i16::from_be_bytes(
            self.source.available()[..2]
                .try_into()
                .map_err(|_| PgWireError::Protocol("truncated binary COPY row"))?,
        );
        self.source.consume(2);
        if count == -1 {
            self.finished = true;
            return Ok(None);
        }
        if count < 0 {
            return Err(PgWireError::Protocol("negative binary COPY field count"));
        }
        let has_oid = self.flags & COPY_BINARY_FLAG_OIDS != 0;
        let total_fields = count as usize + usize::from(has_oid);
        let min_row_len = 2 + total_fields * 4;
        if min_row_len > self.max_row_len {
            return Err(PgWireError::TooLarge {
                len: min_row_len,
                max: self.max_row_len,
            });
        }

        let mut fields = Vec::with_capacity((count as usize).min(64));
        let mut row_len = 2usize;
        for index in 0..total_fields {
            let is_oid = has_oid && index == 0;
            self.ensure(4)?;
            let len = i32::from_be_bytes(
                self.source.available()[..4]
                    .try_into()
                    .map_err(|_| PgWireError::Protocol("truncated binary COPY field"))?,
            );
            self.source.consume(4);
            row_len = row_len.saturating_add(4);
            if len == -1 {
                if !is_oid {
                    fields.push(None);
                }
                continue;
            }
            if len < 0 {
                return Err(PgWireError::Protocol("invalid binary COPY field length"));
            }
            let len = len as usize;
            row_len = row_len.saturating_add(len);
            if row_len > self.max_row_len {
                return Err(PgWireError::TooLarge {
                    len: row_len,
                    max: self.max_row_len,
                });
            }
            self.ensure(len)?;
            if !is_oid {
                fields.push(Some(self.source.available()[..len].to_vec()));
            }
            self.source.consume(len);
        }
        Ok(Some(fields))
    }

    /// Returns `true` after the binary trailer was read.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Returns the header flags, or `0` before the header is read.
    pub fn flags(&self) -> i32 {
        self.flags
    }

    fn ensure(&mut self, needed: usize) -> Result<(), PgWireError> {
        if needed > self.max_row_len {
            return Err(PgWireError::TooLarge {
                len: needed,
                max: self.max_row_len,
            });
        }
        loop {
            if self.source.available().len() >= needed {
                return Ok(());
            }
            if self.source.available().len() > self.max_row_len {
                return Err(PgWireError::TooLarge {
                    len: self.source.available().len(),
                    max: self.max_row_len,
                });
            }
            if !self.source.fill()? {
                return Err(PgWireError::Protocol("truncated binary COPY data"));
            }
        }
    }
}

/// Buffered `CopyData` source shared by the row readers.
#[derive(Debug)]
struct CopySource<R: Read> {
    reader: CopyReader<R>,
    buffer: Vec<u8>,
    start: usize,
    eof: bool,
}

impl<R: Read> CopySource<R> {
    fn new(inner: R, max_message_len: usize) -> Self {
        Self {
            reader: CopyReader::new(inner, max_message_len),
            buffer: Vec::new(),
            start: 0,
            eof: false,
        }
    }

    fn available(&self) -> &[u8] {
        &self.buffer[self.start..]
    }

    fn is_eof(&self) -> bool {
        self.eof
    }

    /// Fetches another `CopyData` chunk, returning `false` at end of stream.
    fn fill(&mut self) -> Result<bool, PgWireError> {
        if self.eof {
            return Ok(false);
        }
        match self.reader.next_chunk()? {
            CopyChunk::Data(data) => {
                self.buffer.extend_from_slice(&data);
                Ok(true)
            }
            CopyChunk::Done => {
                self.eof = true;
                Ok(false)
            }
            CopyChunk::Fail(_) => {
                self.eof = true;
                Err(PgWireError::Protocol("COPY aborted by peer"))
            }
        }
    }

    fn consume(&mut self, len: usize) {
        self.start = self.start.saturating_add(len).min(self.buffer.len());
        if self.start > 8192 || self.start == self.buffer.len() {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
    }
}

enum RowParse {
    Row(Vec<Option<Vec<u8>>>, usize),
    NeedMore,
}

fn parse_text_row(
    data: &[u8],
    eof: bool,
    options: &CopyTextOptions,
) -> Result<RowParse, PgWireError> {
    let mut fields = Vec::new();
    let mut field = Vec::new();
    let mut field_started = false;
    let mut field_start = 0;
    let mut index = 0;
    while index < data.len() {
        let byte = data[index];
        match byte {
            b if b == options.delimiter => {
                fields.push(finish_text_field(
                    std::mem::take(&mut field),
                    &data[field_start..index],
                    &options.null_marker,
                ));
                field_started = false;
                index += 1;
                field_start = index;
            }
            b'\n' => {
                fields.push(finish_text_field(
                    field,
                    &data[field_start..index],
                    &options.null_marker,
                ));
                return Ok(RowParse::Row(fields, index + 1));
            }
            b'\r' if index + 1 == data.len() && !eof => {
                return Ok(RowParse::NeedMore);
            }
            b'\r' if data.get(index + 1) == Some(&b'\n') => {
                fields.push(finish_text_field(
                    field,
                    &data[field_start..index],
                    &options.null_marker,
                ));
                return Ok(RowParse::Row(fields, index + 2));
            }
            b if b == options.escape => {
                field_started = true;
                if index + 1 >= data.len() {
                    if eof {
                        fields.push(finish_text_field(
                            field,
                            &data[field_start..index],
                            &options.null_marker,
                        ));
                        return Ok(RowParse::Row(fields, data.len()));
                    }
                    return Ok(RowParse::NeedMore);
                }
                let next = data[index + 1];
                match next {
                    b'b' => {
                        field.push(0x08);
                        index += 2;
                    }
                    b'f' => {
                        field.push(0x0c);
                        index += 2;
                    }
                    b'n' => {
                        field.push(b'\n');
                        index += 2;
                    }
                    b'r' => {
                        field.push(b'\r');
                        index += 2;
                    }
                    b't' => {
                        field.push(b'\t');
                        index += 2;
                    }
                    b'v' => {
                        field.push(0x0b);
                        index += 2;
                    }
                    b'\\' => {
                        field.push(b'\\');
                        index += 2;
                    }
                    b'0'..=b'7' => {
                        let (value, used) = parse_octal(&data[index + 1..]);
                        field.push(value);
                        index += 1 + used;
                    }
                    b'x' => {
                        let (value, used) = parse_hex(&data[index + 2..]);
                        if used == 0 {
                            field.push(b'x');
                            index += 2;
                        } else {
                            field.push(value);
                            index += 2 + used;
                        }
                    }
                    other => {
                        field.push(other);
                        index += 2;
                    }
                }
            }
            other => {
                field_started = true;
                field.push(other);
                index += 1;
            }
        }
    }
    if eof && (field_started || !fields.is_empty() || !field.is_empty()) {
        fields.push(finish_text_field(
            field,
            &data[field_start..],
            &options.null_marker,
        ));
        return Ok(RowParse::Row(fields, data.len()));
    }
    Ok(RowParse::NeedMore)
}

fn finish_text_field(field: Vec<u8>, raw: &[u8], null_marker: &[u8]) -> Option<Vec<u8>> {
    if raw == null_marker {
        None
    } else {
        Some(field)
    }
}

fn parse_octal(bytes: &[u8]) -> (u8, usize) {
    let mut value = 0u16;
    let mut used = 0;
    for &byte in bytes.iter().take(3) {
        if !(b'0'..=b'7').contains(&byte) {
            break;
        }
        value = value * 8 + u16::from(byte - b'0');
        used += 1;
    }
    ((value & 0xff) as u8, used)
}

fn parse_hex(bytes: &[u8]) -> (u8, usize) {
    let mut value = 0u8;
    let mut used = 0;
    for &byte in bytes.iter().take(2) {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => break,
        };
        value = value * 16 + digit;
        used += 1;
    }
    (value, used)
}

fn parse_csv_row(
    data: &[u8],
    eof: bool,
    options: &CopyTextOptions,
) -> Result<RowParse, PgWireError> {
    let mut fields = Vec::new();
    let mut field = Vec::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut field_started = false;
    let mut index = 0;
    while index < data.len() {
        let byte = data[index];
        if in_quotes {
            if byte == options.escape {
                if let Some(&next) = data.get(index + 1) {
                    if next == options.escape || next == options.quote {
                        field.push(next);
                        index += 2;
                        continue;
                    }
                } else if !eof {
                    return Ok(RowParse::NeedMore);
                }
            }
            if byte == options.quote {
                in_quotes = false;
                index += 1;
            } else {
                field.push(byte);
                index += 1;
            }
            continue;
        }
        match byte {
            b if b == options.delimiter => {
                fields.push(finish_csv_field(
                    std::mem::take(&mut field),
                    quoted,
                    &options.null_marker,
                ));
                quoted = false;
                field_started = false;
                index += 1;
            }
            b'\n' => {
                fields.push(finish_csv_field(field, quoted, &options.null_marker));
                return Ok(RowParse::Row(fields, index + 1));
            }
            b'\r' if index + 1 == data.len() && !eof => {
                return Ok(RowParse::NeedMore);
            }
            b'\r' if data.get(index + 1) == Some(&b'\n') => {
                fields.push(finish_csv_field(field, quoted, &options.null_marker));
                return Ok(RowParse::Row(fields, index + 2));
            }
            b if b == options.quote => {
                quoted = true;
                in_quotes = true;
                field_started = true;
                index += 1;
            }
            other => {
                field.push(other);
                field_started = true;
                index += 1;
            }
        }
    }
    if eof {
        if in_quotes {
            return Err(PgWireError::Protocol("unterminated quoted CSV field"));
        }
        if field_started || !fields.is_empty() || !field.is_empty() {
            fields.push(finish_csv_field(field, quoted, &options.null_marker));
            return Ok(RowParse::Row(fields, data.len()));
        }
    }
    Ok(RowParse::NeedMore)
}

fn finish_csv_field(field: Vec<u8>, quoted: bool, null_marker: &[u8]) -> Option<Vec<u8>> {
    if !quoted && field == null_marker {
        None
    } else {
        Some(field)
    }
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
        assert_eq!(copy_csv_row(&[Some("\\.")]), b"\"\\.\"\n");
        assert_eq!(copy_csv_row(&[Some("\\."), Some("x")]), b"\\.,x\n");
    }

    #[test]
    fn csv_writer_preserves_empty_strings_and_nulls() {
        let values = [
            Some(""),
            None,
            Some("plain"),
            Some(""),
            None,
            Some(""),
            Some("a,b"),
            Some("say \"hi\""),
        ];
        assert_eq!(
            copy_csv_row(&values),
            b"\"\",,plain,\"\",,\"\",\"a,b\",\"say \"\"hi\"\"\"\n"
        );

        let mut writer = CopyWriter::new(Vec::new(), 3);
        writer.write_csv_row(&values).unwrap();
        let stream = writer.finish().unwrap();
        let mut reader = CopyRowReader::new_csv(stream.as_slice(), 1024, CopyTextOptions::csv());
        assert_eq!(
            reader.next_row().unwrap(),
            Some(vec![
                Some(Vec::new()),
                None,
                Some(b"plain".to_vec()),
                Some(Vec::new()),
                None,
                Some(Vec::new()),
                Some(b"a,b".to_vec()),
                Some(b"say \"hi\"".to_vec()),
            ])
        );
        assert_eq!(reader.next_row().unwrap(), None);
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

    fn copy_stream<S: AsRef<[u8]>>(chunks: &[S]) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend_from_slice(&frame(b'd', chunk.as_ref()));
        }
        out.extend_from_slice(&frame(b'c', &[]));
        out
    }

    fn text_rows<S: AsRef<[u8]>>(
        chunks: &[S],
        options: CopyTextOptions,
    ) -> Vec<Vec<Option<Vec<u8>>>> {
        let stream = copy_stream(chunks);
        let mut reader = CopyRowReader::new_text(stream.as_slice(), 10_000, options);
        let mut rows = Vec::new();
        while let Some(row) = reader.next_row().unwrap() {
            rows.push(row);
        }
        rows
    }

    fn csv_rows<S: AsRef<[u8]>>(
        chunks: &[S],
        options: CopyTextOptions,
    ) -> Vec<Vec<Option<Vec<u8>>>> {
        let stream = copy_stream(chunks);
        let mut reader = CopyRowReader::new_csv(stream.as_slice(), 10_000, options);
        let mut rows = Vec::new();
        while let Some(row) = reader.next_row().unwrap() {
            rows.push(row);
        }
        rows
    }

    #[test]
    fn text_copy_rows_across_chunks() {
        let data: &[u8] = b"1\thello\t\\N\n2\twor\\tld\t\\\\N\n";
        let chunks: Vec<&[u8]> = data.chunks(3).collect();
        assert_eq!(
            text_rows(&chunks, CopyTextOptions::text()),
            vec![
                vec![Some(b"1".to_vec()), Some(b"hello".to_vec()), None],
                vec![
                    Some(b"2".to_vec()),
                    Some(b"wor\tld".to_vec()),
                    Some(b"\\N".to_vec())
                ],
            ]
        );
    }

    #[test]
    fn text_copy_escape_sequences() {
        let rows = text_rows(
            &[b"\\101\\x42\\n\\r\\b\\f\\v\\\\\n"],
            CopyTextOptions::text(),
        );
        assert_eq!(
            rows,
            vec![vec![Some(vec![b'A', b'B', b'\n', b'\r', 8, 12, 11, b'\\'])]]
        );
    }

    #[test]
    fn text_copy_header_is_skipped() {
        let mut options = CopyTextOptions::text();
        options.header = true;
        let rows = text_rows(&[b"h1\th2\n1\t2\n"], options);
        assert_eq!(rows, vec![vec![Some(b"1".to_vec()), Some(b"2".to_vec())]]);
    }

    #[test]
    fn text_copy_null_at_end_of_stream() {
        let rows = text_rows(&[b"a\t\\N"], CopyTextOptions::text());
        assert_eq!(rows, vec![vec![Some(b"a".to_vec()), None]]);
    }

    #[test]
    fn text_copy_empty_null_marker_and_raw_escapes() {
        let mut options = CopyTextOptions::text();
        options.null_marker.clear();
        let input = b"\talpha\t\n\\t\tX\t";
        let chunks: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(
            text_rows(&chunks, options),
            vec![
                vec![None, Some(b"alpha".to_vec()), None],
                vec![Some(b"\t".to_vec()), Some(b"X".to_vec()), None],
            ]
        );

        let mut options = CopyTextOptions::text();
        options.null_marker = b"NULL".to_vec();
        let input = b"NULL\t\\116ULL\tNULLx\n";
        let chunks: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(
            text_rows(&chunks, options),
            vec![vec![None, Some(b"NULL".to_vec()), Some(b"NULLx".to_vec())]]
        );

        let mut options = CopyTextOptions::text();
        options.null_marker = b"\\".to_vec();
        let input = b"\\\t\\\\\t\\\tX\tZ\n";
        let chunks: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(
            text_rows(&chunks, options),
            vec![vec![
                Some(b"\t\\".to_vec()),
                Some(b"\tX".to_vec()),
                Some(b"Z".to_vec()),
            ]]
        );
    }

    #[test]
    fn text_copy_trailing_escape_at_eof() {
        let mut options = CopyTextOptions::text();
        options.null_marker = b"\\".to_vec();
        assert_eq!(text_rows(&[b"\\"], options), vec![vec![Some(Vec::new())]]);

        let mut options = CopyTextOptions::text();
        options.null_marker.clear();
        assert_eq!(text_rows(&[b"\\"], options), vec![vec![None]]);
    }

    #[test]
    fn text_copy_preserves_escaped_carriage_return_at_line_end() {
        let input = b"\\r\n\\r\r\n";
        let chunks: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(
            text_rows(&chunks, CopyTextOptions::text()),
            vec![vec![Some(vec![b'\r'])], vec![Some(vec![b'\r'])]]
        );
    }

    #[test]
    fn csv_copy_rows_with_embedded_newline() {
        let rows = csv_rows(&[b"a,b\n\"x,y\",\"line\nbreak\"\n"], CopyTextOptions::csv());
        assert_eq!(
            rows,
            vec![
                vec![Some(b"a".to_vec()), Some(b"b".to_vec())],
                vec![Some(b"x,y".to_vec()), Some(b"line\nbreak".to_vec())],
            ]
        );
    }

    #[test]
    fn csv_copy_distinguishes_null_and_empty() {
        let rows = csv_rows(&[b",\"\"\n"], CopyTextOptions::csv());
        assert_eq!(rows, vec![vec![None, Some(Vec::new())]]);
    }

    #[test]
    fn csv_copy_respects_custom_null_quote_and_escape() {
        let mut options = CopyTextOptions::csv();
        options.delimiter = b'|';
        options.quote = b'\'';
        options.escape = b'!';
        options.null_marker = b"NULL".to_vec();
        let input = b"NULL||''|'NULL'|NULLx|'a!'b!!c!x'|pre'mid'post|'line\r'\nNULL";
        let chunks: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(
            csv_rows(&chunks, options),
            vec![
                vec![
                    None,
                    Some(Vec::new()),
                    Some(Vec::new()),
                    Some(b"NULL".to_vec()),
                    Some(b"NULLx".to_vec()),
                    Some(b"a'b!c!x".to_vec()),
                    Some(b"premidpost".to_vec()),
                    Some(b"line\r".to_vec()),
                ],
                vec![None],
            ]
        );
    }

    #[test]
    fn csv_copy_custom_quote_can_also_be_escape() {
        let mut options = CopyTextOptions::csv();
        options.quote = b'\'';
        options.escape = b'\'';
        let input = b"'a''b',,'',x'y'z";
        let chunks: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(
            csv_rows(&chunks, options),
            vec![vec![
                Some(b"a'b".to_vec()),
                None,
                Some(Vec::new()),
                Some(b"xyz".to_vec()),
            ]]
        );
    }

    #[test]
    fn csv_copy_header_is_skipped() {
        let mut options = CopyTextOptions::csv();
        options.header = true;
        let rows = csv_rows(&[b"a,b\n1,2\n"], options);
        assert_eq!(rows, vec![vec![Some(b"1".to_vec()), Some(b"2".to_vec())]]);
    }

    #[test]
    fn csv_doubled_quote_split_across_chunks() {
        let data: &[u8] = b"\"a\"\"b\"\n";
        // Split between the two quotes of the doubled pair.
        let rows = csv_rows(&[&data[..3], &data[3..]], CopyTextOptions::csv());
        assert_eq!(rows, vec![vec![Some(b"a\"b".to_vec())]]);
    }

    #[test]
    fn csv_unterminated_quote_is_an_error() {
        let stream = copy_stream(&[b"\"abc"]);
        let mut reader = CopyRowReader::new_csv(stream.as_slice(), 1024, CopyTextOptions::csv());
        assert!(matches!(reader.next_row(), Err(PgWireError::Protocol(_))));
    }

    fn binary_stream<S: AsRef<[u8]>>(chunks: &[S]) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend_from_slice(&frame(b'd', chunk.as_ref()));
        }
        out.extend_from_slice(&frame(b'c', &[]));
        out
    }

    #[test]
    fn binary_copy_rows() {
        let header = copy_binary_header(0, &[]);
        let row1 = copy_binary_row(&[Some(b"ab"), None]);
        let row2 = copy_binary_row(&[Some(b"c")]);
        let trailer = copy_binary_trailer();
        let stream = binary_stream(&[&header, &row1, &row2, &trailer]);
        let mut reader = CopyBinaryReader::new(stream.as_slice(), 10_000, 10_000);
        assert_eq!(
            reader.next_row().unwrap(),
            Some(vec![Some(b"ab".to_vec()), None])
        );
        assert_eq!(reader.next_row().unwrap(), Some(vec![Some(b"c".to_vec())]));
        assert_eq!(reader.next_row().unwrap(), None);
        assert!(reader.is_finished());
        assert_eq!(reader.flags(), 0);
    }

    #[test]
    fn binary_copy_skips_row_oids_when_flagged() {
        let header = copy_binary_header(0x0001_0000, &[]);
        let row = vec![0, 1, 0, 0, 0, 4, 0, 0, 0, 7, 0, 0, 0, 1, b'x'];
        let trailer = copy_binary_trailer();
        let stream = binary_stream(&[&header, &row, &trailer]);
        let mut reader = CopyBinaryReader::new(stream.as_slice(), 10_000, 10_000);
        assert_eq!(reader.next_row().unwrap(), Some(vec![Some(b"x".to_vec())]));
        assert_eq!(reader.flags(), 0x0001_0000);
        assert_eq!(reader.next_row().unwrap(), None);
    }

    #[test]
    fn binary_copy_ignores_noncritical_flags_and_rejects_critical_flags() {
        let trailer = copy_binary_trailer();
        let header = copy_binary_header(0xffff, &[]);
        let stream = binary_stream(&[&header, &trailer]);
        let mut reader = CopyBinaryReader::new(stream.as_slice(), 1024, 1024);
        assert_eq!(reader.next_row().unwrap(), None);
        assert_eq!(reader.flags(), 0xffff);

        for flag in [0x0002_0000, i32::MIN] {
            let header = copy_binary_header(flag, &[]);
            let stream = binary_stream(&[&header, &trailer]);
            let mut reader = CopyBinaryReader::new(stream.as_slice(), 1024, 1024);
            assert!(matches!(reader.next_row(), Err(PgWireError::Protocol(_))));
        }
    }

    #[test]
    fn binary_copy_oid_lengths_and_fragmentation() {
        let mut data = copy_binary_header(0x0001_0001, &[]);
        for oid in [None, Some(&b""[..]), Some(&b"abcdefgh"[..])] {
            let row = copy_binary_row(&[oid, Some(b"x")]);
            data.extend_from_slice(&1i16.to_be_bytes());
            data.extend_from_slice(&row[2..]);
        }
        data.extend_from_slice(&copy_binary_trailer());
        let chunks: Vec<&[u8]> = data.chunks(1).collect();
        let stream = binary_stream(&chunks);
        let mut reader = CopyBinaryReader::new(stream.as_slice(), 1024, 1024);
        for _ in 0..3 {
            assert_eq!(reader.next_row().unwrap(), Some(vec![Some(b"x".to_vec())]));
        }
        assert_eq!(reader.next_row().unwrap(), None);
        assert_eq!(reader.flags(), 0x0001_0001);
    }

    #[test]
    fn binary_copy_rejects_invalid_or_oversized_oid() {
        let header = copy_binary_header(0x0001_0000, &[]);
        for row in [vec![0, 0, 255, 255, 255, 254], vec![0, 0, 0, 0, 0, 4, 1, 2]] {
            let stream = binary_stream(&[&header, &row]);
            let mut reader = CopyBinaryReader::new(stream.as_slice(), 1024, 1024);
            assert!(matches!(reader.next_row(), Err(PgWireError::Protocol(_))));
        }
        let mut row = vec![0, 0, 0, 0, 0, 16];
        row.extend_from_slice(&[0; 16]);
        let stream = binary_stream(&[&header, &row]);
        let mut reader = CopyBinaryReader::new(stream.as_slice(), 1024, 20);
        assert!(matches!(
            reader.next_row(),
            Err(PgWireError::TooLarge { .. })
        ));
    }

    #[test]
    fn binary_copy_rejects_bad_signature() {
        let mut header = copy_binary_header(0, &[]);
        header[0] = b'X';
        let trailer = copy_binary_trailer();
        let stream = binary_stream(&[&header, &trailer]);
        let mut reader = CopyBinaryReader::new(stream.as_slice(), 10_000, 10_000);
        assert!(matches!(reader.next_row(), Err(PgWireError::Protocol(_))));
    }

    #[test]
    fn binary_copy_reports_truncation() {
        let header = copy_binary_header(0, &[]);
        let stream = binary_stream(&[&header]);
        let mut reader = CopyBinaryReader::new(stream.as_slice(), 10_000, 10_000);
        assert!(matches!(reader.next_row(), Err(PgWireError::Protocol(_))));
    }

    #[test]
    fn copy_row_reader_bounds_row_length() {
        let mut options = CopyTextOptions::text();
        options.max_row_len = 4;
        let stream = copy_stream(&[b"123456789"]);
        let mut reader = CopyRowReader::new_text(stream.as_slice(), 1024, options);
        assert!(matches!(
            reader.next_row(),
            Err(PgWireError::TooLarge { .. })
        ));
    }

    #[test]
    fn copy_row_reader_reports_client_fail() {
        let stream = frame(b'f', b"no\0");
        let mut reader = CopyRowReader::new_text(stream.as_slice(), 1024, CopyTextOptions::text());
        assert!(matches!(reader.next_row(), Err(PgWireError::Protocol(_))));
    }
}
