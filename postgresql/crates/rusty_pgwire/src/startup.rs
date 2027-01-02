//! Startup packet parsing and encoding.
//!
//! Startup packets have no tag byte: they start with an `i32` length that
//! includes itself, followed by a protocol version or request code.

use std::io::Read;

use crate::PgWireError;
use crate::util::{push_cstr, read_payload};

/// The PostgreSQL v3.0 protocol version number (`196608`).
pub const PROTOCOL_VERSION_3_0: i32 = 196_608;

/// The PostgreSQL v3.2 protocol version number (`196610`).
pub const PROTOCOL_VERSION_3_2: i32 = 196_610;

/// Request code for `SSLRequest` (`80877103`).
pub const SSL_REQUEST_CODE: i32 = 80_877_103;

/// Request code for `CancelRequest` (`80877102`).
pub const CANCEL_REQUEST_CODE: i32 = 80_877_102;

/// Request code for `GSSENCRequest` (`80877104`).
pub const GSSENC_REQUEST_CODE: i32 = 80_877_104;

/// Reply byte for a `GSSENCRequest` when GSSAPI encryption is declined.
pub const GSSENC_REPLY_NO: u8 = b'N';

/// Hard upper bound on a startup packet, in bytes.
///
/// Startup packets only carry a handful of key/value parameters, so 10 kB is
/// generous. Enforcing the bound before allocating prevents a malicious peer
/// from claiming a huge length to exhaust memory.
pub const MAX_STARTUP_LEN: usize = 10_000;

/// A decoded startup request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupRequest {
    /// A normal startup packet.
    Startup {
        /// Protocol version requested by the client (for example
        /// [`PROTOCOL_VERSION_3_0`] or [`PROTOCOL_VERSION_3_2`]).
        protocol_version: i32,
        /// Key/value parameters in the order they appeared, such as
        /// `user`, `database` and `application_name`.
        parameters: Vec<(String, String)>,
    },
    /// An `SSLRequest`; the server answers with a single `'S'` or `'N'` byte.
    Ssl,
    /// A `GSSENCRequest`; the server answers with a single `'G'` or `'N'` byte.
    GssEnc,
    /// A `CancelRequest` carrying the key data from a previous connection.
    Cancel {
        /// Process ID from the original `BackendKeyData`.
        process_id: i32,
        /// Secret key from the original `BackendKeyData`.
        secret_key: i32,
    },
}

/// Replication mode requested through the `replication` startup parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplicationMode {
    /// No replication (`replication=false`).
    False,
    /// Physical replication (`replication=true`).
    True,
    /// Logical replication (`replication=database`).
    Database,
}

/// Parses the value of the `replication` startup parameter.
///
/// Boolean values accept PostgreSQL's case-insensitive spellings and
/// unambiguous prefixes, as well as `0` and `1`. The logical-replication
/// value `database` is case-sensitive.
///
/// # Errors
///
/// Returns [`PgWireError::Protocol`] for any other value.
pub fn parse_replication_mode(value: &str) -> Result<ReplicationMode, PgWireError> {
    let prefix = |word: &str| {
        !value.is_empty()
            && value.len() <= word.len()
            && word[..value.len()].eq_ignore_ascii_case(value)
    };
    if value == "database" {
        Ok(ReplicationMode::Database)
    } else if value == "1" || prefix("true") || prefix("yes") || (value.len() >= 2 && prefix("on"))
    {
        Ok(ReplicationMode::True)
    } else if value == "0" || prefix("false") || prefix("no") || (value.len() >= 2 && prefix("off"))
    {
        Ok(ReplicationMode::False)
    } else {
        Err(PgWireError::Protocol(
            "invalid replication startup parameter",
        ))
    }
}

/// Interprets replication parameters in arrival order.
///
/// The last boolean determines whether replication is enabled. Once
/// `database` has appeared, a later true value retains logical mode.
///
/// # Errors
///
/// Returns the first invalid replication value.
pub fn parse_replication_parameters(
    parameters: &[(String, String)],
) -> Result<Option<ReplicationMode>, &str> {
    let mut mode = None;
    let mut database = false;
    for (name, value) in parameters {
        if name != "replication" {
            continue;
        }
        mode = Some(
            match parse_replication_mode(value).map_err(|_| value.as_str())? {
                ReplicationMode::Database => {
                    database = true;
                    ReplicationMode::Database
                }
                ReplicationMode::True if database => ReplicationMode::Database,
                other => other,
            },
        );
    }
    Ok(mode)
}

impl StartupRequest {
    /// Returns the value of the startup parameter `name`, if present.
    ///
    /// The last duplicate wins, matching PostgreSQL's parameter handling.
    pub fn parameter(&self, name: &str) -> Option<&str> {
        match self {
            Self::Startup { parameters, .. } => parameters
                .iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str()),
            Self::Ssl | Self::GssEnc | Self::Cancel { .. } => None,
        }
    }

    /// Returns the effective `replication` startup parameter, if present.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] when the parameter has an invalid
    /// value; see [`parse_replication_mode`].
    pub fn replication_mode(&self) -> Result<Option<ReplicationMode>, PgWireError> {
        match self {
            Self::Startup { parameters, .. } => parse_replication_parameters(parameters)
                .map_err(|_| PgWireError::Protocol("invalid replication startup parameter")),
            Self::Ssl | Self::GssEnc | Self::Cancel { .. } => Ok(None),
        }
    }
}

/// Returns the one-byte reply to `request` when it is a `GSSENCRequest`.
///
/// GSSAPI encryption is not offered, so the reply is [`GSSENC_REPLY_NO`].
/// Returns `None` for every other request.
pub fn gssenc_reply(request: &StartupRequest) -> Option<u8> {
    match request {
        StartupRequest::GssEnc => Some(GSSENC_REPLY_NO),
        _ => None,
    }
}

/// Reads one startup packet using [`MAX_STARTUP_LEN`] as the limit.
///
/// # Errors
///
/// Returns [`PgWireError::TooLarge`] if the claimed packet length exceeds
/// [`MAX_STARTUP_LEN`], [`PgWireError::Protocol`] for malformed packets,
/// [`PgWireError::InvalidUtf8`] for non-UTF-8 parameter keys or values, and
/// [`PgWireError::Io`] for I/O failures such as a truncated packet.
pub fn read_startup<R: Read>(reader: &mut R) -> Result<StartupRequest, PgWireError> {
    read_startup_with_max(reader, MAX_STARTUP_LEN)
}

/// Reads one startup packet with an explicit length limit.
///
/// # Errors
///
/// Same as [`read_startup`], with [`PgWireError::TooLarge`] comparing against
/// `max`.
pub fn read_startup_with_max<R: Read>(
    reader: &mut R,
    max: usize,
) -> Result<StartupRequest, PgWireError> {
    let mut length_bytes = [0u8; 4];
    reader.read_exact(&mut length_bytes)?;
    let claimed = i32::from_be_bytes(length_bytes);
    if claimed < 8 {
        return Err(PgWireError::Protocol(
            "startup packet length is smaller than 8",
        ));
    }
    let claimed = claimed as usize;
    if claimed > max {
        return Err(PgWireError::TooLarge { len: claimed, max });
    }

    let packet = read_payload(reader, claimed - 4)?;
    if packet.len() < 4 {
        return Err(PgWireError::Protocol("startup packet is truncated"));
    }
    let (code_bytes, rest) = packet.split_at(4);
    let code = i32::from_be_bytes(
        code_bytes
            .try_into()
            .map_err(|_| PgWireError::Protocol("startup packet is truncated"))?,
    );

    match code {
        code if (code >> 16) == 3 => {
            let parameters = parse_parameters(rest)?;
            Ok(StartupRequest::Startup {
                protocol_version: code,
                parameters,
            })
        }
        SSL_REQUEST_CODE => {
            expect_no_trailing(rest, "SSLRequest")?;
            Ok(StartupRequest::Ssl)
        }
        GSSENC_REQUEST_CODE => {
            expect_no_trailing(rest, "GSSENCRequest")?;
            Ok(StartupRequest::GssEnc)
        }
        CANCEL_REQUEST_CODE => {
            if rest.len() != 8 {
                return Err(PgWireError::Protocol(
                    "CancelRequest must carry exactly a process ID and secret key",
                ));
            }
            let process_id = i32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
            let secret_key = i32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]);
            Ok(StartupRequest::Cancel {
                process_id,
                secret_key,
            })
        }
        _ => Err(PgWireError::Protocol(
            "unsupported startup protocol version or request code",
        )),
    }
}

fn expect_no_trailing(rest: &[u8], packet: &'static str) -> Result<(), PgWireError> {
    if rest.is_empty() {
        Ok(())
    } else {
        Err(PgWireError::Protocol(match packet {
            "SSLRequest" => "SSLRequest packet has trailing bytes",
            _ => "GSSENCRequest packet has trailing bytes",
        }))
    }
}

fn parse_parameters(mut rest: &[u8]) -> Result<Vec<(String, String)>, PgWireError> {
    let mut parameters = Vec::new();
    loop {
        if rest.is_empty() {
            return Ok(parameters);
        }
        if rest[0] == 0 {
            if rest.len() != 1 {
                return Err(PgWireError::Protocol(
                    "trailing bytes after startup parameter terminator",
                ));
            }
            return Ok(parameters);
        }

        let (key, after_key) = split_cstr(rest)?;
        let (value, after_value) = split_cstr(after_key)?;
        let key = std::str::from_utf8(key).map_err(|_| PgWireError::InvalidUtf8)?;
        let value = std::str::from_utf8(value).map_err(|_| PgWireError::InvalidUtf8)?;
        parameters.push((key.to_owned(), value.to_owned()));
        rest = after_value;
    }
}

fn split_cstr(input: &[u8]) -> Result<(&[u8], &[u8]), PgWireError> {
    match input.iter().position(|&b| b == 0) {
        Some(position) => Ok((&input[..position], &input[position + 1..])),
        None => Err(PgWireError::Protocol(
            "unterminated string in startup packet",
        )),
    }
}

/// Encodes a v3.0 startup packet carrying `parameters`.
///
/// Keys and values with interior NUL bytes are truncated at the first NUL, as
/// described in the crate-level documentation. The packet is not checked
/// against [`MAX_STARTUP_LEN`]; a peer enforcing that limit may reject it.
pub fn encode_startup(parameters: &[(&str, &str)]) -> Vec<u8> {
    let payload_len: usize = parameters
        .iter()
        .map(|(key, value)| key.len() + value.len() + 2)
        .sum();
    let mut out = Vec::with_capacity(9 + payload_len);
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&PROTOCOL_VERSION_3_0.to_be_bytes());
    for (key, value) in parameters {
        push_cstr(&mut out, key);
        push_cstr(&mut out, value);
    }
    out.push(0);
    let len = i32::try_from(out.len()).unwrap_or(i32::MAX);
    out[0..4].copy_from_slice(&len.to_be_bytes());
    out
}

/// Encodes an `SSLRequest` packet.
pub fn encode_ssl_request() -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&8i32.to_be_bytes());
    out[4..8].copy_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
    out
}

/// Encodes a `GSSENCRequest` packet.
pub fn encode_gssenc_request() -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&8i32.to_be_bytes());
    out[4..8].copy_from_slice(&GSSENC_REQUEST_CODE.to_be_bytes());
    out
}

/// Encodes a `CancelRequest` packet.
pub fn encode_cancel_request(process_id: i32, secret_key: i32) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&16i32.to_be_bytes());
    out[4..8].copy_from_slice(&CANCEL_REQUEST_CODE.to_be_bytes());
    out[8..12].copy_from_slice(&process_id.to_be_bytes());
    out[12..16].copy_from_slice(&secret_key.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(code: i32, rest: &[u8]) -> Vec<u8> {
        let len = 8 + rest.len();
        let mut out = Vec::new();
        out.extend_from_slice(&(len as i32).to_be_bytes());
        out.extend_from_slice(&code.to_be_bytes());
        out.extend_from_slice(rest);
        out
    }

    #[test]
    fn startup_roundtrip() {
        let bytes = encode_startup(&[("user", "alice"), ("database", "testdb")]);
        let request = read_startup(&mut bytes.as_slice()).unwrap();
        assert_eq!(
            request,
            StartupRequest::Startup {
                protocol_version: PROTOCOL_VERSION_3_0,
                parameters: vec![
                    ("user".to_owned(), "alice".to_owned()),
                    ("database".to_owned(), "testdb".to_owned()),
                ],
            }
        );
    }

    #[test]
    fn startup_without_parameters() {
        let bytes = packet(PROTOCOL_VERSION_3_0, &[0]);
        assert_eq!(
            read_startup(&mut bytes.as_slice()).unwrap(),
            StartupRequest::Startup {
                protocol_version: PROTOCOL_VERSION_3_0,
                parameters: Vec::new()
            }
        );
    }

    #[test]
    fn startup_accepts_missing_final_terminator() {
        // Some clients end after the last value's terminator instead of
        // sending an extra zero byte.
        let bytes = packet(PROTOCOL_VERSION_3_0, b"user\0alice\0");
        assert_eq!(
            read_startup(&mut bytes.as_slice()).unwrap(),
            StartupRequest::Startup {
                protocol_version: PROTOCOL_VERSION_3_0,
                parameters: vec![("user".to_owned(), "alice".to_owned())]
            }
        );
    }

    #[test]
    fn ssl_request() {
        let bytes = encode_ssl_request();
        assert_eq!(
            read_startup(&mut bytes.as_slice()).unwrap(),
            StartupRequest::Ssl
        );
    }

    #[test]
    fn gssenc_request() {
        let bytes = encode_gssenc_request();
        assert_eq!(
            read_startup(&mut bytes.as_slice()).unwrap(),
            StartupRequest::GssEnc
        );
    }

    #[test]
    fn cancel_request() {
        let bytes = encode_cancel_request(42, 1_234_567);
        assert_eq!(
            read_startup(&mut bytes.as_slice()).unwrap(),
            StartupRequest::Cancel {
                process_id: 42,
                secret_key: 1_234_567,
            }
        );
    }

    #[test]
    fn oversized_startup_rejected() {
        let mut header = Vec::new();
        header.extend_from_slice(&((MAX_STARTUP_LEN + 1) as i32).to_be_bytes());
        match read_startup(&mut header.as_slice()) {
            Err(PgWireError::TooLarge { len, max }) => {
                assert_eq!(len, MAX_STARTUP_LEN + 1);
                assert_eq!(max, MAX_STARTUP_LEN);
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn malformed_startup_rejected() {
        let cases: Vec<Vec<u8>> = vec![
            // Length below the minimum.
            vec![0, 0, 0, 4],
            // Unterminated key.
            packet(PROTOCOL_VERSION_3_0, b"user"),
            // Key without a value.
            packet(PROTOCOL_VERSION_3_0, b"user\0"),
            // Unterminated second key.
            packet(PROTOCOL_VERSION_3_0, b"user\0alice\0junk"),
            // Data after the terminator.
            packet(PROTOCOL_VERSION_3_0, b"\0junk"),
            // Unknown protocol version.
            packet(12_345, &[]),
            // CancelRequest with the wrong payload size.
            packet(CANCEL_REQUEST_CODE, &[0, 0, 0, 1]),
            // SSLRequest with trailing bytes.
            packet(SSL_REQUEST_CODE, &[1]),
        ];
        for bytes in cases {
            let result = read_startup(&mut bytes.as_slice());
            assert!(
                matches!(result, Err(PgWireError::Protocol(_))),
                "expected Protocol error for {bytes:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn non_utf8_parameter_rejected() {
        let bytes = packet(PROTOCOL_VERSION_3_0, b"user\0\xff\0");
        assert!(matches!(
            read_startup(&mut bytes.as_slice()),
            Err(PgWireError::InvalidUtf8)
        ));
    }

    #[test]
    fn truncated_startup_is_clean_io_error() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&20i32.to_be_bytes());
        bytes.extend_from_slice(&PROTOCOL_VERSION_3_0.to_be_bytes());
        match read_startup(&mut bytes.as_slice()) {
            Err(PgWireError::Io(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
            }
            other => panic!("expected Io(UnexpectedEof), got {other:?}"),
        }
    }

    #[test]
    fn encoding_truncates_interior_nul() {
        let bytes = encode_startup(&[("user", "alice\0ignored")]);
        assert_eq!(
            read_startup(&mut bytes.as_slice()).unwrap(),
            StartupRequest::Startup {
                protocol_version: PROTOCOL_VERSION_3_0,
                parameters: vec![("user".to_owned(), "alice".to_owned())]
            }
        );
    }

    #[test]
    fn replication_startup_parameters() {
        for (value, expected) in [
            ("false", ReplicationMode::False),
            ("f", ReplicationMode::False),
            ("off", ReplicationMode::False),
            ("of", ReplicationMode::False),
            ("NO", ReplicationMode::False),
            ("0", ReplicationMode::False),
            ("true", ReplicationMode::True),
            ("t", ReplicationMode::True),
            ("TR", ReplicationMode::True),
            ("YES", ReplicationMode::True),
            ("on", ReplicationMode::True),
            ("1", ReplicationMode::True),
            ("database", ReplicationMode::Database),
        ] {
            let bytes = encode_startup(&[("replication", value)]);
            let request = read_startup(&mut bytes.as_slice()).unwrap();
            assert_eq!(request.replication_mode().unwrap(), Some(expected));

            let bytes = encode_startup(&[("user", "alice"), ("replication", value)]);
            let mut machine = crate::StartupMachine::new();
            machine.read_and_handle(&mut bytes.as_slice()).unwrap();
            assert_eq!(machine.params().unwrap().replication, Some(expected));
        }

        let bytes = encode_startup(&[("user", "alice")]);
        let request = read_startup(&mut bytes.as_slice()).unwrap();
        assert_eq!(request.replication_mode().unwrap(), None);
        assert_eq!(request.parameter("user"), Some("alice"));
        assert_eq!(request.parameter("missing"), None);

        for value in ["maybe", "o", "DATABASE", "true ", ""] {
            let bytes = encode_startup(&[("replication", value)]);
            let request = read_startup(&mut bytes.as_slice()).unwrap();
            assert!(matches!(
                request.replication_mode(),
                Err(PgWireError::Protocol(_))
            ));
        }
    }

    #[test]
    fn duplicate_replication_parameters_are_validated_in_order() {
        for (values, expected) in [
            (vec!["true", "false"], ReplicationMode::False),
            (vec!["false", "t"], ReplicationMode::True),
            (vec!["database", "false", "true"], ReplicationMode::Database),
            (vec!["database", "false"], ReplicationMode::False),
        ] {
            let parameters: Vec<(String, String)> = values
                .iter()
                .map(|value| ("replication".into(), (*value).into()))
                .collect();
            assert_eq!(
                parse_replication_parameters(&parameters),
                Ok(Some(expected))
            );
            let request = StartupRequest::Startup {
                protocol_version: PROTOCOL_VERSION_3_0,
                parameters,
            };
            assert_eq!(request.replication_mode().unwrap(), Some(expected));
        }
        let parameters = vec![
            ("replication".into(), "bad-first".into()),
            ("replication".into(), "true".into()),
            ("replication".into(), "bad-last".into()),
        ];
        assert_eq!(parse_replication_parameters(&parameters), Err("bad-first"));
    }

    #[test]
    fn gssenc_reply_declines() {
        let bytes = encode_gssenc_request();
        let request = read_startup(&mut bytes.as_slice()).unwrap();
        assert_eq!(gssenc_reply(&request), Some(GSSENC_REPLY_NO));

        let bytes = encode_ssl_request();
        let request = read_startup(&mut bytes.as_slice()).unwrap();
        assert_eq!(gssenc_reply(&request), None);
    }
}
