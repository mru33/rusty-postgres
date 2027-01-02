//! The connection and query API.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::str;
use std::time::{Duration, Instant};

use rusty_pgwire::{
    encode_cancel_request, encode_flush, encode_password, encode_query, encode_ssl_request,
    encode_startup, encode_sync, encode_terminate,
};
use rusty_tls::{CertificateKey, ClientConfig, TlsConnector, TlsStream};

use crate::copy::{BinaryCopyResult, CopyOptions, decode_binary_copy, encode_binary_copy};
use crate::crypto::md5;
use crate::crypto::scram::{self, ScramClient, ScramError};
use crate::protocol::{
    self, Authentication, BackendMessage, Column, CopyFormat, CopyResult, FunctionCall, Notice,
    Notification, QueryResult, StatementTarget, TransactionStatus,
};
use crate::socket::{Connection, Target};
use crate::value::{FormatCode, Value};
use crate::{ClientError, ClientOptions, SslMode};

/// COPY data is written to the server in chunks of this size.
const COPY_CHUNK: usize = 64 * 1024;

/// Callback invoked for each server notice.
type NoticeHandler = Box<dyn FnMut(&Notice) + Send>;

/// Callback invoked for each run-time parameter change.
type ParameterHandler = Box<dyn FnMut(&str, &str) + Send>;

/// Default bound for the SQL-text statement cache.
const STATEMENT_CACHE_CAPACITY: usize = 32;

struct StatementCache {
    capacity: usize,
    entries: BTreeMap<String, Statement>,
    order: VecDeque<String>,
}

impl StatementCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: BTreeMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, sql: &str) -> Option<&Statement> {
        if !self.entries.contains_key(sql) {
            return None;
        }
        self.touch(sql);
        self.entries.get(sql)
    }

    fn contains(&self, sql: &str) -> bool {
        self.entries.contains_key(sql)
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn insert(&mut self, sql: String, statement: Statement) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.contains_key(&sql) {
            self.entries.insert(sql.clone(), statement);
            self.touch(&sql);
            return;
        }
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(sql.clone());
        self.entries.insert(sql, statement);
    }

    fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        if capacity == 0 {
            self.clear();
            return;
        }
        while self.entries.len() > capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn remove_by_name(&mut self, name: &str) {
        let keys: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, statement)| statement.name == name)
            .map(|(sql, _)| sql.clone())
            .collect();
        for key in keys {
            self.entries.remove(&key);
            self.order.retain(|cached| cached != &key);
        }
    }

    fn touch(&mut self, sql: &str) {
        if let Some(position) = self.order.iter().position(|key| key == sql)
            && let Some(key) = self.order.remove(position)
        {
            self.order.push_back(key);
        }
    }
}

/// The byte stream under a client connection: plaintext or TLS.
enum Transport {
    Plain(Connection),
    Tls(Box<TlsStream<Connection>>),
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(connection) => f.debug_tuple("Plain").field(connection).finish(),
            Self::Tls(_) => f.write_str("Tls(..)"),
        }
    }
}

impl Transport {
    fn set_timeout(&self, timeout: Option<std::time::Duration>) -> Result<(), ClientError> {
        match self {
            Self::Plain(connection) => connection.set_timeout(timeout),
            Self::Tls(stream) => stream.get_ref().set_timeout(timeout),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), ClientError> {
        match self {
            Self::Plain(connection) => connection.set_read_timeout(timeout),
            Self::Tls(stream) => stream.get_ref().set_read_timeout(timeout),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> Result<(), ClientError> {
        match self {
            Self::Plain(connection) => connection.set_write_timeout(timeout),
            Self::Tls(stream) => stream.get_ref().set_write_timeout(timeout),
        }
    }

    fn shutdown(&mut self) {
        match self {
            Self::Plain(connection) => connection.shutdown(),
            Self::Tls(stream) => {
                let _ = stream.close();
                stream.get_ref().shutdown();
            }
        }
    }

    fn channel_binding_data(&self) -> Option<Vec<u8>> {
        match self {
            Self::Plain(_) => None,
            Self::Tls(stream) => stream.channel_binding_data().map(<[u8]>::to_vec),
        }
    }
}

impl Read for Transport {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(connection) => connection.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(connection) => connection.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(connection) => connection.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

/// Values needed to send a `CancelRequest` for this connection.
///
/// Obtained from [`Client::cancel_token`] after the server has sent
/// `BackendKeyData`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CancelToken {
    process_id: i32,
    secret_key: i32,
}

/// A prepared statement's server-side metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    /// Statement name.
    pub name: String,
    /// Parameter type OIDs, in order.
    pub parameter_oids: Vec<i32>,
    /// Columns the statement will return, if described.
    pub columns: Vec<Column>,
}

/// A connection to a PostgreSQL-compatible server.
pub struct Client {
    stream: Transport,
    target: Target,
    options: ClientOptions,
    parameters: BTreeMap<String, String>,
    cancel_token: Option<CancelToken>,
    transaction_status: TransactionStatus,
    notices: Vec<Notice>,
    notifications: Vec<Notification>,
    notice_handler: Option<NoticeHandler>,
    parameter_handler: Option<ParameterHandler>,
    prepared: BTreeSet<String>,
    statement_cache: StatementCache,
    next_statement_name: u64,
    in_pipeline: bool,
    pending_sync: bool,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("stream", &self.stream)
            .field("target", &self.target)
            .field("parameters", &self.parameters)
            .field("cancel_token", &self.cancel_token)
            .field("transaction_status", &self.transaction_status)
            .field("notices", &self.notices)
            .field("notifications", &self.notifications)
            .field("has_notice_handler", &self.notice_handler.is_some())
            .field("has_parameter_handler", &self.parameter_handler.is_some())
            .field("prepared", &self.prepared)
            .field("statement_cache_len", &self.statement_cache.len())
            .field("in_pipeline", &self.in_pipeline)
            .field("pending_sync", &self.pending_sync)
            .finish()
    }
}

impl Client {
    /// Connects, negotiates optional TLS, starts up and authenticates.
    ///
    /// TCP is used unless `host` is an absolute path, which selects a
    /// Unix-domain socket on Unix. The startup parameters and authentication
    /// exchange always happen after any TLS handshake.
    ///
    /// # TLS modes
    ///
    /// - [`SslMode::Disable`] never sends `SSLRequest`.
    /// - [`SslMode::Allow`] tries plaintext first and retries with TLS when the
    ///   server refuses the plaintext connection.
    /// - [`SslMode::Prefer`] asks for TLS and continues in plaintext when the
    ///   server answers `'N'`.
    /// - [`SslMode::Require`] fails when the server answers `'N'`.
    /// - [`SslMode::VerifyCa`] and [`SslMode::VerifyFull`] also fail on `'N'`
    ///   and require [`ClientOptions::sslrootcert`].
    ///
    /// When the server answers `'S'` and a CA bundle is configured, the
    /// server certificate chain and host name are validated. Without a CA
    /// bundle the client uses `rusty_tls`'s anonymous fallback: the handshake
    /// is still encrypted and integrity-protected, but the server is not
    /// authenticated, so it is only appropriate on an already-trusted
    /// channel. A certificate-bearing server needs a CA bundle.
    ///
    /// For Unix sockets the TLS server name is `localhost`; for TCP it is
    /// [`ClientOptions::host`].
    pub fn connect(options: ClientOptions) -> Result<Self, ClientError> {
        let mut options = options;
        if options.password.is_none()
            && let Ok(Some(password)) = options.pgpass_password()
        {
            options.password = Some(password);
        }
        match options.sslmode {
            SslMode::Allow => match Self::connect_with_mode(&options, SslMode::Disable) {
                Ok(client) => Ok(client),
                Err(error) if should_retry_with_ssl(&error) => {
                    Self::connect_with_mode(&options, SslMode::Require)
                }
                Err(error) => Err(error),
            },
            mode => Self::connect_with_mode(&options, mode),
        }
    }

    fn connect_with_mode(options: &ClientOptions, mode: SslMode) -> Result<Self, ClientError> {
        let target = Target::from_options(options);
        let connection = target.connect()?;
        if options.connect_timeout.is_some() {
            connection.set_timeout(options.connect_timeout)?;
        }
        let stream = negotiate_tls(connection, options, mode)?;

        let mut client = Self {
            stream,
            target,
            options: options.clone(),
            parameters: BTreeMap::new(),
            cancel_token: None,
            transaction_status: TransactionStatus::Idle,
            notices: Vec::new(),
            notifications: Vec::new(),
            notice_handler: None,
            parameter_handler: None,
            prepared: BTreeSet::new(),
            statement_cache: StatementCache::new(STATEMENT_CACHE_CAPACITY),
            next_statement_name: 0,
            in_pipeline: false,
            pending_sync: false,
        };

        let startup = client.startup(options);
        // The connect timeout only covers connection and startup, like libpq.
        let cleared = client.stream.set_timeout(None);
        startup?;
        cleared?;
        Ok(client)
    }

    fn startup(&mut self, options: &ClientOptions) -> Result<(), ClientError> {
        let parameters = options.startup_parameters()?;
        let references: Vec<(&str, &str)> = parameters
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        self.send_bytes(&encode_startup(&references))?;

        enum AuthState {
            None,
            Scram(ScramClient),
        }

        let mut auth_state = AuthState::None;
        let mut authenticated = false;
        loop {
            match self.read_message()? {
                BackendMessage::Authentication(authentication) => match authentication {
                    Authentication::Ok => {
                        authenticated = true;
                        auth_state = AuthState::None;
                    }
                    Authentication::CleartextPassword => {
                        let password = required_password(options)?;
                        let mut payload = password.as_bytes().to_vec();
                        payload.push(0);
                        self.send_bytes(&encode_password(&payload))?;
                    }
                    Authentication::Md5Password(salt) => {
                        let password = required_password(options)?;
                        let mut payload =
                            md5_password_response(password, &options.user, salt).into_bytes();
                        payload.push(0);
                        self.send_bytes(&encode_password(&payload))?;
                    }
                    Authentication::Sasl(mechanisms) => {
                        let binding = self.stream.channel_binding_data();
                        let use_plus = binding.is_some()
                            && mechanisms.iter().any(|name| name == scram::MECHANISM_PLUS);
                        if !use_plus && !mechanisms.iter().any(|name| name == scram::MECHANISM) {
                            return Err(ClientError::Unsupported(format!(
                                "no supported SASL mechanism in {mechanisms:?}"
                            )));
                        }
                        let password = required_password(options)?;
                        let (mechanism, scram) = if use_plus {
                            (
                                scram::MECHANISM_PLUS,
                                ScramClient::new_with_channel_binding(password, binding.as_deref()),
                            )
                        } else {
                            (scram::MECHANISM, ScramClient::new(password))
                        };
                        let first = scram.client_first();
                        self.send_bytes(&protocol::sasl_initial_response(
                            mechanism,
                            first.as_bytes(),
                        ))?;
                        auth_state = AuthState::Scram(scram);
                    }
                    Authentication::SaslContinue(data) => {
                        let AuthState::Scram(scram) = &mut auth_state else {
                            return Err(ClientError::Protocol(
                                "SASL continue message without a SASL exchange".to_owned(),
                            ));
                        };
                        let server_first = str::from_utf8(&data).map_err(|_| {
                            ClientError::Protocol("SASL challenge is not valid UTF-8".to_owned())
                        })?;
                        let client_final = scram.client_final(server_first).map_err(scram_error)?;
                        self.send_bytes(&encode_password(client_final.as_bytes()))?;
                    }
                    Authentication::SaslFinal(data) => {
                        let AuthState::Scram(scram) = &auth_state else {
                            return Err(ClientError::Protocol(
                                "SASL final message without a SASL exchange".to_owned(),
                            ));
                        };
                        let server_final = str::from_utf8(&data).map_err(|_| {
                            ClientError::Protocol("SASL verifier is not valid UTF-8".to_owned())
                        })?;
                        scram
                            .verify_server_final(server_final)
                            .map_err(scram_error)?;
                        auth_state = AuthState::None;
                    }
                    Authentication::Unsupported(code) => {
                        return Err(ClientError::Unsupported(format!(
                            "authentication method {code}"
                        )));
                    }
                },
                BackendMessage::ParameterStatus(..) => {}
                BackendMessage::BackendKeyData(process_id, secret_key) => {
                    self.cancel_token = Some(CancelToken {
                        process_id,
                        secret_key,
                    });
                }
                BackendMessage::NegotiateProtocolVersion { .. } => {
                    // v3.2 servers may negotiate protocol options down to v3.0.
                    // This client does not advertise v3.2 options, so any
                    // unrecognized options reported here are safely ignored.
                }
                BackendMessage::ReadyForQuery(status) => {
                    if !authenticated {
                        return Err(ClientError::Protocol(
                            "server became ready before authentication completed".to_owned(),
                        ));
                    }
                    self.transaction_status = status;
                    return Ok(());
                }
                BackendMessage::ErrorResponse(fields) => {
                    return Err(fields.into_client_error());
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.record_notice(fields);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message during startup: {other:?}"
                    )));
                }
            }
        }
    }

    /// Runs `sql` through the simple query protocol.
    ///
    /// Returns one [`QueryResult`] per completed statement. Notices and
    /// notifications received along the way are queued on the client. A
    /// server error is returned after `ReadyForQuery`, so the connection
    /// remains usable. COPY statements are rejected with
    /// [`ClientError::Unsupported`]; use [`Self::copy_in`] or
    /// [`Self::copy_out`] instead.
    pub fn simple_query(&mut self, sql: &str) -> Result<Vec<QueryResult>, ClientError> {
        self.send_bytes(&encode_query(sql))?;
        self.collect_simple_results()
    }

    fn collect_simple_results(&mut self) -> Result<Vec<QueryResult>, ClientError> {
        let mut results = Vec::new();
        let mut current: Option<QueryResult> = None;
        let mut error: Option<ClientError> = None;

        loop {
            match self.read_message()? {
                BackendMessage::RowDescription(columns) => {
                    current.get_or_insert_default().columns = columns;
                }
                BackendMessage::DataRow(row) => {
                    current.get_or_insert_default().rows.push(row);
                }
                BackendMessage::CommandComplete(tag) => {
                    let mut result = current.take().unwrap_or_default();
                    result.command_tag = Some(tag);
                    results.push(result);
                }
                BackendMessage::EmptyQueryResponse => {
                    results.push(QueryResult::default());
                }
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.record_notice(fields);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::CopyInResponse(_) => {
                    if error.is_none() {
                        error = Some(ClientError::Unsupported(
                            "COPY FROM STDIN in simple_query; use copy_in".to_owned(),
                        ));
                    }
                    self.send_bytes(&protocol::copy_fail(
                        "COPY FROM STDIN must be driven by copy_in",
                    ))?;
                }
                BackendMessage::CopyOutResponse(_) => {
                    if error.is_none() {
                        error = Some(ClientError::Unsupported(
                            "COPY TO STDOUT in simple_query; use copy_out".to_owned(),
                        ));
                    }
                }
                BackendMessage::CopyData(_) | BackendMessage::CopyDone => {}
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                _ => {}
            }
        }

        match error {
            Some(error) => Err(error),
            None => Ok(results),
        }
    }

    /// Runs one statement with parameters in the extended query protocol.
    ///
    /// Parameters are sent in text format; `None` is SQL `NULL`. Use an
    /// explicit cast such as `$1::int4` when the server cannot infer a type.
    /// More than 65,535 parameters returns a protocol error without sending
    /// the query.
    pub fn execute(
        &mut self,
        sql: &str,
        parameters: &[Option<&str>],
    ) -> Result<QueryResult, ClientError> {
        let encoded: Vec<Option<&[u8]>> = parameters
            .iter()
            .map(|parameter| parameter.map(str::as_bytes))
            .collect();

        let mut batch = Vec::new();
        batch.extend(protocol::parse("", sql, &[])?);
        batch.extend(protocol::bind("", "", &encoded, &[])?);
        batch.extend(protocol::describe(StatementTarget::Portal, ""));
        batch.extend(protocol::execute("", 0));
        batch.extend(encode_sync());
        self.send_bytes(&batch)?;
        self.collect_extended_result()
    }

    /// Runs one statement with typed parameters and explicit result formats.
    ///
    /// Each [`Value`] selects its own parameter format code: text values are
    /// sent as text, typed binary values as binary, and `NULL` as text. Binary
    /// values with known OIDs declare them in Parse; text, `NULL` and
    /// zero-OID binary parameter types are inferred by the server. Empty
    /// `result_formats` asks for text results; otherwise the slice supplies a
    /// format per result column. More than 65,535 parameters or format codes
    /// returns a protocol error without sending the query.
    pub fn execute_typed(
        &mut self,
        sql: &str,
        parameters: &[Value],
        result_formats: &[FormatCode],
    ) -> Result<QueryResult, ClientError> {
        let (formats, values) = encode_values(parameters);
        let references: Vec<Option<&[u8]>> = values.iter().map(|value| value.as_deref()).collect();
        let mut parameter_oids: Vec<i32> = parameters
            .iter()
            .map(|value| match value {
                Value::Binary(value) => value.type_oid().unwrap_or_default(),
                Value::Null | Value::Text(_) => 0,
            })
            .collect();
        if parameter_oids.iter().all(|oid| *oid == 0) {
            parameter_oids.clear();
        }

        let mut batch = Vec::new();
        batch.extend(protocol::parse("", sql, &parameter_oids)?);
        batch.extend(protocol::bind_with_formats(
            "",
            "",
            &formats,
            &references,
            result_formats,
        )?);
        batch.extend(protocol::describe(StatementTarget::Portal, ""));
        batch.extend(protocol::execute("", 0));
        batch.extend(encode_sync());
        self.send_bytes(&batch)?;
        self.collect_extended_result()
    }

    /// Prepares `sql` as `name`, returning its parameter and column metadata.
    /// More than 65,535 parameter OIDs returns a protocol error without sending
    /// the query.
    pub fn prepare(
        &mut self,
        name: &str,
        sql: &str,
        parameter_oids: &[i32],
    ) -> Result<Statement, ClientError> {
        let mut batch = Vec::new();
        batch.extend(protocol::parse(name, sql, parameter_oids)?);
        batch.extend(protocol::describe(StatementTarget::Statement, name));
        batch.extend(encode_sync());
        self.send_bytes(&batch)?;

        let mut statement = Statement {
            name: name.to_owned(),
            parameter_oids: Vec::new(),
            columns: Vec::new(),
        };
        let mut error: Option<ClientError> = None;
        loop {
            match self.read_message()? {
                BackendMessage::ParseComplete => {}
                BackendMessage::ParameterDescription(oids) => statement.parameter_oids = oids,
                BackendMessage::RowDescription(columns) => statement.columns = columns,
                BackendMessage::NoData => {}
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.record_notice(fields);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message while preparing a statement: {other:?}"
                    )));
                }
            }
        }

        match error {
            Some(error) => Err(error),
            None => {
                if !name.is_empty() {
                    self.prepared.insert(name.to_owned());
                }
                Ok(statement)
            }
        }
    }

    /// Prepares `sql` as `name` and caches it by SQL text.
    pub fn prepare_cached(&mut self, name: &str, sql: &str) -> Result<&Statement, ClientError> {
        if name.is_empty() {
            return Err(ClientError::Protocol(
                "prepare_cached requires a non-empty statement name".to_owned(),
            ));
        }
        if self.statement_cache.get(sql).is_none() {
            let statement = self.prepare(name, sql, &[])?;
            self.statement_cache.insert(sql.to_owned(), statement);
        }
        self.statement_cache
            .entries
            .get(sql)
            .ok_or_else(|| ClientError::Protocol("cached statement disappeared".to_owned()))
    }

    /// Number of statements in the SQL-text cache.
    pub fn statement_cache_len(&self) -> usize {
        self.statement_cache.len()
    }

    /// Whether `sql` is currently cached.
    pub fn statement_cache_contains(&self, sql: &str) -> bool {
        self.statement_cache.contains(sql)
    }

    /// Changes the SQL-text cache bound, evicting least-recently-used entries.
    ///
    /// A capacity of zero disables caching.
    pub fn set_statement_cache_capacity(&mut self, capacity: usize) {
        self.statement_cache.set_capacity(capacity);
    }

    /// Executes a statement created by [`Self::prepare`].
    ///
    /// Parameters are sent in text format; `None` is SQL `NULL`.
    pub fn execute_prepared(
        &mut self,
        statement: &str,
        parameters: &[Option<&str>],
    ) -> Result<QueryResult, ClientError> {
        let encoded: Vec<Option<&[u8]>> = parameters
            .iter()
            .map(|parameter| parameter.map(str::as_bytes))
            .collect();

        let mut batch = Vec::new();
        batch.extend(protocol::bind("", statement, &encoded, &[])?);
        batch.extend(protocol::describe(StatementTarget::Portal, ""));
        batch.extend(protocol::execute("", 0));
        batch.extend(encode_sync());
        self.send_bytes(&batch)?;
        self.collect_extended_result()
    }

    /// Executes a prepared statement with typed parameters and result formats.
    ///
    /// See [`Self::execute_typed`] for the format rules.
    pub fn execute_prepared_typed(
        &mut self,
        statement: &str,
        parameters: &[Value],
        result_formats: &[FormatCode],
    ) -> Result<QueryResult, ClientError> {
        let (formats, values) = encode_values(parameters);
        let references: Vec<Option<&[u8]>> = values.iter().map(|value| value.as_deref()).collect();

        let mut batch = Vec::new();
        batch.extend(protocol::bind_with_formats(
            "",
            statement,
            &formats,
            &references,
            result_formats,
        )?);
        batch.extend(protocol::describe(StatementTarget::Portal, ""));
        batch.extend(protocol::execute("", 0));
        batch.extend(encode_sync());
        self.send_bytes(&batch)?;
        self.collect_extended_result()
    }

    /// Closes a prepared statement on the server.
    pub fn close_prepared(&mut self, name: &str) -> Result<(), ClientError> {
        self.close_named(StatementTarget::Statement, name)
    }

    /// Binds `statement` to a named portal and completes the batch with `Sync`.
    ///
    /// Parameters use text format. Use [`Self::execute_portal`] to run the
    /// portal; inside an explicit transaction it survives the `Sync`.
    pub fn bind_portal(
        &mut self,
        portal: &str,
        statement: &str,
        parameters: &[Option<&str>],
    ) -> Result<(), ClientError> {
        let encoded: Vec<Option<&[u8]>> = parameters
            .iter()
            .map(|parameter| parameter.map(str::as_bytes))
            .collect();
        let mut batch = protocol::bind(portal, statement, &encoded, &[])?;
        batch.extend(encode_sync());
        self.send_bytes(&batch)?;

        let mut error: Option<ClientError> = None;
        loop {
            match self.read_message()? {
                BackendMessage::BindComplete => {}
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => self.record_notice(fields),
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::ParameterStatus(..) => {}
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    if error.is_none() {
                        error = Some(ClientError::Protocol(format!(
                            "unexpected message while binding a portal: {other:?}"
                        )));
                    }
                }
            }
        }

        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Executes a named portal and returns its rows.
    ///
    /// `max_rows` of `0` means no limit; a positive value can suspend the
    /// portal after that many rows.
    pub fn execute_portal(
        &mut self,
        portal: &str,
        max_rows: i32,
    ) -> Result<QueryResult, ClientError> {
        let mut batch = protocol::describe(StatementTarget::Portal, portal);
        batch.extend(protocol::execute(portal, max_rows));
        batch.extend(encode_sync());
        self.send_bytes(&batch)?;
        self.collect_extended_result()
    }

    /// Closes a named portal.
    pub fn close_portal(&mut self, portal: &str) -> Result<(), ClientError> {
        self.close_named(StatementTarget::Portal, portal)
    }

    fn close_named(&mut self, target: StatementTarget, name: &str) -> Result<(), ClientError> {
        let mut batch = protocol::close(target, name);
        batch.extend(encode_sync());
        self.send_bytes(&batch)?;

        let mut error: Option<ClientError> = None;
        loop {
            match self.read_message()? {
                BackendMessage::CloseComplete => {}
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.record_notice(fields);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    return Err(ClientError::Protocol(format!(
                        "unexpected message while closing a statement: {other:?}"
                    )));
                }
            }
        }

        match error {
            Some(error) => Err(error),
            None => {
                if target == StatementTarget::Statement {
                    self.prepared.remove(name);
                    self.statement_cache.remove_by_name(name);
                }
                Ok(())
            }
        }
    }

    /// Calls a server function through the fast-path interface.
    ///
    /// Sends a [`FunctionCall`] and returns the raw result value, or `None`
    /// when the function returned SQL `NULL`.
    pub fn function_call(&mut self, call: &FunctionCall) -> Result<Option<Vec<u8>>, ClientError> {
        self.send_bytes(&call.encode())?;

        let mut result = None;
        let mut error: Option<ClientError> = None;
        let mut deadline: Option<Instant> = None;
        loop {
            let message = match deadline {
                Some(deadline) => match self.read_message_until(deadline)? {
                    Some(message) => message,
                    None => break,
                },
                None => self.read_message()?,
            };
            match message {
                BackendMessage::FunctionCallResponse(value) => result = value,
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                    // PostgreSQL follows an error with ReadyForQuery. Some
                    // servers leave the extended-protocol error state open
                    // until Sync, so bound the wait instead of hanging.
                    deadline = Some(Instant::now() + Duration::from_millis(200));
                }
                BackendMessage::NoticeResponse(fields) => self.record_notice(fields),
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::ParameterStatus(..) => {}
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    if error.is_none() {
                        error = Some(ClientError::Protocol(format!(
                            "unexpected message after FunctionCall: {other:?}"
                        )));
                    }
                }
            }
        }

        match error {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }

    fn collect_extended_result(&mut self) -> Result<QueryResult, ClientError> {
        let mut result = QueryResult::default();
        let mut error: Option<ClientError> = None;

        loop {
            match self.read_message()? {
                BackendMessage::RowDescription(columns) => result.columns = columns,
                BackendMessage::DataRow(row) => result.rows.push(row),
                BackendMessage::CommandComplete(tag) => result.command_tag = Some(tag),
                BackendMessage::EmptyQueryResponse => {}
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.record_notice(fields);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::CopyInResponse(_) => {
                    if error.is_none() {
                        error = Some(ClientError::Unsupported(
                            "COPY FROM STDIN in execute; use copy_in".to_owned(),
                        ));
                    }
                    self.send_bytes(&protocol::copy_fail(
                        "COPY FROM STDIN must be driven by copy_in",
                    ))?;
                }
                BackendMessage::CopyOutResponse(_) => {
                    if error.is_none() {
                        error = Some(ClientError::Unsupported(
                            "COPY TO STDOUT in execute; use copy_out".to_owned(),
                        ));
                    }
                }
                BackendMessage::CopyData(_) | BackendMessage::CopyDone => {}
                BackendMessage::ParameterStatus(..) => {}
                BackendMessage::BackendKeyData(process_id, secret_key) => {
                    self.cancel_token = Some(CancelToken {
                        process_id,
                        secret_key,
                    });
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::ParseComplete
                | BackendMessage::BindComplete
                | BackendMessage::CloseComplete
                | BackendMessage::NoData
                | BackendMessage::ParameterDescription(_)
                | BackendMessage::PortalSuspended
                | BackendMessage::CopyBothResponse(_)
                | BackendMessage::FunctionCallResponse(_)
                | BackendMessage::NegotiateProtocolVersion { .. }
                | BackendMessage::Unknown { .. } => {}
                BackendMessage::Authentication(_) => {
                    return Err(ClientError::Protocol(
                        "unexpected authentication message during a query".to_owned(),
                    ));
                }
            }
        }

        match error {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }

    /// Sends `COPY ... FROM STDIN` data after `sql` starts the operation.
    ///
    /// The data is written in chunks followed by `CopyDone`. The returned
    /// [`CopyResult`] carries the command tag and no data.
    pub fn copy_in(&mut self, sql: &str, data: &[u8]) -> Result<CopyResult, ClientError> {
        self.copy_in_with_format(sql, data, None)
    }

    /// Streams `COPY ... FROM STDIN` data produced by `produce`.
    ///
    /// Each returned chunk is written immediately (split into bounded
    /// `CopyData` messages), so socket backpressure bounds memory use. The
    /// callback returns `None` to finish. If it returns an error, the client
    /// sends `CopyFail`, drains the server response, and returns the callback
    /// error.
    pub fn copy_in_stream<F>(&mut self, sql: &str, produce: F) -> Result<CopyResult, ClientError>
    where
        F: FnMut() -> Result<Option<Vec<u8>>, ClientError>,
    {
        self.copy_in_stream_with_format(sql, None, produce)
    }

    fn copy_in_with_format(
        &mut self,
        sql: &str,
        data: &[u8],
        expected_format: Option<CopyFormat>,
    ) -> Result<CopyResult, ClientError> {
        let mut offset = 0;
        self.copy_in_stream_with_format(sql, expected_format, || {
            if offset >= data.len() {
                return Ok(None);
            }
            let end = (offset + COPY_CHUNK).min(data.len());
            let chunk = data[offset..end].to_vec();
            offset = end;
            Ok(Some(chunk))
        })
    }

    fn copy_in_stream_with_format<F>(
        &mut self,
        sql: &str,
        expected_format: Option<CopyFormat>,
        mut produce: F,
    ) -> Result<CopyResult, ClientError>
    where
        F: FnMut() -> Result<Option<Vec<u8>>, ClientError>,
    {
        self.begin_copy_in(sql, expected_format)?;

        let mut callback_error: Option<ClientError> = None;
        loop {
            match produce() {
                Ok(Some(chunk)) => {
                    for part in chunk.chunks(COPY_CHUNK) {
                        self.send_bytes(&protocol::copy_data(part))?;
                    }
                }
                Ok(None) => {
                    self.send_bytes(&protocol::copy_done())?;
                    break;
                }
                Err(error) => {
                    self.send_bytes(&protocol::copy_fail(
                        "COPY FROM STDIN aborted by client callback",
                    ))?;
                    callback_error = Some(error);
                    break;
                }
            }
        }

        let server_result = self.finish_copy_in();
        match callback_error {
            Some(error) => Err(error),
            None => server_result,
        }
    }

    fn begin_copy_in(
        &mut self,
        sql: &str,
        expected_format: Option<CopyFormat>,
    ) -> Result<(), ClientError> {
        self.send_bytes(&encode_query(sql))?;

        let mut started = false;
        let mut error: Option<ClientError> = None;
        loop {
            match self.read_message()? {
                BackendMessage::CopyInResponse(response) => {
                    if let Some(expected) = expected_format
                        && response.format != expected
                    {
                        if error.is_none() {
                            error = Some(ClientError::Unsupported(format!(
                                "server requested {:?} COPY data, expected {expected:?}",
                                response.format
                            )));
                        }
                        self.send_bytes(&protocol::copy_fail("COPY format mismatch"))?;
                    } else {
                        started = true;
                        break;
                    }
                }
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.record_notice(fields);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    if error.is_none() {
                        error = Some(ClientError::Protocol(format!(
                            "unexpected message before COPY FROM STDIN: {other:?}"
                        )));
                    }
                }
            }
        }

        if let Some(error) = error {
            return Err(error);
        }
        if started {
            Ok(())
        } else {
            Err(ClientError::Protocol(
                "statement did not enter COPY FROM STDIN mode".to_owned(),
            ))
        }
    }

    fn finish_copy_in(&mut self) -> Result<CopyResult, ClientError> {
        let mut result = CopyResult::default();
        let mut error: Option<ClientError> = None;
        loop {
            match self.read_message()? {
                BackendMessage::CommandComplete(tag) => result.command_tag = Some(tag),
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.record_notice(fields);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::CopyData(_) | BackendMessage::CopyDone => {}
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    if error.is_none() {
                        error = Some(ClientError::Protocol(format!(
                            "unexpected message after COPY FROM STDIN: {other:?}"
                        )));
                    }
                }
            }
        }

        match error {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }

    /// Runs `sql` and returns the `COPY ... TO STDOUT` data.
    pub fn copy_out(&mut self, sql: &str) -> Result<CopyResult, ClientError> {
        self.copy_out_with_format(sql, None)
    }

    /// Streams `COPY ... TO STDOUT` data into `consume`.
    ///
    /// Each chunk is handed to the callback as it arrives and is not retained,
    /// so memory use is bounded by one protocol message. If the callback
    /// returns an error, the remaining COPY data is drained and the callback
    /// error is returned.
    pub fn copy_out_stream<F>(&mut self, sql: &str, consume: F) -> Result<CopyResult, ClientError>
    where
        F: FnMut(&[u8]) -> Result<(), ClientError>,
    {
        self.copy_out_stream_with_format(sql, None, consume)
    }

    fn copy_out_with_format(
        &mut self,
        sql: &str,
        expected_format: Option<CopyFormat>,
    ) -> Result<CopyResult, ClientError> {
        let mut data = Vec::new();
        let mut result = self.copy_out_stream_with_format(sql, expected_format, |chunk| {
            data.extend_from_slice(chunk);
            Ok(())
        })?;
        result.data = data;
        Ok(result)
    }

    fn copy_out_stream_with_format<F>(
        &mut self,
        sql: &str,
        expected_format: Option<CopyFormat>,
        mut consume: F,
    ) -> Result<CopyResult, ClientError>
    where
        F: FnMut(&[u8]) -> Result<(), ClientError>,
    {
        self.send_bytes(&encode_query(sql))?;

        let mut result = CopyResult::default();
        let mut started = false;
        let mut error: Option<ClientError> = None;
        let mut callback_error: Option<ClientError> = None;
        loop {
            match self.read_message()? {
                BackendMessage::CopyOutResponse(response) => {
                    if let Some(expected) = expected_format
                        && response.format != expected
                    {
                        if error.is_none() {
                            error = Some(ClientError::Unsupported(format!(
                                "server produced {:?} COPY data, expected {expected:?}",
                                response.format
                            )));
                        }
                    } else {
                        started = true;
                    }
                }
                BackendMessage::CopyData(data) => {
                    if callback_error.is_none()
                        && let Err(failure) = consume(&data)
                    {
                        callback_error = Some(failure);
                    }
                }
                BackendMessage::CopyDone => {}
                BackendMessage::CommandComplete(tag) => result.command_tag = Some(tag),
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.record_notice(fields);
                }
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::CopyInResponse(_) => {
                    if error.is_none() {
                        error = Some(ClientError::Unsupported(
                            "COPY FROM STDIN while waiting for COPY TO STDOUT".to_owned(),
                        ));
                    }
                    self.send_bytes(&protocol::copy_fail("expected COPY TO STDOUT"))?;
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                _ => {}
            }
        }

        if let Some(error) = callback_error {
            return Err(error);
        }
        if let Some(error) = error {
            return Err(error);
        }
        if !started {
            return Err(ClientError::Unsupported(
                "statement did not produce COPY TO STDOUT data".to_owned(),
            ));
        }
        Ok(result)
    }

    /// Runs a bidirectional `COPY` (`CopyBothResponse`) exchange.
    ///
    /// `produce` supplies outgoing chunks and returns `None` when the write
    /// side is finished; `consume` receives every server chunk in order. Data
    /// is written one produced chunk at a time, so socket backpressure bounds
    /// memory. A producer or consumer error ends the exchange and is returned
    /// after the server has been drained.
    pub fn copy_both<W, R>(
        &mut self,
        sql: &str,
        mut produce: W,
        mut consume: R,
    ) -> Result<CopyResult, ClientError>
    where
        W: FnMut() -> Result<Option<Vec<u8>>, ClientError>,
        R: FnMut(&[u8]) -> Result<(), ClientError>,
    {
        self.send_bytes(&encode_query(sql))?;

        let mut started = false;
        let mut error: Option<ClientError> = None;
        loop {
            match self.read_message()? {
                BackendMessage::CopyBothResponse(_) => {
                    started = true;
                    break;
                }
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => self.record_notice(fields),
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::ParameterStatus(..) => {}
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::CopyInResponse(_) => {
                    if error.is_none() {
                        error = Some(ClientError::Unsupported(
                            "COPY FROM STDIN where COPY BOTH was expected".to_owned(),
                        ));
                    }
                    self.send_bytes(&protocol::copy_fail("expected COPY BOTH"))?;
                }
                BackendMessage::CopyOutResponse(_) => {
                    if error.is_none() {
                        error = Some(ClientError::Unsupported(
                            "COPY TO STDOUT where COPY BOTH was expected".to_owned(),
                        ));
                    }
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    if error.is_none() {
                        error = Some(ClientError::Protocol(format!(
                            "unexpected message before COPY BOTH: {other:?}"
                        )));
                    }
                }
            }
        }
        if let Some(error) = error {
            return Err(error);
        }
        if !started {
            return Err(ClientError::Protocol(
                "statement did not enter COPY BOTH mode".to_owned(),
            ));
        }

        let mut result = CopyResult::default();
        let mut error: Option<ClientError> = None;
        let mut callback_error: Option<ClientError> = None;
        let mut producer_done = false;

        loop {
            if !producer_done && callback_error.is_none() {
                match produce() {
                    Ok(Some(chunk)) => {
                        for part in chunk.chunks(COPY_CHUNK) {
                            self.send_bytes(&protocol::copy_data(part))?;
                        }
                    }
                    Ok(None) => {
                        self.send_bytes(&protocol::copy_done())?;
                        producer_done = true;
                    }
                    Err(failure) => {
                        self.send_bytes(&protocol::copy_fail(
                            "COPY BOTH aborted by client callback",
                        ))?;
                        callback_error = Some(failure);
                        producer_done = true;
                    }
                }
            }

            match self.read_message()? {
                BackendMessage::CopyData(data) => {
                    let failure = if callback_error.is_none() && error.is_none() {
                        consume(&data).err()
                    } else {
                        None
                    };
                    if let Some(failure) = failure {
                        callback_error = Some(failure);
                        if !producer_done {
                            self.send_bytes(&protocol::copy_done())?;
                            producer_done = true;
                        }
                    }
                }
                BackendMessage::CopyDone => {}
                BackendMessage::CommandComplete(tag) => result.command_tag = Some(tag),
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => self.record_notice(fields),
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::ParameterStatus(..) => {}
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                other => {
                    if error.is_none() {
                        error = Some(ClientError::Protocol(format!(
                            "unexpected message during COPY BOTH: {other:?}"
                        )));
                    }
                }
            }
        }

        if let Some(error) = callback_error {
            return Err(error);
        }
        if let Some(error) = error {
            return Err(error);
        }
        Ok(result)
    }

    /// Runs `COPY ... FROM STDIN` with an option clause appended to `sql`.
    ///
    /// `sql` should name the target and any column list, without its own
    /// `WITH (...)` clause.
    pub fn copy_in_with_options(
        &mut self,
        sql: &str,
        options: &CopyOptions,
        data: &[u8],
    ) -> Result<CopyResult, ClientError> {
        let statement = format!("{sql} {}", options.to_sql_clause());
        self.copy_in(&statement, data)
    }

    /// Runs `COPY ... TO STDOUT` with an option clause appended to `sql`.
    pub fn copy_out_with_options(
        &mut self,
        sql: &str,
        options: &CopyOptions,
    ) -> Result<CopyResult, ClientError> {
        let statement = format!("{sql} {}", options.to_sql_clause());
        self.copy_out(&statement)
    }

    /// Sends rows as a binary COPY stream (`COPY ... FROM STDIN`).
    ///
    /// `sql` should request binary format, for example
    /// `COPY t FROM STDIN WITH (FORMAT binary)`.
    pub fn copy_in_binary(
        &mut self,
        sql: &str,
        rows: &[Vec<Option<Vec<u8>>>],
    ) -> Result<CopyResult, ClientError> {
        let data = encode_binary_copy(rows);
        self.copy_in_with_format(sql, &data, Some(CopyFormat::Binary))
    }

    /// Receives and decodes a binary `COPY ... TO STDOUT` stream.
    pub fn copy_out_binary(&mut self, sql: &str) -> Result<BinaryCopyResult, ClientError> {
        let result = self.copy_out_with_format(sql, Some(CopyFormat::Binary))?;
        let rows = decode_binary_copy(&result.data)?;
        Ok(BinaryCopyResult {
            command_tag: result.command_tag,
            rows,
        })
    }

    /// Streams `COPY ... TO STDOUT` data into `writer`.
    ///
    /// Each protocol chunk is written before the next is read, so the socket
    /// and writer provide backpressure. The writer is flushed at the end.
    pub fn copy_out_to(
        &mut self,
        sql: &str,
        mut writer: impl Write,
    ) -> Result<CopyResult, ClientError> {
        let result = self.copy_out_stream(sql, |chunk| {
            writer.write_all(chunk).map_err(ClientError::from_io)
        })?;
        writer.flush().map_err(ClientError::from_io)?;
        Ok(result)
    }

    /// Streams data from `reader` into `COPY ... FROM STDIN`.
    ///
    /// At most one bounded chunk is buffered at a time.
    pub fn copy_in_from(
        &mut self,
        sql: &str,
        mut reader: impl Read,
    ) -> Result<CopyResult, ClientError> {
        let mut buffer = vec![0u8; COPY_CHUNK];
        self.copy_in_stream(sql, || {
            let read = reader.read(&mut buffer).map_err(ClientError::from_io)?;
            if read == 0 {
                Ok(None)
            } else {
                Ok(Some(buffer[..read].to_vec()))
            }
        })
    }

    /// Enters pipeline mode.
    ///
    /// In pipeline mode, [`Self::send`] queues extended-query batches without
    /// waiting, [`Self::sync`] marks a synchronization point, and
    /// [`Self::read_results`] drains everything up to the matching
    /// `ReadyForQuery`.
    pub fn enter_pipeline(&mut self) -> Result<(), ClientError> {
        if self.in_pipeline {
            return Err(ClientError::Protocol("already in pipeline mode".to_owned()));
        }
        self.in_pipeline = true;
        self.pending_sync = false;
        Ok(())
    }

    /// Leaves pipeline mode once no synchronization is pending.
    pub fn exit_pipeline(&mut self) -> Result<(), ClientError> {
        if !self.in_pipeline {
            return Err(ClientError::Protocol("not in pipeline mode".to_owned()));
        }
        if self.pending_sync {
            return Err(ClientError::Protocol(
                "cannot leave pipeline mode before reading a pending sync".to_owned(),
            ));
        }
        self.in_pipeline = false;
        Ok(())
    }

    /// Queues one extended-query batch without sending `Sync`.
    ///
    /// Requires [`Self::enter_pipeline`]. Parameters use text format.
    pub fn send(&mut self, sql: &str, parameters: &[Option<&str>]) -> Result<(), ClientError> {
        if !self.in_pipeline {
            return Err(ClientError::Protocol(
                "send requires pipeline mode; call enter_pipeline first".to_owned(),
            ));
        }
        let encoded: Vec<Option<&[u8]>> = parameters
            .iter()
            .map(|parameter| parameter.map(str::as_bytes))
            .collect();
        let mut batch = Vec::new();
        batch.extend(protocol::parse("", sql, &[])?);
        batch.extend(protocol::bind("", "", &encoded, &[])?);
        batch.extend(protocol::describe(StatementTarget::Portal, ""));
        batch.extend(protocol::execute("", 0));
        self.send_bytes(&batch)
    }

    /// Sends `Sync` for the queued pipeline batches.
    pub fn sync(&mut self) -> Result<(), ClientError> {
        if !self.in_pipeline {
            return Err(ClientError::Protocol(
                "sync requires pipeline mode".to_owned(),
            ));
        }
        if self.pending_sync {
            return Err(ClientError::Protocol(
                "a previous sync is still pending".to_owned(),
            ));
        }
        self.send_bytes(&encode_sync())?;
        self.pending_sync = true;
        Ok(())
    }

    /// Drains pipelined results up to the `ReadyForQuery` for the last sync.
    pub fn read_results(&mut self) -> Result<Vec<QueryResult>, ClientError> {
        if !self.in_pipeline || !self.pending_sync {
            return Err(ClientError::Protocol(
                "read_results requires pipeline mode and a pending sync".to_owned(),
            ));
        }
        let result = self.collect_pipeline_results();
        self.pending_sync = false;
        result
    }

    /// Runs several parameterized statements in one pipeline.
    ///
    /// Every statement is queued as `Parse`/`Bind`/`Describe`/`Execute` and a
    /// single `Sync` follows. Results are returned in statement order. The
    /// first server error stops result collection; the rest of the pipeline is
    /// still drained to the `Sync` boundary.
    pub fn batch(
        &mut self,
        statements: &[(&str, &[Option<&str>])],
    ) -> Result<Vec<QueryResult>, ClientError> {
        if self.in_pipeline {
            return Err(ClientError::Protocol(
                "batch cannot run inside pipeline mode".to_owned(),
            ));
        }

        let mut wire = Vec::new();
        let mut local_names: BTreeMap<String, String> = BTreeMap::new();
        let mut new_statements: Vec<(String, String, usize)> = Vec::new();
        for (result_index, (sql, parameters)) in statements.iter().enumerate() {
            let name = if let Some(statement) = self.statement_cache.get(sql) {
                statement.name.clone()
            } else if let Some(name) = local_names.get(*sql) {
                name.clone()
            } else {
                let name = format!("__rusty_batch_{}", self.next_statement_name);
                self.next_statement_name += 1;
                local_names.insert((*sql).to_owned(), name.clone());
                new_statements.push(((*sql).to_owned(), name.clone(), result_index));
                wire.extend(protocol::parse(&name, sql, &[])?);
                name
            };

            let encoded: Vec<Option<&[u8]>> = parameters
                .iter()
                .map(|parameter| parameter.map(str::as_bytes))
                .collect();
            wire.extend(protocol::bind("", &name, &encoded, &[])?);
            wire.extend(protocol::describe(StatementTarget::Portal, ""));
            wire.extend(protocol::execute("", 0));
        }
        wire.extend(encode_sync());

        self.enter_pipeline()?;
        if let Err(error) = self.send_bytes(&wire) {
            let _ = self.exit_pipeline();
            return Err(error);
        }
        self.pending_sync = true;
        let results = self.read_results();
        let _ = self.exit_pipeline();
        let results = results?;

        for (sql, name, index) in new_statements {
            let columns = results
                .get(index)
                .map(|result| result.columns.clone())
                .unwrap_or_default();
            self.statement_cache.insert(
                sql,
                Statement {
                    name,
                    parameter_oids: Vec::new(),
                    columns,
                },
            );
        }
        Ok(results)
    }

    fn collect_pipeline_results(&mut self) -> Result<Vec<QueryResult>, ClientError> {
        let mut results = Vec::new();
        let mut current = QueryResult::default();
        let mut error: Option<ClientError> = None;

        loop {
            match self.read_message()? {
                BackendMessage::RowDescription(columns) => current.columns = columns,
                BackendMessage::DataRow(row) => current.rows.push(row),
                BackendMessage::CommandComplete(tag) => {
                    current.command_tag = Some(tag);
                    results.push(std::mem::take(&mut current));
                }
                BackendMessage::EmptyQueryResponse => results.push(QueryResult::default()),
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => self.record_notice(fields),
                BackendMessage::NotificationResponse(notification) => {
                    self.notifications.push(notification);
                }
                BackendMessage::ParameterStatus(..) => {}
                BackendMessage::BackendKeyData(process_id, secret_key) => {
                    self.cancel_token = Some(CancelToken {
                        process_id,
                        secret_key,
                    });
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::ParseComplete
                | BackendMessage::BindComplete
                | BackendMessage::CloseComplete
                | BackendMessage::NoData
                | BackendMessage::ParameterDescription(_)
                | BackendMessage::PortalSuspended
                | BackendMessage::NegotiateProtocolVersion { .. }
                | BackendMessage::Unknown { .. } => {}
                BackendMessage::CopyInResponse(_) => {
                    if error.is_none() {
                        error = Some(ClientError::Unsupported(
                            "COPY FROM STDIN in pipeline mode; use copy_in".to_owned(),
                        ));
                    }
                    self.send_bytes(&protocol::copy_fail(
                        "COPY FROM STDIN must be driven by copy_in",
                    ))?;
                }
                BackendMessage::CopyOutResponse(_) => {
                    if error.is_none() {
                        error = Some(ClientError::Unsupported(
                            "COPY TO STDOUT in pipeline mode; use copy_out".to_owned(),
                        ));
                    }
                }
                BackendMessage::CopyData(_) | BackendMessage::CopyDone => {}
                BackendMessage::CopyBothResponse(_) | BackendMessage::FunctionCallResponse(_) => {}
                BackendMessage::Authentication(_) => {
                    return Err(ClientError::Protocol(
                        "unexpected authentication message during a query".to_owned(),
                    ));
                }
            }
        }

        match error {
            Some(error) => Err(error),
            None => Ok(results),
        }
    }

    /// Queues a `Flush` message, forcing the server to send pending output.
    pub fn flush(&mut self) -> Result<(), ClientError> {
        self.send_bytes(&encode_flush())
    }

    /// Sets or clears the socket read timeout.
    ///
    /// Returns [`ClientError::Unsupported`] when the platform does not
    /// support socket timeouts.
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> Result<(), ClientError> {
        map_timeout_support(self.stream.set_read_timeout(timeout))
    }

    /// Sets or clears the socket write timeout.
    ///
    /// Returns [`ClientError::Unsupported`] when the platform does not
    /// support socket timeouts.
    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) -> Result<(), ClientError> {
        map_timeout_support(self.stream.set_write_timeout(timeout))
    }

    /// Sends `DISCARD ALL` and clears the local session state.
    ///
    /// Notifications, notices, the parameter snapshot and the prepared
    /// statement cache are cleared even when the server rejects the command.
    pub fn reset(&mut self) -> Result<(), ClientError> {
        let result = self.simple_query("DISCARD ALL").map(|_| ());
        self.parameters.clear();
        self.notices.clear();
        self.notifications.clear();
        self.prepared.clear();
        self.statement_cache.clear();
        self.in_pipeline = false;
        self.pending_sync = false;
        result
    }

    /// Runs `SELECT 1` with a five-second read timeout.
    pub fn ping(&mut self) -> Result<(), ClientError> {
        self.ping_timeout(Duration::from_secs(5))
    }

    /// Runs `SELECT 1` with an explicit read timeout.
    ///
    /// The socket read timeout is cleared afterwards, including on failure.
    pub fn ping_timeout(&mut self, timeout: Duration) -> Result<(), ClientError> {
        self.set_read_timeout(Some(timeout))?;
        let result = self.simple_query("SELECT 1").map(|_| ());
        let cleared = self.set_read_timeout(None);
        result.and(cleared)
    }

    /// Re-establishes the connection using the original options.
    ///
    /// Only I/O and timeout failures are retried, with exponential backoff from
    /// [`ClientOptions::retry`]. Notice and parameter handlers are preserved.
    pub fn reconnect(&mut self) -> Result<(), ClientError> {
        let attempts = self.options.retry.attempts.max(1);
        let mut notice_handler = self.notice_handler.take();
        let mut parameter_handler = self.parameter_handler.take();
        let mut last_error = None;

        for attempt in 0..attempts {
            match Self::connect(self.options.clone()) {
                Ok(mut fresh) => {
                    fresh.notice_handler = notice_handler.take();
                    fresh.parameter_handler = parameter_handler.take();
                    *self = fresh;
                    return Ok(());
                }
                Err(error) => {
                    if !retryable(&error) || attempt + 1 == attempts {
                        self.notice_handler = notice_handler;
                        self.parameter_handler = parameter_handler;
                        return Err(error);
                    }
                    last_error = Some(error);
                    std::thread::sleep(self.options.retry.delay(attempt));
                }
            }
        }

        self.notice_handler = notice_handler;
        self.parameter_handler = parameter_handler;
        Err(last_error.unwrap_or_else(|| {
            ClientError::Protocol("reconnect exhausted without an error".to_owned())
        }))
    }

    /// The `BackendKeyData` needed to cancel this connection's queries.
    pub fn cancel_token(&self) -> Option<CancelToken> {
        self.cancel_token
    }

    /// Sends a `CancelRequest` on a fresh connection.
    ///
    /// The request is sent in plaintext without SSL negotiation, as libpq
    /// does. It asks the server to cancel the query currently running on this
    /// connection, but does not wait for a result.
    pub fn cancel(&self) -> Result<(), ClientError> {
        let token = self.cancel_token.ok_or_else(|| {
            ClientError::Protocol("server has not sent BackendKeyData".to_owned())
        })?;
        let mut connection = self.target.connect()?;
        if self.target.connect_timeout.is_some() {
            connection.set_timeout(self.target.connect_timeout)?;
        }
        connection
            .write_all(&encode_cancel_request(token.process_id, token.secret_key))
            .map_err(ClientError::from_io)?;
        connection.flush().map_err(ClientError::from_io)?;
        Ok(())
    }

    /// Drains queued LISTEN/NOTIFY notifications.
    pub fn notifications(&mut self) -> Vec<Notification> {
        std::mem::take(&mut self.notifications)
    }

    /// Waits up to `timeout` for asynchronous notifications.
    ///
    /// Call this while the connection is idle. Already queued notifications are
    /// returned first; the socket is then polled until the deadline. The
    /// plaintext path probes in non-blocking mode, while TLS uses a read
    /// timeout for the remaining deadline so a record is never interrupted
    /// mid-frame.
    pub fn poll_notifications(
        &mut self,
        timeout: Duration,
    ) -> Result<Vec<Notification>, ClientError> {
        let mut received = std::mem::take(&mut self.notifications);
        let start = Instant::now();
        let deadline = start
            .checked_add(timeout)
            .unwrap_or_else(|| start + Duration::from_secs(86_400));
        while Instant::now() < deadline {
            let Some(message) = self.read_message_until(deadline)? else {
                break;
            };
            match message {
                BackendMessage::NotificationResponse(notification) => {
                    received.push(notification);
                }
                BackendMessage::NoticeResponse(fields) => self.record_notice(fields),
                BackendMessage::ParameterStatus(..) => {}
                BackendMessage::BackendKeyData(process_id, secret_key) => {
                    self.cancel_token = Some(CancelToken {
                        process_id,
                        secret_key,
                    });
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                }
                BackendMessage::ErrorResponse(fields) => {
                    return Err(fields.into_client_error());
                }
                _ => {}
            }
        }
        Ok(received)
    }

    /// Drains queued server notices.
    pub fn notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    /// Installs a callback invoked for every server notice as it arrives.
    ///
    /// Notices are still queued for [`Self::notices`].
    pub fn set_notice_handler(&mut self, handler: impl FnMut(&Notice) + Send + 'static) {
        self.notice_handler = Some(Box::new(handler));
    }

    /// Removes the notice callback.
    pub fn clear_notice_handler(&mut self) {
        self.notice_handler = None;
    }

    /// Installs a callback invoked for every `ParameterStatus` change.
    pub fn set_parameter_handler(&mut self, handler: impl FnMut(&str, &str) + Send + 'static) {
        self.parameter_handler = Some(Box::new(handler));
    }

    /// Removes the parameter-change callback.
    pub fn clear_parameter_handler(&mut self) {
        self.parameter_handler = None;
    }

    /// A copy of every run-time parameter reported so far.
    pub fn parameter_snapshot(&self) -> BTreeMap<String, String> {
        self.parameters.clone()
    }

    /// Current transaction status from the last `ReadyForQuery`.
    pub fn transaction_status(&self) -> TransactionStatus {
        self.transaction_status
    }

    /// Value of a run-time parameter reported by `ParameterStatus`.
    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.parameters.get(name).map(String::as_str)
    }

    /// All run-time parameters reported by the server.
    pub fn parameters(&self) -> &BTreeMap<String, String> {
        &self.parameters
    }

    /// Names of the prepared statements tracked on this connection.
    pub fn prepared_statements(&self) -> Vec<String> {
        self.prepared.iter().cloned().collect()
    }

    /// Sends `Terminate` and shuts the connection down.
    pub fn close(mut self) -> Result<(), ClientError> {
        let result = self.send_bytes(&encode_terminate());
        self.stream.shutdown();
        result
    }

    fn send_bytes(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        self.stream.write_all(bytes).map_err(ClientError::from_io)?;
        self.stream.flush().map_err(ClientError::from_io)
    }

    pub(crate) fn send_frontend(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        self.send_bytes(bytes)
    }

    pub(crate) fn read_backend(&mut self) -> Result<BackendMessage, ClientError> {
        self.read_message()
    }

    pub(crate) fn record_notice_fields(&mut self, fields: protocol::ErrorFields) {
        self.record_notice(fields);
    }

    pub(crate) fn push_notification(&mut self, notification: Notification) {
        self.notifications.push(notification);
    }

    pub(crate) fn set_transaction_status(&mut self, status: TransactionStatus) {
        self.transaction_status = status;
    }

    fn read_message(&mut self) -> Result<BackendMessage, ClientError> {
        let message = protocol::read_backend_message(&mut self.stream)?;
        if let BackendMessage::ParameterStatus(name, value) = &message {
            self.apply_parameter_status(name, value);
        }
        Ok(message)
    }

    fn apply_parameter_status(&mut self, name: &str, value: &str) {
        if let Some(handler) = self.parameter_handler.as_mut() {
            handler(name, value);
        }
        self.parameters.insert(name.to_owned(), value.to_owned());
    }

    pub(crate) fn read_message_until(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<BackendMessage>, ClientError> {
        match &mut self.stream {
            Transport::Plain(connection) => {
                connection.set_nonblocking(true)?;
                loop {
                    if Instant::now() >= deadline {
                        connection.set_nonblocking(false)?;
                        return Ok(None);
                    }
                    let mut first = [0u8; 1];
                    match connection.read(&mut first) {
                        Ok(0) => {
                            connection.set_nonblocking(false)?;
                            return Err(ClientError::Io(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "connection closed",
                            )));
                        }
                        Ok(_) => {
                            connection.set_nonblocking(false)?;
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            connection
                                .set_timeout(Some(remaining.max(Duration::from_millis(1))))?;
                            let result = {
                                let mut reader = io::Cursor::new(first).chain(&mut *connection);
                                protocol::read_backend_message(&mut reader)
                            };
                            let _ = connection.set_timeout(None);
                            return result.map(Some);
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                connection.set_nonblocking(false)?;
                                return Ok(None);
                            }
                            std::thread::sleep(remaining.min(Duration::from_millis(10)));
                        }
                        Err(error) => {
                            let _ = connection.set_nonblocking(false);
                            return Err(ClientError::from_io(error));
                        }
                    }
                }
            }
            Transport::Tls(stream) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(None);
                }
                stream.get_ref().set_timeout(Some(remaining))?;
                let result = protocol::read_backend_message(stream);
                let _ = stream.get_ref().set_timeout(None);
                match result {
                    Err(ClientError::Timeout) => Ok(None),
                    other => other.map(Some),
                }
            }
        }
    }

    fn record_notice(&mut self, fields: protocol::ErrorFields) {
        let notice = fields.into_notice();
        if let Some(handler) = self.notice_handler.as_mut() {
            handler(&notice);
        }
        self.notices.push(notice);
    }
}

/// Whether an `sslmode=allow` plaintext attempt failed because the server
/// requires SSL.
fn should_retry_with_ssl(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Db {
            code,
            message,
            ..
        } if code == "28000"
            && (message.contains("no pg_hba.conf entry")
                || message.contains("no encryption")
                || message.contains("requires SSL"))
    )
}

/// Negotiates TLS according to the effective mode, returning the transport to
/// use.
fn negotiate_tls(
    mut connection: Connection,
    options: &ClientOptions,
    mode: SslMode,
) -> Result<Transport, ClientError> {
    if mode == SslMode::Disable {
        return Ok(Transport::Plain(connection));
    }

    connection
        .write_all(&encode_ssl_request())
        .map_err(ClientError::from_io)?;
    connection.flush().map_err(ClientError::from_io)?;
    let mut answer = [0u8; 1];
    connection
        .read_exact(&mut answer)
        .map_err(ClientError::from_io)?;

    match answer[0] {
        b'N' => {
            if matches!(mode, SslMode::Prefer | SslMode::Allow) {
                Ok(Transport::Plain(connection))
            } else {
                Err(ClientError::Unsupported(format!(
                    "sslmode={} but the server does not support SSL",
                    sslmode_name(options.sslmode)
                )))
            }
        }
        b'S' => {
            if matches!(mode, SslMode::VerifyCa | SslMode::VerifyFull)
                && options.sslrootcert.is_none()
            {
                return Err(ClientError::Tls(format!(
                    "sslmode={} requires sslrootcert",
                    sslmode_name(options.sslmode)
                )));
            }
            let ca = load_ca_bundle(options)?;
            let identity = load_client_identity(options)?;
            let server_name = tls_server_name(options);
            // libpq checks the host name only for verify-full; require and
            // prefer verify the chain when a root certificate is present and
            // otherwise encrypt without authenticating the server.
            let config = ClientConfig {
                ca: ca.as_deref(),
                client_identity: identity.as_ref(),
                verify_hostname: mode == SslMode::VerifyFull,
                allow_unverified_certificate: ca.is_none()
                    && !matches!(mode, SslMode::VerifyCa | SslMode::VerifyFull),
                ..ClientConfig::default()
            };
            let stream = TlsConnector::connect_with_config(connection, &server_name, &config)?;
            Ok(Transport::Tls(Box::new(stream)))
        }
        other => Err(ClientError::Protocol(format!(
            "invalid SSLRequest response byte {other:#04x}"
        ))),
    }
}

fn sslmode_name(mode: SslMode) -> &'static str {
    match mode {
        SslMode::Disable => "disable",
        SslMode::Allow => "allow",
        SslMode::Prefer => "prefer",
        SslMode::Require => "require",
        SslMode::VerifyCa => "verify-ca",
        SslMode::VerifyFull => "verify-full",
    }
}

/// The name sent as SNI and checked against the server certificate.
fn tls_server_name(options: &ClientOptions) -> String {
    if options.host.starts_with('/') {
        "localhost".to_owned()
    } else {
        options.host.clone()
    }
}

/// Reads the configured PEM CA bundle.
pub(crate) fn load_ca_bundle(options: &ClientOptions) -> Result<Option<Vec<u8>>, ClientError> {
    options
        .sslrootcert
        .as_deref()
        .map(|path| {
            std::fs::read(path)
                .map_err(|error| ClientError::Tls(format!("cannot read sslrootcert: {error}")))
        })
        .transpose()
}

/// Loads and validates a client certificate chain and private key.
pub(crate) fn load_client_identity(
    options: &ClientOptions,
) -> Result<Option<CertificateKey>, ClientError> {
    match (&options.sslcert, &options.sslkey) {
        (None, None) => Ok(None),
        (Some(cert), Some(key)) => {
            let certificate = std::fs::read_to_string(cert)
                .map_err(|error| ClientError::Tls(format!("cannot read sslcert: {error}")))?;
            let key = std::fs::read_to_string(key)
                .map_err(|error| ClientError::Tls(format!("cannot read sslkey: {error}")))?;
            CertificateKey::from_pem(&certificate, &key)
                .map(Some)
                .map_err(ClientError::from)
        }
        _ => Err(ClientError::Tls(
            "sslcert and sslkey must be set together".to_owned(),
        )),
    }
}

fn retryable(error: &ClientError) -> bool {
    matches!(error, ClientError::Io(_) | ClientError::Timeout)
}

fn map_timeout_support(result: Result<(), ClientError>) -> Result<(), ClientError> {
    match result {
        Err(ClientError::Io(error)) if error.kind() == io::ErrorKind::Unsupported => {
            Err(ClientError::Unsupported(
                "socket timeouts are not supported on this platform".to_owned(),
            ))
        }
        other => other,
    }
}

fn encode_values(parameters: &[Value]) -> (Vec<FormatCode>, Vec<Option<Vec<u8>>>) {
    let formats = parameters.iter().map(Value::format).collect();
    let values = parameters.iter().map(Value::to_wire).collect();
    (formats, values)
}

fn required_password(options: &ClientOptions) -> Result<&str, ClientError> {
    options.password.as_deref().ok_or_else(|| {
        ClientError::Auth("server requested a password but none was supplied".to_owned())
    })
}

/// Builds the legacy MD5 password response: `md5` + md5(hex(md5(password+user)) + salt).
fn md5_password_response(password: &str, user: &str, salt: [u8; 4]) -> String {
    let mut inner = Vec::with_capacity(password.len() + user.len());
    inner.extend_from_slice(password.as_bytes());
    inner.extend_from_slice(user.as_bytes());
    let inner = md5::hex(&md5::digest(&inner));

    let mut outer = Vec::with_capacity(inner.len() + salt.len());
    outer.extend_from_slice(inner.as_bytes());
    outer.extend_from_slice(&salt);
    format!("md5{}", md5::hex(&md5::digest(&outer)))
}

fn scram_error(error: ScramError) -> ClientError {
    ClientError::Auth(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_response_matches_postgres_formula() {
        let salt = [1, 2, 3, 4];
        let expected_inner = md5::hex(&md5::digest(b"secretalice"));
        let mut outer = expected_inner.into_bytes();
        outer.extend_from_slice(&salt);
        let expected = format!("md5{}", md5::hex(&md5::digest(&outer)));
        assert_eq!(md5_password_response("secret", "alice", salt), expected);
        assert!(expected.starts_with("md5"));
        assert_eq!(expected.len(), 35);
    }
}
