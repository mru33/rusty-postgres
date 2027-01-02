//! Small internal helpers shared by the protocol modules.

use std::io::Read;

use crate::PgWireError;

/// Appends `s` to `out` as a NUL-terminated C string.
///
/// An interior NUL cannot be represented on the wire, so this is lossy: the
/// string is truncated at its first NUL byte. Callers that need to reject such
/// input should validate it before calling.
pub(crate) fn push_cstr(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    out.extend_from_slice(&bytes[..end]);
    out.push(0);
}

/// Frames a backend message: tag byte, `i32` length (including itself), payload.
///
/// A payload that cannot fit in an `i32` length is truncated; PostgreSQL
/// messages are limited to 1 GiB in practice.
pub(crate) fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 4 + payload.len());
    frame_into(&mut out, tag, payload);
    out
}

/// Appends a framed backend message to `out`, reusing its capacity.
///
/// This is the append-in-place counterpart of [`frame`]; callers that build
/// several messages into one output buffer use it to avoid a temporary
/// allocation per message.
pub(crate) fn frame_into(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    let max_payload = i32::MAX as usize - 4;
    let payload = if payload.len() > max_payload {
        &payload[..max_payload]
    } else {
        payload
    };
    let len = i32::try_from(payload.len() + 4).unwrap_or(i32::MAX);
    out.reserve(1 + 4 + payload.len());
    out.push(tag);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
}

/// Reads exactly `len` bytes into a fresh `Vec`.
///
/// Allocation failure is reported as [`PgWireError::Io`] with
/// [`std::io::ErrorKind::OutOfMemory`] instead of aborting the process.
pub(crate) fn read_payload<R: Read>(reader: &mut R, len: usize) -> Result<Vec<u8>, PgWireError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| {
        PgWireError::Io(std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "cannot allocate protocol message buffer",
        ))
    })?;
    buf.resize(len, 0);
    reader.read_exact(&mut buf)?;
    Ok(buf)
}

/// A bounds-checked cursor over a message payload.
pub(crate) struct PayloadReader<'a> {
    data: &'a [u8],
}

impl<'a> PayloadReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    pub(crate) fn take(&mut self, len: usize) -> Result<&'a [u8], PgWireError> {
        if self.data.len() < len {
            return Err(PgWireError::Protocol("truncated message payload"));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, PgWireError> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn i16(&mut self) -> Result<i16, PgWireError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| PgWireError::Protocol("truncated i16"))?;
        Ok(i16::from_be_bytes(bytes))
    }

    pub(crate) fn u16(&mut self) -> Result<u16, PgWireError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| PgWireError::Protocol("truncated u16"))?;
        Ok(u16::from_be_bytes(bytes))
    }

    pub(crate) fn i32(&mut self) -> Result<i32, PgWireError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| PgWireError::Protocol("truncated i32"))?;
        Ok(i32::from_be_bytes(bytes))
    }

    pub(crate) fn cstring(&mut self) -> Result<&'a str, PgWireError> {
        let end = self
            .data
            .iter()
            .position(|&byte| byte == 0)
            .ok_or(PgWireError::Protocol(
                "unterminated string in message payload",
            ))?;
        let bytes = &self.data[..end];
        self.data = &self.data[end + 1..];
        std::str::from_utf8(bytes).map_err(|_| PgWireError::InvalidUtf8)
    }

    pub(crate) fn finish(&self) -> Result<(), PgWireError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(PgWireError::Protocol("trailing bytes in message payload"))
        }
    }

    pub(crate) fn expect_empty(&self) -> Result<(), PgWireError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(PgWireError::Protocol("unexpected payload in message"))
        }
    }
}
