//! Session context for session-dependent built-in functions.
//!
//! The function registry has no access to the server's session state, so the
//! embedding server installs a snapshot through [`set_session_context`] while
//! it evaluates a statement. Functions such as `current_user`,
//! `current_database`, `current_schema`, `pg_backend_pid` and
//! `current_setting` read the snapshot when one is installed and otherwise
//! fall back to their static placeholders.
//!
//! The snapshot is thread-local because the server's engine thread processes
//! one request at a time, while every session thread has its own state and
//! evaluates constant `SELECT` statements directly.

use std::cell::RefCell;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Queues one `NOTIFY` produced by `pg_notify(channel, payload)`.
///
/// The server installs this callback in the session snapshot so the function
/// routes notifications through the owning session (including transaction
/// buffering) rather than a process-wide hook.
pub type NotifyProvider = Arc<dyn Fn(String, String) + Send + Sync>;

/// Signals a backend by process id, returning whether it was found.
///
/// Used by `pg_cancel_backend(pid)` and `pg_terminate_backend(pid)`.
pub type BackendControl = Arc<dyn Fn(i32) -> bool + Send + Sync>;

/// One row of `pg_settings` / `pg_show_all_settings()`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingDetail {
    /// Configuration parameter name.
    pub name: String,
    /// Current value as text.
    pub setting: String,
    /// Unit of the setting, when known.
    pub unit: Option<String>,
    /// Parameter category.
    pub category: Option<String>,
    /// One-line description.
    pub short_desc: Option<String>,
    /// Additional description.
    pub extra_desc: Option<String>,
    /// Context in which the parameter can be changed.
    pub context: Option<String>,
    /// Parameter value type.
    pub vartype: Option<String>,
    /// Source of the current value.
    pub source: Option<String>,
    /// Minimum allowed value.
    pub min_val: Option<String>,
    /// Maximum allowed value.
    pub max_val: Option<String>,
    /// Allowed values for enum parameters.
    pub enumvals: Option<Vec<String>>,
    /// Compiled-in default value.
    pub boot_val: Option<String>,
    /// Value a RESET would restore.
    pub reset_val: Option<String>,
    /// Source configuration file.
    pub sourcefile: Option<String>,
    /// Source line number.
    pub sourceline: Option<i32>,
    /// Whether a restart is required for the change to take effect.
    pub pending_restart: bool,
}

/// One row of `pg_prepared_statements` / `pg_prepared_statement()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedStatementInfo {
    /// Prepared statement name.
    pub name: String,
    /// Statement text as submitted or deparsed.
    pub statement: String,
    /// Creation time as seconds since the Unix epoch.
    pub prepare_time: u64,
    /// Expected parameter type names.
    pub parameter_types: Vec<String>,
    /// Result column type names; `None` when the statement has no result.
    pub result_types: Option<Vec<String>>,
    /// Whether the statement was created by SQL `PREPARE`.
    pub from_sql: bool,
    /// Generic plan count.
    pub generic_plans: i64,
    /// Custom plan count.
    pub custom_plans: i64,
}

/// One row of `pg_cursors`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorInfo {
    /// Cursor name.
    pub name: String,
    /// Query string that declared the cursor.
    pub statement: String,
    /// Whether the cursor is declared `WITH HOLD`.
    pub is_holdable: bool,
    /// Whether the cursor is declared `BINARY`.
    pub is_binary: bool,
    /// Whether the cursor is declared `SCROLL`.
    pub is_scrollable: bool,
    /// Creation time as seconds since the Unix epoch.
    pub creation_time: u64,
}

/// Session values visible to built-in functions during one statement.
#[derive(Clone)]
pub struct SessionContext {
    /// Current effective role name (`current_user`).
    pub user: String,
    /// Session login role name (`session_user` / `system_user`).
    pub session_user: String,
    /// Current database name.
    pub database: String,
    /// First schema on the search path.
    pub current_schema: String,
    /// Backend process id advertised in `BackendKeyData`.
    pub backend_pid: i32,
    /// Run-time parameters as `(name, value)` pairs.
    pub settings: Vec<(String, String)>,
    /// Channels this session is listening on, for `pg_listening_channels()`.
    pub listening_channels: Vec<String>,
    /// Callback that queues a notification from `pg_notify()`.
    pub notify: Option<NotifyProvider>,
    /// Cluster data directory, used by server-side file functions to resolve
    /// relative paths.
    pub data_directory: Option<String>,
    /// Cancellation flag shared with the session, set by `CancelRequest` or
    /// the `statement_timeout` watchdog.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Callback that cancels another backend by process id.
    pub cancel_backend: Option<BackendControl>,
    /// Callback that terminates another backend by process id.
    pub terminate_backend: Option<BackendControl>,
    /// Full setting metadata for `pg_show_all_settings()` and `pg_settings`.
    pub setting_details: Vec<SettingDetail>,
    /// Prepared statements visible to `pg_prepared_statement()`.
    pub prepared_statements: Vec<PreparedStatementInfo>,
    /// Open cursors visible to `pg_cursors`.
    pub cursors: Vec<CursorInfo>,
    /// Server (local) IP address of the current connection, if TCP.
    pub server_addr: Option<String>,
    /// Server (local) port of the current connection, if TCP.
    pub server_port: Option<i32>,
    /// Client (peer) IP address of the current connection, if TCP.
    pub client_addr: Option<String>,
    /// Client (peer) port of the current connection, if TCP.
    pub client_port: Option<i32>,
}

impl fmt::Debug for SessionContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionContext")
            .field("user", &self.user)
            .field("session_user", &self.session_user)
            .field("database", &self.database)
            .field("current_schema", &self.current_schema)
            .field("backend_pid", &self.backend_pid)
            .field("settings", &self.settings)
            .field("listening_channels", &self.listening_channels)
            .field("notify", &self.notify.is_some())
            .field("data_directory", &self.data_directory)
            .field("cancel", &self.cancel.is_some())
            .field("cancel_backend", &self.cancel_backend.is_some())
            .field("terminate_backend", &self.terminate_backend.is_some())
            .field("setting_details", &self.setting_details.len())
            .field("prepared_statements", &self.prepared_statements.len())
            .field("cursors", &self.cursors.len())
            .field("server_addr", &self.server_addr)
            .field("server_port", &self.server_port)
            .field("client_addr", &self.client_addr)
            .field("client_port", &self.client_port)
            .finish()
    }
}

impl SessionContext {
    /// Looks up a run-time parameter by name.
    ///
    /// Matching is case-insensitive, accepts spaces as `_` separators, and
    /// recognizes PostgreSQL's multi-word aliases such as `time zone`.
    #[must_use]
    pub fn setting(&self, name: &str) -> Option<&str> {
        let normalized = name.trim().to_ascii_lowercase().replace(' ', "_");
        let canonical = match normalized.as_str() {
            "time_zone" => "timezone",
            "date_style" => "datestyle",
            "client_encoding" => "client_encoding",
            "server_encoding" => "server_encoding",
            "standard_conforming_strings" => "standard_conforming_strings",
            "search_path" => "search_path",
            "application_name" => "application_name",
            "integer_datetimes" => "integer_datetimes",
            "interval_style" => "intervalstyle",
            "transaction_isolation" => "transaction_isolation",
            "tx_isolation" => "transaction_isolation",
            "default_transaction_isolation" => "default_transaction_isolation",
            "session_authorization" => "session_authorization",
            "unix_socket_directories" => "unix_socket_directories",
            "data_directory" => "data_directory",
            "listen_addresses" => "listen_addresses",
            other => other,
        };
        self.settings
            .iter()
            .find(|(key, _)| key == canonical)
            .map(|(_, value)| value.as_str())
            .or_else(|| {
                self.settings
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(&normalized))
                    .map(|(_, value)| value.as_str())
            })
    }
}

thread_local! {
    /// Per-thread session snapshot used by the built-in session functions.
    static SESSION_CONTEXT: RefCell<Option<SessionContext>> = const { RefCell::new(None) };
    /// Per-thread cluster data directory used by server-side file functions.
    static DATA_DIRECTORY: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Per-thread cancellation flag polled by long-running functions.
    static CANCEL_FLAG: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Installs the session context for the current thread.
///
/// Passing `None` clears the context and restores the static fallbacks.
pub fn set_session_context(context: Option<SessionContext>) {
    SESSION_CONTEXT.with(|slot| *slot.borrow_mut() = context);
}

/// Returns the session context installed on the current thread.
pub fn session_context() -> Option<SessionContext> {
    SESSION_CONTEXT.with(|slot| slot.borrow().clone())
}

/// Installs the cluster data directory for the current thread.
///
/// Server-side file functions resolve relative paths against this directory.
/// The engine and session threads install it before evaluating statements.
pub fn set_data_directory(directory: Option<String>) {
    DATA_DIRECTORY.with(|slot| *slot.borrow_mut() = directory);
}

/// Installs the cancellation flag for the current thread.
///
/// Long-running functions such as `pg_sleep` poll the flag and stop early
/// when it is set. Passing `None` clears the flag.
pub fn set_cancel_flag(flag: Option<Arc<AtomicBool>>) {
    CANCEL_FLAG.with(|slot| *slot.borrow_mut() = flag);
}

/// Returns whether the current thread's cancellation flag is set.
pub fn is_cancelled() -> bool {
    CANCEL_FLAG.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    })
}

/// Returns the cluster data directory visible on the current thread.
///
/// The thread-local set by [`set_data_directory`] takes precedence; otherwise
/// the data directory carried by the installed [`SessionContext`] is used.
pub fn data_directory() -> Option<String> {
    let installed = DATA_DIRECTORY.with(|slot| slot.borrow().clone());
    match installed {
        Some(directory) => Some(directory),
        None => session_context().and_then(|context| context.data_directory),
    }
}
