//! Per-connection session state.

use rusty_pgwire::TransactionStatus;

use crate::guc::GucMap;

/// Everything a session carries between statements.
#[derive(Clone, Debug)]
pub struct SessionState {
    /// Session-local run-time parameters.
    pub gucs: GucMap,
    /// Current transaction block status, reported in `ReadyForQuery`.
    pub tx_status: TransactionStatus,
    /// Authenticated user name.
    pub user: String,
    /// Current database name.
    pub database: String,
    /// Backend process id advertised in `BackendKeyData`.
    pub backend_pid: i32,
    /// Secret key advertised in `BackendKeyData`.
    pub secret_key: i32,
}

impl SessionState {
    /// Creates a session state.
    #[must_use]
    pub fn new(
        gucs: GucMap,
        user: String,
        database: String,
        backend_pid: i32,
        secret_key: i32,
    ) -> Self {
        Self {
            gucs,
            tx_status: TransactionStatus::Idle,
            user,
            database,
            backend_pid,
            secret_key,
        }
    }

    /// Whether the session is inside a failed transaction block.
    #[must_use]
    pub fn failed(&self) -> bool {
        matches!(self.tx_status, TransactionStatus::FailedTransaction)
    }

    /// Records that a statement failed, moving an open transaction block into
    /// the failed state.
    pub fn mark_failed(&mut self) {
        if matches!(self.tx_status, TransactionStatus::InTransaction) {
            self.tx_status = TransactionStatus::FailedTransaction;
        }
    }
}
