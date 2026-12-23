//! Streaming replication protocol client.
//!
//! A [`ReplicationClient`] connects with the `replication` startup parameter
//! and speaks the walsender protocol: `IDENTIFY_SYSTEM`,
//! `CREATE_REPLICATION_SLOT`, `START_REPLICATION` (physical or logical),
//! `TIMELINE_HISTORY`, status updates and the `CopyBoth` data stream.

use std::fmt;
use std::str::FromStr;
use std::time::Instant;

use rusty_pgwire::encode_query;

use crate::client::Client;
use crate::protocol::{self, BackendMessage};
use crate::{ClientError, ClientOptions};

/// A PostgreSQL log sequence number, a byte position in the WAL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Lsn(u64);

impl Lsn {
    /// The zero LSN, `0/0`.
    pub const ZERO: Self = Self(0);

    /// Builds an LSN from its raw 64-bit value.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// The raw 64-bit value.
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Lsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:X}/{:X}", self.0 >> 32, self.0 & 0xffff_ffff)
    }
}

impl FromStr for Lsn {
    type Err = ClientError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (high, low) = text
            .split_once('/')
            .ok_or_else(|| ClientError::Protocol(format!("invalid LSN {text:?}; expected X/Y")))?;
        let high = u32::from_str_radix(high, 16)
            .map_err(|_| ClientError::Protocol(format!("invalid LSN {text:?}")))?;
        let low = u32::from_str_radix(low, 16)
            .map_err(|_| ClientError::Protocol(format!("invalid LSN {text:?}")))?;
        Ok(Self((u64::from(high) << 32) | u64::from(low)))
    }
}

/// Result of `IDENTIFY_SYSTEM`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentifySystem {
    /// Unique system identifier of the cluster.
    pub system_id: String,
    /// Current timeline.
    pub timeline: u32,
    /// Current WAL flush position on the primary.
    pub xlogpos: Lsn,
    /// Database the connection is attached to, when reported.
    pub database: Option<String>,
}

/// A replication slot created by `CREATE_REPLICATION_SLOT`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicationSlot {
    /// Slot name.
    pub slot_name: String,
    /// LSN at which the slot becomes consistent.
    pub consistent_point: Lsn,
    /// Exported snapshot name, for logical slots.
    pub snapshot_name: Option<String>,
    /// Output plugin, for logical slots.
    pub output_plugin: Option<String>,
}

/// A timeline history file returned by `TIMELINE_HISTORY`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineHistory {
    /// Requested timeline.
    pub timeline: u32,
    /// Contents of the history file.
    pub contents: String,
}

/// A message received on a replication stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplicationMessage {
    /// WAL or logical replication data (`XLogData`).
    XLogData {
        /// LSN of the first byte in `data`.
        wal_start: Lsn,
        /// End of WAL on the primary when the message was sent.
        wal_end: Lsn,
        /// Send time in microseconds since the PostgreSQL epoch.
        server_time: i64,
        /// Raw payload.
        data: Vec<u8>,
    },
    /// Primary keepalive.
    KeepAlive {
        /// End of WAL on the primary.
        wal_end: Lsn,
        /// Send time in microseconds since the PostgreSQL epoch.
        server_time: i64,
        /// Whether the standby should answer with a status update.
        reply_requested: bool,
    },
    /// Logical replication protocol message (`M`).
    Message {
        /// Whether the message is part of a transaction.
        transactional: bool,
        /// LSN the message belongs to.
        lsn: Lsn,
        /// Message prefix.
        prefix: String,
        /// Message content.
        content: Vec<u8>,
    },
    /// A `CopyData` payload of another kind.
    Other(Vec<u8>),
}

impl ReplicationMessage {
    /// Parses the payload of a replication `CopyData` message.
    pub fn parse(payload: &[u8]) -> Result<Self, ClientError> {
        let (kind, rest) = payload.split_first().ok_or_else(|| {
            ClientError::Protocol("empty replication CopyData payload".to_owned())
        })?;
        match kind {
            b'w' => {
                if rest.len() < 24 {
                    return Err(ClientError::Protocol(
                        "truncated XLogData message".to_owned(),
                    ));
                }
                Ok(Self::XLogData {
                    wal_start: Lsn(read_u64(&rest[0..8])),
                    wal_end: Lsn(read_u64(&rest[8..16])),
                    server_time: read_i64(&rest[16..24]),
                    data: rest[24..].to_vec(),
                })
            }
            b'k' => {
                if rest.len() < 17 {
                    return Err(ClientError::Protocol(
                        "truncated keepalive message".to_owned(),
                    ));
                }
                Ok(Self::KeepAlive {
                    wal_end: Lsn(read_u64(&rest[0..8])),
                    server_time: read_i64(&rest[8..16]),
                    reply_requested: rest[16] != 0,
                })
            }
            b'M' => {
                if rest.len() < 9 {
                    return Err(ClientError::Protocol(
                        "truncated logical message".to_owned(),
                    ));
                }
                let end = rest[9..]
                    .iter()
                    .position(|&byte| byte == 0)
                    .map(|offset| 9 + offset)
                    .ok_or_else(|| {
                        ClientError::Protocol("unterminated prefix in logical message".to_owned())
                    })?;
                let prefix = String::from_utf8(rest[9..end].to_vec()).map_err(|_| {
                    ClientError::Protocol("logical message prefix is not UTF-8".to_owned())
                })?;
                Ok(Self::Message {
                    transactional: rest[0] & 1 != 0,
                    lsn: Lsn(read_u64(&rest[1..9])),
                    prefix,
                    content: rest[end + 1..].to_vec(),
                })
            }
            _ => Ok(Self::Other(payload.to_vec())),
        }
    }
}

fn read_u64(bytes: &[u8]) -> u64 {
    let mut buffer = [0u8; 8];
    buffer.copy_from_slice(bytes);
    u64::from_be_bytes(buffer)
}

fn read_i64(bytes: &[u8]) -> i64 {
    let mut buffer = [0u8; 8];
    buffer.copy_from_slice(bytes);
    i64::from_be_bytes(buffer)
}

/// A standby status update sent to the primary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StandbyStatusUpdate {
    /// Last LSN written locally.
    pub write_lsn: Lsn,
    /// Last LSN flushed to durable storage.
    pub flush_lsn: Lsn,
    /// Last LSN applied during recovery.
    pub apply_lsn: Lsn,
    /// Client clock in microseconds since the PostgreSQL epoch.
    pub client_time: i64,
    /// Whether the primary should answer with a keepalive.
    pub reply_requested: bool,
}

impl StandbyStatusUpdate {
    /// Creates an update with the three positions and no reply request.
    pub fn new(write_lsn: Lsn, flush_lsn: Lsn, apply_lsn: Lsn) -> Self {
        Self {
            write_lsn,
            flush_lsn,
            apply_lsn,
            client_time: 0,
            reply_requested: false,
        }
    }

    /// Sets the client clock field.
    pub fn with_client_time(mut self, client_time: i64) -> Self {
        self.client_time = client_time;
        self
    }

    /// Sets whether a reply is requested.
    pub fn with_reply_requested(mut self, reply_requested: bool) -> Self {
        self.reply_requested = reply_requested;
        self
    }

    /// Encodes the update as a complete `CopyData` message.
    pub fn encode(self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(1 + 8 + 8 + 8 + 8 + 1);
        payload.push(b'r');
        payload.extend_from_slice(&self.write_lsn.0.to_be_bytes());
        payload.extend_from_slice(&self.flush_lsn.0.to_be_bytes());
        payload.extend_from_slice(&self.apply_lsn.0.to_be_bytes());
        payload.extend_from_slice(&self.client_time.to_be_bytes());
        payload.push(u8::from(self.reply_requested));
        protocol::copy_data(&payload)
    }
}

/// What [`ReplicationClient::stream_until`] should do after a message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StreamControl {
    /// Keep streaming.
    #[default]
    Continue,
    /// Send a status update, then keep streaming.
    SendStatus(StandbyStatusUpdate),
    /// Stop streaming and return.
    Stop,
}

/// A client connected in replication mode.
#[derive(Debug)]
pub struct ReplicationClient {
    client: Client,
}

impl ReplicationClient {
    /// Connects with `replication=database` unless the options already set a
    /// replication mode.
    pub fn connect(mut options: ClientOptions) -> Result<Self, ClientError> {
        if options.replication.is_none() {
            options.replication = Some("database".to_owned());
        }
        Ok(Self {
            client: Client::connect(options)?,
        })
    }

    /// Wraps an already-connected client.
    pub fn from_client(client: Client) -> Self {
        Self { client }
    }

    /// Returns the underlying client.
    pub fn into_client(self) -> Client {
        self.client
    }

    /// Sends `Terminate` and shuts the connection down.
    pub fn close(self) -> Result<(), ClientError> {
        self.client.close()
    }

    /// Runs `IDENTIFY_SYSTEM`.
    pub fn identify_system(&mut self) -> Result<IdentifySystem, ClientError> {
        let result = self.run("IDENTIFY_SYSTEM")?;
        let row = first_row(&result)?;
        Ok(IdentifySystem {
            system_id: text_column(&result, row, "systemid")?,
            timeline: text_column(&result, row, "timeline")?
                .parse()
                .map_err(|_| {
                    ClientError::Protocol("IDENTIFY_SYSTEM returned an invalid timeline".to_owned())
                })?,
            xlogpos: text_column(&result, row, "xlogpos")?.parse()?,
            database: optional_column(&result, row, "dbname")?,
        })
    }

    /// Creates a physical replication slot.
    pub fn create_physical_slot(
        &mut self,
        slot: &str,
        temporary: bool,
        reserve_wal: bool,
    ) -> Result<ReplicationSlot, ClientError> {
        let mut sql = format!("CREATE_REPLICATION_SLOT {}", quote_identifier(slot));
        if temporary {
            sql.push_str(" TEMPORARY");
        }
        sql.push_str(" PHYSICAL");
        if reserve_wal {
            sql.push_str(" RESERVE_WAL");
        }
        let result = self.run(&sql)?;
        parse_slot(&result)
    }

    /// Creates a logical replication slot for `output_plugin`.
    pub fn create_logical_slot(
        &mut self,
        slot: &str,
        output_plugin: &str,
        temporary: bool,
    ) -> Result<ReplicationSlot, ClientError> {
        let mut sql = format!("CREATE_REPLICATION_SLOT {}", quote_identifier(slot));
        if temporary {
            sql.push_str(" TEMPORARY");
        }
        sql.push_str(" LOGICAL ");
        sql.push_str(&quote_identifier(output_plugin));
        let result = self.run(&sql)?;
        parse_slot(&result)
    }

    /// Starts physical replication and consumes the `CopyBothResponse`.
    ///
    /// After this returns, call [`Self::stream_until`] to read the stream.
    pub fn start_replication_physical(
        &mut self,
        slot: Option<&str>,
        start: Lsn,
        timeline: Option<u32>,
    ) -> Result<(), ClientError> {
        let mut sql = String::from("START_REPLICATION");
        if let Some(slot) = slot {
            sql.push_str(" SLOT ");
            sql.push_str(&quote_identifier(slot));
        }
        sql.push_str(" PHYSICAL ");
        sql.push_str(&start.to_string());
        if let Some(timeline) = timeline {
            sql.push_str(&format!(" TIMELINE {timeline}"));
        }
        self.start_stream(&sql)
    }

    /// Starts logical replication and consumes the `CopyBothResponse`.
    ///
    /// `options` are sent as the parenthesised `(name 'value', ...)` list,
    /// for example `proto_version` and `publication_names`.
    pub fn start_replication_logical(
        &mut self,
        slot: &str,
        start: Lsn,
        options: &[(&str, &str)],
    ) -> Result<(), ClientError> {
        let mut sql = format!(
            "START_REPLICATION SLOT {} LOGICAL {}",
            quote_identifier(slot),
            start
        );
        if !options.is_empty() {
            sql.push_str(" (");
            for (index, (name, value)) in options.iter().enumerate() {
                if index > 0 {
                    sql.push_str(", ");
                }
                sql.push_str(&quote_identifier(name));
                sql.push(' ');
                sql.push_str(&quote_literal(value));
            }
            sql.push(')');
        }
        self.start_stream(&sql)
    }

    fn start_stream(&mut self, sql: &str) -> Result<(), ClientError> {
        self.client.send_frontend(&encode_query(sql))?;
        loop {
            match self.client.read_backend()? {
                BackendMessage::CopyBothResponse(_) => return Ok(()),
                BackendMessage::ErrorResponse(fields) => {
                    return Err(fields.into_client_error());
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.client.record_notice_fields(fields);
                }
                BackendMessage::ParameterStatus(name, value) => {
                    self.client.set_parameter(name, value);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.client.push_notification(notification);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.client.set_transaction_status(status);
                    return Err(ClientError::Protocol(
                        "START_REPLICATION did not enter COPY BOTH mode".to_owned(),
                    ));
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message while starting replication: {other:?}"
                    )));
                }
            }
        }
    }

    /// Sends a standby status update.
    pub fn send_status_update(&mut self, update: StandbyStatusUpdate) -> Result<(), ClientError> {
        self.client.send_frontend(&update.encode())
    }

    /// Reads replication messages until `deadline` or until the callback stops.
    ///
    /// The callback returns [`StreamControl`] for each message. A `None`
    /// deadline blocks until the server ends the stream.
    pub fn stream_until<F>(
        &mut self,
        deadline: Option<Instant>,
        mut on_message: F,
    ) -> Result<(), ClientError>
    where
        F: FnMut(ReplicationMessage) -> StreamControl,
    {
        loop {
            let message = match deadline {
                Some(deadline) => match self.client.read_message_until(deadline)? {
                    Some(message) => message,
                    None => return Ok(()),
                },
                None => self.client.read_backend()?,
            };
            match message {
                BackendMessage::CopyData(payload) => {
                    let message = ReplicationMessage::parse(&payload)?;
                    match on_message(message) {
                        StreamControl::Continue => {}
                        StreamControl::SendStatus(update) => {
                            self.client.send_frontend(&update.encode())?;
                        }
                        StreamControl::Stop => return Ok(()),
                    }
                }
                BackendMessage::CopyDone => return Ok(()),
                BackendMessage::CopyBothResponse(_) => {}
                BackendMessage::ErrorResponse(fields) => {
                    return Err(fields.into_client_error());
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.client.record_notice_fields(fields);
                }
                BackendMessage::ParameterStatus(name, value) => {
                    self.client.set_parameter(name, value);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.client.push_notification(notification);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.client.set_transaction_status(status);
                    return Ok(());
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message on a replication stream: {other:?}"
                    )));
                }
            }
        }
    }

    /// Requests the history file for `timeline`.
    pub fn timeline_history(&mut self, timeline: u32) -> Result<TimelineHistory, ClientError> {
        self.client
            .send_frontend(&encode_query(&format!("TIMELINE_HISTORY {timeline}")))?;
        let mut contents = Vec::new();
        let mut started = false;
        loop {
            match self.client.read_backend()? {
                BackendMessage::CopyOutResponse(_) => started = true,
                BackendMessage::CopyData(data) => contents.extend_from_slice(&data),
                BackendMessage::CopyDone => {}
                BackendMessage::CommandComplete(_) => {}
                BackendMessage::ErrorResponse(fields) => {
                    return Err(fields.into_client_error());
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.client.record_notice_fields(fields);
                }
                BackendMessage::ParameterStatus(name, value) => {
                    self.client.set_parameter(name, value);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.client.push_notification(notification);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.client.set_transaction_status(status);
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message while reading a timeline history: {other:?}"
                    )));
                }
            }
        }
        if !started {
            return Err(ClientError::Protocol(
                "TIMELINE_HISTORY did not return COPY data".to_owned(),
            ));
        }
        let contents = String::from_utf8(contents)
            .map_err(|_| ClientError::Protocol("timeline history file is not UTF-8".to_owned()))?;
        Ok(TimelineHistory { timeline, contents })
    }

    fn run(&mut self, sql: &str) -> Result<crate::protocol::QueryResult, ClientError> {
        let mut results = self.client.simple_query(sql)?;
        if results.is_empty() {
            return Err(ClientError::Protocol(format!("{sql} returned no result")));
        }
        Ok(results.remove(0))
    }
}

fn first_row(result: &protocol::QueryResult) -> Result<&[Option<Vec<u8>>], ClientError> {
    result
        .rows
        .first()
        .map(Vec::as_slice)
        .ok_or_else(|| ClientError::Protocol("replication command returned no rows".to_owned()))
}

fn column_index(result: &protocol::QueryResult, name: &str) -> Option<usize> {
    result.columns.iter().position(|column| column.name == name)
}

fn text_column(
    result: &protocol::QueryResult,
    row: &[Option<Vec<u8>>],
    name: &str,
) -> Result<String, ClientError> {
    let index = column_index(result, name)
        .ok_or_else(|| ClientError::Protocol(format!("missing {name} column")))?;
    let value = row
        .get(index)
        .and_then(Option::as_deref)
        .ok_or_else(|| ClientError::Protocol(format!("{name} column is NULL or missing")))?;
    String::from_utf8(value.to_vec())
        .map_err(|_| ClientError::Protocol(format!("{name} column is not UTF-8")))
}

fn optional_column(
    result: &protocol::QueryResult,
    row: &[Option<Vec<u8>>],
    name: &str,
) -> Result<Option<String>, ClientError> {
    match column_index(result, name) {
        None => Ok(None),
        Some(index) => match row.get(index).and_then(Option::as_deref) {
            None => Ok(None),
            Some(value) => String::from_utf8(value.to_vec())
                .map(Some)
                .map_err(|_| ClientError::Protocol(format!("{name} column is not UTF-8"))),
        },
    }
}

fn parse_slot(result: &protocol::QueryResult) -> Result<ReplicationSlot, ClientError> {
    let row = first_row(result)?;
    Ok(ReplicationSlot {
        slot_name: text_column(result, row, "slot_name")?,
        consistent_point: text_column(result, row, "consistent_point")?.parse()?,
        snapshot_name: optional_column(result, row, "snapshot_name")?,
        output_plugin: optional_column(result, row, "output_plugin")?,
    })
}

fn quote_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsn_parses_and_displays() {
        let lsn: Lsn = "1A/2B3C4D".parse().unwrap();
        assert_eq!(lsn, Lsn::new((0x1A << 32) | 0x2B3C4D));
        assert_eq!(lsn.to_string(), "1A/2B3C4D");
        assert_eq!("0/0".parse::<Lsn>().unwrap(), Lsn::ZERO);
        assert!("nope".parse::<Lsn>().is_err());
        assert!("1/2/3".parse::<Lsn>().is_err());
    }

    #[test]
    fn parses_xlog_data_and_keepalive() {
        let mut payload = vec![b'w'];
        payload.extend_from_slice(&10u64.to_be_bytes());
        payload.extend_from_slice(&20u64.to_be_bytes());
        payload.extend_from_slice(&30i64.to_be_bytes());
        payload.extend_from_slice(b"wal");
        assert_eq!(
            ReplicationMessage::parse(&payload).unwrap(),
            ReplicationMessage::XLogData {
                wal_start: Lsn::new(10),
                wal_end: Lsn::new(20),
                server_time: 30,
                data: b"wal".to_vec(),
            }
        );

        let mut payload = vec![b'k'];
        payload.extend_from_slice(&40u64.to_be_bytes());
        payload.extend_from_slice(&50i64.to_be_bytes());
        payload.push(1);
        assert_eq!(
            ReplicationMessage::parse(&payload).unwrap(),
            ReplicationMessage::KeepAlive {
                wal_end: Lsn::new(40),
                server_time: 50,
                reply_requested: true,
            }
        );
    }

    #[test]
    fn parses_logical_messages() {
        let mut payload = vec![b'M', 1];
        payload.extend_from_slice(&7u64.to_be_bytes());
        payload.extend_from_slice(b"prefix\0body");
        assert_eq!(
            ReplicationMessage::parse(&payload).unwrap(),
            ReplicationMessage::Message {
                transactional: true,
                lsn: Lsn::new(7),
                prefix: "prefix".to_owned(),
                content: b"body".to_vec(),
            }
        );
    }

    #[test]
    fn rejects_malformed_replication_messages() {
        assert!(ReplicationMessage::parse(&[]).is_err());
        assert!(ReplicationMessage::parse(b"w").is_err());
        assert!(ReplicationMessage::parse(b"k\0\0").is_err());
        let mut truncated = vec![b'M', 0];
        truncated.extend_from_slice(&[0; 8]);
        truncated.extend_from_slice(b"no terminator");
        assert!(ReplicationMessage::parse(&truncated).is_err());
    }

    #[test]
    fn standby_status_update_encoding() {
        let update = StandbyStatusUpdate::new(
            Lsn::new(0x0102_0304_0506_0708),
            Lsn::new(0x1112_1314_1516_1718),
            Lsn::new(0x2122_2324_2526_2728),
        )
        .with_client_time(0x3132_3334_3536_3738)
        .with_reply_requested(true);
        let mut expected = vec![b'd', 0, 0, 0, 38, b'r'];
        expected.extend_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
        expected.extend_from_slice(&0x1112_1314_1516_1718u64.to_be_bytes());
        expected.extend_from_slice(&0x2122_2324_2526_2728u64.to_be_bytes());
        expected.extend_from_slice(&0x3132_3334_3536_3738i64.to_be_bytes());
        expected.push(1);
        assert_eq!(update.encode(), expected);
    }
}
