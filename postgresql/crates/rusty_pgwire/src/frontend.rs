//! Frontend (client-to-server) message parsing and encoding.

use std::io::Read;

use crate::PgWireError;
use crate::function::FunctionCall;
use crate::messages::{BindMessage, CloseMessage, DescribeMessage, ExecuteMessage, ParseMessage};
use crate::util::{PayloadReader, frame, push_cstr, read_payload};

/// Default upper bound for a frontend message, in bytes: 16 MiB.
///
/// The bound applies to the length field, which includes itself but excludes
/// the tag byte. It is large enough for bulk `COPY` data while remaining small
/// enough that a hostile peer cannot exhaust memory with a single length claim.
pub const DEFAULT_MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;

/// A decoded frontend (client-to-server) message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrontendMessage {
    /// Simple query (`'Q'`).
    Query(String),
    /// Terminate (`'X'`).
    Terminate,
    /// Extended-protocol Parse (`'P'`).
    Parse(ParseMessage),
    /// Function call (`'F'`).
    FunctionCall(FunctionCall),
    /// Extended-protocol Bind (`'B'`).
    Bind(BindMessage),
    /// Extended-protocol Describe (`'D'`).
    Describe(DescribeMessage),
    /// Extended-protocol Execute (`'E'`).
    Execute(ExecuteMessage),
    /// Sync (`'S'`): end of an extended-protocol batch.
    Sync,
    /// Flush (`'H'`): force pending output to be sent.
    Flush,
    /// Extended-protocol Close (`'C'`).
    Close(CloseMessage),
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
    pub(crate) fn from_byte(byte: u8) -> Result<Self, PgWireError> {
        match byte {
            b'S' => Ok(Self::Statement),
            b'P' => Ok(Self::Portal),
            _ => Err(PgWireError::Protocol(
                "invalid statement or portal target in frontend message",
            )),
        }
    }

    /// The single-byte wire representation.
    pub fn as_byte(self) -> u8 {
        match self {
            Self::Statement => b'S',
            Self::Portal => b'P',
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
    // Read the tag and length as one 5-byte header. Issuing a single
    // `read_exact` for the whole header keeps the common case to one header
    // read instead of separate 1-byte and 4-byte reads (and therefore one
    // fewer socket recv syscall per message).
    let mut header = [0u8; 5];
    reader.read_exact(&mut header)?;
    let tag = header[0];
    let claimed = i32::from_be_bytes([header[1], header[2], header[3], header[4]]);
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
    decode_frontend(tag, payload, password_mode)
}

/// Decodes a simple-query payload (`<query>\0`), reusing the payload's
/// allocation for the query string.
fn decode_query(payload: Vec<u8>) -> Result<FrontendMessage, PgWireError> {
    let payload_len = payload.len();
    let nul = payload
        .iter()
        .position(|&byte| byte == 0)
        .ok_or(PgWireError::Protocol(
            "unterminated string in message payload",
        ))?;
    // `CString` semantics: only the bytes before the first NUL are text.
    // Truncating before `String::from_utf8` both validates exactly the query
    // bytes and lets the resulting `String` reuse the payload buffer.
    let mut bytes = payload;
    bytes.truncate(nul);
    let query = String::from_utf8(bytes).map_err(|_| PgWireError::InvalidUtf8)?;
    // The terminating NUL must be the final payload byte (`finish`).
    if nul + 1 != payload_len {
        return Err(PgWireError::Protocol(
            "trailing bytes in message payload",
        ));
    }
    Ok(FrontendMessage::Query(query))
}

fn decode_frontend(
    tag: u8,
    payload: Vec<u8>,
    password_mode: PasswordMode,
) -> Result<FrontendMessage, PgWireError> {
    let message = match tag {
        b'Q' => decode_query(payload)?,
        b'X' => {
            PayloadReader::new(&payload).expect_empty()?;
            FrontendMessage::Terminate
        }
        b'P' => FrontendMessage::Parse(ParseMessage::parse(&payload)?),
        b'B' => FrontendMessage::Bind(BindMessage::parse(&payload)?),
        b'F' => FrontendMessage::FunctionCall(FunctionCall::parse(&payload)?),
        b'D' => FrontendMessage::Describe(DescribeMessage::parse(&payload)?),
        b'E' => FrontendMessage::Execute(ExecuteMessage::parse(&payload)?),
        b'S' => {
            PayloadReader::new(&payload).expect_empty()?;
            FrontendMessage::Sync
        }
        b'H' => {
            PayloadReader::new(&payload).expect_empty()?;
            FrontendMessage::Flush
        }
        b'C' => FrontendMessage::Close(CloseMessage::parse(&payload)?),
        // These messages carry the raw payload unchanged; move the buffer
        // instead of copying it into a second Vec.
        b'd' => FrontendMessage::CopyData(payload),
        b'c' => {
            PayloadReader::new(&payload).expect_empty()?;
            FrontendMessage::CopyDone
        }
        b'f' => {
            let mut reader = PayloadReader::new(&payload);
            let reason = reader.cstring()?.to_owned();
            reader.finish()?;
            FrontendMessage::CopyFail(reason)
        }
        b'p' => match password_mode {
            PasswordMode::Password => FrontendMessage::PasswordMessage(payload),
            PasswordMode::SaslInitial => {
                let mut reader = PayloadReader::new(&payload);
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
            PasswordMode::SaslResponse => FrontendMessage::SaslResponse(payload),
        },
        _ => FrontendMessage::Unknown { tag, payload },
    };
    Ok(message)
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

/// Encodes a `CopyData` message carrying one chunk of COPY payload.
pub fn encode_copy_data(data: &[u8]) -> Vec<u8> {
    frame(b'd', data)
}

/// Encodes a `CopyDone` message.
pub fn encode_copy_done() -> Vec<u8> {
    frame(b'c', &[])
}

/// Encodes a `CopyFail` message with the client's reason.
///
/// An interior NUL in `reason` is truncated at the first NUL, as described in
/// the crate-level documentation.
pub fn encode_copy_fail(reason: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(reason.len() + 1);
    push_cstr(&mut payload, reason);
    frame(b'f', &payload)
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
            FrontendMessage::Parse(ParseMessage {
                name: "stmt".to_owned(),
                query: "SELECT $1".to_owned(),
                parameter_types: vec![23],
            })
        );
    }

    #[test]
    fn function_call_message() {
        let call = FunctionCall::new(99)
            .with_argument(Some(b"x".to_vec()), 0)
            .with_result_format(1);
        let bytes = call.encode();
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::FunctionCall(call)
        );
    }

    #[test]
    fn describe_execute_sync_and_close() {
        let bytes = frame(b'D', b"Pportal\0");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Describe(DescribeMessage::new(StatementTarget::Portal, "portal"))
        );

        let mut payload = Vec::new();
        payload.extend_from_slice(b"portal\0");
        payload.extend_from_slice(&100i32.to_be_bytes());
        let bytes = frame(b'E', &payload);
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Execute(ExecuteMessage::new("portal", 100))
        );

        let bytes = encode_sync();
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Sync
        );

        let bytes = frame(b'C', b"Pportal\0");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Close(CloseMessage::new(StatementTarget::Portal, "portal"))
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
            // Parse with a parameter count larger than the available payload.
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
