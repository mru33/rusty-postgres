//! PostgreSQL v3 wire-protocol messages used by the client.
//!
//! The [`rusty_pgwire`] crate supplies the startup packet encoders and a few
//! frontend message encoders. This module adds the backend (server-to-client)
//! decoder and the remaining frontend encoders (extended query, COPY, SASL).

use std::io::Read;

use crate::ClientError;
use crate::value::{BinaryValue, FormatCode, Value};

/// Largest backend message accepted, in bytes.
///
/// PostgreSQL caps a protocol message at 1 GiB. The bound is checked before
/// allocating so a hostile server cannot exhaust memory with a length claim.
pub(crate) const MAX_BACKEND_MESSAGE_LEN: usize = 1024 * 1024 * 1024;

/// Transaction status reported by `ReadyForQuery`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransactionStatus {
    /// Not inside a transaction block (`'I'`).
    #[default]
    Idle,
    /// Inside a transaction block (`'T'`).
    InTransaction,
    /// Inside a failed transaction block (`'E'`).
    FailedTransaction,
}

impl TransactionStatus {
    /// The single-byte wire representation.
    pub fn as_byte(self) -> u8 {
        match self {
            Self::Idle => b'I',
            Self::InTransaction => b'T',
            Self::FailedTransaction => b'E',
        }
    }

    fn from_byte(byte: u8) -> Result<Self, ClientError> {
        match byte {
            b'I' => Ok(Self::Idle),
            b'T' => Ok(Self::InTransaction),
            b'E' => Ok(Self::FailedTransaction),
            other => Err(ClientError::Protocol(format!(
                "invalid transaction status byte {other:#04x}"
            ))),
        }
    }
}

/// One result column from `RowDescription`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    /// Column name.
    pub name: String,
    /// OID of the column data type.
    pub type_oid: i32,
    /// `0` for text format, `1` for binary format.
    pub format: i16,
}

impl Column {
    /// The column's wire format.
    pub fn format_code(&self) -> Result<FormatCode, ClientError> {
        FormatCode::from_code(self.format)
    }
}

/// One statement's worth of results from a query.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryResult {
    /// Command tag such as `SELECT 1`, or `None` for an empty query.
    pub command_tag: Option<String>,
    /// Columns described by the server, in order.
    pub columns: Vec<Column>,
    /// Rows of values in text format; `None` is SQL `NULL`.
    pub rows: Vec<Vec<Option<Vec<u8>>>>,
}

impl QueryResult {
    /// Returns the column named `name`, if any.
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|column| column.name == name)
    }

    /// Number of rows in the result.
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Decodes every row into typed [`Value`]s using the column metadata.
    ///
    /// Binary columns are decoded according to their type OID; text columns
    /// stay [`Value::Text`]. A row whose width does not match the column
    /// description is a protocol error.
    pub fn typed_rows(&self) -> Result<Vec<Vec<Value>>, ClientError> {
        let formats: Vec<FormatCode> = self
            .columns
            .iter()
            .map(Column::format_code)
            .collect::<Result<_, _>>()?;
        self.rows
            .iter()
            .map(|row| {
                if row.len() != formats.len() {
                    return Err(ClientError::Protocol(format!(
                        "row has {} values but {} columns were described",
                        row.len(),
                        formats.len()
                    )));
                }
                row.iter()
                    .zip(&formats)
                    .enumerate()
                    .map(|(index, (cell, format))| match cell {
                        None => Ok(Value::Null),
                        Some(bytes) => Value::decode(self.columns[index].type_oid, *format, bytes),
                    })
                    .collect()
            })
            .collect()
    }

    /// Returns a text-format value as UTF-8, or `None` for `NULL`, binary
    /// columns, missing cells or invalid UTF-8.
    pub fn value(&self, row: usize, col: usize) -> Option<&str> {
        let column = self.columns.get(col)?;
        if column.format != 0 {
            return None;
        }
        std::str::from_utf8(self.rows.get(row)?.get(col)?.as_ref()?).ok()
    }

    /// Reads an `int4` value.
    pub fn get_i32(&self, row: usize, col: usize) -> Result<i32, ClientError> {
        match self.typed_cell(row, col, 23, "int4")? {
            Value::Text(text) => text.parse().map_err(|_| {
                self.conversion_error(col, "int4", &format!("invalid integer {text:?}"))
            }),
            Value::Binary(BinaryValue::Int4(value)) => Ok(value),
            other => Err(self.conversion_error(col, "int4", &format!("got {other:?}"))),
        }
    }

    /// Reads an `int8` value.
    pub fn get_i64(&self, row: usize, col: usize) -> Result<i64, ClientError> {
        match self.typed_cell(row, col, 20, "int8")? {
            Value::Text(text) => text.parse().map_err(|_| {
                self.conversion_error(col, "int8", &format!("invalid integer {text:?}"))
            }),
            Value::Binary(BinaryValue::Int8(value)) => Ok(value),
            other => Err(self.conversion_error(col, "int8", &format!("got {other:?}"))),
        }
    }

    /// Reads a `bool` value.
    pub fn get_bool(&self, row: usize, col: usize) -> Result<bool, ClientError> {
        match self.typed_cell(row, col, 16, "bool")? {
            Value::Text(text) => match text.to_ascii_lowercase().as_str() {
                "t" | "true" | "1" => Ok(true),
                "f" | "false" | "0" => Ok(false),
                _ => Err(self.conversion_error(col, "bool", &format!("invalid boolean {text:?}"))),
            },
            Value::Binary(BinaryValue::Bool(value)) => Ok(value),
            other => Err(self.conversion_error(col, "bool", &format!("got {other:?}"))),
        }
    }

    /// Reads a `bytea` value, decoding PostgreSQL's hex or escape text form.
    pub fn get_bytes(&self, row: usize, col: usize) -> Result<Vec<u8>, ClientError> {
        match self.typed_cell(row, col, 17, "bytea")? {
            Value::Text(text) => rusty_types::typeio::decode_bytea_text(text.as_bytes())
                .map_err(|error| ClientError::Protocol(error.to_string())),
            Value::Binary(BinaryValue::Bytea(bytes)) => Ok(bytes),
            other => Err(self.conversion_error(col, "bytea", &format!("got {other:?}"))),
        }
    }

    fn typed_cell(
        &self,
        row: usize,
        col: usize,
        expected_oid: i32,
        type_name: &str,
    ) -> Result<Value, ClientError> {
        let column = self.columns.get(col).ok_or_else(|| {
            ClientError::Protocol(format!(
                "column {col} does not exist; the result has {} columns",
                self.columns.len()
            ))
        })?;
        if column.type_oid != expected_oid {
            return Err(ClientError::Protocol(format!(
                "column {col} (\"{}\") has type OID {}, expected {expected_oid} ({type_name})",
                column.name, column.type_oid
            )));
        }
        let values = self.rows.get(row).ok_or_else(|| {
            ClientError::Protocol(format!(
                "row {row} does not exist; the result has {} rows",
                self.rows.len()
            ))
        })?;
        let bytes = values.get(col).ok_or_else(|| {
            ClientError::Protocol(format!("column {col} is missing from row {row}"))
        })?;
        let bytes = bytes
            .as_ref()
            .ok_or_else(|| ClientError::Protocol(format!("column {col} in row {row} is NULL")))?;
        Value::decode(expected_oid, column.format_code()?, bytes)
    }

    fn conversion_error(&self, col: usize, type_name: &str, reason: &str) -> ClientError {
        let name = self
            .columns
            .get(col)
            .map(|column| column.name.as_str())
            .unwrap_or("?");
        ClientError::Protocol(format!(
            "column {col} (\"{name}\") is not a valid {type_name}: {reason}"
        ))
    }
}

/// Data format used by a COPY operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CopyFormat {
    /// Textual COPY data (`0`).
    #[default]
    Text,
    /// CSV COPY data, which also travels as text (`0`).
    Csv,
    /// Binary COPY data (`1`).
    Binary,
}

impl CopyFormat {
    fn from_byte(byte: u8) -> Result<Self, ClientError> {
        match byte {
            0 => Ok(Self::Text),
            1 => Ok(Self::Binary),
            other => Err(ClientError::Protocol(format!(
                "invalid COPY format byte {other}"
            ))),
        }
    }
}

/// The server's `CopyInResponse` or `CopyOutResponse`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyResponse {
    /// Overall COPY format.
    pub format: CopyFormat,
    /// Per-column format codes (`0` text, `1` binary).
    pub column_formats: Vec<i16>,
}

/// Result of [`Client::copy_in`](crate::Client::copy_in) or
/// [`Client::copy_out`](crate::Client::copy_out).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopyResult {
    /// Command tag such as `COPY 3`.
    pub command_tag: Option<String>,
    /// Data received from the server; empty for `copy_in`.
    pub data: Vec<u8>,
}

/// A `NoticeResponse` from the server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notice {
    /// Human-readable severity, such as `NOTICE` or `WARNING`.
    pub severity: String,
    /// SQLSTATE code.
    pub code: String,
    /// Primary message.
    pub message: String,
    /// Secondary detail.
    pub detail: Option<String>,
    /// Hint suggesting how to fix the problem.
    pub hint: Option<String>,
    /// 1-based character position in the query, when the server reported one.
    pub position: Option<i32>,
    /// Context in which the notice was raised, when reported.
    pub context: Option<String>,
    /// Source location in the server, when reported.
    pub location: Option<String>,
}

/// An asynchronous `NotificationResponse` from LISTEN/NOTIFY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// Process ID of the notifying backend.
    pub process_id: i32,
    /// Channel name.
    pub channel: String,
    /// Payload string.
    pub payload: String,
}

/// Fields shared by `ErrorResponse` and `NoticeResponse`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ErrorFields {
    pub(crate) severity: String,
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) detail: Option<String>,
    pub(crate) hint: Option<String>,
    pub(crate) position: Option<i32>,
    pub(crate) context: Option<String>,
    pub(crate) source_file: Option<String>,
    pub(crate) source_line: Option<String>,
    pub(crate) source_function: Option<String>,
}

impl ErrorFields {
    fn location(&self) -> Option<String> {
        match (
            self.source_function.as_deref(),
            self.source_file.as_deref(),
            self.source_line.as_deref(),
        ) {
            (Some(function), Some(file), Some(line)) => Some(format!("{function}, {file}:{line}")),
            (None, Some(file), Some(line)) => Some(format!("{file}:{line}")),
            (Some(function), Some(file), None) => Some(format!("{function}, {file}")),
            (Some(function), None, _) => Some(function.to_owned()),
            (None, Some(file), None) => Some(file.to_owned()),
            _ => None,
        }
    }

    pub(crate) fn into_notice(self) -> Notice {
        let location = self.location();
        Notice {
            severity: self.severity,
            code: self.code,
            message: self.message,
            detail: self.detail,
            hint: self.hint,
            position: self.position,
            context: self.context,
            location,
        }
    }

    pub(crate) fn into_client_error(self) -> ClientError {
        let location = self.location();
        ClientError::Db {
            severity: self.severity,
            code: self.code,
            message: self.message,
            detail: self.detail,
            hint: self.hint,
            position: self.position,
            context: self.context,
            location,
        }
    }
}

/// An authentication request from the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Authentication {
    /// Authentication succeeded (`0`).
    Ok,
    /// Cleartext password requested (`3`).
    CleartextPassword,
    /// MD5 password requested (`5`) with the server salt.
    Md5Password([u8; 4]),
    /// SASL requested (`10`) with the advertised mechanisms.
    Sasl(Vec<String>),
    /// SASL challenge (`11`).
    SaslContinue(Vec<u8>),
    /// SASL completion (`12`).
    SaslFinal(Vec<u8>),
    /// An authentication method this client does not implement.
    Unsupported(i32),
}

/// A decoded backend message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackendMessage {
    Authentication(Authentication),
    ParameterStatus(String, String),
    BackendKeyData(i32, i32),
    ReadyForQuery(TransactionStatus),
    RowDescription(Vec<Column>),
    DataRow(Vec<Option<Vec<u8>>>),
    CommandComplete(String),
    EmptyQueryResponse,
    ErrorResponse(ErrorFields),
    NoticeResponse(ErrorFields),
    ParseComplete,
    BindComplete,
    CloseComplete,
    NoData,
    ParameterDescription(Vec<i32>),
    PortalSuspended,
    CopyInResponse(CopyResponse),
    CopyOutResponse(CopyResponse),
    CopyBothResponse(CopyResponse),
    CopyData(Vec<u8>),
    CopyDone,
    FunctionCallResponse(Option<Vec<u8>>),
    NotificationResponse(Notification),
    /// Protocol version negotiation (`'v'`, protocol v3.2+).
    NegotiateProtocolVersion {
        newest_minor: i32,
        unrecognized_options: Vec<String>,
    },
    Unknown { tag: u8, payload: Vec<u8> },
}

/// Reads and decodes one backend message.
pub(crate) fn read_backend_message<R: Read>(reader: &mut R) -> Result<BackendMessage, ClientError> {
    let mut tag = [0u8; 1];
    read_exact(reader, &mut tag)?;

    let mut length = [0u8; 4];
    read_exact(reader, &mut length)?;
    let claimed = i32::from_be_bytes(length);
    if claimed < 4 {
        return Err(ClientError::Protocol(
            "backend message length is smaller than 4".to_owned(),
        ));
    }
    let claimed = claimed as usize;
    if claimed > MAX_BACKEND_MESSAGE_LEN {
        return Err(ClientError::Protocol(format!(
            "backend message of {claimed} bytes exceeds the {MAX_BACKEND_MESSAGE_LEN}-byte limit"
        )));
    }

    let mut payload = Vec::new();
    payload
        .try_reserve_exact(claimed - 4)
        .map_err(|_| ClientError::Protocol("cannot allocate backend message buffer".to_owned()))?;
    payload.resize(claimed - 4, 0);
    read_exact(reader, &mut payload)?;
    decode_backend(tag[0], payload)
}

fn read_exact<R: Read>(reader: &mut R, buffer: &mut [u8]) -> Result<(), ClientError> {
    reader.read_exact(buffer).map_err(ClientError::from_io)
}

fn decode_backend(tag: u8, payload: Vec<u8>) -> Result<BackendMessage, ClientError> {
    let mut cursor = Payload::new(&payload);
    let message = match tag {
        b'R' => {
            let code = cursor.i32()?;
            let authentication = match code {
                0 => {
                    cursor.finish()?;
                    Authentication::Ok
                }
                3 => {
                    cursor.finish()?;
                    Authentication::CleartextPassword
                }
                5 => {
                    let salt = cursor.take(4)?;
                    cursor.finish()?;
                    Authentication::Md5Password([salt[0], salt[1], salt[2], salt[3]])
                }
                10 => {
                    let mut mechanisms = Vec::new();
                    while cursor.peek() != Some(0) {
                        mechanisms.push(cursor.cstring()?);
                    }
                    cursor.take(1)?;
                    cursor.finish()?;
                    Authentication::Sasl(mechanisms)
                }
                11 => Authentication::SaslContinue(cursor.rest().to_vec()),
                12 => Authentication::SaslFinal(cursor.rest().to_vec()),
                other => Authentication::Unsupported(other),
            };
            BackendMessage::Authentication(authentication)
        }
        b'S' => {
            let name = cursor.cstring()?;
            let value = cursor.cstring()?;
            cursor.finish()?;
            BackendMessage::ParameterStatus(name, value)
        }
        b'K' => {
            let process_id = cursor.i32()?;
            let secret_key = cursor.i32()?;
            cursor.finish()?;
            BackendMessage::BackendKeyData(process_id, secret_key)
        }
        b'Z' => {
            let status = TransactionStatus::from_byte(cursor.u8()?)?;
            cursor.finish()?;
            BackendMessage::ReadyForQuery(status)
        }
        b'T' => {
            let count = cursor.count()?;
            let mut columns = Vec::with_capacity(count);
            for _ in 0..count {
                let name = cursor.cstring()?;
                let _table_oid = cursor.i32()?;
                let _attribute = cursor.i16()?;
                let type_oid = cursor.i32()?;
                let _type_size = cursor.i16()?;
                let _type_modifier = cursor.i32()?;
                let format = cursor.i16()?;
                columns.push(Column {
                    name,
                    type_oid,
                    format,
                });
            }
            cursor.finish()?;
            BackendMessage::RowDescription(columns)
        }
        b'D' => {
            let count = cursor.count()?;
            let mut row = Vec::with_capacity(count);
            for _ in 0..count {
                let len = cursor.i32()?;
                match len {
                    -1 => row.push(None),
                    len if len < -1 => {
                        return Err(ClientError::Protocol(format!(
                            "invalid column length {len} in DataRow"
                        )));
                    }
                    len => row.push(Some(cursor.take(len as usize)?.to_vec())),
                }
            }
            cursor.finish()?;
            BackendMessage::DataRow(row)
        }
        b'C' => {
            let tag = cursor.cstring()?;
            cursor.finish()?;
            BackendMessage::CommandComplete(tag)
        }
        b'I' => {
            cursor.finish()?;
            BackendMessage::EmptyQueryResponse
        }
        b'E' => BackendMessage::ErrorResponse(cursor.error_fields()?),
        b'N' => BackendMessage::NoticeResponse(cursor.error_fields()?),
        b'1' => {
            cursor.finish()?;
            BackendMessage::ParseComplete
        }
        b'2' => {
            cursor.finish()?;
            BackendMessage::BindComplete
        }
        b'3' => {
            cursor.finish()?;
            BackendMessage::CloseComplete
        }
        b'n' => {
            cursor.finish()?;
            BackendMessage::NoData
        }
        b's' => {
            cursor.finish()?;
            BackendMessage::PortalSuspended
        }
        b't' => {
            let count = cursor.count()?;
            let mut oids = Vec::with_capacity(count);
            for _ in 0..count {
                oids.push(cursor.i32()?);
            }
            cursor.finish()?;
            BackendMessage::ParameterDescription(oids)
        }
        b'V' => {
            let len = cursor.i32()?;
            let result = match len {
                -1 => None,
                len if len < -1 => {
                    return Err(ClientError::Protocol(format!(
                        "invalid result length {len} in FunctionCallResponse"
                    )));
                }
                len => Some(cursor.take(len as usize)?.to_vec()),
            };
            cursor.finish()?;
            BackendMessage::FunctionCallResponse(result)
        }
        b'G' => BackendMessage::CopyInResponse(cursor.copy_response()?),
        b'H' => BackendMessage::CopyOutResponse(cursor.copy_response()?),
        b'W' => BackendMessage::CopyBothResponse(cursor.copy_response()?),
        b'd' => BackendMessage::CopyData(cursor.rest().to_vec()),
        b'c' => {
            cursor.finish()?;
            BackendMessage::CopyDone
        }
        b'A' => {
            let process_id = cursor.i32()?;
            let channel = cursor.cstring()?;
            let payload = cursor.cstring()?;
            cursor.finish()?;
            BackendMessage::NotificationResponse(Notification {
                process_id,
                channel,
                payload,
            })
        }
        b'v' => {
            let newest_minor = cursor.i32()?;
            let option_count = cursor.i32()?;
            if option_count < 0 {
                return Err(ClientError::Protocol(format!(
                    "negative unrecognized-option count {option_count} in NegotiateProtocolVersion"
                )));
            }
            let mut unrecognized_options = Vec::with_capacity(option_count as usize);
            for _ in 0..option_count {
                unrecognized_options.push(cursor.cstring()?);
            }
            cursor.finish()?;
            BackendMessage::NegotiateProtocolVersion {
                newest_minor,
                unrecognized_options,
            }
        }
        _ => BackendMessage::Unknown {
            tag,
            payload: cursor.rest().to_vec(),
        },
    };
    Ok(message)
}

/// Bounds-checked cursor over a backend message payload.
struct Payload<'a> {
    data: &'a [u8],
}

impl<'a> Payload<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn peek(&self) -> Option<u8> {
        self.data.first().copied()
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ClientError> {
        if self.data.len() < len {
            return Err(ClientError::Protocol(
                "truncated backend message payload".to_owned(),
            ));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, ClientError> {
        Ok(self.take(1)?[0])
    }

    fn i16(&mut self) -> Result<i16, ClientError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| ClientError::Protocol("truncated i16".to_owned()))?;
        Ok(i16::from_be_bytes(bytes))
    }

    fn i32(&mut self) -> Result<i32, ClientError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| ClientError::Protocol("truncated i32".to_owned()))?;
        Ok(i32::from_be_bytes(bytes))
    }

    fn count(&mut self) -> Result<usize, ClientError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| ClientError::Protocol("truncated count".to_owned()))?;
        Ok(usize::from(u16::from_be_bytes(bytes)))
    }

    fn cstring(&mut self) -> Result<String, ClientError> {
        let end = self
            .data
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| ClientError::Protocol("unterminated protocol string".to_owned()))?;
        let bytes = &self.data[..end];
        self.data = &self.data[end + 1..];
        String::from_utf8(bytes.to_vec())
            .map_err(|_| ClientError::Protocol("protocol string is not valid UTF-8".to_owned()))
    }

    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.data)
    }

    fn finish(&self) -> Result<(), ClientError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(ClientError::Protocol(
                "trailing bytes in backend message".to_owned(),
            ))
        }
    }

    fn error_fields(&mut self) -> Result<ErrorFields, ClientError> {
        let mut fields = ErrorFields::default();
        loop {
            let code = self.u8()?;
            if code == 0 {
                break;
            }
            let value = self.cstring()?;
            match code {
                b'S' => fields.severity = value,
                b'C' => fields.code = value,
                b'M' => fields.message = value,
                b'D' => fields.detail = Some(value),
                b'H' => fields.hint = Some(value),
                b'P' => fields.position = value.parse().ok(),
                b'W' => fields.context = Some(value),
                b'F' => fields.source_file = Some(value),
                b'L' => fields.source_line = Some(value),
                b'R' => fields.source_function = Some(value),
                _ => {}
            }
        }
        self.finish()?;
        Ok(fields)
    }

    fn copy_response(&mut self) -> Result<CopyResponse, ClientError> {
        let format = CopyFormat::from_byte(self.u8()?)?;
        let count = self.count()?;
        let mut column_formats = Vec::with_capacity(count);
        for _ in 0..count {
            column_formats.push(self.i16()?);
        }
        self.finish()?;
        Ok(CopyResponse {
            format,
            column_formats,
        })
    }
}

/// Encodes a framed frontend message.
fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let len = i32::try_from(payload.len() + 4).unwrap_or(i32::MAX);
    let mut out = Vec::with_capacity(1 + 4 + payload.len());
    out.push(tag);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Appends `value` as a NUL-terminated string, truncating at an interior NUL.
fn push_cstr(out: &mut Vec<u8>, value: &str) {
    let bytes = value.as_bytes();
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    out.extend_from_slice(&bytes[..end]);
    out.push(0);
}

/// Target of a `Describe` or `Close` message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatementTarget {
    /// A prepared statement (`'S'`).
    Statement,
    /// A portal (`'P'`).
    Portal,
}

impl StatementTarget {
    fn as_byte(self) -> u8 {
        match self {
            Self::Statement => b'S',
            Self::Portal => b'P',
        }
    }
}

fn wire_count(count: usize, description: &str) -> Result<u16, ClientError> {
    u16::try_from(count).map_err(|_| {
        ClientError::Protocol(format!(
            "{description} exceeds the 65535-item protocol limit"
        ))
    })
}

/// Encodes `Parse`.
pub(crate) fn parse(name: &str, sql: &str, parameter_oids: &[i32]) -> Result<Vec<u8>, ClientError> {
    let count = wire_count(parameter_oids.len(), "parameter type count")?;
    let mut payload = Vec::new();
    push_cstr(&mut payload, name);
    push_cstr(&mut payload, sql);
    payload.extend_from_slice(&count.to_be_bytes());
    for oid in parameter_oids {
        payload.extend_from_slice(&oid.to_be_bytes());
    }
    Ok(frame(b'P', &payload))
}

/// Encodes `Bind` with text-format parameters.
pub(crate) fn bind(
    portal: &str,
    statement: &str,
    parameters: &[Option<&[u8]>],
    result_formats: &[i16],
) -> Result<Vec<u8>, ClientError> {
    let count = wire_count(parameters.len(), "parameter count")?;
    let formats = wire_count(result_formats.len(), "result format count")?;
    let mut payload = Vec::new();
    push_cstr(&mut payload, portal);
    push_cstr(&mut payload, statement);
    // Zero parameter format codes means "all text".
    payload.extend_from_slice(&0i16.to_be_bytes());
    payload.extend_from_slice(&count.to_be_bytes());
    for parameter in parameters {
        match parameter {
            Some(bytes) => {
                let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
                payload.extend_from_slice(&len.to_be_bytes());
                payload.extend_from_slice(&bytes[..len as usize]);
            }
            None => payload.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    payload.extend_from_slice(&formats.to_be_bytes());
    for format in result_formats {
        payload.extend_from_slice(&format.to_be_bytes());
    }
    Ok(frame(b'B', &payload))
}

/// Encodes `Bind` with explicit parameter and result format codes.
pub(crate) fn bind_with_formats(
    portal: &str,
    statement: &str,
    parameter_formats: &[FormatCode],
    parameters: &[Option<&[u8]>],
    result_formats: &[FormatCode],
) -> Result<Vec<u8>, ClientError> {
    let count = wire_count(parameters.len(), "parameter count")?;
    let mut payload = Vec::new();
    push_cstr(&mut payload, portal);
    push_cstr(&mut payload, statement);
    push_format_codes(&mut payload, parameter_formats)?;
    payload.extend_from_slice(&count.to_be_bytes());
    for parameter in parameters {
        match parameter {
            Some(bytes) => {
                let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
                payload.extend_from_slice(&len.to_be_bytes());
                payload.extend_from_slice(&bytes[..len as usize]);
            }
            None => payload.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    push_format_codes(&mut payload, result_formats)?;
    Ok(frame(b'B', &payload))
}

fn push_format_codes(out: &mut Vec<u8>, formats: &[FormatCode]) -> Result<(), ClientError> {
    let count = wire_count(formats.len(), "format count")?;
    out.extend_from_slice(&count.to_be_bytes());
    for format in formats {
        out.extend_from_slice(&format.code().to_be_bytes());
    }
    Ok(())
}

/// Encodes `Describe`.
pub(crate) fn describe(target: StatementTarget, name: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(1 + name.len() + 1);
    payload.push(target.as_byte());
    push_cstr(&mut payload, name);
    frame(b'D', &payload)
}

/// Encodes `Execute`.
pub(crate) fn execute(portal: &str, max_rows: i32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(portal.len() + 5);
    push_cstr(&mut payload, portal);
    payload.extend_from_slice(&max_rows.to_be_bytes());
    frame(b'E', &payload)
}

/// Encodes `Close`.
pub(crate) fn close(target: StatementTarget, name: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(1 + name.len() + 1);
    payload.push(target.as_byte());
    push_cstr(&mut payload, name);
    frame(b'C', &payload)
}

/// Encodes `CopyData`.
pub(crate) fn copy_data(data: &[u8]) -> Vec<u8> {
    frame(b'd', data)
}

/// Encodes `CopyDone`.
pub(crate) fn copy_done() -> Vec<u8> {
    frame(b'c', &[])
}

/// Encodes `CopyFail`.
pub(crate) fn copy_fail(reason: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(reason.len() + 1);
    push_cstr(&mut payload, reason);
    frame(b'f', &payload)
}

/// A frontend `FunctionCall` (`'F'`) message for the fast-path interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionCall {
    /// OID of the function to call.
    pub function_oid: i32,
    /// Format code for each argument; an empty list means all text.
    pub argument_formats: Vec<i16>,
    /// Argument values; `None` is SQL `NULL`.
    pub arguments: Vec<Option<Vec<u8>>>,
    /// Requested format code for the result.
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

    /// Encodes the complete `FunctionCall` message.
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

    /// Parses the payload of a `FunctionCall` message.
    pub fn parse(payload: &[u8]) -> Result<Self, ClientError> {
        let mut cursor = Payload::new(payload);
        let function_oid = cursor.i32()?;
        let format_count = cursor.count()?;
        let mut argument_formats = Vec::with_capacity(format_count);
        for _ in 0..format_count {
            argument_formats.push(cursor.i16()?);
        }
        let argument_count = cursor.count()?;
        let mut arguments = Vec::with_capacity(argument_count);
        for _ in 0..argument_count {
            let len = cursor.i32()?;
            match len {
                -1 => arguments.push(None),
                len if len < -1 => {
                    return Err(ClientError::Protocol(format!(
                        "invalid argument length {len} in FunctionCall"
                    )));
                }
                len => arguments.push(Some(cursor.take(len as usize)?.to_vec())),
            }
        }
        let result_format = cursor.i16()?;
        cursor.finish()?;
        Ok(Self {
            function_oid,
            argument_formats,
            arguments,
            result_format,
        })
    }
}

/// Encodes a SASL initial response (`PasswordMessage` with mechanism and data).
pub(crate) fn sasl_initial_response(mechanism: &str, data: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(mechanism.len() + 1 + 4 + data.len());
    push_cstr(&mut payload, mechanism);
    let len = i32::try_from(data.len()).unwrap_or(i32::MAX);
    payload.extend_from_slice(&len.to_be_bytes());
    payload.extend_from_slice(&data[..len as usize]);
    frame(b'p', &payload)
}

#[cfg(test)]
mod tests {
    use rusty_pgwire::{
        BindMessage, CloseMessage, DescribeMessage, ExecuteMessage, FrontendMessage, ParseMessage,
        StatementTarget as PgTarget, read_frontend_message,
    };

    use super::*;

    #[test]
    fn parse_roundtrips_through_pgwire() {
        let bytes = parse("stmt", "SELECT $1", &[23]).unwrap();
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
    fn extended_query_counts_support_unsigned_range_and_reject_overflow() {
        for count in [32768, 65535] {
            let oids = vec![23; count];
            let bytes = parse("", "SELECT 1", &oids).unwrap();
            let FrontendMessage::Parse(message) =
                read_frontend_message(&mut bytes.as_slice()).unwrap()
            else {
                panic!("expected Parse");
            };
            assert_eq!(message.parameter_types, oids);

            let parameters = vec![None; count];
            let bytes = bind("", "", &parameters, &[]).unwrap();
            let FrontendMessage::Bind(message) =
                read_frontend_message(&mut bytes.as_slice()).unwrap()
            else {
                panic!("expected Bind");
            };
            assert_eq!(message.parameters.len(), count);

            let formats = vec![FormatCode::Binary; count];
            let bytes = bind_with_formats("", "", &formats, &parameters, &[]).unwrap();
            let FrontendMessage::Bind(message) =
                read_frontend_message(&mut bytes.as_slice()).unwrap()
            else {
                panic!("expected Bind");
            };
            assert_eq!(message.parameter_formats.len(), count);
            assert_eq!(message.parameters.len(), count);
        }

        let count = usize::from(u16::MAX) + 1;
        assert!(parse("", "", &vec![23; count]).is_err());
        assert!(bind("", "", &vec![None; count], &[]).is_err());
        assert!(bind("", "", &[], &vec![0; count]).is_err());
        assert!(bind_with_formats("", "", &vec![FormatCode::Text; count], &[], &[]).is_err());
        assert!(bind_with_formats("", "", &[], &vec![None; count], &[]).is_err());
        assert!(bind_with_formats("", "", &[], &[], &vec![FormatCode::Text; count]).is_err());
    }

    #[test]
    fn describe_and_execute_roundtrip() {
        let bytes = describe(StatementTarget::Portal, "p");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Describe(DescribeMessage {
                target: PgTarget::Portal,
                name: "p".to_owned(),
            })
        );

        let bytes = execute("p", 0);
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Execute(ExecuteMessage {
                portal: "p".to_owned(),
                max_rows: 0,
            })
        );

        let bytes = close(StatementTarget::Statement, "s");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Close(CloseMessage {
                target: PgTarget::Statement,
                name: "s".to_owned(),
            })
        );
    }

    #[test]
    fn bind_encodes_text_parameters_and_nulls() {
        let bytes = bind("p", "s", &[Some(b"42"), None, Some(b"hi")], &[]).unwrap();
        // B, length, portal, statement, param format count, param count,
        // 3 values, result format count.
        let expected_payload: &[u8] = &[
            0x70, 0x00, // portal "p"
            0x73, 0x00, // statement "s"
            0x00, 0x00, // no parameter format codes (all text)
            0x00, 0x03, // three parameters
            0x00, 0x00, 0x00, 0x02, b'4', b'2', // "42"
            0xff, 0xff, 0xff, 0xff, // NULL
            0x00, 0x00, 0x00, 0x02, b'h', b'i', // "hi"
            0x00, 0x00, // no result format codes (all text)
        ];
        let mut expected = vec![b'B'];
        expected.extend_from_slice(&(expected_payload.len() as i32 + 4).to_be_bytes());
        expected.extend_from_slice(expected_payload);
        assert_eq!(bytes, expected);

        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::Bind(BindMessage {
                portal: "p".to_owned(),
                statement: "s".to_owned(),
                parameter_formats: Vec::new(),
                parameters: vec![Some(b"42".to_vec()), None, Some(b"hi".to_vec())],
                result_formats: Vec::new(),
            })
        );
    }

    #[test]
    fn copy_and_sasl_messages_roundtrip() {
        let bytes = copy_data(b"1\t2\n");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::CopyData(b"1\t2\n".to_vec())
        );

        let bytes = copy_done();
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::CopyDone
        );

        let bytes = copy_fail("nope");
        assert_eq!(
            read_frontend_message(&mut bytes.as_slice()).unwrap(),
            FrontendMessage::CopyFail("nope".to_owned())
        );

        let bytes = sasl_initial_response("SCRAM-SHA-256", b"n,,n=,r=abc");
        assert_eq!(
            read_frontend_message_with_mode(&bytes),
            FrontendMessage::SaslInitialResponse {
                mechanism: "SCRAM-SHA-256".to_owned(),
                data: b"n,,n=,r=abc".to_vec(),
            }
        );
    }

    fn read_frontend_message_with_mode(bytes: &[u8]) -> FrontendMessage {
        let mut cursor = bytes;
        rusty_pgwire::read_frontend_message_with(
            &mut cursor,
            rusty_pgwire::DEFAULT_MAX_MESSAGE_LEN,
            rusty_pgwire::PasswordMode::SaslInitial,
        )
        .unwrap()
    }

    #[test]
    fn transaction_status_bytes() {
        assert_eq!(TransactionStatus::Idle.as_byte(), b'I');
        assert_eq!(TransactionStatus::InTransaction.as_byte(), b'T');
        assert_eq!(TransactionStatus::FailedTransaction.as_byte(), b'E');
        assert_eq!(
            TransactionStatus::from_byte(b'T').unwrap(),
            TransactionStatus::InTransaction
        );
        assert!(TransactionStatus::from_byte(b'?').is_err());
    }

    #[test]
    fn decodes_error_response_fields() {
        let fields = rusty_pgwire::ErrorFields::new("ERROR", "42P01", "missing table")
            .with_detail("no such relation")
            .with_hint("create it first")
            .with_position(15)
            .with_where("PL/pgSQL function f() line 2 at RAISE");
        let bytes = rusty_pgwire::error_response(&fields);
        match read_backend_message(&mut bytes.as_slice()).unwrap() {
            BackendMessage::ErrorResponse(fields) => {
                assert_eq!(fields.severity, "ERROR");
                assert_eq!(fields.code, "42P01");
                assert_eq!(fields.message, "missing table");
                assert_eq!(fields.detail.as_deref(), Some("no such relation"));
                assert_eq!(fields.hint.as_deref(), Some("create it first"));
                assert_eq!(fields.position, Some(15));
                assert_eq!(
                    fields.context.as_deref(),
                    Some("PL/pgSQL function f() line 2 at RAISE")
                );
            }
            other => panic!("expected ErrorResponse, got {other:?}"),
        }
    }

    #[test]
    fn rejects_malformed_backend_messages() {
        let cases: Vec<Vec<u8>> = vec![
            // Length below the minimum.
            vec![b'Z', 0, 0, 0, 3],
            // ReadyForQuery with an invalid status.
            vec![b'Z', 0, 0, 0, 5, b'?'],
            // DataRow with a negative column length other than -1.
            vec![b'D', 0, 0, 0, 10, 0, 1, 0xff, 0xff, 0xff, 0xfe],
            // RowDescription with a truncated field.
            vec![b'T', 0, 0, 0, 6, 0, 1],
            // Authentication MD5 without a salt.
            vec![b'R', 0, 0, 0, 8, 0, 0, 0, 5],
        ];
        for bytes in cases {
            assert!(
                matches!(
                    read_backend_message(&mut bytes.as_slice()),
                    Err(ClientError::Protocol(_))
                ),
                "expected Protocol error for {bytes:?}"
            );
        }
    }

    #[test]
    fn function_call_roundtrip() {
        let call = FunctionCall::new(1234)
            .with_argument(Some(b"abc".to_vec()), 0)
            .with_argument(None, 1)
            .with_result_format(1);
        let bytes = call.encode();
        assert_eq!(bytes[0], b'F');
        assert_eq!(FunctionCall::parse(&bytes[5..]).unwrap(), call);
    }

    #[test]
    fn function_call_rejects_malformed_payloads() {
        assert!(FunctionCall::parse(&[0, 0, 0, 1]).is_err());
        assert!(FunctionCall::parse(&[0, 0, 0, 1, 0xff, 0xff]).is_err());
        assert!(FunctionCall::parse(&[0, 0, 0, 1, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0xfe]).is_err());
    }

    #[test]
    fn decodes_copy_both_response() {
        let bytes = frame(b'W', &[0, 0, 2, 0, 0, 0, 1]);
        assert_eq!(
            read_backend_message(&mut bytes.as_slice()).unwrap(),
            BackendMessage::CopyBothResponse(CopyResponse {
                format: CopyFormat::Text,
                column_formats: vec![0, 1],
            })
        );
    }

    #[test]
    fn decodes_function_call_response() {
        let bytes = rusty_pgwire::function_call_response(Some(b"42"));
        assert_eq!(
            read_backend_message(&mut bytes.as_slice()).unwrap(),
            BackendMessage::FunctionCallResponse(Some(b"42".to_vec()))
        );
        let bytes = rusty_pgwire::function_call_response(None);
        assert_eq!(
            read_backend_message(&mut bytes.as_slice()).unwrap(),
            BackendMessage::FunctionCallResponse(None)
        );
    }

    #[test]
    fn decodes_negotiate_protocol_version() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0i32.to_be_bytes());
        payload.extend_from_slice(&2i32.to_be_bytes());
        payload.extend_from_slice(b"_pq_.foo\0");
        payload.extend_from_slice(b"some_option\0");
        let bytes = frame(b'v', &payload);
        assert_eq!(
            read_backend_message(&mut bytes.as_slice()).unwrap(),
            BackendMessage::NegotiateProtocolVersion {
                newest_minor: 0,
                unrecognized_options: vec!["_pq_.foo".to_owned(), "some_option".to_owned()],
            }
        );
    }

    #[test]
    fn decodes_negotiate_protocol_version_with_no_options() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0i32.to_be_bytes());
        payload.extend_from_slice(&0i32.to_be_bytes());
        let bytes = frame(b'v', &payload);
        assert_eq!(
            read_backend_message(&mut bytes.as_slice()).unwrap(),
            BackendMessage::NegotiateProtocolVersion {
                newest_minor: 0,
                unrecognized_options: Vec::new(),
            }
        );
    }

    #[test]
    fn negotiate_protocol_version_rejects_malformed_payloads() {
        let cases: Vec<Vec<u8>> = vec![
            frame(b'v', &{
                let mut p = Vec::new();
                p.extend_from_slice(&0i32.to_be_bytes());
                p.extend_from_slice(&(-1i32).to_be_bytes());
                p
            }),
            frame(b'v', &{
                let mut p = Vec::new();
                p.extend_from_slice(&0i32.to_be_bytes());
                p.extend_from_slice(&1i32.to_be_bytes());
                p
            }),
            frame(b'v', &{
                let mut p = Vec::new();
                p.extend_from_slice(&0i32.to_be_bytes());
                p.extend_from_slice(&0i32.to_be_bytes());
                p.push(1);
                p
            }),
        ];
        for bytes in cases {
            assert!(
                matches!(
                    read_backend_message(&mut bytes.as_slice()),
                    Err(ClientError::Protocol(_))
                ),
                "expected Protocol error for {bytes:?}"
            );
        }
    }
}
