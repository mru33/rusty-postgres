//! Typed messages for the extended query protocol.
//!
//! Each type can parse its payload and encode a complete frontend message.

use crate::util::{PayloadReader, frame, push_cstr};
use crate::{PgWireError, StatementTarget};

/// A `Parse` (`'P'`) message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseMessage {
    /// Prepared statement name; empty for the unnamed statement.
    pub name: String,
    /// SQL text.
    pub query: String,
    /// Type OIDs for the statement parameters, in order.
    pub parameter_types: Vec<i32>,
}

impl ParseMessage {
    /// Creates a `Parse` message.
    pub fn new(name: impl Into<String>, query: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            query: query.into(),
            parameter_types: Vec::new(),
        }
    }

    /// Parses the payload of a `Parse` message.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] for malformed payloads and
    /// [`PgWireError::InvalidUtf8`] for invalid statement names or SQL text.
    pub fn parse(payload: &[u8]) -> Result<Self, PgWireError> {
        let mut reader = PayloadReader::new(payload);
        let name = reader.cstring()?.to_owned();
        let query = reader.cstring()?.to_owned();
        let count = reader.u16()?;
        if count as usize > payload.len() / 4 {
            return Err(PgWireError::Protocol(
                "invalid parameter count in Parse message",
            ));
        }
        let mut parameter_types = Vec::with_capacity(count as usize);
        for _ in 0..count {
            parameter_types.push(reader.i32()?);
        }
        reader.finish()?;
        Ok(Self {
            name,
            query,
            parameter_types,
        })
    }

    /// Encodes a complete `Parse` message.
    ///
    /// At most [`u16::MAX`] parameter OIDs are encoded.
    pub fn encode(&self) -> Vec<u8> {
        let count = self.parameter_types.len().min(u16::MAX as usize);
        let mut payload = Vec::new();
        push_cstr(&mut payload, &self.name);
        push_cstr(&mut payload, &self.query);
        payload.extend_from_slice(&(count as u16).to_be_bytes());
        for oid in &self.parameter_types[..count] {
            payload.extend_from_slice(&oid.to_be_bytes());
        }
        frame(b'P', &payload)
    }
}

/// A `Bind` (`'B'`) message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BindMessage {
    /// Portal name; empty for the unnamed portal.
    pub portal: String,
    /// Prepared statement name; empty for the unnamed statement.
    pub statement: String,
    /// Format code for each parameter; an empty list means all text and a
    /// single entry applies to every parameter. Otherwise, its length must
    /// match the number of parameters.
    pub parameter_formats: Vec<i16>,
    /// Parameter values; `None` is SQL `NULL`.
    pub parameters: Vec<Option<Vec<u8>>>,
    /// Format code for each result column, with the same list rules.
    pub result_formats: Vec<i16>,
}

impl BindMessage {
    /// Creates an empty `Bind` message for `statement` and `portal`.
    pub fn new(portal: impl Into<String>, statement: impl Into<String>) -> Self {
        Self {
            portal: portal.into(),
            statement: statement.into(),
            ..Self::default()
        }
    }

    /// Parses the payload of a `Bind` message.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] for mismatched parameter format
    /// counts, invalid value lengths, truncated values or trailing bytes, and
    /// [`PgWireError::InvalidUtf8`] for invalid portal or statement names.
    pub fn parse(payload: &[u8]) -> Result<Self, PgWireError> {
        let mut reader = PayloadReader::new(payload);
        let portal = reader.cstring()?.to_owned();
        let statement = reader.cstring()?.to_owned();

        let format_count = reader.u16()?;
        if format_count as usize > payload.len() / 2 {
            return Err(PgWireError::Protocol(
                "invalid parameter format count in Bind message",
            ));
        }
        let mut parameter_formats = Vec::with_capacity(format_count as usize);
        for _ in 0..format_count {
            parameter_formats.push(reader.i16()?);
        }

        let parameter_count = reader.u16()?;
        if parameter_count as usize > payload.len() / 4 {
            return Err(PgWireError::Protocol(
                "invalid parameter count in Bind message",
            ));
        }
        if format_count > 1 && format_count != parameter_count {
            return Err(PgWireError::Protocol(
                "parameter format count does not match parameter count in Bind message",
            ));
        }
        let mut parameters = Vec::with_capacity(parameter_count as usize);
        for _ in 0..parameter_count {
            let len = reader.i32()?;
            if len == -1 {
                parameters.push(None);
            } else if len < 0 {
                return Err(PgWireError::Protocol(
                    "invalid parameter length in Bind message",
                ));
            } else {
                parameters.push(Some(reader.take(len as usize)?.to_vec()));
            }
        }

        let result_format_count = reader.u16()?;
        if result_format_count as usize > payload.len() / 2 {
            return Err(PgWireError::Protocol(
                "invalid result format count in Bind message",
            ));
        }
        let mut result_formats = Vec::with_capacity(result_format_count as usize);
        for _ in 0..result_format_count {
            result_formats.push(reader.i16()?);
        }
        reader.finish()?;

        Ok(Self {
            portal,
            statement,
            parameter_formats,
            parameters,
            result_formats,
        })
    }

    /// Encodes a complete `Bind` message.
    ///
    /// At most [`u16::MAX`] formats and parameters are encoded. The caller
    /// must ensure the parameter format count follows the rules above.
    pub fn encode(&self) -> Vec<u8> {
        let format_count = self.parameter_formats.len().min(u16::MAX as usize);
        let parameter_count = self.parameters.len().min(u16::MAX as usize);
        let result_format_count = self.result_formats.len().min(u16::MAX as usize);
        let mut payload = Vec::new();
        push_cstr(&mut payload, &self.portal);
        push_cstr(&mut payload, &self.statement);
        payload.extend_from_slice(&(format_count as u16).to_be_bytes());
        for format in &self.parameter_formats[..format_count] {
            payload.extend_from_slice(&format.to_be_bytes());
        }
        payload.extend_from_slice(&(parameter_count as u16).to_be_bytes());
        for parameter in &self.parameters[..parameter_count] {
            match parameter {
                None => payload.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(bytes) => {
                    let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
                    payload.extend_from_slice(&len.to_be_bytes());
                    payload.extend_from_slice(&bytes[..len as usize]);
                }
            }
        }
        payload.extend_from_slice(&(result_format_count as u16).to_be_bytes());
        for format in &self.result_formats[..result_format_count] {
            payload.extend_from_slice(&format.to_be_bytes());
        }
        frame(b'B', &payload)
    }
}

/// A `Describe` (`'D'`) message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DescribeMessage {
    /// Whether the name refers to a statement or a portal.
    pub target: StatementTarget,
    /// Statement or portal name; empty for the unnamed one.
    pub name: String,
}

impl DescribeMessage {
    /// Creates a `Describe` message.
    pub fn new(target: StatementTarget, name: impl Into<String>) -> Self {
        Self {
            target,
            name: name.into(),
        }
    }

    /// Parses the payload of a `Describe` message.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] for an invalid target or trailing
    /// bytes, and [`PgWireError::InvalidUtf8`] for an invalid name.
    pub fn parse(payload: &[u8]) -> Result<Self, PgWireError> {
        let mut reader = PayloadReader::new(payload);
        let target = StatementTarget::from_byte(reader.u8()?)?;
        let name = reader.cstring()?.to_owned();
        reader.finish()?;
        Ok(Self { target, name })
    }

    /// Encodes a complete `Describe` message.
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.push(self.target.as_byte());
        push_cstr(&mut payload, &self.name);
        frame(b'D', &payload)
    }
}

/// An `Execute` (`'E'`) message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecuteMessage {
    /// Portal name; empty for the unnamed portal.
    pub portal: String,
    /// Maximum rows to return, or `0` for no limit.
    pub max_rows: i32,
}

impl ExecuteMessage {
    /// Creates an `Execute` message.
    pub fn new(portal: impl Into<String>, max_rows: i32) -> Self {
        Self {
            portal: portal.into(),
            max_rows,
        }
    }

    /// Parses the payload of an `Execute` message.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] for truncated or trailing bytes, and
    /// [`PgWireError::InvalidUtf8`] for an invalid portal name.
    pub fn parse(payload: &[u8]) -> Result<Self, PgWireError> {
        let mut reader = PayloadReader::new(payload);
        let portal = reader.cstring()?.to_owned();
        let max_rows = reader.i32()?;
        reader.finish()?;
        Ok(Self { portal, max_rows })
    }

    /// Encodes a complete `Execute` message.
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        push_cstr(&mut payload, &self.portal);
        payload.extend_from_slice(&self.max_rows.to_be_bytes());
        frame(b'E', &payload)
    }
}

/// A `Close` (`'C'`) message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseMessage {
    /// Whether the name refers to a statement or a portal.
    pub target: StatementTarget,
    /// Statement or portal name; empty for the unnamed one.
    pub name: String,
}

impl CloseMessage {
    /// Creates a `Close` message.
    pub fn new(target: StatementTarget, name: impl Into<String>) -> Self {
        Self {
            target,
            name: name.into(),
        }
    }

    /// Parses the payload of a `Close` message.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] for an invalid target or trailing
    /// bytes, and [`PgWireError::InvalidUtf8`] for an invalid name.
    pub fn parse(payload: &[u8]) -> Result<Self, PgWireError> {
        let mut reader = PayloadReader::new(payload);
        let target = StatementTarget::from_byte(reader.u8()?)?;
        let name = reader.cstring()?.to_owned();
        reader.finish()?;
        Ok(Self { target, name })
    }

    /// Encodes a complete `Close` message.
    pub fn encode(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.push(self.target.as_byte());
        push_cstr(&mut payload, &self.name);
        frame(b'C', &payload)
    }
}

/// Encodes a `Parse` message.
pub fn encode_parse(message: &ParseMessage) -> Vec<u8> {
    message.encode()
}

/// Encodes a `Bind` message.
pub fn encode_bind(message: &BindMessage) -> Vec<u8> {
    message.encode()
}

/// Encodes a `Describe` message.
pub fn encode_describe(message: &DescribeMessage) -> Vec<u8> {
    message.encode()
}

/// Encodes an `Execute` message.
pub fn encode_execute(message: &ExecuteMessage) -> Vec<u8> {
    message.encode()
}

/// Encodes a `Close` message.
pub fn encode_close(message: &CloseMessage) -> Vec<u8> {
    message.encode()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_message_roundtrip() {
        let message = ParseMessage {
            name: "stmt".to_owned(),
            query: "SELECT $1".to_owned(),
            parameter_types: vec![23, 25],
        };
        let bytes = message.encode();
        assert_eq!(ParseMessage::parse(&bytes[5..]).unwrap(), message);
        assert_eq!(encode_parse(&message), bytes);
    }

    #[test]
    fn bind_message_roundtrip() {
        let message = BindMessage {
            portal: "portal".to_owned(),
            statement: "stmt".to_owned(),
            parameter_formats: vec![0, 1],
            parameters: vec![Some(b"abc".to_vec()), None],
            result_formats: vec![1],
        };
        let bytes = message.encode();
        assert_eq!(BindMessage::parse(&bytes[5..]).unwrap(), message);
        assert_eq!(encode_bind(&message), bytes);
    }

    #[test]
    fn extended_query_parameter_counts_use_full_unsigned_range() {
        for count in [32_768usize, 65_535] {
            let parse = ParseMessage {
                name: String::new(),
                query: format!("SELECT ${count}"),
                parameter_types: vec![23; count],
            };
            let bytes = parse.encode();
            let count_offset = 7 + parse.query.len();
            assert_eq!(
                &bytes[count_offset..count_offset + 2],
                &(count as u16).to_be_bytes()
            );
            let parsed = ParseMessage::parse(&bytes[5..]).unwrap();
            assert_eq!(parsed.parameter_types.len(), count);
            assert!(parsed.parameter_types.iter().all(|oid| *oid == 23));

            for format_count in [0, count] {
                let bind = BindMessage {
                    parameter_formats: vec![0; format_count],
                    parameters: vec![None; count],
                    result_formats: vec![0; format_count],
                    ..BindMessage::default()
                };
                let bytes = bind.encode();
                let count_offset = 9 + format_count * 2;
                assert_eq!(
                    &bytes[count_offset..count_offset + 2],
                    &(count as u16).to_be_bytes()
                );
                let parsed = BindMessage::parse(&bytes[5..]).unwrap();
                assert_eq!(parsed.parameter_formats.len(), format_count);
                assert_eq!(parsed.parameters.len(), count);
                assert_eq!(parsed.result_formats.len(), format_count);
            }

            let bytes = crate::parameter_description(&parse.parameter_types);
            assert_eq!(&bytes[..1], b"t");
            assert_eq!(&bytes[5..7], &(count as u16).to_be_bytes());
            assert_eq!(bytes.len(), 7 + count * 4);
        }
    }

    #[test]
    fn bind_message_golden_bytes() {
        let message = BindMessage {
            portal: "p".to_owned(),
            statement: String::new(),
            parameter_formats: vec![0],
            parameters: vec![Some(b"hi".to_vec()), None],
            result_formats: vec![1, 0],
        };
        let expected: &[u8] = &[
            b'B', 0, 0, 0, 29, b'p', 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 2, b'h', b'i', 0xff, 0xff,
            0xff, 0xff, 0, 2, 0, 1, 0, 0,
        ];
        assert_eq!(message.encode(), expected);
    }

    #[test]
    fn bind_parameter_format_count_must_match_parameters() {
        use crate::{FrontendMessage, read_frontend_message};

        for (format_count, parameter_count) in [(0, 0), (1, 0), (0, 3), (1, 3), (2, 2), (3, 3)] {
            let message = BindMessage {
                parameter_formats: vec![0; format_count],
                parameters: vec![None; parameter_count],
                ..BindMessage::default()
            };
            let bytes = message.encode();
            assert_eq!(
                read_frontend_message(&mut bytes.as_slice()).unwrap(),
                FrontendMessage::Bind(message)
            );
        }

        for (format_count, parameter_count) in [(2, 0), (2, 1), (2, 3), (3, 2)] {
            let message = BindMessage {
                parameter_formats: vec![0; format_count],
                parameters: vec![None; parameter_count],
                ..BindMessage::default()
            };
            let bytes = message.encode();
            assert!(
                matches!(
                    read_frontend_message(&mut bytes.as_slice()),
                    Err(PgWireError::Protocol(_))
                ),
                "accepted {format_count} formats for {parameter_count} parameters"
            );
        }
    }

    #[test]
    fn bind_message_rejects_malformed_payloads() {
        let cases: Vec<Vec<u8>> = vec![
            // Unterminated portal.
            b"p".to_vec(),
            // Format count larger than the available payload.
            b"p\0s\0\xff\xff".to_vec(),
            // Parameter count larger than the available payload.
            b"p\0s\0\0\0\xff\xff".to_vec(),
            // Invalid parameter length.
            b"p\0s\0\0\0\0\x01\xff\xff\xff\xfe".to_vec(),
            // Truncated parameter value.
            b"p\0s\0\0\0\0\x01\0\0\0\x04ab".to_vec(),
            // Negative result format count.
            b"p\0s\0\0\0\0\0\0\0\xff\xff".to_vec(),
            // Trailing bytes.
            b"p\0s\0\0\0\0\0\0\0\0x".to_vec(),
        ];
        for payload in cases {
            assert!(
                matches!(BindMessage::parse(&payload), Err(PgWireError::Protocol(_))),
                "expected Protocol error for {payload:?}"
            );
        }
    }

    #[test]
    fn describe_execute_close_roundtrips() {
        let describe = DescribeMessage::new(StatementTarget::Portal, "portal");
        let bytes = describe.encode();
        assert_eq!(DescribeMessage::parse(&bytes[5..]).unwrap(), describe);
        assert_eq!(encode_describe(&describe), bytes);

        let execute = ExecuteMessage::new("portal", 50);
        let bytes = execute.encode();
        assert_eq!(ExecuteMessage::parse(&bytes[5..]).unwrap(), execute);
        assert_eq!(encode_execute(&execute), bytes);

        let close = CloseMessage::new(StatementTarget::Statement, "stmt");
        let bytes = close.encode();
        assert_eq!(CloseMessage::parse(&bytes[5..]).unwrap(), close);
        assert_eq!(encode_close(&close), bytes);
    }
}
