//! The connection and query API.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::str;

use rusty_pgwire::{
    encode_cancel_request, encode_flush, encode_password, encode_query, encode_ssl_request,
    encode_startup, encode_sync, encode_terminate,
};
use rusty_tls::{CertificateKey, TlsConnector, TlsStream};

use crate::crypto::md5;
use crate::crypto::scram::{self, ScramClient, ScramError};
use crate::protocol::{
    self, Authentication, BackendMessage, Column, CopyResult, Notice, Notification, QueryResult,
    StatementTarget, TransactionStatus,
};
use crate::socket::{Connection, Target};
use crate::{ClientError, ClientOptions, SslMode};

/// COPY data is written to the server in chunks of this size.
const COPY_CHUNK: usize = 64 * 1024;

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

    fn shutdown(&mut self) {
        match self {
            Self::Plain(connection) => connection.shutdown(),
            Self::Tls(stream) => {
                let _ = stream.close();
                stream.get_ref().shutdown();
            }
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
#[derive(Debug)]
pub struct Client {
    stream: Transport,
    target: Target,
    parameters: BTreeMap<String, String>,
    cancel_token: Option<CancelToken>,
    transaction_status: TransactionStatus,
    notices: Vec<Notice>,
    notifications: Vec<Notification>,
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
        let target = Target::from_options(&options);
        let connection = target.connect()?;
        if options.connect_timeout.is_some() {
            connection.set_timeout(options.connect_timeout)?;
        }
        let stream = negotiate_tls(connection, &options)?;

        let mut client = Self {
            stream,
            target,
            parameters: BTreeMap::new(),
            cancel_token: None,
            transaction_status: TransactionStatus::Idle,
            notices: Vec::new(),
            notifications: Vec::new(),
        };

        let startup = client.startup(&options);
        // The connect timeout only covers connection and startup, like libpq.
        let cleared = client.stream.set_timeout(None);
        startup?;
        cleared?;
        Ok(client)
    }

    fn startup(&mut self, options: &ClientOptions) -> Result<(), ClientError> {
        let database = options.database.as_deref().unwrap_or(&options.user);
        let mut parameters = vec![("user", options.user.as_str()), ("database", database)];
        if let Some(application_name) = options.application_name.as_deref() {
            parameters.push(("application_name", application_name));
        }
        self.send(&encode_startup(&parameters))?;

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
                        self.send(&encode_password(&payload))?;
                    }
                    Authentication::Md5Password(salt) => {
                        let password = required_password(options)?;
                        let mut payload =
                            md5_password_response(password, &options.user, salt).into_bytes();
                        payload.push(0);
                        self.send(&encode_password(&payload))?;
                    }
                    Authentication::Sasl(mechanisms) => {
                        if !mechanisms.iter().any(|name| name == scram::MECHANISM) {
                            return Err(ClientError::Unsupported(format!(
                                "no supported SASL mechanism in {mechanisms:?}; \
                                 SCRAM-SHA-256-PLUS channel binding is not implemented"
                            )));
                        }
                        let password = required_password(options)?;
                        let scram = ScramClient::new(password);
                        let first = scram.client_first();
                        self.send(&protocol::sasl_initial_response(
                            scram::MECHANISM,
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
                        self.send(&encode_password(client_final.as_bytes()))?;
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
                BackendMessage::ParameterStatus(name, value) => {
                    self.parameters.insert(name, value);
                }
                BackendMessage::BackendKeyData(process_id, secret_key) => {
                    self.cancel_token = Some(CancelToken {
                        process_id,
                        secret_key,
                    });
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
                    self.notices.push(fields.into_notice());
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
        self.send(&encode_query(sql))?;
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
                    self.notices.push(fields.into_notice());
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
                    self.send(&protocol::copy_fail(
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
        batch.extend(protocol::parse("", sql, &[]));
        batch.extend(protocol::bind("", "", &encoded, &[]));
        batch.extend(protocol::describe(StatementTarget::Portal, ""));
        batch.extend(protocol::execute("", 0));
        batch.extend(encode_sync());
        self.send(&batch)?;
        self.collect_extended_result()
    }

    /// Prepares `sql` as `name`, returning its parameter and column metadata.
    pub fn prepare(
        &mut self,
        name: &str,
        sql: &str,
        parameter_oids: &[i32],
    ) -> Result<Statement, ClientError> {
        let mut batch = Vec::new();
        batch.extend(protocol::parse(name, sql, parameter_oids));
        batch.extend(protocol::describe(StatementTarget::Statement, name));
        batch.extend(encode_sync());
        self.send(&batch)?;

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
                    self.notices.push(fields.into_notice());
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
            None => Ok(statement),
        }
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
        batch.extend(protocol::bind("", statement, &encoded, &[]));
        batch.extend(protocol::describe(StatementTarget::Portal, ""));
        batch.extend(protocol::execute("", 0));
        batch.extend(encode_sync());
        self.send(&batch)?;
        self.collect_extended_result()
    }

    /// Closes a prepared statement on the server.
    pub fn close_prepared(&mut self, name: &str) -> Result<(), ClientError> {
        let mut batch = protocol::close(StatementTarget::Statement, name);
        batch.extend(encode_sync());
        self.send(&batch)?;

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
                    self.notices.push(fields.into_notice());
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
            None => Ok(()),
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
                    self.notices.push(fields.into_notice());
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
                    self.send(&protocol::copy_fail(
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
                BackendMessage::ParameterStatus(name, value) => {
                    self.parameters.insert(name, value);
                }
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
        self.send(&encode_query(sql))?;

        let mut started = false;
        let mut error: Option<ClientError> = None;
        loop {
            match self.read_message()? {
                BackendMessage::CopyInResponse(_) => {
                    started = true;
                    break;
                }
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.notices.push(fields.into_notice());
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
        if !started {
            return Err(ClientError::Protocol(
                "statement did not enter COPY FROM STDIN mode".to_owned(),
            ));
        }

        for chunk in data.chunks(COPY_CHUNK) {
            self.send(&protocol::copy_data(chunk))?;
        }
        self.send(&protocol::copy_done())?;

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
                    self.notices.push(fields.into_notice());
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
        self.send(&encode_query(sql))?;

        let mut result = CopyResult::default();
        let mut started = false;
        let mut error: Option<ClientError> = None;
        loop {
            match self.read_message()? {
                BackendMessage::CopyOutResponse(_) => started = true,
                BackendMessage::CopyData(data) => result.data.extend_from_slice(&data),
                BackendMessage::CopyDone => {}
                BackendMessage::CommandComplete(tag) => result.command_tag = Some(tag),
                BackendMessage::ErrorResponse(fields) => {
                    if error.is_none() {
                        error = Some(fields.into_client_error());
                    }
                }
                BackendMessage::NoticeResponse(fields) => {
                    self.notices.push(fields.into_notice());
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
                    self.send(&protocol::copy_fail("expected COPY TO STDOUT"))?;
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::Unknown { .. } => {}
                _ => {}
            }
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

    /// Queues a `Flush` message, forcing the server to send pending output.
    pub fn flush(&mut self) -> Result<(), ClientError> {
        self.send(&encode_flush())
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

    /// Drains queued server notices.
    pub fn notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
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

    /// Sends `Terminate` and shuts the connection down.
    pub fn close(mut self) -> Result<(), ClientError> {
        let result = self.send(&encode_terminate());
        self.stream.shutdown();
        result
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), ClientError> {
        self.stream.write_all(bytes).map_err(ClientError::from_io)?;
        self.stream.flush().map_err(ClientError::from_io)
    }

    fn read_message(&mut self) -> Result<BackendMessage, ClientError> {
        protocol::read_backend_message(&mut self.stream)
    }
}

/// Negotiates TLS according to `sslmode`, returning the transport to use.
fn negotiate_tls(
    mut connection: Connection,
    options: &ClientOptions,
) -> Result<Transport, ClientError> {
    if options.sslmode == SslMode::Disable {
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
            if options.sslmode == SslMode::Prefer {
                Ok(Transport::Plain(connection))
            } else {
                Err(ClientError::Unsupported(format!(
                    "sslmode={} but the server does not support SSL",
                    sslmode_name(options.sslmode)
                )))
            }
        }
        b'S' => {
            if matches!(options.sslmode, SslMode::VerifyCa | SslMode::VerifyFull)
                && options.sslrootcert.is_none()
            {
                return Err(ClientError::Tls(format!(
                    "sslmode={} requires sslrootcert",
                    sslmode_name(options.sslmode)
                )));
            }
            let ca = load_ca_bundle(options)?;
            // The material is validated here; the connector has no client
            // authentication parameter to send it with.
            let _identity = load_client_identity(options)?;
            let server_name = tls_server_name(options);
            let stream = TlsConnector::connect(connection, &server_name, ca.as_deref())?;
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
