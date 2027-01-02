//! Backend (server-to-client) message builders.
//!
//! Every builder returns a complete message, including the tag byte and the
//! length header, ready to be written to the socket.

use crate::format::FormatCode;
use crate::util::{frame, frame_into, push_cstr};

/// Description of one result column, used by [`row_description`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDescription {
    /// Column name.
    pub name: String,
    /// OID of the table the column belongs to, or `0` if none.
    pub table_oid: i32,
    /// Attribute number of the column within its table, or `0`.
    pub column_attribute: i16,
    /// OID of the column data type.
    pub type_oid: i32,
    /// Size in bytes of the type, or `-1` for variable-length types.
    pub type_size: i16,
    /// Type modifier, or `-1` for none.
    pub type_modifier: i32,
    /// `0` for text format, `1` for binary format.
    pub format_code: i16,
}

impl FieldDescription {
    /// Creates a text-format description for a column named `name`.
    ///
    /// The type defaults to `text` (OID 25), with no table, modifier or
    /// format metadata.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            table_oid: 0,
            column_attribute: 0,
            type_oid: 25,
            type_size: -1,
            type_modifier: -1,
            format_code: 0,
        }
    }

    /// Creates a binary-format description for a column named `name`.
    pub fn binary(name: impl Into<String>) -> Self {
        Self::new(name).with_format(FormatCode::Binary)
    }

    /// Sets the column format code.
    pub fn with_format(mut self, format: FormatCode) -> Self {
        self.format_code = format.as_i16();
        self
    }

    /// Sets the column type OID.
    pub fn with_type_oid(mut self, type_oid: i32) -> Self {
        self.type_oid = type_oid;
        self
    }

    /// Sets the table OID and column attribute number.
    pub fn with_table(mut self, table_oid: i32, column_attribute: i16) -> Self {
        self.table_oid = table_oid;
        self.column_attribute = column_attribute;
        self
    }
}

/// Transaction status reported by [`ready_for_query`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionStatus {
    /// Not inside a transaction block (`'I'`).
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
}

/// Overall data format used by COPY responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyFormat {
    /// Textual COPY data (`0`).
    Text,
    /// Binary COPY data (`1`).
    Binary,
}

impl CopyFormat {
    /// The single-byte wire representation.
    pub fn as_byte(self) -> u8 {
        match self {
            Self::Text => 0,
            Self::Binary => 1,
        }
    }
}

/// Fields carried by an `ErrorResponse` or `NoticeResponse`.
///
/// Every field is optional; encoding writes only the fields that are present
/// and always terminates the list with a zero byte. Strings are encoded as
/// NUL-terminated C strings, so an interior NUL is truncated at the first NUL
/// as described in the crate-level documentation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ErrorFields {
    /// Human-readable severity, such as `ERROR` or `FATAL` (`'S'`).
    pub severity: Option<String>,
    /// SQLSTATE code, such as `42601` (`'C'`).
    pub code: Option<String>,
    /// Primary message (`'M'`).
    pub message: Option<String>,
    /// Secondary detail (`'D'`).
    pub detail: Option<String>,
    /// Hint suggesting how to fix the problem (`'H'`).
    pub hint: Option<String>,
    /// 1-based character position in the original query (`'P'`).
    pub position: Option<i32>,
    /// Context in which the error occurred (`'W'`).
    pub r#where: Option<String>,
    /// Schema name (`'s'`).
    pub schema_name: Option<String>,
    /// Table name (`'t'`).
    pub table_name: Option<String>,
    /// Column name (`'c'`).
    pub column_name: Option<String>,
    /// Data type name (`'d'`).
    pub type_name: Option<String>,
    /// Constraint name (`'n'`).
    pub constraint_name: Option<String>,
}

impl ErrorFields {
    /// Creates fields with the three required-ish entries set.
    pub fn new(
        severity: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity: Some(severity.into()),
            code: Some(code.into()),
            message: Some(message.into()),
            ..Self::default()
        }
    }

    /// Sets the severity.
    pub fn with_severity(mut self, severity: impl Into<String>) -> Self {
        self.severity = Some(severity.into());
        self
    }

    /// Sets the SQLSTATE code.
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    /// Sets the primary message.
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Sets the detail.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Sets the hint.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Sets the query character position.
    pub fn with_position(mut self, position: i32) -> Self {
        self.position = Some(position);
        self
    }

    /// Sets the context location.
    pub fn with_where(mut self, location: impl Into<String>) -> Self {
        self.r#where = Some(location.into());
        self
    }

    /// Sets the schema name.
    pub fn with_schema_name(mut self, schema: impl Into<String>) -> Self {
        self.schema_name = Some(schema.into());
        self
    }

    /// Sets the table name.
    pub fn with_table_name(mut self, table: impl Into<String>) -> Self {
        self.table_name = Some(table.into());
        self
    }

    /// Sets the column name.
    pub fn with_column_name(mut self, column: impl Into<String>) -> Self {
        self.column_name = Some(column.into());
        self
    }

    /// Sets the data type name.
    pub fn with_type_name(mut self, type_name: impl Into<String>) -> Self {
        self.type_name = Some(type_name.into());
        self
    }

    /// Sets the constraint name.
    pub fn with_constraint_name(mut self, constraint: impl Into<String>) -> Self {
        self.constraint_name = Some(constraint.into());
        self
    }
}

fn encode_error_fields(fields: &ErrorFields) -> Vec<u8> {
    let mut payload = Vec::new();
    if let Some(value) = &fields.severity {
        payload.push(b'S');
        push_cstr(&mut payload, value);
        // The nonlocalized severity is known only for the standard names.
        if matches!(
            value.as_str(),
            "ERROR" | "FATAL" | "PANIC" | "WARNING" | "NOTICE" | "DEBUG" | "INFO" | "LOG"
        ) {
            payload.push(b'V');
            push_cstr(&mut payload, value);
        }
    }
    if let Some(value) = &fields.code {
        payload.push(b'C');
        push_cstr(&mut payload, value);
    }
    if let Some(value) = &fields.message {
        payload.push(b'M');
        push_cstr(&mut payload, value);
    }
    if let Some(value) = &fields.detail {
        payload.push(b'D');
        push_cstr(&mut payload, value);
    }
    if let Some(value) = &fields.hint {
        payload.push(b'H');
        push_cstr(&mut payload, value);
    }
    if let Some(value) = fields.position {
        payload.push(b'P');
        push_cstr(&mut payload, &value.to_string());
    }
    if let Some(value) = &fields.r#where {
        payload.push(b'W');
        push_cstr(&mut payload, value);
    }
    if let Some(value) = &fields.schema_name {
        payload.push(b's');
        push_cstr(&mut payload, value);
    }
    if let Some(value) = &fields.table_name {
        payload.push(b't');
        push_cstr(&mut payload, value);
    }
    if let Some(value) = &fields.column_name {
        payload.push(b'c');
        push_cstr(&mut payload, value);
    }
    if let Some(value) = &fields.type_name {
        payload.push(b'd');
        push_cstr(&mut payload, value);
    }
    if let Some(value) = &fields.constraint_name {
        payload.push(b'n');
        push_cstr(&mut payload, value);
    }
    payload.push(0);
    payload
}

/// Builds `AuthenticationOk` (`'R'`).
pub fn authentication_ok() -> Vec<u8> {
    frame(b'R', &0i32.to_be_bytes())
}

/// Builds `AuthenticationCleartextPassword` (`'R'`, code 3).
pub fn authentication_cleartext_password() -> Vec<u8> {
    frame(b'R', &3i32.to_be_bytes())
}

/// Builds `AuthenticationMD5Password` (`'R'`, code 5) with a 4-byte `salt`.
pub fn authentication_md5_password(salt: [u8; 4]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&5i32.to_be_bytes());
    payload.extend_from_slice(&salt);
    frame(b'R', &payload)
}

/// Builds `AuthenticationSASL` (`'R'`, code 10) advertising `mechanisms`.
///
/// `mechanisms` should not be empty; the list is terminated with a zero byte
/// as required by the protocol.
pub fn authentication_sasl(mechanisms: &[&str]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&10i32.to_be_bytes());
    for mechanism in mechanisms {
        push_cstr(&mut payload, mechanism);
    }
    payload.push(0);
    frame(b'R', &payload)
}

/// Builds `AuthenticationSASLContinue` (`'R'`, code 11) carrying server data.
pub fn authentication_sasl_continue(data: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + data.len());
    payload.extend_from_slice(&11i32.to_be_bytes());
    payload.extend_from_slice(data);
    frame(b'R', &payload)
}

/// Builds `AuthenticationSASLFinal` (`'R'`, code 12) carrying server data.
pub fn authentication_sasl_final(data: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + data.len());
    payload.extend_from_slice(&12i32.to_be_bytes());
    payload.extend_from_slice(data);
    frame(b'R', &payload)
}

/// Builds `ParameterStatus` (`'S'`) for a run-time parameter.
pub fn parameter_status(name: &str, value: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    push_cstr(&mut payload, name);
    push_cstr(&mut payload, value);
    frame(b'S', &payload)
}

/// Builds `BackendKeyData` (`'K'`), used for query cancellation.
pub fn backend_key_data(process_id: i32, secret_key: i32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&process_id.to_be_bytes());
    payload.extend_from_slice(&secret_key.to_be_bytes());
    frame(b'K', &payload)
}

/// Appends `ReadyForQuery` (`'Z'`) with the current transaction status.
pub fn ready_for_query_into(out: &mut Vec<u8>, status: TransactionStatus) {
    frame_into(out, b'Z', &[status.as_byte()]);
}

/// Builds `ReadyForQuery` (`'Z'`) with the current transaction status.
pub fn ready_for_query(status: TransactionStatus) -> Vec<u8> {
    let mut out = Vec::with_capacity(6);
    ready_for_query_into(&mut out, status);
    out
}

/// Builds `NotificationResponse` (`'A'`) for an asynchronous LISTEN/NOTIFY
/// message.
///
/// `process_id` is the backend pid of the notifying session; `channel` and
/// `payload` are encoded as NUL-terminated strings (truncated at an interior
/// NUL, as described in the crate-level documentation).
pub fn notification_response(process_id: i32, channel: &str, payload: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + channel.len() + 1 + payload.len() + 1);
    body.extend_from_slice(&process_id.to_be_bytes());
    push_cstr(&mut body, channel);
    push_cstr(&mut body, payload);
    frame(b'A', &body)
}

/// Extra capacity reserved beyond the exact `RowDescription` frame.
///
/// A `RowDescription` is always followed (in the same output buffer) by result
/// rows, `CommandComplete` and `ReadyForQuery`. Reserving a small amount of
/// headroom up front means a typical first row does not immediately force the
/// output `Vec` to reallocate and copy the just-written description. Wide
/// rows still grow through the normal amortized path.
const ROW_DESCRIPTION_HEADROOM: usize = 128;

/// Resolves the effective format code for one result column.
///
/// An empty list means every column uses text (`0`); a single entry applies to
/// every column; otherwise each column has its own code and missing entries
/// default to text.
fn result_format_code(result_formats: &[i16], index: usize) -> i16 {
    match result_formats.len() {
        0 => 0,
        1 => result_formats[0],
        _ => result_formats.get(index).copied().unwrap_or(0),
    }
}

/// Appends a `RowDescription` (`'T'`) message to `out`.
///
/// At most [`i16::MAX`] fields are encoded.
pub fn row_description_into(out: &mut Vec<u8>, fields: &[FieldDescription]) {
    encode_row_description(out, fields, None);
}

/// Appends a `RowDescription` (`'T'`) message whose per-column format codes
/// come from `result_formats` instead of each field's stored `format_code`.
///
/// This lets a portal's bind-time result formats be applied while encoding
/// without cloning the whole field list. The format list follows the same
/// rules as `Bind`: empty means all text, one entry applies to every column,
/// otherwise one code per column.
pub fn row_description_with_formats_into(
    out: &mut Vec<u8>,
    fields: &[FieldDescription],
    result_formats: &[i16],
) {
    encode_row_description(out, fields, Some(result_formats));
}

fn encode_row_description(
    out: &mut Vec<u8>,
    fields: &[FieldDescription],
    result_formats: Option<&[i16]>,
) {
    let count = fields.len().min(i16::MAX as usize);
    // Upper bound on the frame size: tag(1) + length(4) + count(2), then per
    // field the NUL-terminated name (<= name.len() + 1) plus 18 fixed bytes.
    // Using `name.len()` here avoids a first NUL scan; `push_cstr` performs
    // the single authoritative scan while writing.
    let reserve = 1 + 4 + 2
        + fields[..count]
            .iter()
            .map(|field| field.name.len() + 1 + 18)
            .sum::<usize>()
        + ROW_DESCRIPTION_HEADROOM;
    out.reserve(reserve);
    let start = out.len();
    out.push(b'T');
    out.extend_from_slice(&0i32.to_be_bytes()); // length placeholder
    out.extend_from_slice(&(count as i16).to_be_bytes());
    for (index, field) in fields[..count].iter().enumerate() {
        push_cstr(out, &field.name);
        let format_code = match result_formats {
            Some(formats) => result_format_code(formats, index),
            None => field.format_code,
        };
        // Pack the six fixed-width fields into one 18-byte tail so the loop
        // performs a single bounds-checked append instead of six.
        let mut fixed = [0u8; 18];
        fixed[0..4].copy_from_slice(&field.table_oid.to_be_bytes());
        fixed[4..6].copy_from_slice(&field.column_attribute.to_be_bytes());
        fixed[6..10].copy_from_slice(&field.type_oid.to_be_bytes());
        fixed[10..12].copy_from_slice(&field.type_size.to_be_bytes());
        fixed[12..16].copy_from_slice(&field.type_modifier.to_be_bytes());
        fixed[16..18].copy_from_slice(&format_code.to_be_bytes());
        out.extend_from_slice(&fixed);
    }
    let msg_len = i32::try_from(out.len() - start - 1).unwrap_or(i32::MAX);
    out[start + 1..start + 5].copy_from_slice(&msg_len.to_be_bytes());
}

/// Builds `RowDescription` (`'T'`) for the given fields.
///
/// At most [`i16::MAX`] fields are encoded.
pub fn row_description(fields: &[FieldDescription]) -> Vec<u8> {
    let mut out = Vec::new();
    row_description_into(&mut out, fields);
    out
}

/// Appends a `DataRow` (`'D'`) message to `out`.
///
/// `None` encodes a SQL `NULL`. At most [`i16::MAX`] columns are encoded, and a
/// value longer than [`i32::MAX`] bytes is truncated.
pub fn data_row_into(out: &mut Vec<u8>, columns: &[Option<&[u8]>]) {
    let count = columns.len().min(i16::MAX as usize);
    let data_len: usize = columns[..count]
        .iter()
        .map(|c| 4 + c.map_or(0, |b| b.len().min(i32::MAX as usize)))
        .sum();
    out.reserve(1 + 4 + 2 + data_len);
    let start = out.len();
    out.push(b'D');
    out.extend_from_slice(&0i32.to_be_bytes()); // length placeholder
    out.extend_from_slice(&(count as i16).to_be_bytes());
    for column in &columns[..count] {
        match column {
            Some(bytes) => {
                let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(&bytes[..len as usize]);
            }
            None => out.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    let msg_len = i32::try_from(out.len() - start - 1).unwrap_or(i32::MAX);
    out[start + 1..start + 5].copy_from_slice(&msg_len.to_be_bytes());
}

/// Builds `DataRow` (`'D'`) from column values.
///
/// `None` encodes a SQL `NULL`. At most [`i16::MAX`] columns are encoded, and a
/// value longer than [`i32::MAX`] bytes is truncated.
pub fn data_row(columns: &[Option<&[u8]>]) -> Vec<u8> {
    let mut out = Vec::new();
    data_row_into(&mut out, columns);
    out
}

/// Appends a `CommandComplete` (`'C'`) message to `out`.
pub fn command_complete_into(out: &mut Vec<u8>, tag: &str) {
    // Upper bound (the tag may be truncated at an interior NUL); this avoids
    // a separate NUL scan just to size the reservation.
    out.reserve(1 + 4 + tag.len() + 1);
    let start = out.len();
    out.push(b'C');
    out.extend_from_slice(&0i32.to_be_bytes()); // length placeholder
    push_cstr(out, tag);
    let msg_len = i32::try_from(out.len() - start - 1).unwrap_or(i32::MAX);
    out[start + 1..start + 5].copy_from_slice(&msg_len.to_be_bytes());
}

/// Builds `CommandComplete` (`'C'`) with a command tag such as `SELECT 1`.
pub fn command_complete(tag: &str) -> Vec<u8> {
    let mut out = Vec::new();
    command_complete_into(&mut out, tag);
    out
}

/// Builds `ErrorResponse` (`'E'`) from `fields`.
pub fn error_response(fields: &ErrorFields) -> Vec<u8> {
    frame(b'E', &encode_error_fields(fields))
}

/// Builds `NoticeResponse` (`'N'`) from `fields`.
pub fn notice_response(fields: &ErrorFields) -> Vec<u8> {
    frame(b'N', &encode_error_fields(fields))
}

/// Appends a tag-only backend message (tag byte plus the length header).
fn tag_message_into(out: &mut Vec<u8>, tag: u8) {
    frame_into(out, tag, &[]);
}

/// Appends `EmptyQueryResponse` (`'I'`).
pub fn empty_query_response_into(out: &mut Vec<u8>) {
    tag_message_into(out, b'I');
}

/// Builds `EmptyQueryResponse` (`'I'`).
pub fn empty_query_response() -> Vec<u8> {
    frame(b'I', &[])
}

/// Appends `ParseComplete` (`'1'`).
pub fn parse_complete_into(out: &mut Vec<u8>) {
    tag_message_into(out, b'1');
}

/// Builds `ParseComplete` (`'1'`).
pub fn parse_complete() -> Vec<u8> {
    frame(b'1', &[])
}

/// Appends `BindComplete` (`'2'`).
pub fn bind_complete_into(out: &mut Vec<u8>) {
    tag_message_into(out, b'2');
}

/// Builds `BindComplete` (`'2'`).
pub fn bind_complete() -> Vec<u8> {
    frame(b'2', &[])
}

/// Appends `CloseComplete` (`'3'`).
pub fn close_complete_into(out: &mut Vec<u8>) {
    tag_message_into(out, b'3');
}

/// Builds `CloseComplete` (`'3'`).
pub fn close_complete() -> Vec<u8> {
    frame(b'3', &[])
}

/// Appends `NoData` (`'n'`).
pub fn no_data_into(out: &mut Vec<u8>) {
    tag_message_into(out, b'n');
}

/// Builds `NoData` (`'n'`).
pub fn no_data() -> Vec<u8> {
    frame(b'n', &[])
}

/// Appends `PortalSuspended` (`'s'`).
pub fn portal_suspended_into(out: &mut Vec<u8>) {
    tag_message_into(out, b's');
}

/// Builds `PortalSuspended` (`'s'`).
pub fn portal_suspended() -> Vec<u8> {
    frame(b's', &[])
}

/// Appends `ParameterDescription` (`'t'`) from parameter type OIDs.
///
/// At most [`u16::MAX`] OIDs are encoded.
pub fn parameter_description_into(out: &mut Vec<u8>, type_oids: &[i32]) {
    let count = type_oids.len().min(u16::MAX as usize);
    let start = out.len();
    out.push(b't');
    out.extend_from_slice(&0i32.to_be_bytes()); // length placeholder
    out.extend_from_slice(&(count as u16).to_be_bytes());
    for oid in &type_oids[..count] {
        out.extend_from_slice(&oid.to_be_bytes());
    }
    let msg_len = i32::try_from(out.len() - start - 1).unwrap_or(i32::MAX);
    out[start + 1..start + 5].copy_from_slice(&msg_len.to_be_bytes());
}

/// Builds `ParameterDescription` (`'t'`) from parameter type OIDs.
///
/// At most [`u16::MAX`] OIDs are encoded.
pub fn parameter_description(type_oids: &[i32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(7 + type_oids.len().min(u16::MAX as usize) * 4);
    parameter_description_into(&mut out, type_oids);
    out
}

fn copy_response(tag: u8, format: CopyFormat, column_formats: &[i16]) -> Vec<u8> {
    let count = column_formats.len().min(i16::MAX as usize);
    let mut payload = Vec::with_capacity(3 + count * 2);
    payload.push(format.as_byte());
    payload.extend_from_slice(&(count as i16).to_be_bytes());
    for column_format in &column_formats[..count] {
        payload.extend_from_slice(&column_format.to_be_bytes());
    }
    frame(tag, &payload)
}

/// Builds `CopyInResponse` (`'G'`) for a `COPY ... FROM STDIN` operation.
///
/// `column_formats` holds one format code (`0` text, `1` binary) per column.
pub fn copy_in_response(format: CopyFormat, column_formats: &[i16]) -> Vec<u8> {
    copy_response(b'G', format, column_formats)
}

/// Builds `CopyOutResponse` (`'H'`) for a `COPY ... TO STDOUT` operation.
///
/// `column_formats` holds one format code (`0` text, `1` binary) per column.
pub fn copy_out_response(format: CopyFormat, column_formats: &[i16]) -> Vec<u8> {
    copy_response(b'H', format, column_formats)
}

/// Builds `CopyBothResponse` (`'W'`) for a bidirectional COPY operation such
/// as WAL streaming.
///
/// `column_formats` holds one format code (`0` text, `1` binary) per column.
pub fn copy_both_response(format: CopyFormat, column_formats: &[i16]) -> Vec<u8> {
    copy_response(b'W', format, column_formats)
}

/// Builds a `CopyData` (`'d'`) message carrying one chunk of COPY payload.
pub fn copy_data(data: &[u8]) -> Vec<u8> {
    frame(b'd', data)
}

/// Builds a `NegotiateProtocolVersion` (`'v'`) message.
///
/// `protocol_version` is the newest minor version the server supports for the
/// major version requested by the client; `unrecognized_options` lists the
/// `_pq_.`-prefixed protocol options the server did not recognize.
pub fn negotiate_protocol_version(
    protocol_version: i32,
    unrecognized_options: &[&str],
) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&protocol_version.to_be_bytes());
    let count = i32::try_from(unrecognized_options.len()).unwrap_or(i32::MAX);
    payload.extend_from_slice(&count.to_be_bytes());
    for option in unrecognized_options {
        push_cstr(&mut payload, option);
    }
    frame(b'v', &payload)
}

/// Builds a `CopyDone` (`'c'`) message.
pub fn copy_done() -> Vec<u8> {
    frame(b'c', &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_for_query_statuses() {
        assert_eq!(
            ready_for_query(TransactionStatus::Idle),
            &b"Z\0\0\0\x05I"[..]
        );
        assert_eq!(
            ready_for_query(TransactionStatus::InTransaction),
            &b"Z\0\0\0\x05T"[..]
        );
        assert_eq!(
            ready_for_query(TransactionStatus::FailedTransaction),
            &b"Z\0\0\0\x05E"[..]
        );
    }

    #[test]
    fn notification_response_golden() {
        let frame = notification_response(1234, "chan1", "hello");
        assert_eq!(
            frame,
            &b"A\0\0\0\x14\0\0\x04\xd2chan1\0hello\0"[..]
        );
        let length = i32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]);
        assert_eq!(length as usize, frame.len() - 1);
        assert_eq!(notification_response(1, "c", ""), &b"A\0\0\0\x0b\0\0\0\x01c\0\0"[..]);
    }

    #[test]
    fn authentication_ok_golden() {
        assert_eq!(authentication_ok(), &b"R\0\0\0\x08\0\0\0\0"[..]);
        assert_eq!(
            authentication_cleartext_password(),
            &b"R\0\0\0\x08\0\0\0\x03"[..]
        );
        assert_eq!(
            authentication_md5_password([1, 2, 3, 4]),
            &b"R\0\0\0\x0c\0\0\0\x05\x01\x02\x03\x04"[..]
        );
    }

    #[test]
    fn negotiate_protocol_version_golden() {
        let message = negotiate_protocol_version(crate::PROTOCOL_VERSION_3_0, &["_pq_.foo", "_pq_.bar"]);
        let mut expected = Vec::new();
        expected.push(b'v');
        expected.extend_from_slice(&30i32.to_be_bytes());
        expected.extend_from_slice(&crate::PROTOCOL_VERSION_3_0.to_be_bytes());
        expected.extend_from_slice(&2i32.to_be_bytes());
        expected.extend_from_slice(b"_pq_.foo\0");
        expected.extend_from_slice(b"_pq_.bar\0");
        assert_eq!(message, expected);
    }

    #[test]
    fn row_description_and_data_row_golden() {
        let field = FieldDescription {
            name: "id".to_owned(),
            table_oid: 0,
            column_attribute: 0,
            type_oid: 23,
            type_size: 4,
            type_modifier: -1,
            format_code: 0,
        };
        let expected_row_description: &[u8] = &[
            0x54, 0x00, 0x00, 0x00, 0x1b, 0x00, 0x01, 0x69, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x17, 0x00, 0x04, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00,
        ];
        assert_eq!(row_description(&[field]), expected_row_description);

        let expected_data_row: &[u8] = &[
            0x44, 0x00, 0x00, 0x00, 0x10, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, b'4', b'2', 0xff,
            0xff, 0xff, 0xff,
        ];
        assert_eq!(data_row(&[Some(b"42"), None]), expected_data_row);

        assert_eq!(data_row(&[]), &b"D\0\0\0\x06\0\0"[..]);
    }

    #[test]
    fn error_response_field_encoding() {
        let fields = ErrorFields::new("ERROR", "42601", "boom").with_position(3);
        let expected: &[u8] = &[
            b'E', 0x00, 0x00, 0x00, 0x23, b'S', b'E', b'R', b'R', b'O', b'R', 0x00, b'V',
            b'E', b'R', b'R', b'O', b'R', 0x00, b'C', b'4', b'2', b'6', b'0', b'1', 0x00,
            b'M', b'b', b'o', b'o', b'm', 0x00, b'P', b'3', 0x00, 0x00,
        ];
        assert_eq!(error_response(&fields), expected);
        assert_eq!(notice_response(&fields)[0], b'N');
    }

    #[test]
    fn error_fields_omit_absent_values() {
        let fields = ErrorFields {
            hint: Some("try again".to_owned()),
            ..ErrorFields::default()
        };
        assert_eq!(error_response(&fields), &b"E\0\0\0\x10Htry again\0\0"[..]);
    }

    #[test]
    fn command_complete_truncates_interior_nul() {
        assert_eq!(
            command_complete("SELECT\0evil"),
            &b"C\0\0\0\x0bSELECT\0"[..]
        );
    }

    #[test]
    fn parameter_and_copy_responses() {
        assert_eq!(
            parameter_description(&[23, 25]),
            &b"t\0\0\0\x0e\0\x02\0\0\0\x17\0\0\0\x19"[..]
        );
        assert_eq!(
            copy_in_response(CopyFormat::Text, &[0, 0]),
            &b"G\0\0\0\x0b\x00\0\x02\0\x00\0\x00"[..]
        );
        assert_eq!(
            copy_out_response(CopyFormat::Binary, &[]),
            &b"H\0\0\0\x07\x01\0\x00"[..]
        );
    }

    #[test]
    fn empty_response_builders() {
        assert_eq!(empty_query_response(), &b"I\0\0\0\x04"[..]);
        assert_eq!(parse_complete(), &b"1\0\0\0\x04"[..]);
        assert_eq!(bind_complete(), &b"2\0\0\0\x04"[..]);
        assert_eq!(close_complete(), &b"3\0\0\0\x04"[..]);
        assert_eq!(no_data(), &b"n\0\0\0\x04"[..]);
        assert_eq!(portal_suspended(), &b"s\0\0\0\x04"[..]);
    }

    #[test]
    fn into_builders_match_allocating_ones_and_append() {
        let mut out = b"prefix".to_vec();
        parse_complete_into(&mut out);
        assert_eq!(&out[..6], b"prefix");
        assert_eq!(&out[6..], &parse_complete()[..]);

        let mut out = Vec::new();
        bind_complete_into(&mut out);
        assert_eq!(out, bind_complete());

        let mut out = Vec::new();
        close_complete_into(&mut out);
        assert_eq!(out, close_complete());

        let mut out = Vec::new();
        no_data_into(&mut out);
        assert_eq!(out, no_data());

        let mut out = Vec::new();
        portal_suspended_into(&mut out);
        assert_eq!(out, portal_suspended());

        let mut out = Vec::new();
        empty_query_response_into(&mut out);
        assert_eq!(out, empty_query_response());

        let mut out = Vec::new();
        ready_for_query_into(&mut out, TransactionStatus::InTransaction);
        assert_eq!(out, ready_for_query(TransactionStatus::InTransaction));

        let mut out = b"x".to_vec();
        parameter_description_into(&mut out, &[23, 25]);
        assert_eq!(&out[..1], b"x");
        assert_eq!(&out[1..], &parameter_description(&[23, 25])[..]);
    }

    #[test]
    fn row_description_with_formats_applies_without_mutating_fields() {
        let fields = vec![
            FieldDescription::new("a").with_type_oid(23),
            FieldDescription::new("bb").with_type_oid(25),
        ];

        // One format code per column.
        let mut expected = fields.clone();
        expected[0].format_code = 1;
        expected[1].format_code = 0;
        let mut out = Vec::new();
        row_description_with_formats_into(&mut out, &fields, &[1, 0]);
        assert_eq!(out, row_description(&expected));

        // A single code applies to every column.
        let mut expected = fields.clone();
        for field in &mut expected {
            field.format_code = 1;
        }
        let mut out = Vec::new();
        row_description_with_formats_into(&mut out, &fields, &[1]);
        assert_eq!(out, row_description(&expected));

        // An empty list means all text, matching the stored codes.
        let mut out = Vec::new();
        row_description_with_formats_into(&mut out, &fields, &[]);
        let mut plain = Vec::new();
        row_description_into(&mut plain, &fields);
        assert_eq!(out, plain);

        // The shared field list is not modified by encoding.
        assert_eq!(fields[0].format_code, 0);
        assert_eq!(fields[1].format_code, 0);
    }
}
