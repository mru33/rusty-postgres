//! Transaction, statement and savepoint state kept by an SPI session.

use std::collections::HashMap;
use std::path::PathBuf;

use rusty_catalog::Catalog;
use rusty_mvcc::{Clog, CommandId, Snapshot, TransactionId, TransactionStatus};

use crate::cursors::Portal;

/// The MVCC state of the session's current transaction.
pub(crate) struct TransactionState {
    /// The transaction id, assigned on the first write.
    pub(crate) xid: Option<TransactionId>,
    /// The next transaction id to hand out.
    pub(crate) next_xid: TransactionId,
    /// The current command id.
    pub(crate) command_id: CommandId,
    /// The snapshot of the current command.
    pub(crate) snapshot: Snapshot,
    /// The commit log.
    pub(crate) clog: Clog,
}

impl TransactionState {
    /// Starts a transaction with no assigned xid.
    pub(crate) fn new() -> Self {
        let next_xid = TransactionId::FIRST_NORMAL;
        Self {
            xid: None,
            next_xid,
            command_id: CommandId::FIRST,
            snapshot: Snapshot::new(next_xid, next_xid, Vec::new(), CommandId::FIRST),
            clog: Clog::in_memory(),
        }
    }

    /// Builds a snapshot for the current command.
    ///
    /// The session is the only writer, so there are no other in-progress
    /// transactions to list: the upper bound is the next unassigned xid.
    pub(crate) fn take_snapshot(&self) -> Snapshot {
        Snapshot::new(self.next_xid, self.next_xid, Vec::new(), self.command_id)
    }

    /// Advances the command id and refreshes the snapshot.
    pub(crate) fn advance_command(&mut self) -> CommandId {
        self.command_id = self.command_id.next();
        self.snapshot = self.take_snapshot();
        self.command_id
    }

    /// Assigns a transaction id on first use.
    pub(crate) fn ensure_xid(&mut self) -> Result<TransactionId, rusty_mvcc::MvccError> {
        if let Some(xid) = self.xid {
            return Ok(xid);
        }
        let xid = self.next_xid;
        self.next_xid = xid.checked_next()?;
        self.clog.set_status(xid, TransactionStatus::InProgress)?;
        self.xid = Some(xid);
        self.snapshot = self.take_snapshot();
        Ok(xid)
    }

    /// Marks the transaction committed and starts a fresh command sequence.
    pub(crate) fn commit(&mut self) -> Result<(), rusty_mvcc::MvccError> {
        if let Some(xid) = self.xid.take() {
            self.clog.set_status(xid, TransactionStatus::Committed)?;
        }
        self.command_id = CommandId::FIRST;
        self.snapshot = self.take_snapshot();
        Ok(())
    }

    /// Marks the transaction aborted and starts a fresh command sequence.
    pub(crate) fn abort(&mut self) -> Result<(), rusty_mvcc::MvccError> {
        if let Some(xid) = self.xid.take() {
            self.clog.set_status(xid, TransactionStatus::Aborted)?;
        }
        self.command_id = CommandId::FIRST;
        self.snapshot = self.take_snapshot();
        Ok(())
    }
}

/// One open savepoint: the statement state to restore and the heap files
/// copied when it was opened.
#[derive(Clone, Debug)]
pub(crate) struct SavepointState {
    /// Command id at the time the savepoint was opened.
    pub(crate) command_id: CommandId,
    /// Snapshot at the time the savepoint was opened.
    pub(crate) snapshot: Snapshot,
    /// Directory holding the copied relation files.
    pub(crate) backup: PathBuf,
    /// Catalog as it was when the savepoint opened.
    pub(crate) catalog: Catalog,
    /// Relation heap paths as they were when the savepoint opened.
    pub(crate) paths: HashMap<u32, PathBuf>,
    /// Open portals as they were when the savepoint opened.
    pub(crate) portals: HashMap<String, Portal>,
}

/// The outcome of the most recent statement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatementState {
    /// PostgreSQL command tag such as `SELECT 3` or `INSERT 0 1`.
    pub command_tag: String,
    /// Number of rows affected or returned.
    pub row_count: u64,
    /// SQLSTATE when the statement failed.
    pub sqlstate: Option<String>,
    /// Message when the statement failed.
    pub message: Option<String>,
}

impl StatementState {
    /// Creates a successful statement state.
    pub(crate) fn success(command_tag: String, row_count: u64) -> Self {
        Self {
            command_tag,
            row_count,
            sqlstate: None,
            message: None,
        }
    }

    /// Creates a failed statement state.
    pub(crate) fn failure(sqlstate: String, message: String) -> Self {
        Self {
            command_tag: String::new(),
            row_count: 0,
            sqlstate: Some(sqlstate),
            message: Some(message),
        }
    }

    /// Returns `true` when the statement failed.
    #[must_use]
    pub fn is_error(&self) -> bool {
        self.sqlstate.is_some()
    }
}
