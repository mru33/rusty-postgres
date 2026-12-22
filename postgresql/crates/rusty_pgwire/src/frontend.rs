//! Frontend (client-to-server) message parsing and encoding.

use std::io::Read;

use crate::PgWireError;
use crate::util::{frame, push_cstr, read_payload};

/// Default upper bound for a frontend message, in bytes: 16 MiB.
///
/// The bound applies to the length field, which includes itself but excludes
/// the tag byte. It is large enough for bulk `COPY` data yet small enough that
/// a hostile peer cannot exhaust memory with a single length claim.
pub const DEFAULT_MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;

/// A decoded frontend (client-to-server) message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrontendMessage {
    /// Simple query (`'Q'`).
    Query(String),
    /// Terminate (`'X'`).
    Terminate,
    /// Extended-protocol Parse (`'P'`).
    Parse {
        /// Prepared statement name; empty for the unnamed statement.
        name: String,
        /// SQL text.
        query: String,
        /// Type OIDs for the statement parameters, in order.
        parameter_types: Vec<i32>,
    },
    /// Extended-protocol Bind (`'B'`).
    ///
    /// The payload is kept raw because binding involves parameter formats,
    /// parameter values and result formats that are not needed yet.
    Bind {
        /// Raw payload after the length header.
        payload: Vec<u8>,
    },
    /// Extended-protocol Describe (`'D'`).
    Describe {
        /// Whether the name refers to a statement or a portal.
        target: StatementTarget,
        /// Statement or portal name; empty for the unnamed one.
        name: String,
    },
    /// Extended-protocol Execute (`'E'`).
    Execute {
        /// Portal name; empty for the unnamed portal.
        portal: String,
        /// Maximum rows to return, or `0` for no limit.
        max_rows: i32,
    },
    /// Sync (`'S'`): end of an extended-protocol batch.
    Sync,
    /// Flush (`'H'`): force pending output to be sent.
    Flush,
    /// Extended-protocol Close (`'C'`).
    Close {
        /// Whether the name refers to a statement or a portal.
        target: StatementTarget,
        /// Statement or portal name; empty for the unnamed one.
        name: String,
    },
    /// Copy data (`'d'`), kept raw.
    CopyData(Vec<u8>),
    /// Copy done (`'c'`).
    CopyDone,
    /// Copy failed (`'f'`) with the client's reason.
    CopyFail(String),
    /// A password response (`'p'`), kept raw.
    ///
    /// In the default [`PasswordMode::Password`] mode this is the cleartext or
    /// MD5 password payload, typically NUL-terminated. SASL messages are
    /// decoded into [`FrontendMessage::SaslInitialResponse`] and
    /// [`FrontendMessage::SaslResponse`] when the matching mode is selected.
    PasswordMessage(Vec<u8>),
    /// First SASL message (`'p'`): mechanism name and optional initial data.
    SaslInitialResponse {
        /// SASL mechanism, such as `SCRAM-SHA-256`.
        mechanism: String,
        /// Initial response bytes; empty when the client sent none.
        data: Vec<u8>,
    },
    /// A subsequent SASL message (`'p'`): opaque challenge response bytes.
    SaslResponse(Vec<u8>),
    /// A message with a tag this codec does not decode.
    Unknown {
        /// The raw tag byte.
        tag: u8,
        /// Raw payload after the length header.
        payload: Vec<u8>,
    },
}

/// Whether a Describe or Close message refers to a statement or a portal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatementTarget {
    /// A prepared statement (`'S'`).
    Statement,
    /// A portal (`'P'`).
    Portal,
}

impl StatementTarget {
    fn from_byte(byte: u8) -> Result<Self, PgWireError> {
        match byte {
            b'S' => Ok(Self::Statement),
            b'P' => Ok(Self::Portal),
            _ => Err(PgWireError::Protocol(
                "invalid statement or portal target in frontend message",
            )),
        }
    }
}

/// How the next `'p'` (PasswordMessage) payload should be decoded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PasswordMode {
    /// Cleartext or MD5 password; the payload is kept raw.
    #[default]
    Password,
    /// First SASL message: mechanism name plus optional initial response.
    SaslInitial,
    /// Subsequent SASL message: opaque response bytes.
    SaslResponse,
}

/// Reads one frontend message using [`DEFAULT_MAX_MESSAGE_LEN`] and
/// [`PasswordMode::Password`].
///
/// # Errors
///
/// Returns [`PgWireError::TooLarge`] if the claimed length exceeds the limit,
/// [`PgWireError::Protocol`] for malformed messages,
/// [`PgWireError::InvalidUtf8`] for non-UTF-8 strings, and
/// [`PgWireError::Io`] for I/O failures such as a truncated message.
pub fn read_frontend_message<R: Read>(reader: &mut R) -> Result<FrontendMessage, PgWireError> {
    read_frontend_message_with(reader, DEFAULT_MAX_MESSAGE_LEN, PasswordMode::Password)
}

/// Reads one frontend message with an explicit length limit.
///
/// # Errors
///
/// Same as [`read_frontend_message`], with [`PgWireError::TooLarge`] comparing
/// against `max`.
pub fn read_frontend_message_with_max<R: Read>(
    reader: &mut R,
    max: usize,
) -> Result<FrontendMessage, PgWireError> {
    read_frontend_message_with(reader, max, PasswordMode::Password)
}

/// Reads one frontend message with an explicit length limit and password mode.
///
/// # Errors
///
/// Same as [`read_frontend_message`], with [`PgWireError::TooLarge`] comparing
/// against `max`.
pub fn read_frontend_message_with<R: Read>(
    reader: &mut R,
    max: usize,
    password_mode: PasswordMode,
) -> Result<FrontendMessage, PgWireError> {
    let mut tag = [0u8; 1];
    reader.read_exact(&mut tag)?;
    let tag = tag[0];

    let mut length_bytes = [0u8; 4];
    reader.read_exact(&mut length_bytes)?;
    let claimed = i32::from_be_bytes(length_bytes);
    if claimed < 4 {
        return Err(PgWireError::Protocol(
            "frontend message length is smaller than 4",
        ));
    }
    let claimed = claimed as usize;
    if claimed > max {
        return Err(PgWireError::TooLarge { len: claimed, max });
    }

    let payload = read_payload(reader, claimed - 4)?;
    decode_frontend(tag, &payload, password_mode)
}

fn decode_frontend(
    tag: u8,
    payload: &[u8],
    password_mode: PasswordMode,
) -> Result<FrontendMessage, PgWireError> {
    let mut reader = PayloadReader::new(payload);
    let message = match tag {
        b'Q' => {
            let query = reader.cstring()?.to_owned();
            reader.finish()?;
            FrontendMessage::Query(query)
        }
        b'X' => {
            reader.expect_empty()?;
            FrontendMessage::Terminate
        }
        b'P' => {
            let name = reader.cstring()?.to_owned();
            let query = reader.cstring()?.to_owned();
            let count = reader.i16()?;
            if count < 0 {
                return Err(PgWireError::Protocol(
                    "negative parameter count in Parse message",
                ));
            }
            let mut parameter_types = Vec::with_capacity(count as usize);
            for _ in 0..count {
                parameter_types.push(reader.i32()?);
            }
            reader.finish()?;
            FrontendMessage::Parse {
                name,
                query,
                parameter_types,
            }
        }
        b'B' => FrontendMessage::Bind {
            payload: reader.rest().to_vec(),
        },
        b'D' => {
            let target = StatementTarget::from_byte(reader.u8()?)?;
            let name = reader.cstring()?.to_owned();
            reader.finish()?;
            FrontendMessage::Describe { target, name }
        }
        b'E' => {
            let portal = reader.cstring()?.to_owned();
            let max_rows = reader.i32()?;
            reader.finish()?;
            FrontendMessage::Execute { portal, max_rows }
        }
        b'S' => {
            reader.expect_empty()?;
            FrontendMessage::Sync
        }
        b'H' => {
            reader.expect_empty()?;
            FrontendMessage::Flush
        }
        b'C' => {
            let target = StatementTarget::from_byte(reader.u8()?)?;
            let name = reader.cstring()?.to_owned();
            reader.finish()?;
            FrontendMessage::Close { target, name }
        }
        b'd' => FrontendMessage::CopyData(reader.rest().to_vec()),
        b'c' => {
            reader.expect_empty()?;
            FrontendMessage::CopyDone
        }
        b'f' => {
            let reason = reader.cstring()?.to_owned();
            reader.finish()?;
            FrontendMessage::CopyFail(reason)
        }
        b'p' => match password_mode {
            PasswordMode::Password => FrontendMessage::PasswordMessage(reader.rest().to_vec()),
            PasswordMode::SaslInitial => {
                let mechanism = reader.cstring()?.to_owned();
                let len = reader.i32()?;
                let data = if len == -1 {
                    Vec::new()
                } else if len < 0 {
                    return Err(PgWireError::Protocol(
                        "invalid SASL initial response length",
                    ));
                } else {
                    reader.take(len as usize)?.to_vec()
                };
                reader.finish()?;
                FrontendMessage::SaslInitialResponse { mechanism, data }
            }
            PasswordMode::SaslResponse => FrontendMessage::SaslResponse(reader.rest().to_vec()),
        },
        _ => FrontendMessage::Unknown {
            tag,
            payload: reader.rest().to_vec(),
        },
    };
    Ok(message)
}

/// A bounds-checked cursor over a message payload.
struct PayloadReader<'a> {
    data: &'a [u8],
}

impl<'a> PayloadReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], PgWireError> {
        if self.data.len() < len {
            return Err(PgWireError::Protocol("truncated frontend message payload"));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, PgWireError> {
        Ok(self.take(1)?[0])
    }

    fn i16(&mut self) -> Result<i16, PgWireError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| PgWireError::Protocol("truncated i16"))?;
        Ok(i16::from_be_bytes(bytes))
    }

    fn i32(&mut self) -> Result<i32, PgWireError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| PgWireError::Protocol("truncated i32"))?;
        Ok(i32::from_be_bytes(bytes))
    }

    fn cstring(&mut self) -> Result<&'a str, PgWireError> {
        let end = self
            .data
            .iter()
            .position(|&byte| byte == 0)
            .ok_or(PgWireError::Protocol(
                "unterminated string in frontend message",
            ))?;
        let bytes = &self.data[..end];
        self.data = &self.data[end + 1..];
        std::str::from_utf8(bytes).map_err(|_| PgWireError::InvalidUtf8)
    }

    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.data)
    }

    fn finish(&self) -> Result<(), PgWireError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(PgWireError::Protocol("trailing bytes in frontend message"))
        }
    }

    fn expect_empty(&self) -> Result<(), PgWireError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(PgWireError::Protocol(
                "unexpected payload in frontend message",
            ))
        }
    }
}

/// Encodes a simple query message.
///
/// An interior NUL in `query` is truncated at the first NUL, as described in
/// the crate-level documentation.
pub fn encode_query(query: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(query.len() + 1);
    push_cstr(&mut payload, query);
    frame(b'Q', &payload)
}

/// Encodes a Terminate message.
pub fn encode_terminate() -> Vec<u8> {
    frame(b'X', &[])
}

/// Encodes a password response message from raw bytes.
///
/// A cleartext password should be NUL-terminated; MD5 and SASL payloads are
/// passed through unchanged.
pub fn encode_password(password: &[u8]) -> Vec<u8> {
    frame(b'p', password)
}

/// Encodes a Sync message.
pub fn encode_sync() -> Vec<u8> {
    frame(b'S', &[])
}

/// Encodes a Flush message.
pub fn encode_flush() -> Vec<u8> {
    frame(b'H', &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::frame;

    #[test]
    fn simple_query_framing() {
        let bytes = encode_query("SELECT 1");
        assert_eq!(&bytes, b"Q\0\0\0\x0dSELECT 1\0");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Query("SELECT 1".to_owned())
        );
    }

    #[test]
    fn terminate() {
        let bytes = encode_terminate();
        assert_eq!(&bytes, b"X\0\0\0\x04");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Terminate
        );
    }

    #[test]
    fn parse_message() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"stmt\0SELECT $1\0");
        payload.extend_from_slice(&1i16.to_be_bytes());
        payload.extend_from_slice(&23i32.to_be_bytes());
        let bytes = frame(b'P', &payload);
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Parse {
                name: "stmt".to_owned(),
                query: "SELECT $1".to_owned(),
                parameter_types: vec![23],
            }
        );
    }

    #[test]
    fn describe_execute_sync_and_close() {
        let bytes = frame(b'D', b"Pportal\0");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Describe {
                target: StatementTarget::Portal,
                name: "portal".to_owned(),
            }
        );

        let mut payload = Vec::new();
        payload.extend_from_slice(b"portal\0");
        payload.extend_from_slice(&100i32.to_be_bytes());
        let bytes = frame(b'E', &payload);
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Execute {
                portal: "portal".to_owned(),
                max_rows: 100,
            }
        );

        let bytes = encode_sync();
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Sync
        );

        let bytes = frame(b'C', b"Pportal\0");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Close {
                target: StatementTarget::Portal,
                name: "portal".to_owned(),
            }
        );
    }

    #[test]
    fn copy_messages() {
        let bytes = frame(b'd', b"raw copy bytes");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::CopyData(b"raw copy bytes".to_vec())
        );

        let bytes = frame(b'c', &[]);
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::CopyDone
        );

        let bytes = frame(b'f', b"disk full\0");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::CopyFail("disk full".to_owned())
        );
    }

    #[test]
    fn unknown_tag_is_preserved() {
        let bytes = frame(b'Z', b"whatever");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Unknown {
                tag: b'Z',
                payload: b"whatever".to_vec(),
            }
        );
    }

    #[test]
    fn password_modes() {
        let bytes = frame(b'p', b"secret\0");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::PasswordMessage(b"secret\0".to_vec())
        );

        let data = b"n,,n=,r=abc";
        let mut payload = Vec::new();
        payload.extend_from_slice(b"SCRAM-SHA-256\0");
        payload.extend_from_slice(&(data.len() as i32).to_be_bytes());
        payload.extend_from_slice(data);
        let bytes = frame(b'p', &payload);
        assert_eq!(
            read_frontend_message_with(
                &mut bytes.as_slice(),
                DEFAULT_MAX_MESSAGE_LEN,
                PasswordMode::SaslInitial,
            )
            .unwrap(),
            FrontendMessage::SaslInitialResponse {
                mechanism: "SCRAM-SHA-256".to_owned(),
                data: data.to_vec(),
            }
        );

        let bytes = frame(b'p', b"client-final-response");
        assert_eq!(
            read_frontend_message_with(
                &mut bytes.as_slice(),
                DEFAULT_MAX_MESSAGE_LEN,
                PasswordMode::SaslResponse,
            )
            .unwrap(),
            FrontendMessage::SaslResponse(b"client-final-response".to_vec())
        );
    }

    #[test]
    fn oversized_message_rejected() {
        let len = DEFAULT_MAX_MESSAGE_LEN + 1;
        let mut bytes = vec![b'Q'];
        bytes.extend_from_slice(&(len as i32).to_be_bytes());
        match read_frontend_message(&mut bytes.as_slice()) {
            Err(PgWireError::TooLarge { len: got, max }) => {
                assert_eq!(got, len);
                assert_eq!(max, DEFAULT_MAX_MESSAGE_LEN);
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn truncated_message_is_clean_io_error() {
        let mut bytes = vec![b'Q'];
        bytes.extend_from_slice(&100i32.to_be_bytes());
        bytes.extend_from_slice(b"SELECT");
        match read_frontend_message(&mut bytes.as_slice()) {
            Err(PgWireError::Io(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
            }
            other => panic!("expected Io(UnexpectedEof), got {other:?}"),
        }
    }

    #[test]
    fn length_too_small_rejected() {
        let bytes = [b'Q', 0, 0, 0, 3];
        assert!(matches!(
            read_frontend_message(&mut bytes.as_slice()),
            Err(PgWireError::Protocol(_))
        ));
    }

    #[test]
    fn malformed_payloads_rejected() {
        let cases: Vec<Vec<u8>> = vec![
            // Query without terminator.
            frame(b'Q', b"SELECT 1"),
            // Query with trailing bytes after the terminator.
            frame(b'Q', b"SELECT 1\0junk"),
            // Terminate with a payload.
            frame(b'X', b"x"),
            // Describe with an invalid target.
            frame(b'D', b"Xname\0"),
            // Parse with a negative parameter count.
            frame(b'P', b"\0\0\xff\xff"),
            // Parse claiming more OIDs than present.
            frame(b'P', b"\0\0\0\x02\0\0\0\x17"),
        ];
        for bytes in cases {
            let result = read_frontend_message(&mut bytes.as_slice());
            assert!(
                matches!(result, Err(PgWireError::Protocol(_))),
                "expected Protocol error for {bytes:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn non_utf8_query_rejected() {
        let bytes = frame(b'Q', b"\xff\0");
        assert!(matches!(
            read_frontend_message(&mut bytes.as_slice()),
            Err(PgWireError::InvalidUtf8)
        ));
    }
}
