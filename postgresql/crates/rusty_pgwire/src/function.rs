//! The FunctionCall protocol (`'F'` and `'V'` messages).

use crate::PgWireError;
use crate::util::{PayloadReader, frame};

/// A frontend `FunctionCall` (`'F'`) message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionCall {
    /// OID of the function to call.
    pub function_oid: i32,
    /// Format code for each argument; an empty list means all text, and a
    /// single entry applies to every argument.
    pub argument_formats: Vec<i16>,
    /// Argument values; `None` is SQL `NULL`.
    pub arguments: Vec<Option<Vec<u8>>>,
    /// Format code requested for the result.
    pub result_format: i16,
}

impl FunctionCall {
    /// Creates a call for `function_oid` with a text result format.
    pub fn new(function_oid: i32) -> Self {
        Self {
            function_oid,
            ..Self::default()
        }
    }

    /// Appends an argument with its format code.
    pub fn with_argument(mut self, value: Option<Vec<u8>>, format: i16) -> Self {
        self.arguments.push(value);
        self.argument_formats.push(format);
        self
    }

    /// Sets the result format code.
    pub fn with_result_format(mut self, format: i16) -> Self {
        self.result_format = format;
        self
    }

    /// Parses the payload of a `FunctionCall` message.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] for malformed payloads and
    /// [`PgWireError::InvalidUtf8`] is never produced here because the
    /// payload is binary.
    pub fn parse(payload: &[u8]) -> Result<Self, PgWireError> {
        let mut reader = PayloadReader::new(payload);
        let function_oid = reader.i32()?;
        let format_count = reader.i16()?;
        if format_count < 0 || format_count as usize > payload.len() / 2 {
            return Err(PgWireError::Protocol(
                "invalid argument format count in FunctionCall",
            ));
        }
        let mut argument_formats = Vec::with_capacity(format_count as usize);
        for _ in 0..format_count {
            argument_formats.push(reader.i16()?);
        }
        let argument_count = reader.i16()?;
        if argument_count < 0 || argument_count as usize > payload.len() / 4 {
            return Err(PgWireError::Protocol(
                "invalid argument count in FunctionCall",
            ));
        }
        let mut arguments = Vec::with_capacity(argument_count as usize);
        for _ in 0..argument_count {
            let len = reader.i32()?;
            if len == -1 {
                arguments.push(None);
            } else if len < 0 {
                return Err(PgWireError::Protocol(
                    "invalid argument length in FunctionCall",
                ));
            } else {
                arguments.push(Some(reader.take(len as usize)?.to_vec()));
            }
        }
        let result_format = reader.i16()?;
        reader.finish()?;
        Ok(Self {
            function_oid,
            argument_formats,
            arguments,
            result_format,
        })
    }

    /// Encodes this call as a complete `FunctionCall` message.
    ///
    /// At most [`i16::MAX`] argument formats and arguments are encoded.
    pub fn encode(&self) -> Vec<u8> {
        let format_count = self.argument_formats.len().min(i16::MAX as usize);
        let argument_count = self.arguments.len().min(i16::MAX as usize);
        let mut payload = Vec::new();
        payload.extend_from_slice(&self.function_oid.to_be_bytes());
        payload.extend_from_slice(&(format_count as i16).to_be_bytes());
        for format in &self.argument_formats[..format_count] {
            payload.extend_from_slice(&format.to_be_bytes());
        }
        payload.extend_from_slice(&(argument_count as i16).to_be_bytes());
        for argument in &self.arguments[..argument_count] {
            match argument {
                None => payload.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(bytes) => {
                    let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
                    payload.extend_from_slice(&len.to_be_bytes());
                    payload.extend_from_slice(&bytes[..len as usize]);
                }
            }
        }
        payload.extend_from_slice(&self.result_format.to_be_bytes());
        frame(b'F', &payload)
    }
}

/// A backend `FunctionCallResponse` (`'V'`) message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionCallResponse {
    /// Result value; `None` is SQL `NULL`.
    pub result: Option<Vec<u8>>,
}

impl FunctionCallResponse {
    /// Parses the payload of a `FunctionCallResponse` message.
    ///
    /// # Errors
    ///
    /// Returns [`PgWireError::Protocol`] for malformed payloads.
    pub fn parse(payload: &[u8]) -> Result<Self, PgWireError> {
        let mut reader = PayloadReader::new(payload);
        let len = reader.i32()?;
        let result = if len == -1 {
            None
        } else if len < 0 {
            return Err(PgWireError::Protocol(
                "invalid result length in FunctionCallResponse",
            ));
        } else {
            Some(reader.take(len as usize)?.to_vec())
        };
        reader.finish()?;
        Ok(Self { result })
    }

    /// Encodes this response as a complete `FunctionCallResponse` message.
    pub fn encode(&self) -> Vec<u8> {
        function_call_response(self.result.as_deref())
    }
}

/// Builds a complete `FunctionCallResponse` (`'V'`) message.
pub fn function_call_response(result: Option<&[u8]>) -> Vec<u8> {
    let mut payload = Vec::new();
    match result {
        None => payload.extend_from_slice(&(-1i32).to_be_bytes()),
        Some(bytes) => {
            let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
            payload.extend_from_slice(&len.to_be_bytes());
            payload.extend_from_slice(&bytes[..len as usize]);
        }
    }
    frame(b'V', &payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_call_roundtrip() {
        let call = FunctionCall::new(1234)
            .with_argument(Some(b"abc".to_vec()), 0)
            .with_argument(None, 1)
            .with_result_format(1);
        let bytes = call.encode();
        assert_eq!(bytes[0], b'F');
        let payload = &bytes[5..];
        assert_eq!(FunctionCall::parse(payload).unwrap(), call);
    }

    #[test]
    fn function_call_golden_bytes() {
        let call = FunctionCall::new(0x0102_0304)
            .with_argument(Some(b"hi".to_vec()), 0)
            .with_result_format(1);
        let expected: &[u8] = &[
            b'F', 0, 0, 0, 22, 0x01, 0x02, 0x03, 0x04, 0, 1, 0, 0, 0, 1, 0, 0, 0, 2, b'h', b'i', 0,
            1,
        ];
        assert_eq!(call.encode(), expected);
    }

    #[test]
    fn function_call_rejects_truncated_and_negative_fields() {
        let truncated = [0, 0, 0, 1];
        assert!(matches!(
            FunctionCall::parse(&truncated),
            Err(PgWireError::Protocol(_))
        ));

        let negative_formats = [0, 0, 0, 1, 0xff, 0xff];
        assert!(matches!(
            FunctionCall::parse(&negative_formats),
            Err(PgWireError::Protocol(_))
        ));

        let negative_args = [0, 0, 0, 1, 0, 0, 0xff, 0xff];
        assert!(matches!(
            FunctionCall::parse(&negative_args),
            Err(PgWireError::Protocol(_))
        ));

        let bad_len = [0, 0, 0, 1, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0xfe];
        assert!(matches!(
            FunctionCall::parse(&bad_len),
            Err(PgWireError::Protocol(_))
        ));
    }

    #[test]
    fn function_call_response_roundtrip() {
        let response = FunctionCallResponse {
            result: Some(b"value".to_vec()),
        };
        let bytes = response.encode();
        assert_eq!(bytes[0], b'V');
        assert_eq!(FunctionCallResponse::parse(&bytes[5..]).unwrap(), response);

        let null = FunctionCallResponse { result: None };
        let bytes = null.encode();
        assert_eq!(bytes, b"V\0\0\0\x08\xff\xff\xff\xff");
        assert_eq!(FunctionCallResponse::parse(&bytes[5..]).unwrap(), null);
    }

    #[test]
    fn function_call_response_rejects_malformed_payloads() {
        assert!(matches!(
            FunctionCallResponse::parse(&[0, 0, 0, 2, 1]),
            Err(PgWireError::Protocol(_))
        ));
        assert!(matches!(
            FunctionCallResponse::parse(&[0xff, 0xff, 0xff, 0xfe]),
            Err(PgWireError::Protocol(_))
        ));
        assert!(matches!(
            FunctionCallResponse::parse(&[0, 0, 0, 1, 1, 2]),
            Err(PgWireError::Protocol(_))
        ));
    }
}
