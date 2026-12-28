//! Per-connection session state.

use rusty_pgwire::TransactionStatus;

use crate::guc::GucMap;
use crate::stats::{StatsHandle, StatsShared};

/// Everything a session carries between statements.
#[derive(Clone, Debug)]
pub struct SessionState {
    /// Session-local run-time parameters.
    pub gucs: GucMap,
    /// Current transaction block status, reported in `ReadyForQuery`.
    pub tx_status: TransactionStatus,
    /// Bound parameters for the current statement.
    pub params: Vec<rusty_types::Datum>,
    /// Authenticated user name.
    pub user: String,
    /// Current database name.
    pub database: String,
    /// Backend process id advertised in `BackendKeyData`.
    pub backend_pid: i32,
    /// Secret key advertised in `BackendKeyData`.
    pub secret_key: i32,
    /// Server statistics, present when the session belongs to a server.
    stats: Option<StatsHandle>,
    /// Data directory, used by helpers that need catalog state.
    pub data_dir: Option<std::path::PathBuf>,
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
            params: Vec::new(),
            stats: None,
            data_dir: None,
        }
    }

    /// Attaches the server's shared statistics.
    pub(crate) fn with_stats(mut self, stats: StatsHandle) -> Self {
        self.stats = Some(stats);
        self
    }

    /// Returns the server's shared statistics, if attached.
    pub(crate) fn stats(&self) -> Option<&StatsShared> {
        self.stats.as_deref()
    }

    /// Returns the session user name (`session_user` / `system_user`).
    ///
    /// `SET SESSION AUTHORIZATION` updates the `session_authorization` GUC;
    /// otherwise the authenticated connection user is used.
    #[must_use]
    pub fn session_user(&self) -> String {
        match self.gucs.get("session_authorization") {
            Some(user) if !user.is_empty() => user.to_owned(),
            _ => self.user.clone(),
        }
    }

    /// Returns the effective role name for the current statement.
    ///
    /// `SET ROLE` updates the `role` GUC; `none` (or an empty value) falls
    /// back to the session user.
    #[must_use]
    pub fn effective_user(&self) -> String {
        match self.gucs.get("role") {
            Some(role) if !role.is_empty() && !role.eq_ignore_ascii_case("none") => {
                role.to_owned()
            }
            _ => self.session_user(),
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
