//! Protocol tracing for captured PostgreSQL traffic.
//!
//! A [`ProtocolTracer`] walks a capture in one direction, framing messages and
//! producing human-readable [`TracedMessage`] values. Framing is robust by
//! design: a partial trailing message is reported as
//! [`TraceItem::Incomplete`], and an impossible length as
//! [`TracedError::BadLength`].

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::fmt::Write as _;

use crate::{
    BindMessage, CANCEL_REQUEST_CODE, CloseMessage, DEFAULT_MAX_MESSAGE_LEN, DescribeMessage,
    ExecuteMessage, GSSENC_REQUEST_CODE, MAX_STARTUP_LEN, PROTOCOL_VERSION_3_0, ParseMessage,
    SSL_REQUEST_CODE, StartupRequest, read_startup_with_max,
};

/// Number of payload bytes kept for the hexadecimal preview.
pub const PAYLOAD_PREVIEW_LEN: usize = 32;

/// Direction of a captured stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Client to server.
    Frontend,
    /// Server to client.
    Backend,
}

impl Direction {
    /// Parses `frontend` or `backend`, case-insensitively.
    pub fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("frontend") {
            Some(Self::Frontend)
        } else if value.eq_ignore_ascii_case("backend") {
            Some(Self::Backend)
        } else {
            None
        }
    }

    /// Returns the direction as `F->S` or `S->F`.
    pub fn arrow(self) -> &'static str {
        match self {
            Self::Frontend => "F->S",
            Self::Backend => "S->F",
        }
    }
}

/// One decoded message in a trace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TracedMessage {
    /// Direction the message travelled.
    pub direction: Direction,
    /// Message tag, or `None` for a startup-phase packet.
    pub tag: Option<u8>,
    /// Human-readable message name.
    pub name: String,
    /// Short summary of the message contents.
    pub summary: String,
    /// Payload length after the length prefix.
    pub payload_len: usize,
    /// First [`PAYLOAD_PREVIEW_LEN`] payload bytes.
    pub preview: Vec<u8>,
}

/// One item produced while tracing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceItem {
    /// A complete message.
    Message(TracedMessage),
    /// The capture ends with a partial message.
    Incomplete {
        /// Number of additional bytes required.
        needed: usize,
    },
}

/// A tracing failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TracedError {
    /// A length prefix was below the protocol minimum or above the limit.
    BadLength,
}

impl fmt::Display for TracedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadLength => f.write_str("bad message length"),
        }
    }
}

impl Error for TracedError {}

/// Selects messages by direction and tag.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceFilter {
    direction: Option<Direction>,
    tags: BTreeSet<u8>,
}

impl TraceFilter {
    /// Creates a filter that matches everything.
    pub fn new() -> Self {
        Self::default()
    }

    /// Restricts the trace to one direction.
    pub fn with_direction(mut self, direction: Direction) -> Self {
        self.direction = Some(direction);
        self
    }

    /// Restricts the trace to the given message tags.
    ///
    /// An empty tag set matches every message, including startup packets,
    /// which have no tag.
    pub fn with_tags(mut self, tags: impl IntoIterator<Item = u8>) -> Self {
        self.tags.extend(tags);
        self
    }

    /// Returns the direction restriction.
    pub fn direction(&self) -> Option<Direction> {
        self.direction
    }

    /// Returns the tag restriction.
    pub fn tags(&self) -> &BTreeSet<u8> {
        &self.tags
    }

    /// Returns `true` when `message` passes this filter.
    pub fn matches(&self, message: &TracedMessage) -> bool {
        if let Some(direction) = self.direction
            && message.direction != direction
        {
            return false;
        }
        if self.tags.is_empty() {
            return true;
        }
        message.tag.is_some_and(|tag| self.tags.contains(&tag))
    }
}

enum Parsed {
    Message(TracedMessage),
    Incomplete(usize),
}

/// Frames and describes a captured PostgreSQL byte stream.
#[derive(Debug)]
pub struct ProtocolTracer {
    data: Vec<u8>,
    position: usize,
    direction: Direction,
    max_message_len: usize,
    filter: TraceFilter,
    replication: bool,
    finished: bool,
}

impl ProtocolTracer {
    /// Creates a tracer for `data` flowing in `direction`.
    pub fn new(data: impl Into<Vec<u8>>, direction: Direction) -> Self {
        Self {
            data: data.into(),
            position: 0,
            direction,
            max_message_len: DEFAULT_MAX_MESSAGE_LEN,
            filter: TraceFilter::new(),
            replication: false,
            finished: false,
        }
    }

    /// Sets the maximum regular-message length accepted.
    pub fn with_max_message_len(mut self, max: usize) -> Self {
        self.max_message_len = max;
        self
    }

    /// Applies a filter; matching messages are emitted, others are skipped.
    pub fn with_filter(mut self, filter: TraceFilter) -> Self {
        self.filter = filter;
        self
    }

    /// Returns the stream direction.
    pub fn direction(&self) -> Direction {
        self.direction
    }

    fn parse_one(&mut self) -> Result<Parsed, TracedError> {
        let available = self.data.len() - self.position;
        debug_assert!(available > 0);
        if self.direction == Direction::Frontend && self.data[self.position] == 0 {
            self.parse_startup(available)
        } else {
            self.parse_regular(available)
        }
    }

    fn parse_startup(&mut self, available: usize) -> Result<Parsed, TracedError> {
        if available < 4 {
            return Ok(Parsed::Incomplete(4 - available));
        }
        let len = i32::from_be_bytes([
            self.data[self.position],
            self.data[self.position + 1],
            self.data[self.position + 2],
            self.data[self.position + 3],
        ]);
        if len < 8 || len as usize > MAX_STARTUP_LEN {
            return Err(TracedError::BadLength);
        }
        let total = len as usize;
        if available < total {
            return Ok(Parsed::Incomplete(total - available));
        }
        let packet = &self.data[self.position..self.position + total];
        let message = describe_startup(packet);
        self.position += total;
        Ok(Parsed::Message(message))
    }

    fn parse_regular(&mut self, available: usize) -> Result<Parsed, TracedError> {
        if available < 5 {
            return Ok(Parsed::Incomplete(5 - available));
        }
        let tag = self.data[self.position];
        let len = i32::from_be_bytes([
            self.data[self.position + 1],
            self.data[self.position + 2],
            self.data[self.position + 3],
            self.data[self.position + 4],
        ]);
        if len < 4 || len as usize > self.max_message_len {
            return Err(TracedError::BadLength);
        }
        let total = 1 + len as usize;
        if available < total {
            return Ok(Parsed::Incomplete(total - available));
        }
        let payload = &self.data[self.position + 5..self.position + total];
        let (message, replication) =
            describe_message(self.direction, tag, payload, self.replication);
        self.replication = replication;
        self.position += total;
        Ok(Parsed::Message(message))
    }
}

impl Iterator for ProtocolTracer {
    type Item = Result<TraceItem, TracedError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        loop {
            if self.position >= self.data.len() {
                self.finished = true;
                return None;
            }
            match self.parse_one() {
                Ok(Parsed::Message(message)) => {
                    if self.filter.matches(&message) {
                        return Some(Ok(TraceItem::Message(message)));
                    }
                }
                Ok(Parsed::Incomplete(needed)) => {
                    self.finished = true;
                    return Some(Ok(TraceItem::Incomplete { needed }));
                }
                Err(error) => {
                    self.finished = true;
                    return Some(Err(error));
                }
            }
        }
    }
}

/// Renders traced messages as one line per message.
///
/// Each line contains the direction arrow, tag, name, summary, payload length
/// and at most [`PAYLOAD_PREVIEW_LEN`] payload bytes in hexadecimal.
pub fn render_trace(messages: &[TracedMessage]) -> String {
    let mut out = String::new();
    for message in messages {
        let tag = match message.tag {
            None => "*".to_owned(),
            Some(tag) if tag.is_ascii_graphic() => (tag as char).to_string(),
            Some(tag) => format!("0x{tag:02x}"),
        };
        let preview = hex_preview(&message.preview);
        let ellipsis = if message.payload_len > message.preview.len() {
            " ..."
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "{} {} {}: {} [{} bytes] | {}{}",
            message.direction.arrow(),
            tag,
            message.name,
            message.summary,
            message.payload_len,
            preview,
            ellipsis
        );
    }
    out
}

fn hex_preview(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (index, byte) in bytes.iter().take(PAYLOAD_PREVIEW_LEN).enumerate() {
        if index > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{byte:02X}");
    }
    out
}

fn traced(
    direction: Direction,
    tag: Option<u8>,
    name: &str,
    summary: String,
    payload: &[u8],
) -> TracedMessage {
    TracedMessage {
        direction,
        tag,
        name: name.to_owned(),
        summary,
        payload_len: payload.len(),
        preview: payload.iter().copied().take(PAYLOAD_PREVIEW_LEN).collect(),
    }
}

fn truncate(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

fn describe_startup(packet: &[u8]) -> TracedMessage {
    let payload = &packet[4..];
    let mut cursor = packet;
    match read_startup_with_max(&mut cursor, MAX_STARTUP_LEN) {
        Ok(StartupRequest::Startup { parameters, .. }) => {
            let mut summary = String::new();
            for (index, (key, value)) in parameters.iter().take(4).enumerate() {
                if index > 0 {
                    summary.push(' ');
                }
                let _ = write!(summary, "{key}={}", truncate(value, 40));
            }
            if parameters.len() > 4 {
                let _ = write!(summary, " (+{} more)", parameters.len() - 4);
            }
            if summary.is_empty() {
                summary.push_str("no parameters");
            }
            traced(
                Direction::Frontend,
                None,
                "StartupMessage",
                summary,
                payload,
            )
        }
        Ok(StartupRequest::Ssl) => traced(
            Direction::Frontend,
            None,
            "SSLRequest",
            "SSL negotiation request".to_owned(),
            payload,
        ),
        Ok(StartupRequest::GssEnc) => traced(
            Direction::Frontend,
            None,
            "GSSENCRequest",
            "GSSAPI encryption request".to_owned(),
            payload,
        ),
        Ok(StartupRequest::Cancel {
            process_id,
            secret_key,
        }) => traced(
            Direction::Frontend,
            None,
            "CancelRequest",
            format!("process_id={process_id} secret_key={secret_key}"),
            payload,
        ),
        Err(_) => {
            let code = payload
                .get(..4)
                .map(|bytes| i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
            let name = match code {
                Some(PROTOCOL_VERSION_3_0) | Some(crate::PROTOCOL_VERSION_3_2) => "StartupMessage",
                Some(SSL_REQUEST_CODE) => "SSLRequest",
                Some(GSSENC_REQUEST_CODE) => "GSSENCRequest",
                Some(CANCEL_REQUEST_CODE) => "CancelRequest",
                _ => "StartupMessage",
            };
            traced(
                Direction::Frontend,
                None,
                name,
                "malformed startup packet".to_owned(),
                payload,
            )
        }
    }
}

fn describe_message(
    direction: Direction,
    tag: u8,
    payload: &[u8],
    replication: bool,
) -> (TracedMessage, bool) {
    let mut replication = replication;
    let (name, summary) = match (direction, tag) {
        (Direction::Frontend, b'Q') => {
            let query = first_cstr(payload).unwrap_or("");
            ("Query", truncate(&query.replace(['\n', '\r'], " "), 60))
        }
        (Direction::Frontend, b'X') => ("Terminate", "close connection".to_owned()),
        (Direction::Frontend, b'P') => match ParseMessage::parse(payload) {
            Ok(message) => (
                "Parse",
                format!(
                    "statement={:?} query={:?} params={}",
                    message.name,
                    truncate(&message.query, 50),
                    message.parameter_types.len()
                ),
            ),
            Err(_) => ("Parse", "malformed Parse message".to_owned()),
        },
        (Direction::Frontend, b'B') => match BindMessage::parse(payload) {
            Ok(message) => (
                "Bind",
                format!(
                    "portal={:?} statement={:?} formats={} params={} results={}",
                    message.portal,
                    message.statement,
                    message.parameter_formats.len(),
                    message.parameters.len(),
                    message.result_formats.len()
                ),
            ),
            Err(_) => ("Bind", "malformed Bind message".to_owned()),
        },
        (Direction::Frontend, b'D') => match DescribeMessage::parse(payload) {
            Ok(message) => (
                "Describe",
                format!("{} name={:?}", target_name(message.target), message.name),
            ),
            Err(_) => ("Describe", "malformed Describe message".to_owned()),
        },
        (Direction::Frontend, b'E') => match ExecuteMessage::parse(payload) {
            Ok(message) => (
                "Execute",
                format!("portal={:?} max_rows={}", message.portal, message.max_rows),
            ),
            Err(_) => ("Execute", "malformed Execute message".to_owned()),
        },
        (Direction::Frontend, b'C') => match CloseMessage::parse(payload) {
            Ok(message) => (
                "Close",
                format!("{} name={:?}", target_name(message.target), message.name),
            ),
            Err(_) => ("Close", "malformed Close message".to_owned()),
        },
        (Direction::Frontend, b'S') => ("Sync", "end of extended query batch".to_owned()),
        (Direction::Frontend, b'H') => ("Flush", "flush pending output".to_owned()),
        (Direction::Frontend, b'F') => ("FunctionCall", "function call".to_owned()),
        (Direction::Frontend, b'd') => ("CopyData", format!("{} payload bytes", payload.len())),
        (Direction::Frontend, b'c') => ("CopyDone", "copy finished".to_owned()),
        (Direction::Frontend, b'f') => (
            "CopyFail",
            format!("reason={:?}", first_cstr(payload).unwrap_or("")),
        ),
        (Direction::Frontend, b'p') => (
            "PasswordMessage",
            format!("password response ({} bytes)", payload.len()),
        ),
        (Direction::Backend, b'R') => ("Authentication", authentication_summary(payload)),
        (Direction::Backend, b'S') => {
            let mut offset = 0;
            let name = read_cstr(payload, &mut offset).unwrap_or("");
            let value = read_cstr(payload, &mut offset).unwrap_or("");
            ("ParameterStatus", format!("{name}={value}"))
        }
        (Direction::Backend, b'K') => {
            let summary = if payload.len() >= 8 {
                let process_id =
                    i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let secret_key =
                    i32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                format!("process_id={process_id} secret_key={secret_key}")
            } else {
                "malformed BackendKeyData".to_owned()
            };
            ("BackendKeyData", summary)
        }
        (Direction::Backend, b'Z') => (
            "ReadyForQuery",
            match payload.first() {
                Some(b'I') => "idle".to_owned(),
                Some(b'T') => "in transaction".to_owned(),
                Some(b'E') => "failed transaction".to_owned(),
                _ => "unknown status".to_owned(),
            },
        ),
        (Direction::Backend, b'T') => (
            "RowDescription",
            format!("{} field(s)", payload_i16(payload).unwrap_or(0)),
        ),
        (Direction::Backend, b'D') => (
            "DataRow",
            format!("{} column(s)", payload_i16(payload).unwrap_or(0)),
        ),
        (Direction::Backend, b'C') => (
            "CommandComplete",
            first_cstr(payload).unwrap_or("").to_owned(),
        ),
        (Direction::Backend, b'E') => ("ErrorResponse", error_summary(payload)),
        (Direction::Backend, b'N') => ("NoticeResponse", error_summary(payload)),
        (Direction::Backend, b'I') => ("EmptyQueryResponse", "empty query".to_owned()),
        (Direction::Backend, b'1') => ("ParseComplete", "parse complete".to_owned()),
        (Direction::Backend, b'2') => ("BindComplete", "bind complete".to_owned()),
        (Direction::Backend, b'3') => ("CloseComplete", "close complete".to_owned()),
        (Direction::Backend, b'n') => ("NoData", "no data".to_owned()),
        (Direction::Backend, b's') => ("PortalSuspended", "portal suspended".to_owned()),
        (Direction::Backend, b't') => (
            "ParameterDescription",
            format!("{} parameter(s)", payload_i16(payload).unwrap_or(0)),
        ),
        (Direction::Backend, b'A') => {
            let summary = if payload.len() >= 4 {
                let process_id =
                    i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let mut offset = 4;
                let channel = read_cstr(payload, &mut offset).unwrap_or("");
                format!("process_id={process_id} channel={channel:?}")
            } else {
                "malformed NotificationResponse".to_owned()
            };
            ("NotificationResponse", summary)
        }
        (Direction::Backend, b'G') => ("CopyInResponse", copy_response_summary(payload)),
        (Direction::Backend, b'H') => ("CopyOutResponse", copy_response_summary(payload)),
        (Direction::Backend, b'W') => {
            replication = true;
            ("CopyBothResponse", copy_response_summary(payload))
        }
        (Direction::Backend, b'd') if replication => replication_summary(payload)
            .unwrap_or_else(|| ("CopyData", format!("{} payload bytes", payload.len()))),
        (Direction::Backend, b'd') => ("CopyData", format!("{} payload bytes", payload.len())),
        (Direction::Backend, b'c') => {
            replication = false;
            ("CopyDone", "copy finished".to_owned())
        }
        (Direction::Backend, b'V') => (
            "FunctionCallResponse",
            match payload.get(..4) {
                Some(bytes) => {
                    let len = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    if len == -1 {
                        "NULL result".to_owned()
                    } else {
                        format!("{len} result bytes")
                    }
                }
                None => "malformed FunctionCallResponse".to_owned(),
            },
        ),
        _ => ("Unknown", format!("unhandled tag {}", tag_display(tag))),
    };
    (
        traced(direction, Some(tag), name, summary, payload),
        replication,
    )
}

fn tag_display(tag: u8) -> String {
    if tag.is_ascii_graphic() {
        format!("{:?}", tag as char)
    } else {
        format!("0x{tag:02x}")
    }
}

fn target_name(target: crate::StatementTarget) -> &'static str {
    match target {
        crate::StatementTarget::Statement => "statement",
        crate::StatementTarget::Portal => "portal",
    }
}

fn payload_i16(payload: &[u8]) -> Option<i16> {
    payload
        .get(..2)
        .map(|bytes| i16::from_be_bytes([bytes[0], bytes[1]]))
}

fn first_cstr(payload: &[u8]) -> Option<&str> {
    let end = payload.iter().position(|&byte| byte == 0)?;
    std::str::from_utf8(&payload[..end]).ok()
}

fn read_cstr<'a>(payload: &'a [u8], offset: &mut usize) -> Option<&'a str> {
    let rest = payload.get(*offset..)?;
    let end = rest.iter().position(|&byte| byte == 0)?;
    let text = std::str::from_utf8(&rest[..end]).ok()?;
    *offset += end + 1;
    Some(text)
}

fn authentication_summary(payload: &[u8]) -> String {
    let Some(bytes) = payload.get(..4) else {
        return "malformed Authentication message".to_owned();
    };
    let code = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    match code {
        0 => "AuthenticationOk".to_owned(),
        3 => "cleartext password requested".to_owned(),
        5 => "MD5 password requested".to_owned(),
        10 => "SASL mechanisms requested".to_owned(),
        11 => "SASL continue".to_owned(),
        12 => "SASL final".to_owned(),
        other => format!("authentication code {other}"),
    }
}

fn error_summary(payload: &[u8]) -> String {
    let mut offset = 0;
    let mut severity = None;
    let mut code = None;
    let mut message = None;
    while let Some(&field) = payload.get(offset) {
        offset += 1;
        if field == 0 {
            break;
        }
        let Some(value) = read_cstr(payload, &mut offset) else {
            break;
        };
        match field {
            b'S' => severity = Some(value),
            b'C' => code = Some(value),
            b'M' => message = Some(value),
            _ => {}
        }
    }
    match (severity, code, message) {
        (Some(severity), Some(code), Some(message)) => {
            format!("{severity} {code}: {message}")
        }
        (_, Some(code), Some(message)) => format!("{code}: {message}"),
        (_, _, Some(message)) => message.to_owned(),
        _ => "error response".to_owned(),
    }
}

fn copy_response_summary(payload: &[u8]) -> String {
    let format = match payload.first() {
        Some(0) => "text",
        Some(1) => "binary",
        _ => "unknown",
    };
    let columns = payload
        .get(1..3)
        .map(|bytes| i16::from_be_bytes([bytes[0], bytes[1]]))
        .unwrap_or(0);
    format!("format={format} columns={columns}")
}

fn read_i64(payload: &[u8], offset: usize) -> Option<i64> {
    let bytes = payload.get(offset..offset + 8)?;
    Some(i64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn replication_summary(payload: &[u8]) -> Option<(&'static str, String)> {
    match payload.first()? {
        b'w' => {
            let wal_start = read_i64(payload, 1)?;
            let wal_end = read_i64(payload, 9)?;
            Some((
                "XLogData",
                format!(
                    "wal_start={wal_start} wal_end={wal_end} data={} bytes",
                    payload.len().saturating_sub(25)
                ),
            ))
        }
        b'k' => {
            let wal_end = read_i64(payload, 1)?;
            let reply = payload.get(17).copied().unwrap_or(0);
            Some((
                "PrimaryKeepalive",
                format!("wal_end={wal_end} reply_requested={reply}"),
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CopyFormat, FieldDescription, TransactionStatus, authentication_ok, command_complete,
        copy_both_response, copy_data, copy_done, copy_in_response, copy_out_response, data_row,
        encode_cancel_request, encode_copy_data, encode_copy_done, encode_copy_fail,
        encode_gssenc_request, encode_query, encode_ssl_request, encode_startup, encode_terminate,
        parameter_status, ready_for_query, row_description,
    };

    fn trace_events(bytes: Vec<u8>, direction: Direction) -> Vec<Result<TraceItem, TracedError>> {
        ProtocolTracer::new(bytes, direction).collect()
    }

    fn messages(bytes: Vec<u8>, direction: Direction) -> Vec<TracedMessage> {
        trace_events(bytes, direction)
            .into_iter()
            .map(|event| match event.unwrap() {
                TraceItem::Message(message) => message,
                TraceItem::Incomplete { needed } => panic!("unexpected incomplete: {needed}"),
            })
            .collect()
    }

    fn names(bytes: Vec<u8>, direction: Direction) -> Vec<String> {
        messages(bytes, direction)
            .into_iter()
            .map(|message| message.name)
            .collect()
    }

    #[test]
    fn startup_packet_is_traced() {
        let traced = messages(
            encode_startup(&[("user", "alice"), ("database", "app")]).to_vec(),
            Direction::Frontend,
        );
        assert_eq!(traced.len(), 1);
        assert_eq!(traced[0].tag, None);
        assert_eq!(traced[0].name, "StartupMessage");
        assert!(traced[0].summary.contains("user=alice"));
        assert!(traced[0].summary.contains("database=app"));
    }

    #[test]
    fn ssl_request_is_traced() {
        let traced = messages(encode_ssl_request().to_vec(), Direction::Frontend);
        assert_eq!(traced[0].name, "SSLRequest");
        assert_eq!(traced[0].tag, None);
    }

    #[test]
    fn cancel_request_is_traced() {
        let traced = messages(encode_cancel_request(7, 9).to_vec(), Direction::Frontend);
        assert_eq!(traced[0].name, "CancelRequest");
        assert!(traced[0].summary.contains("process_id=7"));
        assert!(traced[0].summary.contains("secret_key=9"));
    }

    #[test]
    fn gssenc_request_is_traced() {
        let traced = messages(encode_gssenc_request().to_vec(), Direction::Frontend);
        assert_eq!(traced[0].name, "GSSENCRequest");
    }

    #[test]
    fn simple_messages_are_traced() {
        let stream = [encode_query("SELECT 1"), encode_terminate()].concat();
        let traced = messages(stream, Direction::Frontend);
        assert_eq!(traced.len(), 2);
        assert_eq!(traced[0].tag, Some(b'Q'));
        assert_eq!(traced[0].name, "Query");
        assert!(traced[0].summary.contains("SELECT 1"));
        assert_eq!(traced[1].name, "Terminate");
    }

    #[test]
    fn extended_protocol_messages_are_traced() {
        let stream = [
            ParseMessage::new("s", "SELECT 1").encode(),
            BindMessage::new("p", "s").encode(),
            DescribeMessage::new(crate::StatementTarget::Statement, "s").encode(),
            ExecuteMessage::new("p", 10).encode(),
            CloseMessage::new(crate::StatementTarget::Portal, "p").encode(),
        ]
        .concat();
        assert_eq!(
            names(stream, Direction::Frontend),
            vec!["Parse", "Bind", "Describe", "Execute", "Close"]
        );
    }

    #[test]
    fn copy_messages_are_traced() {
        let stream = [
            encode_copy_data(b"abc"),
            encode_copy_done(),
            encode_copy_fail("boom"),
        ]
        .concat();
        let traced = messages(stream, Direction::Frontend);
        assert_eq!(traced[0].name, "CopyData");
        assert_eq!(traced[0].payload_len, 3);
        assert_eq!(traced[1].name, "CopyDone");
        assert_eq!(traced[2].name, "CopyFail");
        assert!(traced[2].summary.contains("boom"));
    }

    #[test]
    fn replication_messages_are_traced() {
        let mut xlog = vec![b'w'];
        xlog.extend_from_slice(&1i64.to_be_bytes());
        xlog.extend_from_slice(&2i64.to_be_bytes());
        xlog.extend_from_slice(&3i64.to_be_bytes());
        xlog.extend_from_slice(b"wal");
        let mut keepalive = vec![b'k'];
        keepalive.extend_from_slice(&4i64.to_be_bytes());
        keepalive.extend_from_slice(&5i64.to_be_bytes());
        keepalive.push(1);
        let stream = [
            copy_both_response(CopyFormat::Binary, &[1]),
            copy_data(&xlog),
            copy_data(&keepalive),
            copy_done(),
        ]
        .concat();
        let traced = messages(stream, Direction::Backend);
        assert_eq!(
            traced.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            vec![
                "CopyBothResponse",
                "XLogData",
                "PrimaryKeepalive",
                "CopyDone"
            ]
        );
        assert!(traced[1].summary.contains("wal_start=1"));
        assert!(traced[2].summary.contains("reply_requested=1"));
    }

    #[test]
    fn unknown_tags_are_kept_raw() {
        let stream = vec![b'Z', 0, 0, 0, 6, 1, 2];
        let traced = messages(stream, Direction::Frontend);
        assert_eq!(traced[0].name, "Unknown");
        assert_eq!(traced[0].tag, Some(b'Z'));
        assert_eq!(traced[0].payload_len, 2);
        assert_eq!(traced[0].preview, vec![1, 2]);
    }

    #[test]
    fn partial_message_is_incomplete() {
        let events = trace_events(vec![b'Q', 0, 0, 0, 10, b'S'], Direction::Frontend);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].as_ref().unwrap(),
            &TraceItem::Incomplete { needed: 5 }
        );

        let events = trace_events(vec![0, 0], Direction::Frontend);
        assert_eq!(
            events[0].as_ref().unwrap(),
            &TraceItem::Incomplete { needed: 2 }
        );
    }

    #[test]
    fn bogus_length_is_an_error() {
        let events = trace_events(vec![b'Q', 0, 0, 0, 3], Direction::Frontend);
        assert_eq!(events[0], Err(TracedError::BadLength));

        let events = trace_events(vec![0, 0, 0, 4], Direction::Frontend);
        assert_eq!(events[0], Err(TracedError::BadLength));
    }

    #[test]
    fn filters_by_direction_and_tags() {
        let stream = [encode_query("SELECT 1"), encode_terminate()].concat();
        let by_tag: Vec<_> = ProtocolTracer::new(stream.clone(), Direction::Frontend)
            .with_filter(TraceFilter::new().with_tags(std::iter::once(b'Q')))
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .into_iter()
            .map(|item| match item {
                TraceItem::Message(message) => message.name,
                TraceItem::Incomplete { .. } => String::new(),
            })
            .collect();
        assert_eq!(by_tag, vec!["Query"]);

        let by_direction: Vec<_> = ProtocolTracer::new(stream, Direction::Frontend)
            .with_filter(TraceFilter::new().with_direction(Direction::Backend))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(by_direction.is_empty());
    }

    #[test]
    fn hex_preview_is_capped() {
        let long = "x".repeat(64);
        let traced = messages(encode_query(&long), Direction::Frontend);
        assert!(traced[0].payload_len > PAYLOAD_PREVIEW_LEN);
        assert_eq!(traced[0].preview.len(), PAYLOAD_PREVIEW_LEN);
        let rendered = render_trace(&traced);
        assert!(rendered.contains(" ..."));
        let hex = rendered.split(" | ").nth(1).unwrap();
        let hex = hex.trim();
        let hex = hex.strip_suffix("...").unwrap_or(hex).trim();
        assert_eq!(hex.split(' ').count(), PAYLOAD_PREVIEW_LEN);
    }

    #[test]
    fn render_trace_has_arrows_and_names() {
        let traced = messages(encode_query("SELECT 1"), Direction::Frontend);
        let rendered = render_trace(&traced);
        assert!(rendered.starts_with("F->S Q Query:"));
        assert!(rendered.contains("53 45 4C 45 43 54 20 31 00"));

        let traced = messages(authentication_ok(), Direction::Backend);
        assert!(render_trace(&traced).starts_with("S->F R Authentication:"));
    }

    #[test]
    fn backend_messages_are_traced() {
        let stream = [
            authentication_ok(),
            parameter_status("server_version", "16.0"),
            row_description(&[FieldDescription::new("id")]),
            data_row(&[Some(b"1")]),
            command_complete("SELECT 1"),
            ready_for_query(TransactionStatus::Idle),
        ]
        .concat();
        assert_eq!(
            names(stream, Direction::Backend),
            vec![
                "Authentication",
                "ParameterStatus",
                "RowDescription",
                "DataRow",
                "CommandComplete",
                "ReadyForQuery",
            ]
        );
    }

    #[test]
    fn mixed_stream_roundtrip() {
        let stream = [
            encode_startup(&[("user", "alice")]).to_vec(),
            encode_query("SELECT 1"),
            ParseMessage::new("s", "SELECT 2").encode(),
            encode_terminate(),
        ]
        .concat();
        assert_eq!(
            names(stream, Direction::Frontend),
            vec!["StartupMessage", "Query", "Parse", "Terminate"]
        );
    }

    #[test]
    fn copy_responses_are_traced() {
        let stream = [
            copy_in_response(CopyFormat::Text, &[0]),
            copy_out_response(CopyFormat::Binary, &[1]),
        ]
        .concat();
        let traced = messages(stream, Direction::Backend);
        assert_eq!(traced[0].name, "CopyInResponse");
        assert!(traced[0].summary.contains("format=text"));
        assert_eq!(traced[1].name, "CopyOutResponse");
        assert!(traced[1].summary.contains("format=binary"));
    }
}
