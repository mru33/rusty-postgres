//! Errors produced by the replication subsystem.

use std::fmt;
use std::io;
use std::time::Duration;

use rusty_pgwire::PgWireError;
use rusty_wal::{Lsn, WalError};

/// An error from the replication subsystem.
#[derive(Debug)]
pub enum ReplicationError {
    /// An underlying I/O operation failed.
    Io(io::Error),
    /// A protocol message was malformed, truncated or carried unexpected data.
    Protocol(String),
    /// A length-prefixed message exceeded the configured maximum.
    TooLarge {
        /// The claimed length, in bytes.
        len: usize,
        /// The maximum length that was allowed.
        max: usize,
    },
    /// Persisted or streamed data was damaged, truncated or failed its checksum.
    Corrupt(String),
    /// The WAL subsystem reported an error.
    Wal(WalError),
    /// The wire codec reported an error.
    PgWire(PgWireError),
    /// A slot name was empty, too long or contained unsupported characters.
    InvalidName(String),
    /// No replication slot with this name exists.
    SlotNotFound(String),
    /// A replication slot with this name already exists.
    SlotExists(String),
    /// No publication with this name exists.
    PublicationNotFound(String),
    /// No subscription with this name exists.
    SubscriptionNotFound(String),
    /// A subscription with this name already exists.
    SubscriptionExists(String),
    /// No replication origin with this name exists.
    OriginNotFound(String),
    /// A replication origin with this name or OID already exists.
    OriginExists(String),
    /// A change could not be applied and the policy is to stop.
    ApplyConflict {
        /// Relation involved.
        relation_id: u32,
        /// Conflict category, such as `unique_violation`.
        kind: String,
        /// Details reported by the server or the apply logic.
        reason: String,
    },
    /// The PostgreSQL client reported an error.
    Client(String),
    /// The slot is reserved by another process.
    SlotActive {
        /// Slot name.
        name: String,
        /// Process id that currently holds the slot.
        pid: u32,
    },
    /// An LSN was outside the range valid for the requested operation.
    InvalidLsn(Lsn),
    /// Promoting the standby would overflow the timeline identifier.
    TimelineOverflow,
    /// Synchronous replication did not reach the target LSN in time.
    SyncRepTimeout {
        /// The LSN that was awaited.
        target: Lsn,
    },
    /// A condition variable wait elapsed without the expected state change.
    Timeout {
        /// How long the caller waited.
        waited: Duration,
    },
    /// The peer sent an `ErrorResponse`.
    Server {
        /// Severity reported by the peer, such as `ERROR`.
        severity: String,
        /// SQLSTATE code.
        code: String,
        /// Human-readable message.
        message: String,
    },
    /// A configuration value was not usable.
    Config(String),
}

impl ReplicationError {
    /// Builds a [`ReplicationError::Protocol`] with a descriptive reason.
    pub fn protocol(reason: impl Into<String>) -> Self {
        Self::Protocol(reason.into())
    }

    /// Builds a [`ReplicationError::Corrupt`] with a descriptive reason.
    pub fn corrupt(reason: impl Into<String>) -> Self {
        Self::Corrupt(reason.into())
    }

    /// Returns `true` when this error indicates damaged or truncated data.
    pub fn is_corrupt(&self) -> bool {
        matches!(self, Self::Corrupt(_))
    }
}

impl fmt::Display for ReplicationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "replication I/O error: {error}"),
            Self::Protocol(reason) => write!(f, "replication protocol error: {reason}"),
            Self::TooLarge { len, max } => {
                write!(
                    f,
                    "replication message too large: {len} bytes exceeds {max}"
                )
            }
            Self::Corrupt(reason) => write!(f, "corrupt replication data: {reason}"),
            Self::Wal(error) => write!(f, "WAL error: {error}"),
            Self::PgWire(error) => write!(f, "wire error: {error}"),
            Self::InvalidName(name) => {
                write!(f, "invalid replication slot name: {name:?}")
            }
            Self::SlotNotFound(name) => write!(f, "replication slot {name:?} does not exist"),
            Self::SlotExists(name) => write!(f, "replication slot {name:?} already exists"),
            Self::PublicationNotFound(name) => write!(f, "publication {name:?} does not exist"),
            Self::SubscriptionNotFound(name) => write!(f, "subscription {name:?} does not exist"),
            Self::SubscriptionExists(name) => write!(f, "subscription {name:?} already exists"),
            Self::OriginNotFound(name) => write!(f, "replication origin {name:?} does not exist"),
            Self::OriginExists(name) => write!(f, "replication origin {name:?} already exists"),
            Self::ApplyConflict {
                relation_id,
                kind,
                reason,
            } => write!(
                f,
                "apply conflict on relation {relation_id} ({kind}): {reason}"
            ),
            Self::Client(reason) => write!(f, "client error: {reason}"),
            Self::SlotActive { name, pid } => {
                write!(f, "replication slot {name:?} is active for process {pid}")
            }
            Self::InvalidLsn(lsn) => write!(f, "invalid LSN {lsn}"),
            Self::TimelineOverflow => f.write_str("timeline identifier overflow"),
            Self::SyncRepTimeout { target } => {
                write!(f, "synchronous replication timed out waiting for {target}")
            }
            Self::Timeout { waited } => {
                write!(
                    f,
                    "timed out after {waited:?} waiting for replication state"
                )
            }
            Self::Server {
                severity,
                code,
                message,
            } => write!(f, "{severity} {code}: {message}"),
            Self::Config(reason) => write!(f, "invalid replication configuration: {reason}"),
        }
    }
}

impl std::error::Error for ReplicationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Wal(error) => Some(error),
            Self::PgWire(error) => Some(error),
            Self::Protocol(_)
            | Self::TooLarge { .. }
            | Self::Corrupt(_)
            | Self::InvalidName(_)
            | Self::SlotNotFound(_)
            | Self::SlotExists(_)
            | Self::PublicationNotFound(_)
            | Self::SubscriptionNotFound(_)
            | Self::SubscriptionExists(_)
            | Self::OriginNotFound(_)
            | Self::OriginExists(_)
            | Self::ApplyConflict { .. }
            | Self::Client(_)
            | Self::SlotActive { .. }
            | Self::InvalidLsn(_)
            | Self::TimelineOverflow
            | Self::SyncRepTimeout { .. }
            | Self::Timeout { .. }
            | Self::Server { .. }
            | Self::Config(_) => None,
        }
    }
}

impl From<io::Error> for ReplicationError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<WalError> for ReplicationError {
    fn from(error: WalError) -> Self {
        Self::Wal(error)
    }
}

impl From<PgWireError> for ReplicationError {
    fn from(error: PgWireError) -> Self {
        Self::PgWire(error)
    }
}
