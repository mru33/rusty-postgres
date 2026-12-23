//! Replication protocol messages carried over PostgreSQL wire framing.
//!
//! The replication protocol reuses the v3 message framing: a one-byte tag, a
//! big-endian `i32` length that includes itself, and a payload.  Commands such
//! as `IDENTIFY_SYSTEM` or `START_REPLICATION` are sent as ordinary simple
//! queries, while the streaming exchange uses `CopyData` frames in both
//! directions.  This module encodes and decodes those messages with strict
//! length checks and a hard upper bound on any single message.

use std::io::Read;

use rusty_pgwire::{
    ErrorFields, FieldDescription, FrontendMessage, command_complete, data_row, encode_query,
    error_response, parameter_status, read_frontend_message_with_max, row_description,
};
use rusty_wal::{Lsn, TimelineId};

use crate::error::ReplicationError;

/// Hard upper bound on a replication protocol message, in bytes.
pub const MAX_REPLICATION_MESSAGE: usize = 16 * 1024 * 1024;

/// Size in bytes of a standby status update payload (`'r'` plus fields).
pub const STANDBY_STATUS_UPDATE_LEN: usize = 34;

/// Size in bytes of a hot standby feedback payload (`'h'` plus fields).
pub const HOT_STANDBY_FEEDBACK_LEN: usize = 17;

/// Number of microseconds between the Unix epoch and PostgreSQL's epoch
/// (2000-01-01 00:00:00 UTC).
pub const POSTGRES_EPOCH_OFFSET_MICROS: i64 = 946_684_800_000_000;

const TAG_ROW_DESCRIPTION: u8 = b'T';
const TAG_DATA_ROW: u8 = b'D';
const TAG_COMMAND_COMPLETE: u8 = b'C';
const TAG_READY_FOR_QUERY: u8 = b'Z';
const TAG_COPY_BOTH: u8 = b'W';
const TAG_COPY_OUT: u8 = b'H';
const TAG_COPY_DONE: u8 = b'c';
const TAG_COPY_DATA: u8 = b'd';
const TAG_PARAMETER_STATUS: u8 = b'S';
const TAG_BACKEND_KEY_DATA: u8 = b'K';
const TAG_ERROR_RESPONSE: u8 = b'E';

const COPY_DATA_XLOG: u8 = b'w';
const COPY_DATA_KEEPALIVE: u8 = b'k';
const COPY_DATA_STATUS_UPDATE: u8 = b'r';
const COPY_DATA_HOT_STANDBY: u8 = b'h';

/// Options carried by a `BASE_BACKUP` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseBackupRequest {
    /// Backup label written into `backup_label`.
    pub label: String,
    /// Destination directory, when the primary should write the files itself.
    pub target: Option<String>,
    /// Whether the server should stream the WAL range needed for consistency.
    pub wal: bool,
    /// Whether the backup may skip throttling and checkpoint waits.
    pub fast: bool,
    /// Optional throttling limit in bytes per second.
    pub max_rate: Option<u64>,
}

impl Default for BaseBackupRequest {
    fn default() -> Self {
        Self {
            label: "base backup".to_owned(),
            target: None,
            wal: false,
            fast: false,
            max_rate: None,
        }
    }
}

impl BaseBackupRequest {
    /// Creates a request with a label and no target directory.
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            ..Self::default()
        }
    }

    /// Sets the target directory.
    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }

    /// Enables or disables WAL streaming.
    pub fn with_wal(mut self, wal: bool) -> Self {
        self.wal = wal;
        self
    }

    /// Enables or disables fast mode.
    pub fn with_fast(mut self, fast: bool) -> Self {
        self.fast = fast;
        self
    }

    /// Sets the throttling limit.
    pub fn with_max_rate(mut self, max_rate: u64) -> Self {
        self.max_rate = Some(max_rate);
        self
    }
}

/// A replication command sent by a standby or a client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplicationCommand {
    /// `IDENTIFY_SYSTEM`: report the system identifier, timeline and WAL end.
    IdentifySystem,
    /// `CREATE_REPLICATION_SLOT <name> PHYSICAL`.
    CreatePhysicalSlot {
        /// Name of the slot to create.
        slot_name: String,
        /// Whether the slot disappears when the session ends.
        temporary: bool,
        /// Whether to reserve WAL immediately.
        reserve_wal: bool,
    },
    /// `CREATE_REPLICATION_SLOT <name> LOGICAL <plugin>`.
    CreateLogicalSlot {
        /// Name of the slot to create.
        slot_name: String,
        /// Output plugin that decodes the WAL.
        plugin: String,
        /// Whether the slot disappears when the session ends.
        temporary: bool,
    },
    /// `DROP_REPLICATION_SLOT <name>`.
    DropReplicationSlot {
        /// Name of the slot to drop.
        slot_name: String,
        /// Whether to wait for the slot to become inactive.
        wait: bool,
    },
    /// `START_REPLICATION [SLOT <name>] PHYSICAL <lsn>`.
    StartReplication {
        /// Optional slot whose restart LSN gates WAL retention.
        slot_name: Option<String>,
        /// First LSN the standby wants to receive.
        start_lsn: Lsn,
        /// Optional timeline the standby wants to follow.
        timeline: Option<TimelineId>,
    },
    /// `TIMELINE_HISTORY <tli>`: request a timeline history file.
    TimelineHistory {
        /// Timeline whose history is requested.
        timeline: TimelineId,
    },
    /// `START_REPLICATION SLOT <slot> LOGICAL <lsn> (...)`.
    StartLogicalReplication {
        /// Slot that supplies decoding state and WAL retention.
        slot_name: String,
        /// First LSN the subscriber wants to receive.
        start_lsn: Lsn,
        /// Output plugin protocol version; only version 1 is supported.
        proto_version: u32,
        /// Publications that filter the stream.
        publication_names: Vec<String>,
    },
    /// `BASE_BACKUP`: start a physical base backup.
    BaseBackup(BaseBackupRequest),
}

impl ReplicationCommand {
    /// Renders the command as the SQL text sent in a simple query.
    pub fn to_sql(&self) -> String {
        match self {
            Self::IdentifySystem => "IDENTIFY_SYSTEM".to_owned(),
            Self::CreatePhysicalSlot {
                slot_name,
                temporary,
                reserve_wal,
            } => {
                let mut sql = format!("CREATE_REPLICATION_SLOT {slot_name} PHYSICAL");
                if *reserve_wal {
                    sql.push_str(" RESERVE_WAL");
                }
                if *temporary {
                    sql.push_str(" TEMPORARY");
                }
                sql
            }
            Self::CreateLogicalSlot {
                slot_name,
                plugin,
                temporary,
            } => {
                let mut sql = format!("CREATE_REPLICATION_SLOT {slot_name} LOGICAL {plugin}");
                if *temporary {
                    sql.push_str(" TEMPORARY");
                }
                sql
            }
            Self::DropReplicationSlot { slot_name, wait } => {
                let mut sql = format!("DROP_REPLICATION_SLOT {slot_name}");
                if *wait {
                    sql.push_str(" WAIT");
                }
                sql
            }
            Self::StartReplication {
                slot_name,
                start_lsn,
                timeline,
            } => {
                let mut sql = String::from("START_REPLICATION");
                if let Some(slot) = slot_name {
                    sql.push_str(" SLOT ");
                    sql.push_str(slot);
                }
                sql.push_str(" PHYSICAL ");
                sql.push_str(&start_lsn.to_string());
                if let Some(timeline) = timeline {
                    sql.push_str(" TIMELINE ");
                    sql.push_str(&timeline.as_u32().to_string());
                }
                sql
            }
            Self::StartLogicalReplication {
                slot_name,
                start_lsn,
                proto_version,
                publication_names,
            } => {
                format!(
                    "START_REPLICATION SLOT {slot_name} LOGICAL {start_lsn} \
                     (proto_version '{proto_version}', publication_names '{}')",
                    publication_names.join(",")
                )
            }
            Self::TimelineHistory { timeline } => {
                format!("TIMELINE_HISTORY {}", timeline.as_u32())
            }
            Self::BaseBackup(request) => {
                let mut options = vec![format!("LABEL '{}'", escape_option(&request.label))];
                if let Some(target) = &request.target {
                    options.push(format!("TARGET '{}'", escape_option(target)));
                }
                options.push(format!("WAL {}", request.wal));
                options.push(format!("FAST {}", request.fast));
                if let Some(max_rate) = request.max_rate {
                    options.push(format!("MAX_RATE {max_rate}"));
                }
                format!("BASE_BACKUP ({})", options.join(", "))
            }
        }
    }

    /// Encodes the command as a simple-query wire message.
    pub fn encode(&self) -> Vec<u8> {
        encode_query(&self.to_sql())
    }

    /// Parses a replication command from its SQL text.
    ///
    /// Keywords are matched case-insensitively.  The grammar is the subset
    /// implemented by this crate; unsupported spellings are rejected with
    /// [`ReplicationError::Protocol`].
    pub fn parse(sql: &str) -> Result<Self, ReplicationError> {
        let sql = sql.trim().trim_end_matches(';').trim();
        let mut words = sql.split_whitespace();
        let Some(first) = words.next() else {
            return Err(ReplicationError::protocol("empty replication command"));
        };
        match first.to_ascii_uppercase().as_str() {
            "IDENTIFY_SYSTEM" => {
                if words.next().is_some() {
                    return Err(ReplicationError::protocol(
                        "IDENTIFY_SYSTEM takes no arguments",
                    ));
                }
                Ok(Self::IdentifySystem)
            }
            "CREATE_REPLICATION_SLOT" => parse_create_slot(words),
            "DROP_REPLICATION_SLOT" => parse_drop_slot(words),
            "START_REPLICATION" => parse_start_replication(words),
            "TIMELINE_HISTORY" => {
                let timeline = words.next().ok_or_else(|| {
                    ReplicationError::protocol("TIMELINE_HISTORY needs a timeline")
                })?;
                if words.next().is_some() {
                    return Err(ReplicationError::protocol(
                        "TIMELINE_HISTORY takes exactly one timeline",
                    ));
                }
                let timeline = timeline
                    .parse::<u32>()
                    .map_err(|_| ReplicationError::protocol("invalid timeline number"))?;
                Ok(Self::TimelineHistory {
                    timeline: TimelineId::new(timeline),
                })
            }
            "BASE_BACKUP" => parse_base_backup(sql),
            _ => Err(ReplicationError::protocol(format!(
                "unknown replication command {first:?}"
            ))),
        }
    }
}

fn parse_create_slot<'a>(
    mut words: impl Iterator<Item = &'a str>,
) -> Result<ReplicationCommand, ReplicationError> {
    let slot_name = words
        .next()
        .ok_or_else(|| ReplicationError::protocol("CREATE_REPLICATION_SLOT needs a name"))?
        .to_owned();
    let mut temporary = false;
    let mut reserve_wal = false;
    let mut physical = false;
    let mut plugin: Option<String> = None;
    while let Some(word) = words.next() {
        match word.to_ascii_uppercase().as_str() {
            "PHYSICAL" => physical = true,
            "LOGICAL" => {
                let name = words
                    .next()
                    .ok_or_else(|| ReplicationError::protocol("LOGICAL needs an output plugin"))?;
                plugin = Some(name.to_owned());
            }
            "TEMPORARY" => temporary = true,
            "RESERVE_WAL" => reserve_wal = true,
            other => {
                return Err(ReplicationError::protocol(format!(
                    "unsupported CREATE_REPLICATION_SLOT option {other:?}"
                )));
            }
        }
    }
    match (physical, plugin) {
        (true, None) => Ok(ReplicationCommand::CreatePhysicalSlot {
            slot_name,
            temporary,
            reserve_wal,
        }),
        (false, Some(plugin)) => {
            if reserve_wal {
                return Err(ReplicationError::protocol(
                    "RESERVE_WAL is only valid for physical slots",
                ));
            }
            Ok(ReplicationCommand::CreateLogicalSlot {
                slot_name,
                plugin,
                temporary,
            })
        }
        (true, Some(_)) => Err(ReplicationError::protocol(
            "a slot cannot be both PHYSICAL and LOGICAL",
        )),
        (false, None) => Err(ReplicationError::protocol(
            "CREATE_REPLICATION_SLOT needs PHYSICAL or LOGICAL",
        )),
    }
}

fn parse_drop_slot<'a>(
    mut words: impl Iterator<Item = &'a str>,
) -> Result<ReplicationCommand, ReplicationError> {
    let slot_name = words
        .next()
        .ok_or_else(|| ReplicationError::protocol("DROP_REPLICATION_SLOT needs a name"))?
        .to_owned();
    let mut wait = false;
    for word in words {
        match word.to_ascii_uppercase().as_str() {
            "WAIT" => wait = true,
            other => {
                return Err(ReplicationError::protocol(format!(
                    "unsupported DROP_REPLICATION_SLOT option {other:?}"
                )));
            }
        }
    }
    Ok(ReplicationCommand::DropReplicationSlot { slot_name, wait })
}

fn parse_start_replication<'a>(
    mut words: impl Iterator<Item = &'a str>,
) -> Result<ReplicationCommand, ReplicationError> {
    let mut slot_name = None;
    let mut start_lsn = None;
    let mut timeline = None;
    let mut physical = false;
    let mut logical = false;
    let mut tail = Vec::new();
    while let Some(word) = words.next() {
        let upper = word.to_ascii_uppercase();
        match upper.as_str() {
            "SLOT" => {
                let name = words
                    .next()
                    .ok_or_else(|| ReplicationError::protocol("SLOT needs a name"))?;
                slot_name = Some(name.to_owned());
            }
            "PHYSICAL" => physical = true,
            "LOGICAL" => logical = true,
            "TIMELINE" => {
                let value = words
                    .next()
                    .ok_or_else(|| ReplicationError::protocol("TIMELINE needs a number"))?;
                let value = value
                    .parse::<u32>()
                    .map_err(|_| ReplicationError::protocol("invalid timeline number"))?;
                timeline = Some(TimelineId::new(value));
            }
            _ => {
                if start_lsn.is_none() {
                    start_lsn = Some(parse_lsn(word)?);
                } else {
                    tail.push(word);
                }
            }
        }
    }
    let start_lsn =
        start_lsn.ok_or_else(|| ReplicationError::protocol("START_REPLICATION needs an LSN"))?;
    match (physical, logical) {
        (true, false) => {
            if !tail.is_empty() {
                return Err(ReplicationError::protocol(format!(
                    "unexpected START_REPLICATION argument {:?}",
                    tail[0]
                )));
            }
            Ok(ReplicationCommand::StartReplication {
                slot_name,
                start_lsn,
                timeline,
            })
        }
        (false, true) => {
            if timeline.is_some() {
                return Err(ReplicationError::protocol(
                    "TIMELINE is only valid for physical replication",
                ));
            }
            let slot_name = slot_name
                .ok_or_else(|| ReplicationError::protocol("logical replication needs a SLOT"))?;
            let (proto_version, publication_names) = parse_logical_options(&tail)?;
            Ok(ReplicationCommand::StartLogicalReplication {
                slot_name,
                start_lsn,
                proto_version,
                publication_names,
            })
        }
        (true, true) => Err(ReplicationError::protocol(
            "START_REPLICATION cannot be both PHYSICAL and LOGICAL",
        )),
        (false, false) => Err(ReplicationError::protocol(
            "START_REPLICATION needs PHYSICAL or LOGICAL",
        )),
    }
}

fn parse_logical_options(tail: &[&str]) -> Result<(u32, Vec<String>), ReplicationError> {
    let mut proto_version = 1u32;
    let mut publication_names = Vec::new();
    if tail.is_empty() {
        return Ok((proto_version, publication_names));
    }
    let joined = tail.join(" ");
    let joined = joined.trim();
    if !joined.starts_with('(') || !joined.ends_with(')') {
        return Err(ReplicationError::protocol(
            "logical replication options must be parenthesised",
        ));
    }
    for option in split_options(&joined[1..joined.len() - 1]) {
        let option = option.trim();
        if option.is_empty() {
            continue;
        }
        let (key, value) = match option.find(char::is_whitespace) {
            Some(index) => (&option[..index], option[index..].trim()),
            None => (option, ""),
        };
        match key.to_ascii_uppercase().as_str() {
            "PROTO_VERSION" => {
                let raw = parse_option_string(value, "PROTO_VERSION")?;
                proto_version = raw.parse::<u32>().map_err(|_| {
                    ReplicationError::protocol("PROTO_VERSION must be a positive integer")
                })?;
            }
            "PUBLICATION_NAMES" => {
                let raw = parse_option_string(value, "PUBLICATION_NAMES")?;
                publication_names = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            other => {
                return Err(ReplicationError::protocol(format!(
                    "unsupported logical replication option {other:?}"
                )));
            }
        }
    }
    if proto_version != 1 {
        return Err(ReplicationError::protocol(format!(
            "unsupported PROTO_VERSION {proto_version}"
        )));
    }
    Ok((proto_version, publication_names))
}

fn parse_base_backup(sql: &str) -> Result<ReplicationCommand, ReplicationError> {
    let rest = sql.get(11..).unwrap_or("").trim();
    if rest.is_empty() {
        return Ok(ReplicationCommand::BaseBackup(BaseBackupRequest::default()));
    }
    if !rest.starts_with('(') {
        return Err(ReplicationError::protocol(
            "BASE_BACKUP options must be parenthesised",
        ));
    }
    let open = 0;
    let close = rest
        .rfind(')')
        .ok_or_else(|| ReplicationError::protocol("BASE_BACKUP options are not closed"))?;
    if !rest[close + 1..].trim().is_empty() {
        return Err(ReplicationError::protocol(
            "trailing bytes after BASE_BACKUP options",
        ));
    }
    let mut request = BaseBackupRequest::default();
    for option in split_options(&rest[open + 1..close]) {
        let option = option.trim();
        if option.is_empty() {
            continue;
        }
        let (key, value) = match option.find(char::is_whitespace) {
            Some(index) => (&option[..index], option[index..].trim()),
            None => (option, ""),
        };
        match key.to_ascii_uppercase().as_str() {
            "LABEL" => request.label = parse_option_string(value, "LABEL")?,
            "TARGET" => request.target = Some(parse_option_string(value, "TARGET")?),
            "WAL" => request.wal = parse_option_bool(value, "WAL")?,
            "FAST" => request.fast = parse_option_bool(value, "FAST")?,
            "MAX_RATE" => {
                request.max_rate = Some(value.parse::<u64>().map_err(|_| {
                    ReplicationError::protocol("MAX_RATE must be a non-negative integer")
                })?);
            }
            other => {
                return Err(ReplicationError::protocol(format!(
                    "unsupported BASE_BACKUP option {other:?}"
                )));
            }
        }
    }
    Ok(ReplicationCommand::BaseBackup(request))
}

fn split_options(input: &str) -> Vec<String> {
    let mut options = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        match ch {
            '\'' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ',' if !in_quotes => {
                options.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    options.push(current);
    options
}

fn parse_option_string(value: &str, key: &str) -> Result<String, ReplicationError> {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        Ok(value[1..value.len() - 1].replace("''", "'"))
    } else if value.is_empty() {
        Err(ReplicationError::protocol(format!("{key} needs a value")))
    } else {
        Ok(value.to_owned())
    }
}

fn parse_option_bool(value: &str, key: &str) -> Result<bool, ReplicationError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        _ => Err(ReplicationError::protocol(format!(
            "{key} must be true or false"
        ))),
    }
}

fn escape_option(value: &str) -> String {
    value.replace('\'', "''")
}

/// Parses a PostgreSQL `X/Y` LSN.
pub fn parse_lsn(text: &str) -> Result<Lsn, ReplicationError> {
    let (high, low) = text
        .split_once('/')
        .ok_or_else(|| ReplicationError::protocol(format!("invalid LSN {text:?}")))?;
    let high = u64::from_str_radix(high, 16)
        .map_err(|_| ReplicationError::protocol(format!("invalid LSN {text:?}")))?;
    let low = u64::from_str_radix(low, 16)
        .map_err(|_| ReplicationError::protocol(format!("invalid LSN {text:?}")))?;
    if high > u64::from(u32::MAX) || low > u64::from(u32::MAX) {
        return Err(ReplicationError::protocol(format!(
            "LSN {text:?} does not fit in 64 bits"
        )));
    }
    Ok(Lsn::new((high << 32) | low))
}

/// Reads a replication command from a simple-query wire message.
///
/// The message must be a `Query`; anything else is rejected.
pub fn read_command<R: Read>(reader: &mut R) -> Result<ReplicationCommand, ReplicationError> {
    match read_frontend_message_with_max(reader, MAX_REPLICATION_MESSAGE)? {
        FrontendMessage::Query(sql) => ReplicationCommand::parse(&sql),
        other => Err(ReplicationError::protocol(format!(
            "expected a simple query, got {other:?}"
        ))),
    }
}

/// A message sent by the primary to a standby during replication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrimaryMessage {
    /// A result-set description; carries the column names.
    RowDescription(Vec<String>),
    /// One result row; `None` is SQL `NULL`.
    DataRow(Vec<Option<String>>),
    /// A command tag such as `START_REPLICATION`.
    CommandComplete(String),
    /// End of a command batch with the transaction status byte.
    ReadyForQuery(u8),
    /// Streaming begins: `CopyBothResponse`.
    CopyBoth,
    /// A one-way copy begins: `CopyOutResponse`.
    CopyOut,
    /// A copy stream ended.
    CopyDone,
    /// A block of WAL bytes.
    XLogData {
        /// LSN of the first byte in `data`.
        start_lsn: Lsn,
        /// End of WAL on the primary when the message was sent.
        wal_end: Lsn,
        /// Send time in microseconds since PostgreSQL's epoch.
        send_time_micros: i64,
        /// Raw WAL bytes.
        data: Vec<u8>,
    },
    /// A keepalive with the primary's WAL end.
    Keepalive {
        /// End of WAL on the primary.
        wal_end: Lsn,
        /// Send time in microseconds since PostgreSQL's epoch.
        send_time_micros: i64,
        /// Whether the standby should answer with a status update.
        reply_requested: bool,
    },
    /// A run-time parameter.
    ParameterStatus {
        /// Parameter name.
        name: String,
        /// Parameter value.
        value: String,
    },
    /// Process id and secret key for cancellation.
    BackendKeyData {
        /// Backend process id.
        process_id: i32,
        /// Secret key.
        secret_key: i32,
    },
    /// An error reported by the peer.
    ErrorResponse {
        /// Severity, such as `ERROR`.
        severity: String,
        /// SQLSTATE code.
        code: String,
        /// Human-readable message.
        message: String,
    },
}

impl PrimaryMessage {
    /// Encodes the message into complete wire bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::TooLarge`] when the payload exceeds
    /// [`MAX_REPLICATION_MESSAGE`].
    pub fn encode(&self) -> Result<Vec<u8>, ReplicationError> {
        let bytes = match self {
            Self::RowDescription(columns) => {
                let fields: Vec<FieldDescription> = columns
                    .iter()
                    .map(|name| FieldDescription::new(name.clone()))
                    .collect();
                row_description(&fields)
            }
            Self::DataRow(columns) => {
                let values: Vec<Option<&[u8]>> = columns
                    .iter()
                    .map(|value| value.as_deref().map(str::as_bytes))
                    .collect();
                data_row(&values)
            }
            Self::CommandComplete(tag) => command_complete(tag),
            Self::ReadyForQuery(status) => frame(TAG_READY_FOR_QUERY, &[*status])?,
            Self::CopyBoth => frame(TAG_COPY_BOTH, &[0, 0, 0])?,
            Self::CopyOut => frame(TAG_COPY_OUT, &[0, 0, 0])?,
            Self::CopyDone => frame(TAG_COPY_DONE, &[])?,
            Self::XLogData {
                start_lsn,
                wal_end,
                send_time_micros,
                data,
            } => {
                let mut payload = Vec::with_capacity(25 + data.len());
                payload.push(COPY_DATA_XLOG);
                payload.extend_from_slice(&start_lsn.as_u64().to_be_bytes());
                payload.extend_from_slice(&wal_end.as_u64().to_be_bytes());
                payload.extend_from_slice(&send_time_micros.to_be_bytes());
                payload.extend_from_slice(data);
                frame(TAG_COPY_DATA, &payload)?
            }
            Self::Keepalive {
                wal_end,
                send_time_micros,
                reply_requested,
            } => {
                let mut payload = Vec::with_capacity(18);
                payload.push(COPY_DATA_KEEPALIVE);
                payload.extend_from_slice(&wal_end.as_u64().to_be_bytes());
                payload.extend_from_slice(&send_time_micros.to_be_bytes());
                payload.push(u8::from(*reply_requested));
                frame(TAG_COPY_DATA, &payload)?
            }
            Self::ParameterStatus { name, value } => parameter_status(name, value),
            Self::BackendKeyData {
                process_id,
                secret_key,
            } => rusty_pgwire::backend_key_data(*process_id, *secret_key),
            Self::ErrorResponse {
                severity,
                code,
                message,
            } => error_response(&ErrorFields::new(
                severity.clone(),
                code.clone(),
                message.clone(),
            )),
        };
        Ok(bytes)
    }

    /// Decodes one message from `reader`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::TooLarge`] when the length prefix exceeds
    /// [`MAX_REPLICATION_MESSAGE`], [`ReplicationError::Protocol`] when the
    /// payload is malformed, and [`ReplicationError::Io`] on truncation.
    pub fn decode<R: Read>(reader: &mut R) -> Result<Self, ReplicationError> {
        let (tag, payload) = read_frame(reader, MAX_REPLICATION_MESSAGE)?;
        let mut data = payload.as_slice();
        let message = match tag {
            TAG_ROW_DESCRIPTION => {
                let count = take_i16(&mut data)?;
                if count < 0 {
                    return Err(ReplicationError::protocol(
                        "negative field count in RowDescription",
                    ));
                }
                let mut columns = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    columns.push(take_cstr(&mut data)?.to_owned());
                    take(&mut data, 18)?;
                }
                finish(data)?;
                Self::RowDescription(columns)
            }
            TAG_DATA_ROW => {
                let count = take_i16(&mut data)?;
                if count < 0 {
                    return Err(ReplicationError::protocol(
                        "negative column count in DataRow",
                    ));
                }
                let mut columns = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let len = take_i32(&mut data)?;
                    if len == -1 {
                        columns.push(None);
                    } else if len < 0 {
                        return Err(ReplicationError::protocol(
                            "invalid column length in DataRow",
                        ));
                    } else {
                        let bytes = take(&mut data, len as usize)?;
                        let value = std::str::from_utf8(bytes)
                            .map_err(|_| ReplicationError::protocol("non-UTF-8 DataRow value"))?;
                        columns.push(Some(value.to_owned()));
                    }
                }
                finish(data)?;
                Self::DataRow(columns)
            }
            TAG_COMMAND_COMPLETE => {
                let tag = take_cstr(&mut data)?.to_owned();
                finish(data)?;
                Self::CommandComplete(tag)
            }
            TAG_READY_FOR_QUERY => {
                let status = take_u8(&mut data)?;
                finish(data)?;
                Self::ReadyForQuery(status)
            }
            TAG_COPY_BOTH | TAG_COPY_OUT => {
                let format = take_u8(&mut data)?;
                if format > 1 {
                    return Err(ReplicationError::protocol("invalid copy format code"));
                }
                let count = take_i16(&mut data)?;
                if count < 0 {
                    return Err(ReplicationError::protocol("negative copy column count"));
                }
                for _ in 0..count {
                    take_i16(&mut data)?;
                }
                finish(data)?;
                if tag == TAG_COPY_BOTH {
                    Self::CopyBoth
                } else {
                    Self::CopyOut
                }
            }
            TAG_COPY_DONE => {
                finish(data)?;
                Self::CopyDone
            }
            TAG_COPY_DATA => decode_copy_data(&mut data)?,
            TAG_PARAMETER_STATUS => {
                let name = take_cstr(&mut data)?.to_owned();
                let value = take_cstr(&mut data)?.to_owned();
                finish(data)?;
                Self::ParameterStatus { name, value }
            }
            TAG_BACKEND_KEY_DATA => {
                let process_id = take_i32(&mut data)?;
                let secret_key = take_i32(&mut data)?;
                finish(data)?;
                Self::BackendKeyData {
                    process_id,
                    secret_key,
                }
            }
            TAG_ERROR_RESPONSE => {
                let mut severity = String::new();
                let mut code = String::new();
                let mut message = String::new();
                loop {
                    let field = take_u8(&mut data)?;
                    if field == 0 {
                        break;
                    }
                    let value = take_cstr(&mut data)?;
                    match field {
                        b'S' => severity = value.to_owned(),
                        b'C' => code = value.to_owned(),
                        b'M' => message = value.to_owned(),
                        _ => {}
                    }
                }
                finish(data)?;
                Self::ErrorResponse {
                    severity,
                    code,
                    message,
                }
            }
            other => {
                return Err(ReplicationError::protocol(format!(
                    "unsupported primary message tag {:?}",
                    other as char
                )));
            }
        };
        Ok(message)
    }
}

fn decode_copy_data(data: &mut &[u8]) -> Result<PrimaryMessage, ReplicationError> {
    let kind = take_u8(data)?;
    match kind {
        COPY_DATA_XLOG => {
            let start_lsn = Lsn::new(take_u64(data)?);
            let wal_end = Lsn::new(take_u64(data)?);
            let send_time_micros = take_i64(data)?;
            let payload = std::mem::take(data).to_vec();
            Ok(PrimaryMessage::XLogData {
                start_lsn,
                wal_end,
                send_time_micros,
                data: payload,
            })
        }
        COPY_DATA_KEEPALIVE => {
            let wal_end = Lsn::new(take_u64(data)?);
            let send_time_micros = take_i64(data)?;
            let reply_requested = take_u8(data)? != 0;
            finish(data)?;
            Ok(PrimaryMessage::Keepalive {
                wal_end,
                send_time_micros,
                reply_requested,
            })
        }
        other => Err(ReplicationError::protocol(format!(
            "unsupported CopyData kind {:?} from primary",
            other as char
        ))),
    }
}

/// A message sent by a standby to the primary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StandbyMessage {
    /// Standby status update: positions written, flushed and applied.
    StatusUpdate {
        /// Last LSN written to local WAL.
        write_lsn: Lsn,
        /// Last LSN flushed to durable local WAL.
        flush_lsn: Lsn,
        /// Last LSN applied during recovery.
        apply_lsn: Lsn,
        /// Client clock in microseconds since PostgreSQL's epoch.
        client_time_micros: i64,
        /// Whether the primary should answer with a keepalive.
        reply_requested: bool,
    },
    /// Hot standby feedback: the oldest transaction ids still needed.
    HotStandbyFeedback {
        /// Oldest running transaction id.
        xmin: u32,
        /// Epoch of `xmin`.
        epoch: u32,
        /// Oldest catalog transaction id still needed.
        catalog_xmin: u32,
        /// Epoch of `catalog_xmin`.
        catalog_epoch: u32,
    },
}

impl StandbyMessage {
    /// Encodes the message as a `CopyData` wire frame.
    ///
    /// # Errors
    ///
    /// The messages are fixed-size, so this only fails if the framing limit is
    /// misconfigured.
    pub fn encode(&self) -> Result<Vec<u8>, ReplicationError> {
        match self {
            Self::StatusUpdate {
                write_lsn,
                flush_lsn,
                apply_lsn,
                client_time_micros,
                reply_requested,
            } => {
                let mut payload = Vec::with_capacity(STANDBY_STATUS_UPDATE_LEN);
                payload.push(COPY_DATA_STATUS_UPDATE);
                payload.extend_from_slice(&write_lsn.as_u64().to_be_bytes());
                payload.extend_from_slice(&flush_lsn.as_u64().to_be_bytes());
                payload.extend_from_slice(&apply_lsn.as_u64().to_be_bytes());
                payload.extend_from_slice(&client_time_micros.to_be_bytes());
                payload.push(u8::from(*reply_requested));
                frame(TAG_COPY_DATA, &payload)
            }
            Self::HotStandbyFeedback {
                xmin,
                epoch,
                catalog_xmin,
                catalog_epoch,
            } => {
                let mut payload = Vec::with_capacity(HOT_STANDBY_FEEDBACK_LEN);
                payload.push(COPY_DATA_HOT_STANDBY);
                payload.extend_from_slice(&xmin.to_be_bytes());
                payload.extend_from_slice(&epoch.to_be_bytes());
                payload.extend_from_slice(&catalog_xmin.to_be_bytes());
                payload.extend_from_slice(&catalog_epoch.to_be_bytes());
                frame(TAG_COPY_DATA, &payload)
            }
        }
    }

    /// Decodes one standby message from `reader`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Protocol`] when the frontend message is not
    /// a well-formed standby `CopyData`, and [`ReplicationError::TooLarge`]
    /// when its length prefix exceeds [`MAX_REPLICATION_MESSAGE`].
    pub fn decode<R: Read>(reader: &mut R) -> Result<Self, ReplicationError> {
        match read_frontend_message_with_max(reader, MAX_REPLICATION_MESSAGE)? {
            FrontendMessage::CopyData(payload) => Self::decode_copy_data(&payload),
            other => Err(ReplicationError::protocol(format!(
                "expected CopyData from standby, got {other:?}"
            ))),
        }
    }

    fn decode_copy_data(payload: &[u8]) -> Result<Self, ReplicationError> {
        let mut data = payload;
        let kind = take_u8(&mut data)?;
        match kind {
            COPY_DATA_STATUS_UPDATE => {
                let write_lsn = Lsn::new(take_u64(&mut data)?);
                let flush_lsn = Lsn::new(take_u64(&mut data)?);
                let apply_lsn = Lsn::new(take_u64(&mut data)?);
                let client_time_micros = take_i64(&mut data)?;
                let reply_requested = take_u8(&mut data)? != 0;
                finish(data)?;
                Ok(Self::StatusUpdate {
                    write_lsn,
                    flush_lsn,
                    apply_lsn,
                    client_time_micros,
                    reply_requested,
                })
            }
            COPY_DATA_HOT_STANDBY => {
                let xmin = take_u32(&mut data)?;
                let epoch = take_u32(&mut data)?;
                let catalog_xmin = take_u32(&mut data)?;
                let catalog_epoch = take_u32(&mut data)?;
                finish(data)?;
                Ok(Self::HotStandbyFeedback {
                    xmin,
                    epoch,
                    catalog_xmin,
                    catalog_epoch,
                })
            }
            other => Err(ReplicationError::protocol(format!(
                "unsupported CopyData kind {:?} from standby",
                other as char
            ))),
        }
    }
}

/// Encodes a `TIMELINE_HISTORY` response: `CopyOutResponse`, the file contents
/// as a single `CopyData`, and `CopyDone`.
///
/// # Errors
///
/// Returns [`ReplicationError::TooLarge`] when `content` exceeds the message
/// limit.
pub fn encode_timeline_history(content: &[u8]) -> Result<Vec<u8>, ReplicationError> {
    let mut out = PrimaryMessage::CopyOut.encode()?;
    out.extend_from_slice(&frame(TAG_COPY_DATA, content)?);
    out.extend_from_slice(&PrimaryMessage::CopyDone.encode()?);
    Ok(out)
}

/// Reads a `TIMELINE_HISTORY` response, returning the history file contents.
///
/// # Errors
///
/// Returns [`ReplicationError::Protocol`] if the stream is not a
/// `CopyOutResponse` followed by `CopyData` and `CopyDone`.
pub fn read_timeline_history<R: Read>(reader: &mut R) -> Result<Vec<u8>, ReplicationError> {
    match PrimaryMessage::decode(reader)? {
        PrimaryMessage::CopyOut => {}
        other => {
            return Err(ReplicationError::protocol(format!(
                "expected CopyOutResponse, got {other:?}"
            )));
        }
    }
    let (tag, content) = read_frame(reader, MAX_REPLICATION_MESSAGE)?;
    if tag != TAG_COPY_DATA {
        return Err(ReplicationError::protocol(format!(
            "expected timeline history CopyData, got tag {:?}",
            tag as char
        )));
    }
    match PrimaryMessage::decode(reader)? {
        PrimaryMessage::CopyDone => Ok(content),
        other => Err(ReplicationError::protocol(format!(
            "expected CopyDone, got {other:?}"
        ))),
    }
}

/// Microseconds since the Unix epoch for the current time.
pub fn now_unix_micros() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_micros()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// Converts microseconds since the Unix epoch to PostgreSQL's epoch.
pub fn unix_micros_to_pg(micros: i64) -> i64 {
    micros.saturating_sub(POSTGRES_EPOCH_OFFSET_MICROS)
}

/// Converts microseconds since PostgreSQL's epoch to the Unix epoch.
pub fn pg_micros_to_unix(micros: i64) -> i64 {
    micros.saturating_add(POSTGRES_EPOCH_OFFSET_MICROS)
}

/// Current time in microseconds since PostgreSQL's epoch.
pub fn now_pg_micros() -> i64 {
    unix_micros_to_pg(now_unix_micros())
}

fn frame(tag: u8, payload: &[u8]) -> Result<Vec<u8>, ReplicationError> {
    let len = payload.len() + 4;
    if len > MAX_REPLICATION_MESSAGE {
        return Err(ReplicationError::TooLarge {
            len,
            max: MAX_REPLICATION_MESSAGE,
        });
    }
    let len = i32::try_from(len)
        .map_err(|_| ReplicationError::protocol("message length does not fit in i32"))?;
    let mut out = Vec::with_capacity(1 + payload.len() + 4);
    out.push(tag);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn read_frame<R: Read>(reader: &mut R, max: usize) -> Result<(u8, Vec<u8>), ReplicationError> {
    let mut tag = [0u8; 1];
    reader.read_exact(&mut tag)?;
    let mut length_bytes = [0u8; 4];
    reader.read_exact(&mut length_bytes)?;
    let claimed = i32::from_be_bytes(length_bytes);
    if claimed < 4 {
        return Err(ReplicationError::protocol(
            "message length is smaller than 4",
        ));
    }
    let claimed = claimed as usize;
    if claimed > max {
        return Err(ReplicationError::TooLarge { len: claimed, max });
    }
    let mut payload = vec![0u8; claimed - 4];
    reader.read_exact(&mut payload)?;
    Ok((tag[0], payload))
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> Result<&'a [u8], ReplicationError> {
    if data.len() < len {
        return Err(ReplicationError::protocol("truncated message payload"));
    }
    let (head, tail) = data.split_at(len);
    *data = tail;
    Ok(head)
}

fn take_u8(data: &mut &[u8]) -> Result<u8, ReplicationError> {
    Ok(take(data, 1)?[0])
}

fn take_i16(data: &mut &[u8]) -> Result<i16, ReplicationError> {
    let bytes: [u8; 2] = take(data, 2)?
        .try_into()
        .map_err(|_| ReplicationError::protocol("truncated i16"))?;
    Ok(i16::from_be_bytes(bytes))
}

fn take_u32(data: &mut &[u8]) -> Result<u32, ReplicationError> {
    let bytes: [u8; 4] = take(data, 4)?
        .try_into()
        .map_err(|_| ReplicationError::protocol("truncated u32"))?;
    Ok(u32::from_be_bytes(bytes))
}

fn take_i32(data: &mut &[u8]) -> Result<i32, ReplicationError> {
    let bytes: [u8; 4] = take(data, 4)?
        .try_into()
        .map_err(|_| ReplicationError::protocol("truncated i32"))?;
    Ok(i32::from_be_bytes(bytes))
}

fn take_u64(data: &mut &[u8]) -> Result<u64, ReplicationError> {
    let bytes: [u8; 8] = take(data, 8)?
        .try_into()
        .map_err(|_| ReplicationError::protocol("truncated u64"))?;
    Ok(u64::from_be_bytes(bytes))
}

fn take_i64(data: &mut &[u8]) -> Result<i64, ReplicationError> {
    let bytes: [u8; 8] = take(data, 8)?
        .try_into()
        .map_err(|_| ReplicationError::protocol("truncated i64"))?;
    Ok(i64::from_be_bytes(bytes))
}

fn take_cstr<'a>(data: &mut &'a [u8]) -> Result<&'a str, ReplicationError> {
    let bytes: &[u8] = data;
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .ok_or_else(|| ReplicationError::protocol("unterminated string"))?;
    let text = std::str::from_utf8(&bytes[..end])
        .map_err(|_| ReplicationError::protocol("invalid UTF-8 string"))?;
    *data = &bytes[end + 1..];
    Ok(text)
}

fn finish(data: &[u8]) -> Result<(), ReplicationError> {
    if data.is_empty() {
        Ok(())
    } else {
        Err(ReplicationError::protocol(
            "trailing bytes in message payload",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_pgwire::encode_query;

    fn roundtrip_command(command: ReplicationCommand) {
        let sql = command.to_sql();
        assert_eq!(ReplicationCommand::parse(&sql).unwrap(), command);
    }

    #[test]
    fn identify_system_command_roundtrip() {
        roundtrip_command(ReplicationCommand::IdentifySystem);
        assert_eq!(
            ReplicationCommand::IdentifySystem.to_sql(),
            "IDENTIFY_SYSTEM"
        );
    }

    #[test]
    fn create_slot_command_roundtrip() {
        roundtrip_command(ReplicationCommand::CreatePhysicalSlot {
            slot_name: "standby_1".to_owned(),
            temporary: false,
            reserve_wal: false,
        });
        roundtrip_command(ReplicationCommand::CreatePhysicalSlot {
            slot_name: "standby_1".to_owned(),
            temporary: true,
            reserve_wal: true,
        });
    }

    #[test]
    fn create_logical_slot_command_roundtrip() {
        roundtrip_command(ReplicationCommand::CreateLogicalSlot {
            slot_name: "subscriber".to_owned(),
            plugin: "pgoutput".to_owned(),
            temporary: false,
        });
        roundtrip_command(ReplicationCommand::CreateLogicalSlot {
            slot_name: "subscriber".to_owned(),
            plugin: "pgoutput".to_owned(),
            temporary: true,
        });
        assert_eq!(
            ReplicationCommand::parse("create_replication_slot s logical pgoutput")
                .unwrap()
                .to_sql(),
            "CREATE_REPLICATION_SLOT s LOGICAL pgoutput"
        );
    }

    #[test]
    fn drop_slot_command_roundtrip() {
        roundtrip_command(ReplicationCommand::DropReplicationSlot {
            slot_name: "standby_1".to_owned(),
            wait: true,
        });
    }

    #[test]
    fn start_replication_command_roundtrip() {
        roundtrip_command(ReplicationCommand::StartReplication {
            slot_name: Some("standby_1".to_owned()),
            start_lsn: Lsn::new(0x1_0000_0028),
            timeline: Some(TimelineId::new(3)),
        });
        roundtrip_command(ReplicationCommand::StartReplication {
            slot_name: None,
            start_lsn: Lsn::ZERO,
            timeline: None,
        });
    }

    #[test]
    fn start_logical_replication_command_roundtrip() {
        roundtrip_command(ReplicationCommand::StartLogicalReplication {
            slot_name: "subscriber".to_owned(),
            start_lsn: Lsn::new(0x1_0000_0028),
            proto_version: 1,
            publication_names: vec!["pub1".to_owned(), "pub2".to_owned()],
        });
        assert_eq!(
            ReplicationCommand::parse(
                "START_REPLICATION SLOT s LOGICAL 0/10 (proto_version '1', publication_names 'a,b')"
            )
            .unwrap(),
            ReplicationCommand::StartLogicalReplication {
                slot_name: "s".to_owned(),
                start_lsn: Lsn::new(0x10),
                proto_version: 1,
                publication_names: vec!["a".to_owned(), "b".to_owned()],
            }
        );
    }

    #[test]
    fn invalid_logical_start_is_rejected() {
        for sql in [
            "START_REPLICATION LOGICAL 0/0",
            "START_REPLICATION SLOT s LOGICAL 0/0 (proto_version '2')",
            "START_REPLICATION SLOT s LOGICAL 0/0 TIMELINE 1",
            "START_REPLICATION SLOT s LOGICAL 0/0 (unknown '1')",
            "START_REPLICATION SLOT s PHYSICAL 0/0 (proto_version '1')",
            "START_REPLICATION SLOT s PHYSICAL LOGICAL 0/0",
        ] {
            let result = ReplicationCommand::parse(sql);
            assert!(
                matches!(result, Err(ReplicationError::Protocol(_))),
                "expected protocol error for {sql:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn timeline_history_command_roundtrip() {
        roundtrip_command(ReplicationCommand::TimelineHistory {
            timeline: TimelineId::new(7),
        });
    }

    #[test]
    fn base_backup_command_roundtrip() {
        roundtrip_command(ReplicationCommand::BaseBackup(
            BaseBackupRequest::new("nightly")
                .with_target("/tmp/backup")
                .with_wal(true)
                .with_fast(true)
                .with_max_rate(1024),
        ));
    }

    #[test]
    fn command_parsing_is_case_insensitive() {
        assert_eq!(
            ReplicationCommand::parse("identify_system").unwrap(),
            ReplicationCommand::IdentifySystem
        );
        assert!(matches!(
            ReplicationCommand::parse("create_replication_slot s physical reserve_wal").unwrap(),
            ReplicationCommand::CreatePhysicalSlot { .. }
        ));
    }

    #[test]
    fn invalid_commands_are_rejected() {
        for sql in [
            "",
            "IDENTIFY_SYSTEM extra",
            "CREATE_REPLICATION_SLOT name LOGICAL",
            "CREATE_REPLICATION_SLOT",
            "DROP_REPLICATION_SLOT",
            "DROP_REPLICATION_SLOT name NOWAIT",
            "START_REPLICATION LOGICAL 0/0",
            "START_REPLICATION PHYSICAL",
            "START_REPLICATION PHYSICAL zzz",
            "TIMELINE_HISTORY",
            "TIMELINE_HISTORY x",
            "BASE_BACKUP (UNKNOWN true)",
            "BASE_BACKUP (WAL maybe)",
            "BASE_BACKUP (LABEL 'x'",
            "NONSENSE",
        ] {
            let result = ReplicationCommand::parse(sql);
            assert!(
                matches!(result, Err(ReplicationError::Protocol(_))),
                "expected protocol error for {sql:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn read_command_uses_query_framing() {
        let bytes = encode_query("IDENTIFY_SYSTEM");
        assert_eq!(
            read_command(&mut bytes.as_slice()).unwrap(),
            ReplicationCommand::IdentifySystem
        );
        let bytes = encode_query("START_REPLICATION SLOT s PHYSICAL 0/16B6C50");
        assert_eq!(
            read_command(&mut bytes.as_slice()).unwrap(),
            ReplicationCommand::StartReplication {
                slot_name: Some("s".to_owned()),
                start_lsn: Lsn::new(0x16B6C50),
                timeline: None,
            }
        );
    }

    #[test]
    fn lsn_parsing_matches_display() {
        for value in [0u64, 1, 0x16B6C50, 0x1_0000_0000, 0xFFFF_FFFF_FFFF] {
            let lsn = Lsn::new(value);
            assert_eq!(parse_lsn(&lsn.to_string()).unwrap(), lsn);
        }
        assert!(parse_lsn("0").is_err());
        assert!(parse_lsn("1/").is_err());
        assert!(parse_lsn("100000000/0").is_err());
        assert!(parse_lsn("0/100000000").is_err());
    }

    #[test]
    fn identify_system_messages_roundtrip() {
        let messages = [
            PrimaryMessage::RowDescription(vec![
                "systemid".to_owned(),
                "timeline".to_owned(),
                "xlogpos".to_owned(),
                "dbname".to_owned(),
            ]),
            PrimaryMessage::DataRow(vec![
                Some("7000000000000000001".to_owned()),
                Some("1".to_owned()),
                Some("0/16B6C50".to_owned()),
                None,
            ]),
            PrimaryMessage::CommandComplete("IDENTIFY_SYSTEM".to_owned()),
            PrimaryMessage::ReadyForQuery(b'I'),
        ];
        for message in messages {
            let bytes = message.encode().unwrap();
            let decoded = PrimaryMessage::decode(&mut bytes.as_slice()).unwrap();
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn xlog_data_roundtrip() {
        let message = PrimaryMessage::XLogData {
            start_lsn: Lsn::new(0x1000),
            wal_end: Lsn::new(0x2000),
            send_time_micros: 123_456,
            data: b"wal bytes".to_vec(),
        };
        let bytes = message.encode().unwrap();
        assert_eq!(
            PrimaryMessage::decode(&mut bytes.as_slice()).unwrap(),
            message
        );
    }

    #[test]
    fn keepalive_roundtrip() {
        for reply_requested in [false, true] {
            let message = PrimaryMessage::Keepalive {
                wal_end: Lsn::new(0x2000),
                send_time_micros: 99,
                reply_requested,
            };
            let bytes = message.encode().unwrap();
            assert_eq!(
                PrimaryMessage::decode(&mut bytes.as_slice()).unwrap(),
                message
            );
        }
    }

    #[test]
    fn standby_status_update_roundtrip() {
        let message = StandbyMessage::StatusUpdate {
            write_lsn: Lsn::new(10),
            flush_lsn: Lsn::new(9),
            apply_lsn: Lsn::new(8),
            client_time_micros: 42,
            reply_requested: true,
        };
        let bytes = message.encode().unwrap();
        assert_eq!(bytes.len(), 1 + 4 + STANDBY_STATUS_UPDATE_LEN);
        assert_eq!(
            StandbyMessage::decode(&mut bytes.as_slice()).unwrap(),
            message
        );
    }

    #[test]
    fn hot_standby_feedback_roundtrip() {
        let message = StandbyMessage::HotStandbyFeedback {
            xmin: 100,
            epoch: 1,
            catalog_xmin: 50,
            catalog_epoch: 2,
        };
        let bytes = message.encode().unwrap();
        assert_eq!(bytes.len(), 1 + 4 + HOT_STANDBY_FEEDBACK_LEN);
        assert_eq!(
            StandbyMessage::decode(&mut bytes.as_slice()).unwrap(),
            message
        );
    }

    #[test]
    fn copy_messages_roundtrip() {
        for message in [
            PrimaryMessage::CopyBoth,
            PrimaryMessage::CopyOut,
            PrimaryMessage::CopyDone,
        ] {
            let bytes = message.encode().unwrap();
            assert_eq!(
                PrimaryMessage::decode(&mut bytes.as_slice()).unwrap(),
                message
            );
        }
    }

    #[test]
    fn error_response_roundtrip() {
        let message = PrimaryMessage::ErrorResponse {
            severity: "ERROR".to_owned(),
            code: "55006".to_owned(),
            message: "replication slot is active".to_owned(),
        };
        let bytes = message.encode().unwrap();
        assert_eq!(
            PrimaryMessage::decode(&mut bytes.as_slice()).unwrap(),
            message
        );
    }

    #[test]
    fn timeline_history_response_roundtrip() {
        let content = b"1\t0/1000000\tno reason\n";
        let bytes = encode_timeline_history(content).unwrap();
        assert_eq!(
            read_timeline_history(&mut bytes.as_slice()).unwrap(),
            content
        );
    }

    #[test]
    fn malformed_frames_are_rejected() {
        let cases: Vec<Vec<u8>> = vec![
            // Length below the minimum.
            vec![b'd', 0, 0, 0, 3],
            // Truncated payload.
            vec![b'd', 0, 0, 0, 10, 1, 2],
            // Keepalive with a short payload.
            {
                let mut bytes = vec![b'd', 0, 0, 0, 10, COPY_DATA_KEEPALIVE];
                bytes.extend_from_slice(&[0; 5]);
                bytes
            },
            // Keepalive with trailing bytes.
            {
                let mut payload = vec![COPY_DATA_KEEPALIVE];
                payload.extend_from_slice(&[0; 17]);
                payload.push(1);
                let mut bytes = vec![b'd'];
                bytes.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
                bytes.extend_from_slice(&payload);
                bytes
            },
            // RowDescription with an invalid field descriptor.
            {
                let mut payload = vec![0, 1, b'a', 0];
                payload.extend_from_slice(&[0; 3]);
                let mut bytes = vec![b'T'];
                bytes.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
                bytes.extend_from_slice(&payload);
                bytes
            },
            // DataRow with a negative length other than -1.
            vec![b'D', 0, 0, 0, 8, 0, 1, 0xff, 0xff],
            // Unknown tag.
            vec![b'?', 0, 0, 0, 4],
        ];
        for bytes in cases {
            let result = PrimaryMessage::decode(&mut bytes.as_slice());
            let rejected = match &result {
                Err(ReplicationError::Protocol(_)) => true,
                Err(ReplicationError::Io(err)) => err.kind() == std::io::ErrorKind::UnexpectedEof,
                _ => false,
            };
            assert!(
                rejected,
                "expected a protocol or truncation error for {bytes:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn oversized_message_is_rejected() {
        let mut bytes = vec![b'd'];
        bytes.extend_from_slice(&((MAX_REPLICATION_MESSAGE + 1) as i32).to_be_bytes());
        match PrimaryMessage::decode(&mut bytes.as_slice()) {
            Err(ReplicationError::TooLarge { len, max }) => {
                assert_eq!(len, MAX_REPLICATION_MESSAGE + 1);
                assert_eq!(max, MAX_REPLICATION_MESSAGE);
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn malformed_standby_messages_are_rejected() {
        let cases: Vec<Vec<u8>> = vec![
            // Not CopyData.
            encode_query("SELECT 1"),
            // Status update with a short payload.
            vec![b'd', 0, 0, 0, 8, COPY_DATA_STATUS_UPDATE, 0, 0],
            // Unknown CopyData kind.
            vec![b'd', 0, 0, 0, 5, b'?'],
        ];
        for bytes in cases {
            let result = StandbyMessage::decode(&mut bytes.as_slice());
            let rejected = matches!(
                result,
                Err(ReplicationError::Protocol(_)) | Err(ReplicationError::PgWire(_))
            );
            assert!(
                rejected,
                "expected a protocol error for {bytes:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn time_conversion_roundtrips() {
        let unix = 1_700_000_000_000_000i64;
        let pg = unix_micros_to_pg(unix);
        assert_eq!(pg_micros_to_unix(pg), unix);
        assert_eq!(unix_micros_to_pg(POSTGRES_EPOCH_OFFSET_MICROS), 0);
        assert!(now_pg_micros() > 0);
    }
}
