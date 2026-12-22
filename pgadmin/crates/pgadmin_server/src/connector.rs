//! The database connector.
//!
//! [`DatabaseConnector`] is the boundary between the web shell and the
//! PostgreSQL client. [`PgConnector`] implements it with
//! [`rusty_client::Client`].
//!
//! ## Connection lifecycle
//!
//! A fresh connection is opened for every query request and closed afterwards.
//! There is no pool: profiles can change host, credentials or read-only mode at
//! any time, and a per-query connection guarantees no stale session state or
//! transaction leaks between requests. The cost is one startup handshake per
//! query, which is acceptable for an administration console.
//!
//! ## Limits
//!
//! Each query runs on a worker thread and the caller waits at most
//! [`ConnectorConfig::query_timeout`]. Because `rusty_client` has no public
//! socket-timeout or cancellation hook, a timed-out worker keeps its connection
//! until the server closes or answers; its result is discarded.
//!
//! Result rows and bytes are capped by [`ConnectorConfig::max_rows`] and
//! [`ConnectorConfig::max_bytes`]. The client buffers a result before returning
//! it, so these caps bound what the web server converts and serializes; they do
//! not bound the client's peak memory.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rusty_client::{Client, ClientError, ClientOptions, SslMode};

use crate::error::{Error, Result};
use crate::json::Value;
use crate::profiles::{ConnectionProfile, SecretCipher};
use crate::readonly;

/// Limits applied to one database query.
#[derive(Debug, Clone, Copy)]
pub struct ConnectorConfig {
    /// Maximum time to establish the connection and complete startup.
    pub connect_timeout: Duration,
    /// Maximum time the web request waits for the query.
    pub query_timeout: Duration,
    /// Maximum number of rows accepted from one query.
    pub max_rows: usize,
    /// Maximum number of row-value bytes accepted from one query.
    pub max_bytes: usize,
}

impl Default for ConnectorConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            query_timeout: Duration::from_secs(30),
            max_rows: 10_000,
            max_bytes: 8 * 1024 * 1024,
        }
    }
}

/// One result column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryColumn {
    /// Column name as reported by the server.
    pub name: String,
    /// OID of the column data type.
    pub type_oid: i32,
}

/// The result of running SQL.
#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    /// Columns described by the server.
    pub columns: Vec<QueryColumn>,
    /// Rows of text values; `None` is SQL `NULL`.
    pub rows: Vec<Vec<Option<String>>>,
    /// Command tag such as `SELECT 2`.
    pub command: String,
    /// Wall-clock duration of the query in milliseconds.
    pub elapsed_ms: u128,
}

impl QueryResult {
    /// Serializes the result for the API.
    pub fn to_json(&self) -> Value {
        let columns = Value::array(self.columns.iter().map(|column| {
            Value::object([
                ("name", Value::from(column.name.as_str())),
                ("type_oid", Value::from(i64::from(column.type_oid))),
            ])
        }));
        let rows = Value::array(self.rows.iter().map(|row| {
            Value::array(row.iter().map(|cell| match cell {
                Some(value) => Value::from(value.as_str()),
                None => Value::Null,
            }))
        }));
        Value::object([
            ("columns", columns),
            ("rows", rows),
            ("command", Value::from(self.command.as_str())),
            (
                "elapsed_ms",
                Value::from(u64::try_from(self.elapsed_ms).unwrap_or(u64::MAX)),
            ),
        ])
    }
}

/// Executes SQL against a PostgreSQL server.
///
/// Implementations must be safe to share across request threads.
pub trait DatabaseConnector: Send + Sync {
    /// Runs `sql` against the server described by `profile`.
    fn execute(&self, profile: &ConnectionProfile, sql: &str) -> Result<QueryResult>;
}

/// [`DatabaseConnector`] backed by `rusty_client`.
pub struct PgConnector {
    cipher: Arc<dyn SecretCipher>,
    config: ConnectorConfig,
}

impl PgConnector {
    /// Creates a connector that opens profile passwords with `cipher`.
    pub fn new(cipher: Arc<dyn SecretCipher>, config: ConnectorConfig) -> Self {
        Self { cipher, config }
    }

    /// Returns the configured limits.
    pub fn config(&self) -> ConnectorConfig {
        self.config
    }
}

impl std::fmt::Debug for PgConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgConnector")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl DatabaseConnector for PgConnector {
    fn execute(&self, profile: &ConnectionProfile, sql: &str) -> Result<QueryResult> {
        if profile.read_only() && !readonly::is_read_only(sql) {
            return Err(Error::bad_request(
                "statement is not read-only; disable read-only mode on this profile to run it",
            ));
        }

        let password = profile.reveal_password(self.cipher.as_ref())?;
        let mut options = ClientOptions::new(profile.user())
            .with_host(profile.host())
            .with_port(profile.port())
            .with_database(profile.database())
            .with_application_name("pgadmin_server")
            .with_connect_timeout(self.config.connect_timeout.min(self.config.query_timeout))
            // The client does not implement TLS; negotiate in plaintext.
            .with_sslmode(SslMode::Disable);
        if let Some(password) = password {
            options = options.with_password(password);
        }

        let sql = sql.to_owned();
        let config = self.config;
        let (sender, receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = sender.send(run_query(options, &sql, config));
        });

        match receiver.recv_timeout(config.query_timeout) {
            Ok(result) => {
                let _ = worker.join();
                result
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Err(Error::gateway_timeout(
                "database query exceeded its deadline",
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(Error::internal("query worker exited without a result"))
            }
        }
    }
}

fn run_query(options: ClientOptions, sql: &str, config: ConnectorConfig) -> Result<QueryResult> {
    let mut client = Client::connect(options).map_err(map_client_error)?;
    let started = Instant::now();
    let results = match client.simple_query(sql) {
        Ok(results) => results,
        Err(error) => {
            let _ = client.close();
            return Err(map_client_error(error));
        }
    };
    let elapsed = started.elapsed();
    let _ = client.close();

    // The simple query protocol can return several results. The API returns
    // the last one that produced anything, matching the last statement in the
    // editor.
    let last = results
        .into_iter()
        .rev()
        .find(|result| {
            result.command_tag.is_some() || !result.columns.is_empty() || !result.rows.is_empty()
        })
        .unwrap_or_default();
    build_result(last, elapsed, config)
}

fn build_result(
    result: rusty_client::QueryResult,
    elapsed: Duration,
    config: ConnectorConfig,
) -> Result<QueryResult> {
    if result.rows.len() > config.max_rows {
        return Err(Error::bad_gateway(format!(
            "query result exceeded the {}-row cap",
            config.max_rows
        )));
    }
    let columns: Vec<QueryColumn> = result
        .columns
        .iter()
        .map(|column| QueryColumn {
            name: column.name.clone(),
            type_oid: column.type_oid,
        })
        .collect();
    let mut bytes: usize = columns.iter().map(|column| column.name.len()).sum();
    let mut rows = Vec::with_capacity(result.rows.len());
    for row in result.rows {
        let mut converted = Vec::with_capacity(row.len());
        for cell in row {
            match cell {
                Some(raw) => {
                    bytes = bytes.saturating_add(raw.len());
                    if bytes > config.max_bytes {
                        return Err(Error::bad_gateway(format!(
                            "query result exceeded the {}-byte cap",
                            config.max_bytes
                        )));
                    }
                    converted.push(Some(String::from_utf8_lossy(&raw).into_owned()));
                }
                None => converted.push(None),
            }
        }
        rows.push(converted);
    }
    Ok(QueryResult {
        columns,
        rows,
        command: result.command_tag.unwrap_or_default(),
        elapsed_ms: elapsed.as_millis(),
    })
}

fn map_client_error(error: ClientError) -> Error {
    match error {
        ClientError::Db {
            severity,
            code,
            message,
            detail,
            hint,
        } => {
            let mut text = format!("{severity} {code}: {message}");
            if let Some(detail) = detail {
                text.push_str(&format!(" (detail: {detail})"));
            }
            if let Some(hint) = hint {
                text.push_str(&format!(" (hint: {hint})"));
            }
            Error::new(400, text).with_code(code)
        }
        ClientError::Timeout => Error::gateway_timeout("database operation timed out"),
        other => Error::bad_gateway(format!("database connection failed: {other}")),
    }
}
