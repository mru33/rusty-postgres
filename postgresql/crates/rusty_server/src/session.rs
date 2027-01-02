//! One client connection: startup handshake, simple query and the extended
//! protocol.
//!
//! The session is deliberately synchronous and blocking (thread per
//! connection, per ADR-0005). Malformed input never panics: every failure is
//! turned into an `ErrorResponse` or a clean disconnect.
//!
//! ## Authentication
//!
//! `SSLRequest` is answered with `'S'` when `ssl` is on and the connection is
//! upgraded with TLS 1.3 before the startup packet is read. Authentication is
//! selected by the `pg_hba.conf` rules (see [`crate::auth`]); without rules,
//! local and loopback connections use trust and remote connections require
//! TLS plus SCRAM-SHA-256. Remote plaintext connections are refused with
//! `28000` unless an HBA rule explicitly accepts them.
//!
//! ## Secrets
//!
//! `BackendKeyData` carries a process id and a secret key. The process id is
//! the OS pid plus a per-connection counter; the secret is a hash of that id,
//! the clock and [`std::collections::hash_map::RandomState`]'s OS-seeded key.
//! It is unpredictable to a remote client but is *not* a cryptographic
//! generator and will be replaced when real authentication lands.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rusty_tls::{ServerConfig, TlsAcceptor};

use rusty_pgwire::{
    CopyFormat, FieldDescription, FrontendMessage, PROTOCOL_VERSION_3_0, PgWireError,
    ReplicationMode, StartupError, StartupRequest, StatementTarget, TransactionStatus,
    authentication_ok, backend_key_data,
    bind_complete_into, close_complete_into, command_complete, command_complete_into,
    copy_both_response, copy_in_response, copy_out_response, data_row, data_row_into,
    empty_query_response, empty_query_response_into, error_response, negotiate_protocol_version,
    no_data_into, notification_response, parameter_description_into, parameter_status,
    parse_complete_into, parse_replication_parameters, portal_suspended_into,
    read_frontend_message, read_startup,
    ready_for_query, ready_for_query_into, row_description, row_description_into,
    row_description_with_formats_into,
};
use rusty_funcs::{
    CursorInfo, PreparedStatementInfo, SessionContext, SettingDetail,
};
use rusty_sql::ast::Statement;
use rusty_sql::{ParseError, parse_sql};
use rusty_txn::{IsolationLevel, LockOwner, SharedTransactions};
use rusty_types::Datum;
use rusty_types::TypeIo;

use crate::auth;
use crate::dispatch::{self, QueryResult};
use crate::engine::{ConnectionLimits, Engine, TxnContext, set_catalog_introspect_dir};
use crate::error::{DbError, sqlstate};
use crate::guc::{
    GUC_DEFINITIONS, GucContext, GucError, GucKind, GucMap, GucSource, definition as guc_definition,
};
use crate::notifications::{Notification, NotificationHub};
use crate::server::ServerState;
use crate::state::SessionState;
use crate::stats::{StatsHandle, fingerprint};

/// Where a connection came from.
#[derive(Clone, Debug)]
pub struct ConnectionInfo {
    /// Display form of the peer, such as `127.0.0.1:54321` or `unix socket`.
    pub peer: String,
    /// Whether the peer is a Unix-domain socket.
    pub local: bool,
    /// The TCP peer address, absent for Unix sockets.
    pub address: Option<IpAddr>,
    /// The TCP peer port, absent for Unix sockets.
    pub client_port: Option<i32>,
    /// The TCP local (server) address, absent for Unix sockets.
    pub server_address: Option<IpAddr>,
    /// The TCP local (server) port, absent for Unix sockets.
    pub server_port: Option<i32>,
}

/// A byte stream that can be moved to a connection thread.
pub(crate) trait Connection: Read + Write + Send {
    /// Returns a second write handle to the same stream when the transport
    /// supports it. This lets the asynchronous notification writer send frames
    /// while the session thread is blocked reading.
    fn try_clone_writer(&self) -> Option<Box<dyn Write + Send>>;
}

/// A plaintext TCP connection whose write half can be cloned.
pub(crate) struct TcpConnection(std::net::TcpStream);

impl TcpConnection {
    /// Wraps an accepted TCP stream.
    pub(crate) fn new(stream: std::net::TcpStream) -> Self {
        // Extended-protocol batches flush several small frames (ParseComplete,
        // BindComplete, RowDescription, rows, ...) before the client writes
        // again. Nagle's delayed flush interacting with the client's delayed
        // ACK would otherwise add a delayed-ACK pause at each flush boundary;
        // PostgreSQL disables Nagle for the same reason.
        let _ = stream.set_nodelay(true);
        Self(stream)
    }
}

impl Read for TcpConnection {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Write for TcpConnection {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Connection for TcpConnection {
    fn try_clone_writer(&self) -> Option<Box<dyn Write + Send>> {
        self.0
            .try_clone()
            .ok()
            .map(|stream| Box::new(stream) as Box<dyn Write + Send>)
    }
}

/// A plaintext Unix-domain connection whose write half can be cloned.
#[cfg(unix)]
pub(crate) struct UnixConnection(std::os::unix::net::UnixStream);

#[cfg(unix)]
impl UnixConnection {
    /// Wraps an accepted Unix-domain stream.
    pub(crate) fn new(stream: std::os::unix::net::UnixStream) -> Self {
        Self(stream)
    }
}

#[cfg(unix)]
impl Read for UnixConnection {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

#[cfg(unix)]
impl Write for UnixConnection {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(unix)]
impl Connection for UnixConnection {
    fn try_clone_writer(&self) -> Option<Box<dyn Write + Send>> {
        self.0
            .try_clone()
            .ok()
            .map(|stream| Box::new(stream) as Box<dyn Write + Send>)
    }
}

/// Wraps a transport whose write half cannot be cloned, such as TLS.
struct NoCloneConnection<T>(T);

impl<T: Read> Read for NoCloneConnection<T> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

impl<T: Write> Write for NoCloneConnection<T> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl<T: Read + Write + Send> Connection for NoCloneConnection<T> {
    fn try_clone_writer(&self) -> Option<Box<dyn Write + Send>> {
        None
    }
}

/// A write handle shared by the session thread and the notification thread.
#[derive(Clone)]
struct SharedWriter {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl SharedWriter {
    fn new(writer: Box<dyn Write + Send>) -> Self {
        Self {
            writer: Arc::new(Mutex::new(writer)),
        }
    }

    fn write_all(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut guard = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        guard.write_all(bytes)
    }

    fn flush(&self) -> std::io::Result<()> {
        let mut guard = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        guard.flush()
    }

    fn write_and_flush(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut guard = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        guard.write_all(bytes)?;
        guard.flush()
    }
}

/// Session-side reader plus the shared writer used for protocol responses.
///
/// When the stream's write half can be cloned, every write (from both the
/// session thread and the notification writer thread) goes through the mutex
/// so protocol frames never interleave.
struct Transport {
    reader: Box<dyn Connection>,
    writer: Option<SharedWriter>,
}

impl Transport {
    fn new(reader: Box<dyn Connection>) -> Self {
        let writer = reader.try_clone_writer().map(SharedWriter::new);
        Self { reader, writer }
    }

    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match &self.writer {
            Some(writer) => writer.write_all(bytes),
            None => self.reader.write_all(bytes),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &self.writer {
            Some(writer) => writer.flush(),
            None => self.reader.flush(),
        }
    }

    fn notification_writer(&self) -> Option<SharedWriter> {
        self.writer.clone()
    }
}

/// Writes queued notifications from the session's channel until it closes.
fn notification_writer_loop(receiver: Receiver<Notification>, writer: SharedWriter) {
    while let Ok(notification) = receiver.recv() {
        let frame = notification_response(
            notification.pid,
            &notification.channel,
            &notification.payload,
        );
        if writer.write_and_flush(&frame).is_err() {
            break;
        }
    }
}

/// TLS peer information captured during the handshake.
#[derive(Clone, Debug, Default)]
struct TlsPeerInfo {
    authenticated: bool,
    common_name: Option<String>,
}

/// The transport, startup parameters, replication mode, and connection metadata.
type StartupOutcome = Option<(
    Box<dyn Connection>,
    Vec<(String, String)>,
    Option<ReplicationMode>,
    bool,
    TlsPeerInfo,
)>;

/// Runs one connection to completion.
///
/// # Errors
///
/// Returns an I/O error when the socket itself fails. Protocol and SQL errors
/// are reported to the client and are not returned here.
pub fn run<Stream: Connection + 'static>(
    stream: Stream,
    info: ConnectionInfo,
    shared: Arc<ServerState>,
) -> std::io::Result<()> {
    let transport: Box<dyn Connection> = Box::new(stream);
    let Some((mut transport, parameters, replication, tls, peer)) =
        startup_phase(transport, &shared)?
    else {
        return Ok(());
    };

    let mut gucs = shared.config.gucs().clone();
    let mut user = None;
    let mut database = None;
    let mut application_name = None;
    let mut client_encoding = None;
    let mut startup_options = None;
    let replication_mode = replication.unwrap_or(ReplicationMode::False);

    for (name, value) in parameters {
        match name.as_str() {
            "user" => user = Some(value),
            "database" => database = Some(value),
            "application_name" => application_name = Some(value),
            "client_encoding" => client_encoding = Some(value),
            "options" => startup_options = Some(value),
            _ => {}
        }
    }

    let Some(user) = user.filter(|user| !user.is_empty()) else {
        let error = DbError::new(
            sqlstate::INVALID_AUTHORIZATION_SPECIFICATION,
            "no PostgreSQL user name specified in startup packet",
        )
        .fatal();
        let _ = transport.write_all(&error_response(&error.to_fields()));
        let _ = transport.flush();
        return Ok(());
    };
    let database = database
        .filter(|database| !database.is_empty())
        .unwrap_or_else(|| user.clone());

    // Apply per-database then per-role defaults to the new session; role
    // settings override database settings. Existing sessions are unaffected.
    if let Some(engine) = shared.engine() {
        let settings = match engine.session_settings(&database, &user) {
            Ok(settings) => settings,
            Err(error) => {
                let error = error.fatal();
                let _ = transport.write_all(&error_response(&error.to_fields()));
                let _ = transport.flush();
                return Ok(());
            }
        };
        for (name, value) in settings {
            if let Err(error) = gucs.set(&name, &value, GucSource::Startup) {
                let error = error.to_db_error().fatal();
                let _ = transport.write_all(&error_response(&error.to_fields()));
                let _ = transport.flush();
                return Ok(());
            }
        }
    }
    if let Some(options) = startup_options
        && let Err(error) = apply_startup_options(&mut gucs, &options)
    {
        let error = error.to_db_error().fatal();
        let _ = transport.write_all(&error_response(&error.to_fields()));
        let _ = transport.flush();
        return Ok(());
    }

    let channel_binding = if tls {
        shared.tls_channel_binding()
    } else {
        None
    };
    let connection = auth::ConnectionContext {
        local: info.local,
        address: info.address,
        tls,
        peer_authenticated: peer.authenticated,
        peer_common_name: peer.common_name,
    };
    if let Err(error) = auth::authenticate(
        &mut transport,
        shared.auth(),
        &connection,
        channel_binding,
        &database,
        &user,
    ) {
        let error = error.fatal();
        let _ = transport.write_all(&error_response(&error.to_fields()));
        let _ = transport.flush();
        return Ok(());
    }

    if let Some(engine) = shared.engine() {
        if let Err(error) = engine.check_database_connect(&database, &user) {
            let error = error.fatal();
            let _ = transport.write_all(&error_response(&error.to_fields()));
            let _ = transport.flush();
            return Ok(());
        }
        match engine.connection_limits(&database, &user) {
            Ok(limits) => {
                if let Some(error) =
                    connection_restriction_error(&limits, &user, &database, shared.stats())
                {
                    let error = error.fatal();
                    let _ = transport.write_all(&error_response(&error.to_fields()));
                    let _ = transport.flush();
                    return Ok(());
                }
            }
            Err(error) => {
                let error = error.fatal();
                let _ = transport.write_all(&error_response(&error.to_fields()));
                let _ = transport.flush();
                return Ok(());
            }
        }
    }

    if let Some(encoding) = client_encoding
        && let Err(error) = gucs.set("client_encoding", &encoding, GucSource::Startup)
    {
        let error = error.to_db_error().fatal();
        let _ = transport.write_all(&error_response(&error.to_fields()));
        let _ = transport.flush();
        return Ok(());
    }
    if let Some(application_name) = application_name {
        let _ = gucs.set("application_name", &application_name, GucSource::Startup);
    }
    let _ = gucs.set("session_authorization", &user, GucSource::Startup);

    let (backend_pid, secret_key) = shared.next_backend_key();
    let stats = shared.stats().clone();
    let mut state =
        SessionState::new(gucs, user, database, backend_pid, secret_key).with_stats(stats.clone());
    if let Some(engine) = shared.engine() {
        state.data_dir = Some(engine.data_dir().to_path_buf());
    }
    let client_port = info
        .peer
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<i32>().ok())
        .unwrap_or(-1);
    stats.session_connected(
        backend_pid,
        &state.database,
        &state.user,
        state.gucs.get("application_name").unwrap_or(""),
        info.address,
        client_port,
        tls,
    );
    let _activity = ActivityGuard {
        stats: stats.clone(),
        pid: backend_pid,
    };

    if state.gucs.get("log_connections") == Some("on") {
        eprintln!(
            "[rusty_server] connection from {} user={} database={} pid={} tls={}",
            info.peer, state.user, state.database, state.backend_pid, tls
        );
    }

    let mut out = Vec::new();
    out.extend(authentication_ok());
    for (name, value) in startup_parameters(&state) {
        out.extend(parameter_status(name, &value));
    }
    out.extend(backend_key_data(backend_pid, secret_key));
    out.extend(ready_for_query(TransactionStatus::Idle));
    transport.write_all(&out)?;
    transport.flush()?;

    // From here on all writes go through the shared writer so the
    // notification thread can deliver messages while this session is idle.
    let mut transport = Transport::new(transport);
    let mut notification_tx: Option<Sender<Notification>> = None;
    let notification_thread = match transport.notification_writer() {
        Some(writer) => {
            let (sender, receiver) = std::sync::mpsc::channel();
            notification_tx = Some(sender);
            Some(std::thread::spawn(move || {
                notification_writer_loop(receiver, writer);
            }))
        }
        None => None,
    };

    let isolation = IsolationLevel::parse(
        state
            .gucs
            .get("default_transaction_isolation")
            .unwrap_or("read committed"),
    )
    .unwrap_or_default();
    let transactions = shared.transactions();
    let cancel = transactions.register_backend(backend_pid);
    let terminate = Arc::new(AtomicBool::new(false));
    shared.register_cancel(
        backend_pid,
        secret_key,
        Arc::clone(&cancel),
        Arc::clone(&terminate),
    );
    let _cancel_guard = CancelRegistryGuard {
        shared: Arc::clone(&shared),
        pid: backend_pid,
    };
    let pending_notifications: Arc<Mutex<Vec<Notification>>> = Arc::new(Mutex::new(Vec::new()));
    let notify_pending = Arc::clone(&pending_notifications);
    let notify_provider: rusty_funcs::NotifyProvider = Arc::new(move |channel, payload| {
        notify_pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Notification {
                pid: backend_pid,
                channel,
                payload,
            });
    });
    let cancel_state = Arc::clone(&shared);
    let cancel_backend_provider: rusty_funcs::BackendControl =
        Arc::new(move |pid| cancel_state.cancel_backend(pid));
    let terminate_state = Arc::clone(&shared);
    let terminate_backend_provider: rusty_funcs::BackendControl =
        Arc::new(move |pid| terminate_state.terminate_backend(pid));
    let initial_context = SessionContext {
        user: String::new(),
        session_user: String::new(),
        database: state.database.clone(),
        current_schema: String::new(),
        backend_pid,
        settings: Vec::new(),
        listening_channels: Vec::new(),
        notify: Some(Arc::clone(&notify_provider)),
        data_directory: state
            .data_dir
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        cancel: Some(Arc::clone(&cancel)),
        cancel_backend: Some(Arc::clone(&cancel_backend_provider)),
        terminate_backend: Some(Arc::clone(&terminate_backend_provider)),
        setting_details: Vec::new(),
        prepared_statements: Vec::new(),
        cursors: Vec::new(),
        server_addr: info.server_address.map(|addr| addr.to_string()),
        server_port: info.server_port,
        client_addr: info.address.map(|addr| addr.to_string()),
        client_port: info.client_port,
    };
    let mut session = Session {
        engine: shared.engine(),
        shared: Arc::clone(&shared),
        stats,
        txn: TxnContext {
            isolation,
            backend_pid,
            user: state.user.clone(),
            database: state.database.clone(),
            ..TxnContext::default()
        },
        transactions,
        cancel,
        terminate,
        statement_started: Instant::now(),
        state,
        copy_in: None,
        prepared: BTreeMap::new(),
        sql_prepared: BTreeMap::new(),
        portals: BTreeMap::new(),
        extended_error: false,
        cursors: BTreeMap::new(),
        replication: replication_mode,
        replication_streaming: false,
        notifications: shared.notifications(),
        pending_notifications,
        listening_channels: BTreeSet::new(),
        notify_tx: notification_tx,
        client_addr: info.address.map(|addr| addr.to_string()),
        client_port: info.client_port,
        server_addr: info.server_address.map(|addr| addr.to_string()),
        server_port: info.server_port,
        prepared_revision: 0,
        cursors_revision: 0,
        guc_cache_generation: u64::MAX,
        prepared_cache_revision: u64::MAX,
        cursors_cache_revision: u64::MAX,
        context: initial_context,
        notify_provider,
        cancel_backend_provider,
        terminate_backend_provider,
    };

    // Reused across frontend messages; see the capacity reset after each flush.
    let mut out = Vec::new();

    loop {
        let message = match read_frontend_message(&mut transport.reader) {
            Ok(message) => message,
            Err(PgWireError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
                let protocol = DbError::protocol_violation(error.to_string());
                let _ = transport.write_all(&error_response(&protocol.to_fields()));
                skip_to_sync(&mut transport.reader);
                let _ = transport.write_all(&ready_for_query(session.state.tx_status));
                let _ = transport.flush();
                continue;
            }
            Err(PgWireError::Io(error)) => {
                if error.kind() != std::io::ErrorKind::UnexpectedEof {
                    eprintln!("[rusty_server] connection read error: {error}");
                }
                break;
            }
            Err(PgWireError::TooLarge { len, max }) => {
                let error = DbError::new(
                    sqlstate::CONFIGURATION_LIMIT_EXCEEDED,
                    format!("message of {len} bytes exceeds the maximum of {max}"),
                );
                let _ = transport.write_all(&error_response(&error.to_fields()));
                let _ = transport.flush();
                break;
            }
            Err(PgWireError::Protocol(reason)) => {
                let error = DbError::protocol_violation(reason);
                let _ = transport.write_all(&error_response(&error.to_fields()));
                skip_to_sync(&mut transport.reader);
                let _ = transport.write_all(&ready_for_query(session.state.tx_status));
                let _ = transport.flush();
                continue;
            }
            Err(PgWireError::InvalidUtf8) => {
                let error = DbError::new("22021", "invalid UTF-8 in protocol message");
                let _ = transport.write_all(&error_response(&error.to_fields()));
                let _ = transport.flush();
                break;
            }
        };

        if session.termination_requested() {
            let error = Session::termination_error();
            let _ = transport.write_all(&error_response(&error.to_fields()));
            let _ = transport.flush();
            break;
        }
        // The buffer is cleared after each flush; clear again defensively in
        // case an earlier branch left bytes in it.
        out.clear();
        let terminate = session.handle(message, &mut out);
        if session.termination_requested() {
            let error = Session::termination_error();
            let _ = transport.write_all(&error_response(&error.to_fields()));
            let _ = transport.flush();
            break;
        }
        transport.write_all(&out)?;
        transport.flush()?;
        // A single message can materialize a very large result set; do not
        // pin that capacity for the life of the connection.
        if out.capacity() > OUTPUT_BUFFER_MAX_RETAINED {
            out = Vec::new();
        } else {
            out.clear();
        }
        if terminate {
            break;
        }
    }

    session.notifications.unlisten_all(session.state.backend_pid);
    // An open transaction is rolled back when the connection ends.
    if let Some(engine) = session.engine.clone() {
        let _ = engine.rollback(&mut session.txn);
        let _ = engine.drop_temporary(session.state.backend_pid);
    }
    rusty_funcs::replication::cleanup_temporary_slots(session.state.backend_pid);
    rusty_funcs::origin::cleanup_origin_session(session.state.backend_pid);
    session
        .transactions
        .unregister_backend(session.state.backend_pid);

    if session.state.gucs.get("log_connections") == Some("on") {
        eprintln!(
            "[rusty_server] disconnect pid={} user={}",
            session.state.backend_pid, session.state.user
        );
    }
    drop(session);
    if let Some(handle) = notification_thread {
        let _ = handle.join();
    }
    Ok(())
}

/// Reads startup packets until a real `StartupMessage` arrives.
///
/// An `SSLRequest` is answered with `'S'` and upgraded to TLS when `ssl` is
/// enabled, and with `'N'` otherwise. A `GSSENCRequest` is answered with `'N'`
/// and a `CancelRequest` ends the connection.
fn startup_phase(
    mut transport: Box<dyn Connection>,
    shared: &ServerState,
) -> std::io::Result<StartupOutcome> {
    let mut tls = false;
    let mut peer = TlsPeerInfo::default();
    loop {
        match read_startup(&mut transport) {
            Ok(StartupRequest::Startup {
                protocol_version,
                parameters,
            }) => {
                let replication = match parse_replication_parameters(&parameters) {
                    Ok(replication) => replication,
                    Err(value) => {
                        let error = StartupError::invalid_replication(value).to_pg_error();
                        transport.write_all(&error.encode())?;
                        transport.flush()?;
                        return Ok(None);
                    }
                };
                if (protocol_version >> 16) == 3 && (protocol_version & 0xffff) > 0 {
                    let unrecognized: Vec<&str> = parameters
                        .iter()
                        .filter(|(key, _)| key.starts_with("_pq_."))
                        .map(|(key, _)| key.as_str())
                        .collect();
                    transport.write_all(&negotiate_protocol_version(
                        PROTOCOL_VERSION_3_0,
                        &unrecognized,
                    ))?;
                    transport.flush()?;
                }
                return Ok(Some((transport, parameters, replication, tls, peer)));
            }
            Ok(StartupRequest::Ssl) => {
                if tls {
                    let error =
                        DbError::new(sqlstate::PROTOCOL_VIOLATION, "duplicate SSLRequest").fatal();
                    let _ = transport.write_all(&error_response(&error.to_fields()));
                    let _ = transport.flush();
                    return Ok(None);
                }
                if shared.ssl_enabled() {
                    transport.write_all(b"S")?;
                    transport.flush()?;
                    let identity = shared.tls_identity();
                    let mut tls_config = ServerConfig::new(&identity);
                    tls_config.client_ca = shared.tls_client_ca();
                    match TlsAcceptor::accept_with_config(transport, &tls_config) {
                        Ok(stream) => {
                            peer = TlsPeerInfo {
                                authenticated: stream.peer_authenticated(),
                                common_name: stream.peer_common_name().map(str::to_owned),
                            };
                            transport = Box::new(NoCloneConnection(stream));
                            tls = true;
                        }
                        Err(error) => {
                            eprintln!("[rusty_server] TLS handshake failed: {error}");
                            return Ok(None);
                        }
                    }
                } else {
                    transport.write_all(b"N")?;
                    transport.flush()?;
                }
            }
            Ok(StartupRequest::GssEnc) => {
                transport.write_all(b"N")?;
                transport.flush()?;
            }
            Ok(StartupRequest::Cancel {
                process_id,
                secret_key,
            }) => {
                let requested = shared.request_cancel(process_id, secret_key);
                if !requested {
                    eprintln!(
                        "[rusty_server] cancel request for pid {process_id} did not match an active backend"
                    );
                }
                return Ok(None);
            }
            Err(PgWireError::Io(error)) => {
                if error.kind() == std::io::ErrorKind::UnexpectedEof {
                    return Ok(None);
                }
                return Err(error);
            }
            Err(error) => {
                let db_error = DbError::new(
                    sqlstate::PROTOCOL_VIOLATION,
                    format!("invalid startup packet: {error}"),
                )
                .fatal();
                let _ = transport.write_all(&error_response(&db_error.to_fields()));
                let _ = transport.flush();
                return Ok(None);
            }
        }
    }
}

/// Splits a startup `options` string into words, honoring quotes and
/// backslash escapes the way the postmaster does.
fn split_options(options: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut characters = options.chars();
    while let Some(character) = characters.next() {
        match quote {
            Some(active) => {
                if character == active {
                    quote = None;
                } else if character == '\\' && active == '"' {
                    if let Some(next) = characters.next() {
                        current.push(next);
                    }
                } else {
                    current.push(character);
                }
            }
            None => match character {
                '\'' | '"' => quote = Some(character),
                '\\' => {
                    if let Some(next) = characters.next() {
                        current.push(next);
                    }
                }
                character if character.is_whitespace() => {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(character),
            },
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Applies `-c name=value` settings from the startup packet's `options`.
fn apply_startup_options(gucs: &mut GucMap, options: &str) -> Result<(), GucError> {
    let tokens = split_options(options);
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        let setting: Option<String> = if token == "-c" || token == "--config" {
            index += 1;
            tokens.get(index).cloned()
        } else if let Some(rest) = token.strip_prefix("-c") {
            (!rest.is_empty()).then(|| rest.to_owned())
        } else if let Some(rest) = token.strip_prefix("--") {
            rest.contains('=').then(|| rest.to_owned())
        } else {
            None
        };
        if let Some(setting) = setting
            && let Some((name, value)) = setting.split_once('=')
        {
            gucs.set(name.trim(), value.trim(), GucSource::Startup)?;
        }
        index += 1;
    }
    Ok(())
}

/// The `ParameterStatus` set sent after authentication, in PostgreSQL's
/// customary order.
fn startup_parameters(state: &SessionState) -> Vec<(&'static str, String)> {
    let get = |name: &str| state.gucs.get(name).unwrap_or("").to_owned();
    vec![
        ("server_version", get("server_version")),
        ("server_encoding", get("server_encoding")),
        ("client_encoding", get("client_encoding")),
        ("DateStyle", get("datestyle")),
        ("TimeZone", get("timezone")),
        ("integer_datetimes", get("integer_datetimes")),
        (
            "standard_conforming_strings",
            get("standard_conforming_strings"),
        ),
        ("intervalstyle", get("intervalstyle")),
        ("is_superuser", get("is_superuser")),
        ("session_authorization", state.user.clone()),
        ("application_name", get("application_name")),
        ("in_hot_standby", get("in_hot_standby")),
        ("search_path", get("search_path")),
        (
            "default_transaction_read_only",
            get("default_transaction_read_only"),
        ),
        ("scram_iterations", get("scram_iterations")),
    ]
}

/// A statement prepared with the extended protocol.
struct PreparedStatement {
    /// The parsed statement; `None` for an empty query.
    ///
    /// Shared by every portal bound from this statement so `Bind` and
    /// re-execution never clone the AST.
    statement: Option<Arc<Statement>>,
    /// Original query text supplied by `Parse`.
    query: String,
    /// Parameter type OIDs supplied by `Parse`.
    parameter_types: Vec<i32>,
    /// Result shape. The outer [`Option`] is `None` until the shape is first
    /// needed (a `Describe`, binary parameter inference or a multi-format
    /// `Bind`); once computed the inner value is `None` for statements that
    /// return no columns and `Some(fields)` for row-returning ones. The shape
    /// is shared with bound portals.
    fields: Option<Option<Arc<Vec<FieldDescription>>>>,
    /// Creation time as seconds since the Unix epoch.
    prepare_time: u64,
}

/// A statement prepared with the SQL `PREPARE` command.
#[derive(Clone)]
struct SqlPreparedStatement {
    /// The parsed inner statement.
    statement: Statement,
    /// Text shown in `pg_prepared_statements.statement`.
    statement_text: String,
    /// Expected parameter type names.
    parameter_types: Vec<String>,
    /// Creation time as seconds since the Unix epoch.
    prepare_time: u64,
}

/// Returns the current Unix time in seconds.
fn unix_time_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Renders a parsed type name from a SQL `PREPARE` declaration.
fn type_name_text(name: &rusty_sql::ast::TypeName) -> String {
    let mut text = name.words.join(" ");
    for _ in &name.array_dims {
        text.push_str("[]");
    }
    text
}

/// Builds the full `pg_settings` metadata rows for a GUC map.
fn build_setting_details(gucs: &GucMap) -> Vec<SettingDetail> {
    let mut names: BTreeSet<String> = GUC_DEFINITIONS
        .iter()
        .map(|definition| definition.name.to_owned())
        .collect();
    names.extend(gucs.settings().map(|(name, _)| name.to_owned()));
    names
        .into_iter()
        .map(|name| {
            let definition = guc_definition(&name);
            let setting = gucs
                .get(&name)
                .map(str::to_owned)
                .or_else(|| definition.map(|def| def.default_value.to_owned()))
                .unwrap_or_default();
            let context = definition.map(|def| {
                match def.context {
                    GucContext::Internal => "internal",
                    GucContext::Postmaster => "postmaster",
                    GucContext::Sighup => "sighup",
                    GucContext::Backend => "backend",
                    GucContext::Superuser => "superuser",
                    GucContext::User => "user",
                }
                .to_owned()
            });
            let vartype = definition.map(|def| {
                match def.kind {
                    GucKind::Bool => "bool",
                    GucKind::Integer => "integer",
                    GucKind::Real => "real",
                    GucKind::Enum(_) => "enum",
                    GucKind::String => "string",
                }
                .to_owned()
            });
            let enumvals = definition.and_then(|def| match def.kind {
                GucKind::Enum(values) => {
                    Some(values.iter().map(|value| (*value).to_owned()).collect())
                }
                _ => None,
            });
            let source = gucs.source(&name).map(|source| {
                match source {
                    GucSource::Default => "default",
                    GucSource::ConfigurationFile => "configuration file",
                    GucSource::CommandLine => "command line",
                    GucSource::Startup => "client",
                    GucSource::Session => "session",
                }
                .to_owned()
            });
            SettingDetail {
                name,
                setting: setting.clone(),
                unit: None,
                category: None,
                short_desc: definition.map(|def| def.description.to_owned()),
                extra_desc: None,
                context,
                vartype,
                source,
                min_val: None,
                max_val: None,
                enumvals,
                boot_val: definition.map(|def| def.default_value.to_owned()),
                reset_val: Some(setting),
                sourcefile: None,
                sourceline: None,
                pending_restart: false,
            }
        })
        .collect()
}

/// A bound portal.
struct Portal {
    /// Name of the prepared statement this portal was bound from.
    statement_name: String,
    /// The statement this portal runs, shared with the prepared statement.
    statement: Option<Arc<Statement>>,
    /// Bound parameters.
    params: Vec<Datum>,
    /// Result shape, shared with the prepared statement until execution
    /// produces the authoritative result columns.
    fields: Option<Arc<Vec<FieldDescription>>>,
    /// Per-column result format codes from `Bind` (`0` = text, `1` = binary).
    /// Empty means all text; a single entry applies to every column.
    result_formats: Vec<i16>,
    /// Materialized rows, present until the portal is exhausted.
    rows: Option<Vec<Vec<Datum>>>,
    /// How many rows were already sent.
    position: usize,
    /// Command tag for the completed statement.
    tag: String,
    /// Whether the portal already completed.
    done: bool,
}

fn wal_keepalive_message(wal_end: u64, reply_requested: bool) -> Vec<u8> {
    // Primary keepalive message: 'k' | walEnd(8) | serverTime(8) | replyRequested(1)
    let mut msg = Vec::with_capacity(1 + 8 + 8 + 1);
    msg.push(b'k');
    msg.extend_from_slice(&wal_end.to_be_bytes());
    msg.extend_from_slice(&pg_timestamp_now().to_be_bytes());
    msg.push(u8::from(reply_requested));
    msg
}

fn pg_timestamp_now() -> i64 {
    // PostgreSQL epoch is 2000-01-01 00:00:00 UTC.
    // Microseconds between Unix epoch (1970) and Postgres epoch (2000) = 946684800 seconds.
    const USEC_FROM_UNIX_TO_PG: i64 = 946_684_800 * 1_000_000;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let usec = now.as_secs() as i64 * 1_000_000 + i64::from(now.subsec_micros());
    usec - USEC_FROM_UNIX_TO_PG
}

/// Decoded `Bind` payload.
/// Discards frontend messages up to and including the next `Sync`.
///
/// Used after an extended-protocol error so the connection stays in a known
/// state, matching PostgreSQL.
fn skip_to_sync(transport: &mut impl std::io::Read) {
    for _ in 0..256 {
        match read_frontend_message(&mut *transport) {
            Ok(FrontendMessage::Sync) | Ok(FrontendMessage::Terminate) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

#[allow(dead_code)]
struct BindData {
    portal: String,
    statement: String,
    parameter_formats: Vec<i16>,
    parameters: Vec<Option<Vec<u8>>>,
    result_formats: Vec<i16>,
}

/// A `COPY ... FROM STDIN` operation waiting for its data.
struct CopyInState {
    statement: rusty_sql::ast::CopyStmt,
    data: Vec<u8>,
}

/// Checks connection-time restrictions for a new session.
///
/// Runs after authentication and before the session is registered in the
/// statistics table, so rejected connections never count toward limits.
fn connection_restriction_error(
    limits: &ConnectionLimits,
    user: &str,
    database: &str,
    stats: &StatsHandle,
) -> Option<DbError> {
    if !limits.role_login {
        return Some(DbError::new(
            sqlstate::INVALID_AUTHORIZATION_SPECIFICATION,
            format!("role \"{user}\" is not permitted to log in"),
        ));
    }
    if role_valid_until_expired(limits.role_valid_until.as_deref()) {
        return Some(DbError::new(
            sqlstate::INVALID_AUTHORIZATION_SPECIFICATION,
            format!("user \"{user}\" has expired"),
        ));
    }
    if !limits.allow_connections {
        return Some(DbError::new(
            sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("database \"{database}\" is not currently accepting connections"),
        ));
    }
    if !limits.role_superuser {
        if limits.role_limit >= 0
            && stats.active_for_user(user) >= i64::from(limits.role_limit)
        {
            return Some(DbError::new(
                sqlstate::TOO_MANY_CONNECTIONS,
                format!("too many connections for role \"{user}\""),
            ));
        }
        if limits.database_limit >= 0
            && stats.active_for_database(database) >= i64::from(limits.database_limit)
        {
            return Some(DbError::new(
                sqlstate::TOO_MANY_CONNECTIONS,
                format!("too many connections for database \"{database}\""),
            ));
        }
    }
    None
}

/// Whether a role's `VALID UNTIL` timestamp has passed.
fn role_valid_until_expired(valid_until: Option<&str>) -> bool {
    let Some(text) = valid_until else {
        return false;
    };
    let text = text.trim().trim_matches('\'');
    if text.is_empty() || text.eq_ignore_ascii_case("infinity") {
        return false;
    }
    let Ok(until) = text.parse::<rusty_types::datetime::TimestampTz>() else {
        return false;
    };
    if !until.is_finite() {
        return until == rusty_types::datetime::TimestampTz::NEG_INFINITY;
    }
    let now_micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
        - 946_684_800_i64 * 1_000_000;
    until.micros() < now_micros
}

/// Removes a session from `pg_stat_activity` when the connection ends.
struct ActivityGuard {
    stats: StatsHandle,
    pid: i32,
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.stats.session_disconnected(self.pid);
    }
}

/// Removes a session from the cancel-key registry when the connection ends.
struct CancelRegistryGuard {
    shared: Arc<ServerState>,
    pid: i32,
}

impl Drop for CancelRegistryGuard {
    fn drop(&mut self) {
        self.shared.unregister_cancel(self.pid);
    }
}

/// Clears the thread-local cancellation flag installed while a statement runs.
struct CancelFlagGuard;

impl Drop for CancelFlagGuard {
    fn drop(&mut self) {
        rusty_funcs::set_cancel_flag(None);
    }
}

/// Watches one statement's deadline and sets the session cancel flag when it
/// expires.
///
/// The watchdog is a lightweight thread blocked on a condition variable, so
/// stopping it when the statement finishes returns immediately instead of
/// waiting for the deadline.
struct StatementTimer {
    stop: Arc<(Mutex<bool>, std::sync::Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StatementTimer {
    /// Starts a watchdog that sets `cancel` (and `timed_out`) after `timeout`.
    fn start(cancel: Arc<AtomicBool>, timed_out: Arc<AtomicBool>, timeout: Duration) -> Self {
        let stop = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let (lock, condvar) = &*thread_stop;
            let mut stopped = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let started = Instant::now();
            loop {
                if *stopped {
                    return;
                }
                let elapsed = started.elapsed();
                if elapsed >= timeout {
                    timed_out.store(true, Ordering::SeqCst);
                    cancel.store(true, Ordering::SeqCst);
                    return;
                }
                let (guard, wait) = condvar
                    .wait_timeout(stopped, timeout - elapsed)
                    .unwrap_or_else(PoisonError::into_inner);
                stopped = guard;
                if *stopped {
                    return;
                }
                if wait.timed_out() && started.elapsed() >= timeout {
                    timed_out.store(true, Ordering::SeqCst);
                    cancel.store(true, Ordering::SeqCst);
                    return;
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    /// Stops the watchdog and joins its thread without waiting for the
    /// deadline to elapse.
    fn stop(&mut self) {
        {
            let (lock, condvar) = &*self.stop;
            *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
            condvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StatementTimer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A materialized SQL cursor.
struct CursorState {
    fields: Vec<FieldDescription>,
    rows: Vec<Vec<Datum>>,
    position: usize,
    /// Deparsed query text shown in `pg_cursors`.
    statement: String,
    /// Whether the cursor was declared `WITH HOLD`.
    is_holdable: bool,
    /// Whether the cursor was declared `BINARY`.
    is_binary: bool,
    /// Whether the cursor was declared `SCROLL`.
    is_scrollable: bool,
    /// Declaration time as seconds since the Unix epoch.
    creation_time: u64,
}

/// The state of one connection after startup.
struct Session {
    state: SessionState,
    engine: Option<Arc<Engine>>,
    shared: Arc<ServerState>,
    stats: StatsHandle,
    txn: TxnContext,
    transactions: Arc<SharedTransactions>,
    cancel: Arc<AtomicBool>,
    terminate: Arc<AtomicBool>,
    statement_started: Instant,
    copy_in: Option<CopyInState>,
    prepared: BTreeMap<String, PreparedStatement>,
    sql_prepared: BTreeMap<String, SqlPreparedStatement>,
    portals: BTreeMap<String, Portal>,
    extended_error: bool,
    cursors: BTreeMap<String, CursorState>,
    replication: ReplicationMode,
    replication_streaming: bool,
    /// Server-wide LISTEN/NOTIFY router.
    notifications: Arc<NotificationHub>,
    /// Notifications produced by this session, awaiting commit.
    pending_notifications: Arc<Mutex<Vec<Notification>>>,
    /// Channels this session is listening on (for `pg_listening_channels()`).
    listening_channels: BTreeSet<String>,
    /// Queue to the per-connection notification writer thread, absent when
    /// the transport cannot be cloned (TLS).
    notify_tx: Option<Sender<Notification>>,
    /// TCP client address, absent for Unix sockets.
    client_addr: Option<String>,
    /// TCP client port, absent for Unix sockets.
    client_port: Option<i32>,
    /// TCP server address, absent for Unix sockets.
    server_addr: Option<String>,
    /// TCP server port, absent for Unix sockets.
    server_port: Option<i32>,
    /// Bumped after every change to [`Self::prepared`] or [`Self::sql_prepared`].
    prepared_revision: u64,
    /// Bumped after every change to [`Self::cursors`].
    cursors_revision: u64,
    /// GUC generation the cached settings snapshots were built for.
    guc_cache_generation: u64,
    /// Revision the prepared-statement snapshot was built from.
    prepared_cache_revision: u64,
    /// Revision the cursor snapshot was built from.
    cursors_cache_revision: u64,
    /// Session context reused across statements. Its large snapshots
    /// (settings, prepared statements, cursors) are rebuilt in place only when
    /// their source generation/revision changes, so the per-statement context
    /// construction does not deep-clone them.
    context: SessionContext,
    /// Stable `pg_notify` callback shared by every statement context.
    notify_provider: rusty_funcs::NotifyProvider,
    /// Stable `pg_cancel_backend` callback shared by every statement context.
    cancel_backend_provider: rusty_funcs::BackendControl,
    /// Stable `pg_terminate_backend` callback shared by every statement context.
    terminate_backend_provider: rusty_funcs::BackendControl,
}

impl Session {
    fn pending_notification_count(&self) -> usize {
        self.pending_notifications
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    fn truncate_pending_notifications(&self, len: usize) {
        self.pending_notifications
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .truncate(len);
    }

    fn clear_pending_notifications(&self) {
        self.pending_notifications
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Publishes queued notifications now (used at commit and for autocommit).
    fn flush_notifications(&self) {
        let pending: Vec<Notification> = {
            let mut guard = self
                .pending_notifications
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for notification in pending {
            self.notifications.notify(
                &notification.channel,
                &notification.payload,
                &self.state.database,
                notification.pid,
            );
        }
    }

    /// Decides whether notifications produced by one completed statement are
    /// kept, published or discarded according to transaction state.
    fn finish_notifications(
        &mut self,
        statement: &Statement,
        result: &Result<QueryResult, DbError>,
        pending_before: usize,
    ) {
        use rusty_sql::ast::TransactionKind;
        let transaction_kind = match statement {
            Statement::Transaction(transaction) => Some(transaction.kind),
            _ => None,
        };
        match result {
            Err(_) => {
                if matches!(transaction_kind, Some(TransactionKind::Commit)) {
                    self.clear_pending_notifications();
                } else {
                    self.truncate_pending_notifications(pending_before);
                }
            }
            Ok(query_result) => {
                let rolled_back = matches!(transaction_kind, Some(TransactionKind::Rollback))
                    || (matches!(transaction_kind, Some(TransactionKind::Commit))
                        && query_result.tag == "ROLLBACK");
                if rolled_back {
                    self.clear_pending_notifications();
                } else if matches!(self.state.tx_status, TransactionStatus::Idle) {
                    self.flush_notifications();
                }
            }
        }
    }

    fn take_cancel(&self) -> bool {
        self.cancel.swap(false, Ordering::SeqCst)
    }

    fn termination_requested(&self) -> bool {
        self.terminate.load(Ordering::SeqCst)
    }

    fn cancel_error() -> DbError {
        DbError::new("57014", "canceling statement due to user request")
    }

    fn termination_error() -> DbError {
        DbError::new(
            sqlstate::ADMIN_SHUTDOWN,
            "terminating connection due to administrator command",
        )
        .fatal()
    }

    fn statement_timeout_error() -> DbError {
        DbError::new("57014", "canceling statement due to statement timeout")
    }

    /// Handles one frontend message. Returns `true` when the connection should
    /// be closed.
    fn handle(&mut self, message: FrontendMessage, out: &mut Vec<u8>) -> bool {
        if self.extended_error {
            match message {
                FrontendMessage::Sync => {
                    self.extended_error = false;
                    ready_for_query_into(out, self.state.tx_status);
                }
                FrontendMessage::Terminate => return true,
                _ => {}
            }
            return false;
        }
        if self.copy_in.is_some() {
            return self.handle_copy_message(message, out);
        }
        if self.replication_streaming {
            return self.handle_replication_stream_message(message, out);
        }

        match message {
            FrontendMessage::Terminate => return true,
            FrontendMessage::Query(sql) => self.handle_query(&sql, out),
            FrontendMessage::Parse(message) => {
                self.handle_parse(&message.name, &message.query, &message.parameter_types, out);
            }
            FrontendMessage::Bind(message) => self.handle_bind(message, out),
            FrontendMessage::Describe(message) => {
                self.handle_describe(message.target, &message.name, out);
            }
            FrontendMessage::Execute(message) => {
                self.handle_execute(&message.portal, message.max_rows, out);
            }
            FrontendMessage::Close(message) => {
                match message.target {
                    StatementTarget::Statement => {
                        self.prepared.remove(&message.name);
                        self.prepared_revision = self.prepared_revision.wrapping_add(1);
                    }
                    StatementTarget::Portal => {
                        self.portals.remove(&message.name);
                    }
                }
                close_complete_into(out);
            }
            FrontendMessage::Sync => {
                ready_for_query_into(out, self.state.tx_status);
            }
            FrontendMessage::Flush => {}
            FrontendMessage::PasswordMessage(_)
            | FrontendMessage::SaslInitialResponse { .. }
            | FrontendMessage::SaslResponse(_) => {
                let error = DbError::protocol_violation(
                    "unexpected authentication message: no authentication was requested",
                );
                out.extend(error_response(&error.to_fields()));
                return true;
            }
            FrontendMessage::CopyData(_)
            | FrontendMessage::CopyDone
            | FrontendMessage::CopyFail(_) => {
                let error = DbError::feature_not_supported("COPY");
                out.extend(error_response(&error.to_fields()));
            }
            FrontendMessage::FunctionCall(_) => {
                let error = DbError::feature_not_supported("the function call protocol");
                out.extend(error_response(&error.to_fields()));
            }
            FrontendMessage::Unknown { tag, .. } => {
                let error = DbError::protocol_violation(format!(
                    "unsupported frontend message type {:?}",
                    char::from(tag)
                ));
                out.extend(error_response(&error.to_fields()));
                return true;
            }
        }
        false
    }

    // -- replication -------------------------------------------------------

    fn try_replication_command(&mut self, sql: &str, out: &mut Vec<u8>) -> Option<bool> {
        // Returns Some(true) if handled and ReadyForQuery should be sent by caller,
        // Some(false) if handled and caller must NOT send ReadyForQuery (streaming started),
        // None if not a replication command.
        let trimmed = sql.trim().trim_end_matches(';').trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut parts = trimmed.split_whitespace();
        let first = parts.next().unwrap_or_default().to_ascii_uppercase();
        let second = parts.next().unwrap_or_default().to_ascii_uppercase();
        let cmd = if first == "START_REPLICATION" {
            "START_REPLICATION"
        } else if first == "IDENTIFY_SYSTEM" {
            "IDENTIFY_SYSTEM"
        } else if first == "TIMELINE_HISTORY" {
            "TIMELINE_HISTORY"
        } else if first == "CREATE_REPLICATION_SLOT" {
            "CREATE_REPLICATION_SLOT"
        } else if first == "DROP_REPLICATION_SLOT" {
            "DROP_REPLICATION_SLOT"
        } else if first == "READ_REPLICATION_SLOT" {
            "READ_REPLICATION_SLOT"
        } else if first == "BASE_BACKUP" {
            "BASE_BACKUP"
        } else {
            // Not a replication command; let normal SQL handling try (or fail).
            if self.replication == ReplicationMode::False {
                return None;
            }
            // In replication mode, unknown commands fall through to SQL only if they look like SQL.
            return None;
        };

        match cmd {
            "IDENTIFY_SYSTEM" => {
                let systemid = "1".to_string();
                let timeline: i32 = 1;
                let xlogpos = "0/0".to_string();
                let dbname = self.state.database.clone();
                let fields = vec![
                    FieldDescription {
                        name: "systemid".to_string(),
                        table_oid: 0,
                        column_attribute: 0,
                        type_oid: 25,
                        type_size: -1,
                        type_modifier: -1,
                        format_code: 0,
                    },
                    FieldDescription {
                        name: "timeline".to_string(),
                        table_oid: 0,
                        column_attribute: 0,
                        type_oid: 23,
                        type_size: 4,
                        type_modifier: -1,
                        format_code: 0,
                    },
                    FieldDescription {
                        name: "xlogpos".to_string(),
                        table_oid: 0,
                        column_attribute: 0,
                        type_oid: 25,
                        type_size: -1,
                        type_modifier: -1,
                        format_code: 0,
                    },
                    FieldDescription {
                        name: "dbname".to_string(),
                        table_oid: 0,
                        column_attribute: 0,
                        type_oid: 25,
                        type_size: -1,
                        type_modifier: -1,
                        format_code: 0,
                    },
                ];
                out.extend(row_description(&fields));
                let timeline_s = timeline.to_string();
                let row = [
                    Some(systemid.as_bytes()),
                    Some(timeline_s.as_bytes()),
                    Some(xlogpos.as_bytes()),
                    Some(dbname.as_bytes()),
                ];
                out.extend(data_row(&row));
                out.extend(command_complete("IDENTIFY_SYSTEM"));
                Some(true)
            }
            "START_REPLICATION" => {
                // Minimal walsender: accept and enter CopyBoth streaming mode.
                // We do not stream real WAL records yet; we send periodic keepalives
                // and accept client feedback/copydone.
                let _ = (second, parts);
                out.extend(copy_both_response(CopyFormat::Text, &[]));
                // Send an immediate keepalive so clients see the stream is alive.
                out.extend(copy_data(&wal_keepalive_message(0, true)));
                self.replication_streaming = true;
                Some(false)
            }
            "CREATE_REPLICATION_SLOT" => {
                // Minimal support: CREATE_REPLICATION_SLOT name TEMPORARY {PHYSICAL|LOGICAL output_plugin}
                // Return a plausible row for TEMPORARY slots.
                let slot_name = second;
                if slot_name.is_empty() || slot_name == "TEMPORARY" {
                    let error = DbError::new(
                        sqlstate::SYNTAX_ERROR,
                        "CREATE_REPLICATION_SLOT requires a slot name",
                    );
                    self.report_error(out, &error);
                    return Some(true);
                }
                // detect kind
                let upper = trimmed.to_ascii_uppercase();
                let is_logical = upper.contains(" LOGICAL ");
                let is_physical = upper.contains(" PHYSICAL ");
                if !is_logical && !is_physical {
                    let error = DbError::feature_not_supported(
                        "CREATE_REPLICATION_SLOT requires LOGICAL or PHYSICAL",
                    );
                    self.report_error(out, &error);
                    return Some(true);
                }
                let (consistent_point, snapshot_name, output_plugin) = if is_logical {
                    ("0/0".to_string(), Some("00000000-00000000-0".to_string()), {
                        // output plugin is token after LOGICAL
                        let toks: Vec<&str> = trimmed.split_whitespace().collect();
                        let mut plugin = "pgoutput".to_string();
                        for (i, t) in toks.iter().enumerate() {
                            if t.eq_ignore_ascii_case("LOGICAL") {
                                if let Some(p) = toks.get(i + 1) {
                                    plugin = (*p).trim_end_matches(';').to_string();
                                }
                                break;
                            }
                        }
                        Some(plugin)
                    })
                } else {
                    ("0/0".to_string(), None, None)
                };
                let fields = vec![
                    FieldDescription { name: "slot_name".to_string(), table_oid: 0, column_attribute: 0, type_oid: 25, type_size: -1, type_modifier: -1, format_code: 0 },
                    FieldDescription { name: "consistent_point".to_string(), table_oid: 0, column_attribute: 0, type_oid: 25, type_size: -1, type_modifier: -1, format_code: 0 },
                    FieldDescription { name: "snapshot_name".to_string(), table_oid: 0, column_attribute: 0, type_oid: 25, type_size: -1, type_modifier: -1, format_code: 0 },
                    FieldDescription { name: "output_plugin".to_string(), table_oid: 0, column_attribute: 0, type_oid: 25, type_size: -1, type_modifier: -1, format_code: 0 },
                ];
                out.extend(row_description(&fields));
                let slot_name_owned = slot_name.trim_end_matches(';').to_string();
                let snapshot = snapshot_name.unwrap_or_default();
                let plugin = output_plugin.unwrap_or_default();
                let row: [Option<&[u8]>; 4] = [
                    Some(slot_name_owned.as_bytes()),
                    Some(consistent_point.as_bytes()),
                    if is_logical { Some(snapshot.as_bytes()) } else { None },
                    if is_logical { Some(plugin.as_bytes()) } else { None },
                ];
                out.extend(data_row(&row));
                out.extend(command_complete("CREATE_REPLICATION_SLOT"));
                Some(true)
            }
            "DROP_REPLICATION_SLOT" => {
                // Minimal: accept and report OK (especially for TEMPORARY slots which would be gone anyway).
                out.extend(command_complete("DROP_REPLICATION_SLOT"));
                Some(true)
            }
            "TIMELINE_HISTORY" => {
                // Minimal: return an empty timeline history via CopyOut.
                out.extend(copy_out_response(CopyFormat::Text, &[]));
                out.extend(copy_data(b""));
                out.extend(copy_done());
                out.extend(command_complete("TIMELINE_HISTORY"));
                Some(true)
            }
            "READ_REPLICATION_SLOT" => {
                // Minimal: report a slot with null LSNs.
                let fields = vec![
                    FieldDescription { name: "slot_name".to_string(), table_oid: 0, column_attribute: 0, type_oid: 25, type_size: -1, type_modifier: -1, format_code: 0 },
                    FieldDescription { name: "consistent_point".to_string(), table_oid: 0, column_attribute: 0, type_oid: 25, type_size: -1, type_modifier: -1, format_code: 0 },
                    FieldDescription { name: "restart_lsn".to_string(), table_oid: 0, column_attribute: 0, type_oid: 25, type_size: -1, type_modifier: -1, format_code: 0 },
                    FieldDescription { name: "confirmed_flush_lsn".to_string(), table_oid: 0, column_attribute: 0, type_oid: 25, type_size: -1, type_modifier: -1, format_code: 0 },
                ];
                out.extend(row_description(&fields));
                let row: [Option<&[u8]>; 4] = [Some(b"unknown"), Some(b"0/0"), None, None];
                out.extend(data_row(&row));
                out.extend(command_complete("READ_REPLICATION_SLOT"));
                Some(true)
            }
            "BASE_BACKUP" => {
                // Minimal: report start WAL location + tablespace map via CopyOut.
                out.extend(copy_out_response(CopyFormat::Text, &[]));
                out.extend(copy_data(b"0/0\t.\n"));
                out.extend(copy_done());
                out.extend(command_complete("BASE_BACKUP"));
                Some(true)
            }
            _ => None,
        }
    }

    // -- simple query ------------------------------------------------------

    fn handle_query(&mut self, sql: &str, out: &mut Vec<u8>) {
        self.log_statement(sql);
        if self.take_cancel() {
            self.report_error(out, &Self::cancel_error());
            out.extend(ready_for_query(self.state.tx_status));
            return;
        }
        if self.replication != ReplicationMode::False {
            if let Some(send_ready) = self.try_replication_command(sql, out) {
                if send_ready {
                    out.extend(ready_for_query(self.state.tx_status));
                }
                return;
            }
        }

        if let Some(target) = parse_reset(sql) {
            let outcome = target.and_then(|target| match target {
                Some(name) => self
                    .state
                    .gucs
                    .reset(&name, GucSource::Session)
                    .map_err(|error| error.to_db_error()),
                None => {
                    let names: Vec<String> = self
                        .state
                        .gucs
                        .settings()
                        .map(|(name, _)| name.to_owned())
                        .collect();
                    for name in names {
                        let _ = self.state.gucs.reset(&name, GucSource::Session);
                    }
                    Ok(())
                }
            });
            match outcome {
                Ok(()) => out.extend(command_complete("RESET")),
                Err(error) => self.report_error(out, &error),
            }
            out.extend(ready_for_query(self.state.tx_status));
            return;
        }
        let statements = match parse_sql(sql) {
            Ok(statements) => statements,
            Err(error) => {
                self.report_error(out, &parse_error(sql, &error));
                out.extend(ready_for_query(self.state.tx_status));
                return;
            }
        };
        let statements: Vec<Statement> = statements
            .into_iter()
            .filter(|statement| !matches!(statement, Statement::Empty(_)))
            .collect();
        if statements.is_empty() {
            out.extend(empty_query_response());
            out.extend(ready_for_query(self.state.tx_status));
            return;
        }
        for statement in statements {
            if self.take_cancel() {
                self.report_error(out, &Self::cancel_error());
                break;
            }
            if let Statement::Copy(copy) = &statement {
                match self.start_copy(copy, out) {
                    Ok(true) => return,
                    Ok(false) => continue,
                    Err(error) => {
                        self.report_error(out, &error);
                        break;
                    }
                }
            }
            if matches!(
                &statement,
                Statement::Prepare(_) | Statement::Execute(_) | Statement::Deallocate(_)
            ) {
                match self.execute_sql_prepared(&statement) {
                    Ok(result) => encode_result(out, &result, true),
                    Err(error) => {
                        self.report_error(out, &error);
                        break;
                    }
                }
                continue;
            }
            match self.execute_instrumented(&statement, sql) {
                Ok(result) => encode_result(out, &result, true),
                Err(error) => {
                    self.report_error(out, &error);
                    break;
                }
            }
        }
        out.extend(ready_for_query(self.state.tx_status));
    }

    /// Runs one statement, recording its timing, rows and activity.
    fn execute_instrumented(
        &mut self,
        statement: &Statement,
        sql: &str,
    ) -> Result<QueryResult, DbError> {
        let span = statement.span();
        let query = sql
            .get(span.start..span.end)
            .unwrap_or(sql)
            .trim()
            .to_owned();
        let pid = self.state.backend_pid;
        let xid = self.txn.xid.map(|xid| xid.as_u32());
        self.stats.statement_started(pid, &query, xid);
        let failed_before = self.state.failed();
        let start = Instant::now();
        let result = self.execute_statement(statement, &[]);
        let elapsed = start.elapsed();
        let success = result.is_ok();
        let rows = result.as_ref().map_or(0, |result| result.rows.len() as u64);
        let database_oid = self.stats.database_oid(&self.state.database);
        let in_transaction = matches!(
            self.state.tx_status,
            TransactionStatus::InTransaction | TransactionStatus::FailedTransaction
        );
        let transaction_end = matches!(statement, Statement::Transaction(_));
        self.stats.record_statement(
            database_oid,
            &fingerprint(&query),
            &query,
            elapsed,
            rows,
            success,
            in_transaction || transaction_end,
        );
        if let Statement::Transaction(transaction) = statement {
            use rusty_sql::ast::TransactionKind;
            match transaction.kind {
                TransactionKind::Commit => {
                    self.stats
                        .record_transaction(database_oid, success && !failed_before);
                }
                TransactionKind::Rollback => {
                    self.stats.record_transaction(database_oid, false);
                }
                _ => {}
            }
        }
        self.log_duration(&query, elapsed, success);
        self.stats
            .statement_finished(pid, in_transaction, !success, &query, xid);
        result
    }

    /// Logs a statement that exceeded `log_min_duration_statement`.
    fn log_duration(&self, query: &str, elapsed: std::time::Duration, success: bool) {
        let threshold = self
            .state
            .gucs
            .get("log_min_duration_statement")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(-1);
        if threshold < 0 {
            return;
        }
        let millis = elapsed.as_secs_f64() * 1_000.0;
        if millis < threshold as f64 {
            return;
        }
        let display: String = query.chars().take(200).collect();
        eprintln!(
            "[rusty_server] pid {} duration: {millis:.3} ms statement: {display}{}",
            self.state.backend_pid,
            if success { "" } else { " (failed)" }
        );
    }

    // -- SQL PREPARE / EXECUTE / DEALLOCATE --------------------------------

    /// Handles SQL-level `PREPARE`, `EXECUTE` and `DEALLOCATE` in the simple
    /// query path. These live in a separate map from extended-protocol
    /// prepared statements (`prepared`), so the two namespaces do not
    /// interact (a limitation versus PostgreSQL, which shares one).
    fn execute_sql_prepared(&mut self, statement: &Statement) -> Result<QueryResult, DbError> {
        use rusty_sql::ast::DeallocateTarget;

        fn failed_transaction() -> DbError {
            DbError::new(
                sqlstate::IN_FAILED_SQL_TRANSACTION,
                "current transaction is aborted, commands ignored until end of transaction block",
            )
        }
        fn missing(name: &str) -> DbError {
            DbError::new(
                sqlstate::INVALID_SQL_STATEMENT_NAME,
                format!("prepared statement \"{name}\" does not exist"),
            )
        }

        match statement {
            Statement::Prepare(prepare) => {
                if self.state.failed() {
                    return Err(failed_transaction());
                }
                let name = prepare.name.value.clone();
                if self.sql_prepared.contains_key(&name) {
                    return Err(DbError::new(
                        sqlstate::DUPLICATE_PREPARED_STATEMENT,
                        format!("prepared statement \"{name}\" already exists"),
                    ));
                }
                let statement_text = format!(
                    "PREPARE {name} AS {}",
                    rusty_sql::deparse::deparse_statement(prepare.statement.as_ref())
                );
                let parameter_types = prepare.param_types.iter().map(type_name_text).collect();
                self.sql_prepared.insert(
                    name,
                    SqlPreparedStatement {
                        statement: (*prepare.statement).clone(),
                        statement_text,
                        parameter_types,
                        prepare_time: unix_time_seconds(),
                    },
                );
                self.prepared_revision = self.prepared_revision.wrapping_add(1);
                Ok(QueryResult::command("PREPARE"))
            }
            Statement::Execute(execute) => {
                let entry = self
                    .sql_prepared
                    .get(&execute.name.value)
                    .cloned()
                    .ok_or_else(|| missing(&execute.name.value))?;
                // Arguments are arbitrary constant expressions; a simple
                // query has no outer parameters for `$n` placeholders.
                self.state.params = Vec::new();
                let mut args = Vec::with_capacity(execute.params.len());
                for expr in &execute.params {
                    args.push(crate::exec::eval_expr(&self.state, expr)?.datum);
                }
                self.execute_statement(&entry.statement, &args)
            }
            Statement::Deallocate(deallocate) => {
                if self.state.failed() {
                    return Err(failed_transaction());
                }
                match &deallocate.target {
                    DeallocateTarget::All => {
                        self.sql_prepared.clear();
                        self.prepared_revision = self.prepared_revision.wrapping_add(1);
                    }
                    DeallocateTarget::Name(name) => {
                        if self.sql_prepared.remove(&name.value).is_none() {
                            return Err(missing(&name.value));
                        }
                        self.prepared_revision = self.prepared_revision.wrapping_add(1);
                    }
                }
                Ok(QueryResult::command("DEALLOCATE"))
            }
            _ => unreachable!("caller only dispatches PREPARE/EXECUTE/DEALLOCATE"),
        }
    }

    // -- COPY ---------------------------------------------------------------

    /// Starts a COPY operation. Returns `true` when it is waiting for
    /// `CopyData`/`CopyDone` from the client.
    fn start_copy(
        &mut self,
        copy: &rusty_sql::ast::CopyStmt,
        out: &mut Vec<u8>,
    ) -> Result<bool, DbError> {
        use rusty_sql::ast::{CopyDirection, CopyTarget};

        let engine = self
            .engine
            .clone()
            .ok_or_else(|| DbError::feature_not_supported("COPY without a data directory"))?;
        self.txn.user = self.state.effective_user();
        if !self.txn.open {
            self.txn.read_only =
                self.state.gucs.get("default_transaction_read_only") == Some("on");
        }
        let session = self.engine_session_context();
        let copy_format = crate::engine::copy_wire_format(copy)?;
        match (&copy.direction, &copy.target) {
            (CopyDirection::From, CopyTarget::Stdin) => {
                if let Some(data) = &copy.data {
                    let count = engine.copy_from(&mut self.txn, copy, data.as_bytes(), &session)?;
                    out.extend(command_complete(&format!("COPY {count}")));
                    return Ok(false);
                }
                let columns = engine.copy_columns(copy, &session)?;
                out.extend(copy_in_response(copy_format, &vec![0; columns]));
                self.copy_in = Some(CopyInState {
                    statement: copy.clone(),
                    data: Vec::new(),
                });
                Ok(true)
            }
            (CopyDirection::To, CopyTarget::Stdout) => {
                let columns = engine.copy_columns(copy, &session)?;
                let (data, count) = engine.copy_to(&mut self.txn, copy, &session)?;
                out.extend(copy_out_response(copy_format, &vec![0; columns]));
                for chunk in data.chunks(COPY_CHUNK) {
                    out.extend(copy_data(chunk));
                }
                out.extend(copy_done());
                out.extend(command_complete(&format!("COPY {count}")));
                Ok(false)
            }
            (CopyDirection::From, CopyTarget::File(path)) => {
                self.require_file_copy_permission()?;
                let data = std::fs::read(path).map_err(|error| {
                    DbError::new(
                        "58P01",
                        format!("could not open file \"{path}\" for reading: {error}"),
                    )
                })?;
                let count = engine.copy_from(&mut self.txn, copy, &data, &session)?;
                out.extend(command_complete(&format!("COPY {count}")));
                Ok(false)
            }
            (CopyDirection::To, CopyTarget::File(path)) => {
                self.require_file_copy_permission()?;
                let (data, count) = engine.copy_to(&mut self.txn, copy, &session)?;
                std::fs::write(path, &data).map_err(|error| {
                    DbError::new(
                        "58P01",
                        format!("could not open file \"{path}\" for writing: {error}"),
                    )
                })?;
                out.extend(command_complete(&format!("COPY {count}")));
                Ok(false)
            }
            (CopyDirection::From, CopyTarget::Program(command)) => {
                self.require_copy_program_enabled()?;
                let output = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(command)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .output()
                    .map_err(|error| {
                        DbError::new(
                            "58P01",
                            format!("could not execute command \"{command}\": {error}"),
                        )
                    })?;
                if !output.status.success() {
                    let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                    let message = if detail.is_empty() {
                        format!("program \"{command}\" failed with exit code {}", output.status)
                    } else {
                        format!("program \"{command}\" failed: {detail}")
                    };
                    return Err(DbError::new("58P01", message));
                }
                let count = engine.copy_from(&mut self.txn, copy, &output.stdout, &session)?;
                out.extend(command_complete(&format!("COPY {count}")));
                Ok(false)
            }
            (CopyDirection::To, CopyTarget::Program(command)) => {
                self.require_copy_program_enabled()?;
                let (data, count) = engine.copy_to(&mut self.txn, copy, &session)?;
                let mut child = std::process::Command::new("sh")
                    .arg("-c")
                    .arg(command)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .map_err(|error| {
                        DbError::new(
                            "58P01",
                            format!("could not execute command \"{command}\": {error}"),
                        )
                    })?;
                let mut stderr_pipe = child.stderr.take();
                let stderr_handle = std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    if let Some(mut err) = stderr_pipe.take() {
                        let _ = std::io::Read::read_to_end(&mut err, &mut buf);
                    }
                    buf
                });
                if let Some(mut stdin) = child.stdin.take() {
                    if let Err(error) = stdin.write_all(&data) {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stderr_handle.join();
                        return Err(DbError::new(
                            "58P01",
                            format!("could not write to program \"{command}\": {error}"),
                        ));
                    }
                }
                let status = child.wait().map_err(|error| {
                    DbError::new(
                        "58P01",
                        format!("could not execute command \"{command}\": {error}"),
                    )
                })?;
                let stderr = stderr_handle.join().unwrap_or_default();
                if !status.success() {
                    let detail = String::from_utf8_lossy(&stderr).trim().to_owned();
                    let message = if detail.is_empty() {
                        format!("program \"{command}\" failed with exit code {status}")
                    } else {
                        format!("program \"{command}\" failed: {detail}")
                    };
                    return Err(DbError::new("58P01", message));
                }
                out.extend(command_complete(&format!("COPY {count}")));
                Ok(false)
            }
            _ => Err(DbError::feature_not_supported("COPY")),
        }
    }

    /// Server-side file access needs superuser rights, like PostgreSQL's
    /// `pg_read_server_files`/`pg_write_server_files` membership.
    fn require_file_copy_permission(&self) -> Result<(), DbError> {
        if self.state.gucs.get("is_superuser") == Some("on") {
            Ok(())
        } else {
            Err(DbError::new(
                "42501",
                "must be superuser or have privileges of pg_read_server_files or pg_write_server_files to COPY from or to a file",
            ))
        }
    }

    fn require_copy_program_enabled(&self) -> Result<(), DbError> {
        if self.state.gucs.get("allow_copy_program") == Some("on") {
            Ok(())
        } else {
            Err(DbError::new(
                "42501",
                "COPY PROGRAM is disabled; set allow_copy_program to on to enable",
            ))
        }
    }

    fn handle_replication_stream_message(&mut self, message: FrontendMessage, out: &mut Vec<u8>) -> bool {
        match message {
            FrontendMessage::CopyData(data) => {
                // Standby status update: 'r' + 5x8-byte LSN/timestamp + reply(1)
                if data.first() == Some(&b'r') {
                    let reply_requested = data.last().copied() == Some(1);
                    if reply_requested {
                        out.extend(copy_data(&wal_keepalive_message(0, false)));
                    }
                } else if data.first() == Some(&b'h') {
                    // Hot standby feedback - ignore.
                } else {
                    // Unknown feedback message; ignore to be tolerant.
                }
                false
            }
            FrontendMessage::CopyDone => {
                self.replication_streaming = false;
                out.extend(ready_for_query(self.state.tx_status));
                false
            }
            FrontendMessage::CopyFail(_) => {
                self.replication_streaming = false;
                out.extend(ready_for_query(self.state.tx_status));
                false
            }
            FrontendMessage::Terminate => true,
            FrontendMessage::Sync => {
                // Unexpected during CopyBoth, but be tolerant.
                out.extend(ready_for_query(self.state.tx_status));
                false
            }
            _ => {
                let error = DbError::protocol_violation(
                    "unexpected message during replication streaming",
                );
                out.extend(error_response(&error.to_fields()));
                self.replication_streaming = false;
                out.extend(ready_for_query(self.state.tx_status));
                false
            }
        }
    }

    fn handle_copy_message(&mut self, message: FrontendMessage, out: &mut Vec<u8>) -> bool {
        match message {
            FrontendMessage::CopyData(data) => {
                if let Some(copy) = self.copy_in.as_mut() {
                    copy.data.extend_from_slice(&data);
                }
            }
            FrontendMessage::CopyDone => {
                let Some(copy) = self.copy_in.take() else {
                    return false;
                };
                let engine = self.engine.clone();
                let result = match engine {
                    Some(engine) => {
                        let session = self.engine_session_context();
                        engine.copy_from(&mut self.txn, &copy.statement, &copy.data, &session)
                    }
                    None => Err(DbError::feature_not_supported(
                        "COPY without a data directory",
                    )),
                };
                match result {
                    Ok(count) => out.extend(command_complete(&format!("COPY {count}"))),
                    Err(error) => self.report_error(out, &error),
                }
                out.extend(ready_for_query(self.state.tx_status));
            }
            FrontendMessage::CopyFail(reason) => {
                self.copy_in = None;
                let error = DbError::new("57014", format!("COPY from stdin failed: {reason}"));
                self.report_error(out, &error);
                out.extend(ready_for_query(self.state.tx_status));
            }
            FrontendMessage::Terminate => return true,
            _ => {
                self.copy_in = None;
                let error =
                    DbError::protocol_violation("unexpected message during COPY FROM STDIN");
                out.extend(error_response(&error.to_fields()));
                out.extend(ready_for_query(self.state.tx_status));
            }
        }
        false
    }

    // -- extended query ----------------------------------------------------

    fn handle_parse(
        &mut self,
        name: &str,
        query: &str,
        parameter_types: &[i32],
        out: &mut Vec<u8>,
    ) {
        self.log_statement(query);
        match self.do_parse(name, query, parameter_types) {
            Ok(()) => parse_complete_into(out),
            Err(error) => self.extended_failure(out, &error),
        }
    }

    fn do_parse(
        &mut self,
        name: &str,
        query: &str,
        parameter_types: &[i32],
    ) -> Result<(), DbError> {
        if !name.is_empty() && self.prepared.contains_key(name) {
            return Err(DbError::new(
                sqlstate::DUPLICATE_PREPARED_STATEMENT,
                format!("prepared statement \"{name}\" already exists"),
            ));
        }
        let parsed = parse_sql(query).map_err(|error| parse_error(query, &error))?;
        let mut statements: Vec<Statement> = parsed
            .into_iter()
            .filter(|statement| !matches!(statement, Statement::Empty(_)))
            .collect();
        let statement = match statements.len() {
            0 => None,
            1 => statements.pop(),
            _ => {
                return Err(DbError::new(
                    sqlstate::SYNTAX_ERROR,
                    "cannot insert multiple commands into a prepared statement",
                ));
            }
        };
        // The result shape is not computed here: Parse only has to validate
        // the syntax and store the statement. Full analysis/planning for the
        // row description is deferred to the first message that needs it
        // (Describe, binary parameter inference or a multi-format Bind), and
        // Execute obtains the authoritative shape from its result. This avoids
        // running the planner once at Parse and again at Execute for the
        // common Parse/Bind/Execute cycle.
        self.prepared.insert(
            name.to_owned(),
            PreparedStatement {
                statement: statement.map(Arc::new),
                query: query.to_owned(),
                parameter_types: parameter_types.to_vec(),
                fields: None,
                prepare_time: unix_time_seconds(),
            },
        );
        self.prepared_revision = self.prepared_revision.wrapping_add(1);
        if name.is_empty() {
            self.portals.remove("");
        }
        Ok(())
    }

    /// Computes the row shape of one parsed statement, routing engine-backed
    /// statements through the engine and the rest through the local
    /// dispatcher. This is the analysis/planning step that Parse used to run
    /// eagerly.
    fn describe_statement_shape(
        &mut self,
        statement: &Statement,
    ) -> Result<Option<Vec<FieldDescription>>, DbError> {
        let route_to_engine = match &self.engine {
            Some(engine) => {
                engine_describes(statement)
                    || (matches!(statement, Statement::Select(_))
                        && engine.uses_user_function(statement)?)
            }
            None => false,
        };
        if route_to_engine {
            let session = self.engine_session_context();
            self.engine
                .as_ref()
                .expect("engine checked above")
                .describe(statement, &session)
        } else {
            dispatch::describe(&self.state, statement)
        }
    }

    /// Returns the cached row shape of a prepared statement, computing and
    /// caching it on first use. The returned [`Arc`] is shared with the
    /// prepared entry and every portal bound from it.
    fn ensure_prepared_fields(
        &mut self,
        name: &str,
    ) -> Result<Option<Arc<Vec<FieldDescription>>>, DbError> {
        if !self.prepared.contains_key(name) {
            return Err(DbError::new(
                sqlstate::INVALID_SQL_STATEMENT_NAME,
                format!("prepared statement \"{name}\" does not exist"),
            ));
        }
        if let Some(prepared) = self.prepared.get(name)
            && let Some(cached) = &prepared.fields
        {
            return Ok(cached.clone());
        }
        let statement = self
            .prepared
            .get(name)
            .and_then(|prepared| prepared.statement.clone());
        let described = match statement {
            Some(statement) => self.describe_statement_shape(&statement)?,
            None => None,
        };
        let shape = described.map(Arc::new);
        if let Some(prepared) = self.prepared.get_mut(name) {
            prepared.fields = Some(shape.clone());
        }
        Ok(shape)
    }

    fn handle_bind(&mut self, bind: rusty_pgwire::BindMessage, out: &mut Vec<u8>) {
        match self.do_bind(bind) {
            Ok(()) => bind_complete_into(out),
            Err(error) => self.extended_failure(out, &error),
        }
    }

    fn do_bind(&mut self, bind: rusty_pgwire::BindMessage) -> Result<(), DbError> {
        // Validate the target statement and every format code first, and
        // determine whether decoding needs the lazily computed row shape. The
        // immutable map borrow ends before any lazy planning so the shape can
        // be computed through `&mut self`.
        let (statement, check_result_count, inference_needed) = {
            let prepared = self.prepared.get(&bind.statement).ok_or_else(|| {
                DbError::new(
                    sqlstate::INVALID_SQL_STATEMENT_NAME,
                    format!("prepared statement \"{}\" does not exist", bind.statement),
                )
            })?;
            for format in &bind.parameter_formats {
                if *format != 0 && *format != 1 {
                    return Err(DbError::feature_not_supported("unknown parameter format"));
                }
            }
            for format in &bind.result_formats {
                if *format != 0 && *format != 1 {
                    return Err(DbError::feature_not_supported("unknown result format"));
                }
            }
            // Resolve the effective format code for each parameter. PostgreSQL
            // allows a single format code to apply to all parameters.
            let format_for = |index: usize| -> i16 {
                if bind.parameter_formats.len() == 1 {
                    bind.parameter_formats[0]
                } else {
                    bind.parameter_formats.get(index).copied().unwrap_or(0)
                }
            };
            let check_result_count = bind.result_formats.len() > 1;
            let inference_needed = bind.parameters.iter().enumerate().any(|(index, value)| {
                value.is_some()
                    && format_for(index) == 1
                    && prepared
                        .parameter_types
                        .get(index)
                        .copied()
                        .unwrap_or(0)
                        <= 0
            });
            (
                prepared.statement.clone(),
                check_result_count,
                inference_needed,
            )
        };

        if check_result_count || inference_needed {
            self.ensure_prepared_fields(&bind.statement)?;
        }

        // Decode parameters and share the cached shape with the new portal.
        let (params, fields) = {
            let prepared = self
                .prepared
                .get(&bind.statement)
                .expect("statement existence checked above");
            if check_result_count
                && let Some(Some(fields)) = &prepared.fields
            {
                let count = bind.result_formats.len();
                if count != fields.len() {
                    return Err(DbError::protocol_violation(format!(
                        "bind message has {count} result formats but query has {} columns",
                        fields.len()
                    )));
                }
            }
            let format_for = |index: usize| -> i16 {
                if bind.parameter_formats.len() == 1 {
                    bind.parameter_formats[0]
                } else {
                    bind.parameter_formats.get(index).copied().unwrap_or(0)
                }
            };
            let params: Vec<Datum> = bind
                .parameters
                .iter()
                .enumerate()
                .map(|(index, value)| -> Result<Datum, DbError> {
                    match value {
                        None => Ok(Datum::Null),
                        Some(bytes) => {
                            if format_for(index) == 1 {
                                let oid =
                                    resolve_bind_param_oid(prepared, &bind.parameters, index);
                                TypeIo::from_binary(oid, bytes).map_err(|error| {
                                    DbError::new(error.sqlstate(), error.to_string())
                                })
                            } else {
                                Ok(Datum::Text(String::from_utf8_lossy(bytes).to_string()))
                            }
                        }
                    }
                })
                .collect::<Result<Vec<_>, _>>()?;
            let fields = prepared.fields.clone().flatten();
            (params, fields)
        };

        let portal = Portal {
            statement_name: bind.statement.clone(),
            statement,
            params,
            fields,
            result_formats: bind.result_formats,
            rows: None,
            position: 0,
            tag: String::new(),
            done: false,
        };
        self.portals.insert(bind.portal, portal);
        Ok(())
    }

    fn handle_describe(&mut self, target: StatementTarget, name: &str, out: &mut Vec<u8>) {
        match self.do_describe(target, name, out) {
            Ok(()) => {}
            Err(error) => self.extended_failure(out, &error),
        }
    }

    fn do_describe(
        &mut self,
        target: StatementTarget,
        name: &str,
        out: &mut Vec<u8>,
    ) -> Result<(), DbError> {
        match target {
            StatementTarget::Statement => {
                // Computes and caches the shape on first Describe; subsequent
                // Describes reuse the shared Arc.
                let fields = self.ensure_prepared_fields(name)?;
                let parameter_types = &self
                    .prepared
                    .get(name)
                    .expect("statement ensured above")
                    .parameter_types;
                parameter_description_into(out, parameter_types);
                match &fields {
                    Some(fields) if !fields.is_empty() => row_description_into(out, fields),
                    _ => no_data_into(out),
                }
            }
            StatementTarget::Portal => {
                let portal_exists = self.portals.contains_key(name);
                if !portal_exists {
                    return Err(DbError::new(
                        sqlstate::INVALID_CURSOR_NAME,
                        format!("portal \"{name}\" does not exist"),
                    ));
                }
                // A portal bound before its shape was computed computes it
                // from its own shared statement and caches it on the portal.
                if self
                    .portals
                    .get(name)
                    .is_some_and(|portal| portal.fields.is_none())
                {
                    let statement = self
                        .portals
                        .get(name)
                        .and_then(|portal| portal.statement.clone());
                    let described = match statement {
                        Some(statement) => self.describe_statement_shape(&statement)?,
                        None => None,
                    };
                    let shape = described.map(Arc::new);
                    if let Some(portal) = self.portals.get_mut(name) {
                        portal.fields = shape;
                    }
                }
                let portal = self.portals.get(name).expect("portal checked above");
                match &portal.fields {
                    Some(fields) if !fields.is_empty() => row_description_with_formats_into(
                        out,
                        fields,
                        &portal.result_formats,
                    ),
                    _ => no_data_into(out),
                }
            }
        }
        Ok(())
    }

    fn handle_execute(&mut self, portal: &str, max_rows: i32, out: &mut Vec<u8>) {
        match self.do_execute(portal, max_rows, out) {
            Ok(()) => {}
            Err(error) => self.extended_failure(out, &error),
        }
    }

    fn do_execute(
        &mut self,
        portal_name: &str,
        max_rows: i32,
        out: &mut Vec<u8>,
    ) -> Result<(), DbError> {
        if max_rows < 0 {
            return Err(DbError::protocol_violation(
                "negative maximum row count in Execute",
            ));
        }
        if !self.portals.contains_key(portal_name) {
            return Err(DbError::new(
                sqlstate::INVALID_CURSOR_NAME,
                format!("portal \"{portal_name}\" does not exist"),
            ));
        }
        let done = self
            .portals
            .get(portal_name)
            .is_some_and(|portal| portal.done);
        if done {
            return Ok(());
        }
        let needs_execution = self
            .portals
            .get(portal_name)
            .is_some_and(|portal| portal.rows.is_none());
        if needs_execution {
            if self.take_cancel() {
                return Err(Self::cancel_error());
            }
            let statement = self
                .portals
                .get(portal_name)
                .and_then(|portal| portal.statement.clone());
            // Move the bound parameters out for execution instead of cloning
            // the vector and every text datum; they are moved back before the
            // result is handled so a portal stays retryable after an error.
            let params = self
                .portals
                .get_mut(portal_name)
                .map(|portal| std::mem::take(&mut portal.params))
                .unwrap_or_default();
            let outcome = match statement {
                Some(statement) => self.execute_statement(&statement, &params),
                None => {
                    empty_query_response_into(out);
                    Ok(QueryResult::command(""))
                }
            };
            if let Some(portal) = self.portals.get_mut(portal_name) {
                portal.params = params;
            }
            let result = outcome?;
            let produced_fields = Arc::new(result.fields);
            let statement_name = if let Some(portal) = self.portals.get_mut(portal_name) {
                if !produced_fields.is_empty() || portal.fields.is_none() {
                    portal.fields = Some(Arc::clone(&produced_fields));
                }
                portal.rows = Some(result.rows);
                portal.tag = result.tag;
                portal.statement_name.clone()
            } else {
                String::new()
            };
            // Backfill the prepared statement's lazy shape from the executed
            // result so later Describes and the pg_prepared_statements view
            // see the column types without another planning round-trip.
            if !produced_fields.is_empty()
                && let Some(prepared) = self.prepared.get_mut(&statement_name)
                && prepared.fields.is_none()
            {
                prepared.fields = Some(Some(produced_fields));
                // The cached pg_prepared_statements snapshot must be rebuilt
                // before its next use.
                self.prepared_revision = self.prepared_revision.wrapping_add(1);
            }
        }

        let portal = self.portals.get_mut(portal_name).ok_or_else(|| {
            DbError::new(
                sqlstate::INVALID_CURSOR_NAME,
                format!("portal \"{portal_name}\" does not exist"),
            )
        })?;
        let Some(rows) = portal.rows.take() else {
            return Ok(());
        };
        let start = portal.position.min(rows.len());
        let end = if max_rows > 0 {
            start.saturating_add(max_rows as usize).min(rows.len())
        } else {
            rows.len()
        };
        let fields = portal.fields.as_ref().map(|fields| fields.as_slice());
        let result_formats = portal.result_formats.as_slice();
        let mut scratch = String::new();
        for row in &rows[start..end] {
            encode_data_row(out, row, fields, result_formats, &mut scratch)?;
        }
        if end < rows.len() {
            portal.position = end;
            portal.rows = Some(rows);
            portal_suspended_into(out);
        } else {
            portal.position = 0;
            portal.done = true;
            if !portal.tag.is_empty() {
                command_complete_into(out, &portal.tag);
            }
        }
        Ok(())
    }

    // -- shared ------------------------------------------------------------

    fn execute_statement(
        &mut self,
        statement: &Statement,
        params: &[Datum],
    ) -> Result<QueryResult, DbError> {
        let pending_before = self.pending_notification_count();
        self.statement_started = Instant::now();
        let timed_out = Arc::new(AtomicBool::new(false));
        let timer = self.timeout_guc("statement_timeout").map(|timeout| {
            StatementTimer::start(Arc::clone(&self.cancel), Arc::clone(&timed_out), timeout)
        });
        rusty_funcs::set_cancel_flag(Some(Arc::clone(&self.cancel)));
        let _cancel_guard = CancelFlagGuard;
        let result = self.execute_statement_inner(statement, params);
        drop(timer);
        self.take_cancel();
        let result = if timed_out.load(Ordering::SeqCst) {
            Err(Self::statement_timeout_error())
        } else {
            result
        };
        self.finish_notifications(statement, &result, pending_before);
        result
    }

    fn execute_statement_inner(
        &mut self,
        statement: &Statement,
        params: &[Datum],
    ) -> Result<QueryResult, DbError> {
        set_catalog_introspect_dir(self.engine.as_deref().map(Engine::data_dir));
        rusty_funcs::set_data_directory(
            self.engine
                .as_deref()
                .map(|engine| engine.data_dir().to_string_lossy().into_owned())
                .or_else(|| {
                    self.state
                        .data_dir
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned())
                }),
        );
        // Parameter values live in `params` for the engine route; the local
        // dispatcher stores them in `state.params` itself.
        if self.state.failed() && !dispatch::is_transaction_end(statement) {
            return Err(DbError::new(
                sqlstate::IN_FAILED_SQL_TRANSACTION,
                "current transaction is aborted, commands ignored until end of transaction block",
            ));
        }
        if let Statement::Declare(declare) = statement {
            return self.execute_declare(declare);
        }
        if let Statement::Cursor(cursor) = statement {
            return self.execute_cursor(cursor);
        }
        if let Statement::Discard(discard) = statement {
            return self.execute_discard(discard);
        }
        if let Statement::Listen(listen) = statement {
            return self.execute_listen(listen);
        }
        if let Statement::Unlisten(unlisten) = statement {
            return self.execute_unlisten(unlisten);
        }
        if let Statement::Notify(notify) = statement {
            return self.execute_notify(notify);
        }
        if let Statement::Load(_) = statement {
            return Ok(QueryResult::command("LOAD"));
        }
        if let Some(engine) = self.engine.clone() {
            if let Statement::Transaction(transaction) = statement {
                return self.execute_transaction(&engine, transaction);
            }
            if !self.txn.open {
                self.txn.read_only =
                    self.state.gucs.get("default_transaction_read_only") == Some("on");
            }
            let route_to_engine = needs_engine(statement)
                || (matches!(statement, Statement::Select(_))
                    && statement_has_function_call(statement)
                    && engine.uses_user_function(statement)?);
            if route_to_engine {
                let batch_size = self
                    .state
                    .gucs
                    .get("vectorized_batch_size")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(1024)
                    .max(1);
                let access_method = self
                    .state
                    .gucs
                    .get("default_table_access_method")
                    .unwrap_or("rustycolumnar")
                    .to_owned();
                let result = self.execute_with_locks(
                    &engine,
                    statement,
                    params,
                    batch_size,
                    &access_method,
                );
                if matches!(statement, Statement::PrepareTransaction(_)) && result.is_ok() {
                    self.state.tx_status = rusty_pgwire::TransactionStatus::Idle;
                    self.state.gucs.end_local_scope();
                }
                return result;
            }
        }
        if let Statement::Set(set) = statement {
            let name = dispatch::object_name_text(&set.name).to_ascii_lowercase();
            if matches!(name.as_str(), "role" | "session_authorization")
                && let Some(engine) = self.engine.clone()
                && let rusty_sql::ast::SetValue::Values(values) = &set.value
                && let Some(first) = values.first()
                && let rusty_sql::ast::ExprKind::ColumnRef(reference) = &first.kind
                && reference.parts.len() == 1
            {
                let role = &reference.parts[0].value;
                if !matches!(
                    role.to_ascii_lowercase().as_str(),
                    "none" | "default" | "null"
                ) && !engine.role_exists(role)?
                {
                    return Err(DbError::new(
                        "42704",
                        format!("role \"{role}\" does not exist"),
                    ));
                }
            }
        }
        rusty_funcs::set_session_context(Some(self.engine_session_context()));
        let previous_snapshot = rusty_funcs::set_current_snapshot(
            self.txn
                .snapshot
                .as_ref()
                .map(rusty_mvcc::Snapshot::to_pg_snapshot),
        );
        let result = dispatch::execute(&mut self.state, statement, params);
        rusty_funcs::set_current_snapshot(previous_snapshot);
        rusty_funcs::set_session_context(None);
        if result.is_ok()
            && self.txn.open
            && let Statement::Set(set) = statement
        {
            let name = dispatch::object_name_text(&set.name);
            match GucMap::canonical_name(&name) {
                Some("transaction_read_only") => {
                    self.txn.read_only =
                        self.state.gucs.get("transaction_read_only") == Some("on");
                }
                Some("transaction_isolation") => {
                    if let Some(value) = self.state.gucs.get("transaction_isolation") {
                        self.txn.isolation =
                            IsolationLevel::parse(value).unwrap_or(self.txn.isolation);
                    }
                }
                Some("transaction_deferrable") => {
                    self.txn.deferrable =
                        self.state.gucs.get("transaction_deferrable") == Some("on");
                }
                _ => {}
            }
        }
        if let Statement::Set(set) = statement
            && set.local
            && matches!(self.state.tx_status, rusty_pgwire::TransactionStatus::Idle)
        {
            self.state.gucs.end_local_scope();
        }
        result
    }

    fn cursor_key(name: &rusty_sql::ast::Ident) -> String {
        if name.quoted {
            name.value.clone()
        } else {
            name.value.to_ascii_lowercase()
        }
    }

    fn execute_discard(
        &mut self,
        discard: &rusty_sql::ast::DiscardStmt,
    ) -> Result<QueryResult, DbError> {
        use rusty_sql::ast::DiscardKind;
        match discard.kind {
            DiscardKind::All => {
                if !matches!(self.state.tx_status, rusty_pgwire::TransactionStatus::Idle) {
                    return Err(DbError::new(
                        "25001",
                        "DISCARD ALL cannot run inside a transaction block",
                    ));
                }
                self.sql_prepared.clear();
                self.prepared.clear();
                self.portals.clear();
                self.cursors.clear();
                self.prepared_revision = self.prepared_revision.wrapping_add(1);
                self.cursors_revision = self.cursors_revision.wrapping_add(1);
                self.extended_error = false;
                self.state.gucs.reset_all(crate::guc::GucSource::Session);
                if let Some(engine) = self.engine.clone() {
                    engine.drop_temporary(self.state.backend_pid)?;
                }
            }
            DiscardKind::Plans | DiscardKind::Sequences => {
                // No planner/sequence session cache to discard yet.
            }
            DiscardKind::Temp => {
                if let Some(engine) = self.engine.clone() {
                    engine.drop_temporary(self.state.backend_pid)?;
                }
            }
        }
        Ok(QueryResult::command("DISCARD"))
    }

    fn channel_name(channel: &rusty_sql::ast::Ident) -> String {
        if channel.quoted {
            channel.value.clone()
        } else {
            channel.value.to_ascii_lowercase()
        }
    }

    fn execute_listen(
        &mut self,
        listen: &rusty_sql::ast::ListenStmt,
    ) -> Result<QueryResult, DbError> {
        let channel = Self::channel_name(&listen.channel);
        self.listening_channels.insert(channel.clone());
        if let Some(sender) = self.notify_tx.clone() {
            self.notifications.listen(
                self.state.backend_pid,
                &self.state.database,
                &channel,
                sender,
            );
        }
        Ok(QueryResult::command("LISTEN"))
    }

    fn execute_unlisten(
        &mut self,
        unlisten: &rusty_sql::ast::UnlistenStmt,
    ) -> Result<QueryResult, DbError> {
        use rusty_sql::ast::UnlistenTarget;
        match &unlisten.target {
            UnlistenTarget::All => {
                self.listening_channels.clear();
                self.notifications.unlisten_all(self.state.backend_pid);
            }
            UnlistenTarget::Channel(channel) => {
                let channel = Self::channel_name(channel);
                self.listening_channels.remove(&channel);
                self.notifications.unlisten(self.state.backend_pid, &channel);
            }
        }
        Ok(QueryResult::command("UNLISTEN"))
    }

    fn execute_notify(
        &mut self,
        notify: &rusty_sql::ast::NotifyStmt,
    ) -> Result<QueryResult, DbError> {
        let channel = Self::channel_name(&notify.channel);
        let payload = notify.payload.clone().unwrap_or_default();
        self.pending_notifications
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Notification {
                pid: self.state.backend_pid,
                channel,
                payload,
            });
        Ok(QueryResult::command("NOTIFY"))
    }

    fn execute_declare(
        &mut self,
        declare: &rusty_sql::ast::DeclareStmt,
    ) -> Result<QueryResult, DbError> {
        let key = Self::cursor_key(&declare.name);
        if self.cursors.contains_key(&key) {
            return Err(DbError::new(
                "42P03",
                format!("cursor \"{}\" already exists", declare.name.value),
            ));
        }
        let statement = rusty_sql::deparse::deparse_statement(&Statement::Select(
            *declare.query.clone(),
        ));
        let result = self.execute_statement(&Statement::Select(*declare.query.clone()), &[])?;
        self.cursors.insert(
            key,
            CursorState {
                fields: result.fields,
                rows: result.rows,
                position: 0,
                statement,
                is_holdable: declare
                    .options
                    .iter()
                    .any(|option| option.eq_ignore_ascii_case("WITH HOLD")),
                is_binary: declare
                    .options
                    .iter()
                    .any(|option| option.eq_ignore_ascii_case("BINARY")),
                is_scrollable: declare
                    .options
                    .iter()
                    .any(|option| option.eq_ignore_ascii_case("SCROLL")),
                creation_time: unix_time_seconds(),
            },
        );
        self.cursors_revision = self.cursors_revision.wrapping_add(1);
        Ok(QueryResult::command("DECLARE CURSOR"))
    }

    fn execute_cursor(
        &mut self,
        cursor: &rusty_sql::ast::CursorStmt,
    ) -> Result<QueryResult, DbError> {
        let command = cursor.command.to_ascii_uppercase();
        if command == "CLOSE" {
            if let Some(name) = &cursor.name {
                let key = Self::cursor_key(name);
                if self.cursors.remove(&key).is_none() {
                    return Err(DbError::new(
                        sqlstate::INVALID_CURSOR_NAME,
                        format!("cursor \"{}\" does not exist", name.value),
                    ));
                }
                self.cursors_revision = self.cursors_revision.wrapping_add(1);
            } else {
                self.cursors.clear();
                self.cursors_revision = self.cursors_revision.wrapping_add(1);
            }
            return Ok(QueryResult::command("CLOSE CURSOR"));
        }

        let name = cursor.name.as_ref().ok_or_else(|| {
            DbError::new(sqlstate::INVALID_CURSOR_NAME, "cursor name is required")
        })?;
        let key = Self::cursor_key(name);
        let state = self.cursors.get_mut(&key).ok_or_else(|| {
            DbError::new(
                sqlstate::INVALID_CURSOR_NAME,
                format!("cursor \"{}\" does not exist", name.value),
            )
        })?;

        let (count, forward, absolute, relative) = Self::parse_cursor_direction(cursor.direction.as_deref());
        let total = state.rows.len() as isize;
        let old_pos = state.position as isize;

        let (start, end, new_pos, forward_fetch) = if absolute {
            // ABSOLUTE 0 => before first, no row; ABSOLUTE n>0 => n-1 (1-based)
            let target = if count == 0 {
                -1
            } else if count > 0 {
                (count as isize) - 1
            } else {
                // negative: from end, -1 is last
                total + (count as isize)
            };
            let target = target.clamp(-1, total);
            let start = target.clamp(0, total) as usize;
            let take = if target >= 0 && target < total { 1usize } else { 0usize };
            let end = (start + take).min(state.rows.len());
            let new_pos = (target + take as isize).clamp(0, total) as usize;
            (start, end, new_pos, true)
        } else if relative {
            let target = old_pos + (count as isize);
            if count == 0 {
                // RELATIVE 0: re-fetch current row if any (the one before position)
                let cur = old_pos - 1;
                if cur >= 0 && cur < total {
                    (cur as usize, (cur + 1) as usize, old_pos as usize, true)
                } else {
                    (0, 0, old_pos.clamp(0, total) as usize, true)
                }
            } else if target < old_pos {
                // moving backward
                let start = target.clamp(0, total) as usize;
                let end = old_pos.clamp(0, total) as usize;
                (start, end, start, false)
            } else {
                // moving forward
                let start = old_pos.clamp(0, total) as usize;
                let end = target.clamp(0, total) as usize;
                (start, end, end, true)
            }
        } else if forward {
            let start = old_pos.clamp(0, total) as usize;
            let end = (old_pos + (count as isize)).clamp(0, total) as usize;
            (start, end, end, true)
        } else {
            // backward
            let end = old_pos.clamp(0, total) as usize;
            let start = (old_pos - (count as isize)).clamp(0, total) as usize;
            (start, end, start, false)
        };

        let mut rows: Vec<Vec<Datum>> = state.rows[start..end].to_vec();
        if !forward_fetch {
            rows.reverse();
        }
        state.position = new_pos;
        let n = rows.len();
        let tag = if command == "MOVE" {
            format!("MOVE {n}")
        } else {
            format!("FETCH {n}")
        };
        if command == "MOVE" {
            Ok(QueryResult::command(tag))
        } else {
            Ok(QueryResult::new(state.fields.clone(), rows, tag))
        }
    }

    fn parse_cursor_direction(direction: Option<&str>) -> (i64, bool, bool, bool) {
        // returns (count, forward, absolute, relative)
        let Some(direction) = direction.map(str::trim).filter(|s| !s.is_empty()) else {
            return (1, true, false, false); // NEXT
        };
        let upper = direction.to_ascii_uppercase();
        let parts: Vec<&str> = upper.split_whitespace().collect();
        match parts.as_slice() {
            ["NEXT"] => (1, true, false, false),
            ["PRIOR"] => (1, false, false, false),
            ["FIRST"] => (1, true, true, false), // ABSOLUTE 1
            ["LAST"] => (-1, true, true, false),  // ABSOLUTE -1
            ["ALL"] => (i64::MAX / 4, true, false, false),
            ["FORWARD", "ALL"] => (i64::MAX / 4, true, false, false),
            ["FORWARD"] => (1, true, false, false),
            ["FORWARD", n] => (n.parse::<i64>().unwrap_or(1), true, false, false),
            ["BACKWARD", "ALL"] => (i64::MAX / 4, false, false, false),
            ["BACKWARD"] => (1, false, false, false),
            ["BACKWARD", n] => (n.parse::<i64>().unwrap_or(1), false, false, false),
            ["ABSOLUTE", n] => (n.parse::<i64>().unwrap_or(0), true, true, false),
            ["RELATIVE", n] => (n.parse::<i64>().unwrap_or(0), true, false, true),
            // bare number => FORWARD n
            [n] => (n.parse::<i64>().unwrap_or(1), true, false, false),
            _ => (1, true, false, false),
        }
    }

    /// Executes a statement, waiting and retrying when the engine reports a
    /// pending lock. A retry is safe because the engine takes table locks
    /// before doing any work and row locks only for `SELECT ... FOR ...`.
    fn execute_with_locks(
        &mut self,
        engine: &Engine,
        statement: &Statement,
        params: &[Datum],
        batch_size: usize,
        access_method: &str,
    ) -> Result<QueryResult, DbError> {
        self.refresh_session_context();
        self.txn.user = self.context.user.clone();
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                let error = DbError::new("57014", "canceling statement due to user request");
                self.abort_after_lock_failure(engine);
                return Err(error);
            }
            match engine.execute(
                &mut self.txn,
                statement,
                params,
                batch_size,
                access_method,
                &self.context,
            ) {
                Ok(result) => return Ok(result),
                Err(error) => {
                    let Some(wait) = error.wait.clone() else {
                        return Err(error);
                    };
                    if let Err(wait_error) = self.wait_for_lock(&wait) {
                        self.abort_after_lock_failure(engine);
                        return Err(wait_error);
                    }
                }
            }
        }
    }

    /// Builds the `pg_prepared_statements` snapshot from both prepared-statement maps.
    fn build_prepared_statement_infos(&self) -> Vec<PreparedStatementInfo> {
        let mut prepared_statements: Vec<PreparedStatementInfo> = self
            .sql_prepared
            .iter()
            .map(|(name, entry)| PreparedStatementInfo {
                name: name.clone(),
                statement: entry.statement_text.clone(),
                prepare_time: entry.prepare_time,
                parameter_types: entry.parameter_types.clone(),
                result_types: None,
                from_sql: true,
                generic_plans: 0,
                custom_plans: 0,
            })
            .collect();
        prepared_statements.extend(self.prepared.iter().map(|(name, entry)| {
            PreparedStatementInfo {
                name: name.clone(),
                statement: entry.query.clone(),
                prepare_time: entry.prepare_time,
                parameter_types: entry
                    .parameter_types
                    .iter()
                    .map(|oid| {
                        rusty_funcs::type_name(u32::try_from(*oid).unwrap_or(0)).to_owned()
                    })
                    .collect(),
                result_types: entry
                    .fields
                    .as_ref()
                    .and_then(|fields| fields.as_ref())
                    .map(|fields| {
                        fields
                            .iter()
                            .map(|field| {
                                rusty_funcs::type_name(u32::try_from(field.type_oid).unwrap_or(0))
                                    .to_owned()
                            })
                            .collect()
                    }),
                from_sql: false,
                generic_plans: 0,
                custom_plans: 0,
            }
        }));
        prepared_statements.sort_by(|left, right| left.name.cmp(&right.name));
        prepared_statements
    }

    /// Builds the `pg_cursors` snapshot from the open-cursor map.
    fn build_cursor_infos(&self) -> Vec<CursorInfo> {
        self.cursors
            .iter()
            .map(|(name, cursor)| CursorInfo {
                name: name.clone(),
                statement: cursor.statement.clone(),
                is_holdable: cursor.is_holdable,
                is_binary: cursor.is_binary,
                is_scrollable: cursor.is_scrollable,
                creation_time: cursor.creation_time,
            })
            .collect()
    }

    /// Refreshes the reusable [`SessionContext`] for the current statement.
    ///
    /// The GUC-derived settings rows and the prepared-statement/cursor
    /// snapshots are rebuilt in place only when their source state changed,
    /// avoiding the full GUC definition scan, type-name rendering and sorting
    /// on the hot path. The snapshots stay populated even for statements that
    /// do not query the introspection views because user-defined views and
    /// functions can read them through the same session context.
    fn refresh_session_context(&mut self) {
        let search_path = self.state.gucs.get("search_path").unwrap_or("");
        let guc_generation = self.state.gucs.generation();
        if self.guc_cache_generation != guc_generation {
            self.context.settings = self
                .state
                .gucs
                .settings()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            self.context.setting_details = build_setting_details(&self.state.gucs);
            self.guc_cache_generation = guc_generation;
        }
        if self.prepared_cache_revision != self.prepared_revision {
            self.context.prepared_statements = self.build_prepared_statement_infos();
            self.prepared_cache_revision = self.prepared_revision;
        }
        if self.cursors_cache_revision != self.cursors_revision {
            self.context.cursors = self.build_cursor_infos();
            self.cursors_cache_revision = self.cursors_revision;
        }
        self.context.user = self.state.effective_user();
        self.context.session_user = self.state.session_user();
        self.context.database = self.state.database.clone();
        self.context.current_schema = first_search_path_schema(search_path);
        self.context.backend_pid = self.state.backend_pid;
        self.context.listening_channels = self.listening_channels.iter().cloned().collect();
        self.context.data_directory = self
            .state
            .data_dir
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        self.context.notify = Some(Arc::clone(&self.notify_provider));
        self.context.cancel = Some(Arc::clone(&self.cancel));
        self.context.cancel_backend = Some(Arc::clone(&self.cancel_backend_provider));
        self.context.terminate_backend = Some(Arc::clone(&self.terminate_backend_provider));
        self.context.server_addr = self.server_addr.clone();
        self.context.server_port = self.server_port;
        self.context.client_addr = self.client_addr.clone();
        self.context.client_port = self.client_port;
    }

    /// Builds an owned session snapshot for paths that consume one by value
    /// (the local function context and COPY). Engine execution borrows the
    /// persistent context directly via [`Self::refresh_session_context`].
    fn engine_session_context(&mut self) -> SessionContext {
        self.refresh_session_context();
        self.context.clone()
    }

    /// Blocks until a lock request is satisfied, honoring `lock_timeout`,
    /// `statement_timeout` and cancellation.
    fn wait_for_lock(&mut self, wait: &crate::error::LockWait) -> Result<(), DbError> {
        let lock = self.timeout_guc("lock_timeout");
        let statement = self
            .timeout_guc("statement_timeout")
            .map(|limit| limit.saturating_sub(self.statement_started.elapsed()));
        let (timeout, statement_expired) = match (lock, statement) {
            (Some(lock), Some(statement)) if statement <= lock => (Some(statement), true),
            (Some(lock), _) => (Some(lock), false),
            (None, Some(statement)) => (Some(statement), true),
            (None, None) => (None, false),
        };
        match self.transactions.locks.acquire(
            wait.request,
            wait.policy,
            timeout,
            Some(&self.cancel),
        ) {
            Ok(()) => Ok(()),
            Err(rusty_txn::TxnError::LockTimeout) if statement_expired => {
                Err(Self::statement_timeout_error())
            }
            Err(error) => Err(DbError::from(error)),
        }
    }

    fn timeout_guc(&self, name: &str) -> Option<Duration> {
        let milliseconds = self.state.gucs.get(name)?.parse::<u64>().ok()?;
        (milliseconds > 0).then(|| Duration::from_millis(milliseconds))
    }

    /// Ends an implicit transaction after a lock failure; an explicit block
    /// stays open in the failed state until the client rolls back.
    fn abort_after_lock_failure(&mut self, engine: &Engine) {
        if !self.txn.explicit {
            let _ = engine.rollback(&mut self.txn);
        }
    }

    fn execute_transaction(
        &mut self,
        engine: &Engine,
        transaction: &rusty_sql::ast::TransactionStmt,
    ) -> Result<QueryResult, DbError> {
        use rusty_pgwire::TransactionStatus;
        use rusty_sql::ast::{TransactionKind, TransactionMode};

        match transaction.kind {
            TransactionKind::Begin => {
                if self.txn.open {
                    return Ok(QueryResult::command("BEGIN"));
                }
                let mut isolation = IsolationLevel::parse(
                    self.state
                        .gucs
                        .get("default_transaction_isolation")
                        .unwrap_or("read committed"),
                )
                .unwrap_or_default();
                let mut read_only =
                    self.state.gucs.get("default_transaction_read_only") == Some("on");
                let mut deferrable =
                    self.state.gucs.get("default_transaction_deferrable") == Some("on");
                for mode in &transaction.modes {
                    match mode {
                        TransactionMode::IsolationLevel(level) => {
                            isolation = match level {
                                rusty_sql::ast::IsolationLevel::ReadUncommitted => {
                                    IsolationLevel::ReadUncommitted
                                }
                                rusty_sql::ast::IsolationLevel::ReadCommitted => {
                                    IsolationLevel::ReadCommitted
                                }
                                rusty_sql::ast::IsolationLevel::RepeatableRead => {
                                    IsolationLevel::RepeatableRead
                                }
                                rusty_sql::ast::IsolationLevel::Serializable => {
                                    IsolationLevel::Serializable
                                }
                            };
                        }
                        TransactionMode::ReadOnly => read_only = true,
                        TransactionMode::ReadWrite => read_only = false,
                        TransactionMode::Deferrable => deferrable = true,
                        TransactionMode::NotDeferrable => deferrable = false,
                    }
                }
                self.txn.isolation = isolation;
                self.txn.read_only = read_only;
                self.txn.deferrable = deferrable;
                let _ = self.state.gucs.set(
                    "transaction_isolation",
                    isolation.name(),
                    GucSource::Session,
                );
                let _ = self.state.gucs.set(
                    "transaction_read_only",
                    if read_only { "on" } else { "off" },
                    GucSource::Session,
                );
                let _ = self.state.gucs.set(
                    "transaction_deferrable",
                    if deferrable { "on" } else { "off" },
                    GucSource::Session,
                );
                engine.begin(&mut self.txn, isolation);
                self.state.tx_status = TransactionStatus::InTransaction;
                Ok(QueryResult::command("BEGIN"))
            }
            TransactionKind::Commit => self.end_transaction(engine, true),
            TransactionKind::Rollback => self.end_transaction(engine, false),
            TransactionKind::Savepoint => self.create_savepoint(engine, transaction),
            TransactionKind::Release => self.release_savepoint(transaction),
            TransactionKind::RollbackTo => self.rollback_to_savepoint(engine, transaction),
        }
    }

    /// Commits or rolls back the session's transaction, releasing its locks
    /// and clearing savepoints.
    fn end_transaction(&mut self, engine: &Engine, commit: bool) -> Result<QueryResult, DbError> {
        use rusty_pgwire::TransactionStatus;

        if !self.txn.open {
            self.txn.clear();
            self.state.tx_status = TransactionStatus::Idle;
            return Ok(QueryResult::command(if commit {
                "COMMIT"
            } else {
                "ROLLBACK"
            }));
        }
        let xid = self.txn.xid;
        let tag = if commit {
            let failed = self.state.failed();
            match engine.commit(&mut self.txn, failed) {
                Ok(tag) => tag,
                Err(error) => {
                    let _ = engine.rollback(&mut self.txn);
                    self.release_transaction_locks(xid);
                    self.state.tx_status = TransactionStatus::Idle;
                    self.state.gucs.end_local_scope();
                    return Err(error);
                }
            }
        } else {
            engine.rollback(&mut self.txn)?;
            if let Some(xid) = xid {
                self.transactions
                    .ssi
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .abort(rusty_mvcc::TransactionId::from_u32(xid.as_u32()));
            }
            "ROLLBACK".to_owned()
        };
        self.release_transaction_locks(xid);
        self.state.tx_status = TransactionStatus::Idle;
        self.state.gucs.end_local_scope();
        Ok(QueryResult::command(tag))
    }

    /// Releases the transaction-scoped heavyweight locks of one xid.
    fn release_transaction_locks(&self, xid: Option<rusty_mvcc::TransactionId>) {
        if let Some(xid) = xid {
            self.transactions
                .locks
                .release_owner(LockOwner::transaction(self.state.backend_pid, xid.as_u32()));
        }
    }

    fn require_transaction(&self, command: &'static str) -> Result<(), DbError> {
        if self.txn.open {
            Ok(())
        } else {
            Err(DbError::new(
                "25P01",
                format!("{command} can only be used in transaction blocks"),
            ))
        }
    }

    fn create_savepoint(
        &mut self,
        engine: &Engine,
        transaction: &rusty_sql::ast::TransactionStmt,
    ) -> Result<QueryResult, DbError> {
        self.require_transaction("SAVEPOINT")?;
        let name = transaction
            .savepoint
            .as_ref()
            .map(|ident| ident.value.clone())
            .ok_or_else(|| DbError::new(sqlstate::SYNTAX_ERROR, "SAVEPOINT requires a name"))?;
        engine.snapshot_savepoint(&self.txn, self.txn.command_id)?;
        self.txn.savepoints.begin(
            name,
            self.txn.command_id,
            self.txn.snapshot.clone(),
            self.txn.xid,
        );
        Ok(QueryResult::command("SAVEPOINT"))
    }

    fn release_savepoint(
        &mut self,
        transaction: &rusty_sql::ast::TransactionStmt,
    ) -> Result<QueryResult, DbError> {
        self.require_transaction("RELEASE SAVEPOINT")?;
        let name = transaction
            .savepoint
            .as_ref()
            .map(|ident| ident.value.clone())
            .ok_or_else(|| {
                DbError::new(sqlstate::SYNTAX_ERROR, "RELEASE requires a savepoint name")
            })?;
        self.txn.savepoints.release(&name)?;
        Ok(QueryResult::command("RELEASE"))
    }

    fn rollback_to_savepoint(
        &mut self,
        engine: &Engine,
        transaction: &rusty_sql::ast::TransactionStmt,
    ) -> Result<QueryResult, DbError> {
        use rusty_pgwire::TransactionStatus;

        self.require_transaction("ROLLBACK TO SAVEPOINT")?;
        let name = transaction
            .savepoint
            .as_ref()
            .map(|ident| ident.value.clone())
            .ok_or_else(|| {
                DbError::new(
                    sqlstate::SYNTAX_ERROR,
                    "ROLLBACK TO requires a savepoint name",
                )
            })?;
        let target = self.txn.savepoints.rollback_to(&name)?;
        engine.rollback_to_savepoint(&mut self.txn, target.command_id())?;
        self.txn.command_id = target.command_id();
        if let Some(snapshot) = target.snapshot() {
            self.txn.snapshot = Some(snapshot.clone());
        }
        if let Some(xid) = self.txn.xid {
            self.transactions.locks.release_above(
                LockOwner::transaction(self.state.backend_pid, xid.as_u32()),
                target.level(),
            );
        }
        self.state.tx_status = TransactionStatus::InTransaction;
        Ok(QueryResult::command("ROLLBACK"))
    }

    fn report_error(&mut self, out: &mut Vec<u8>, error: &DbError) {
        let verbosity = self
            .state
            .gucs
            .get("log_error_verbosity")
            .unwrap_or("default");
        match verbosity {
            "terse" => eprintln!(
                "[rusty_server] pid {} {}: {}",
                self.state.backend_pid,
                error.severity.as_str(),
                error.message
            ),
            "verbose" => eprintln!(
                "[rusty_server] pid {} {}: {} ({}) detail={:?} hint={:?} position={:?}",
                self.state.backend_pid,
                error.severity.as_str(),
                error.message,
                error.code,
                error.detail,
                error.hint,
                error.position
            ),
            _ => eprintln!(
                "[rusty_server] pid {} {}: {} ({})",
                self.state.backend_pid,
                error.severity.as_str(),
                error.message,
                error.code
            ),
        }
        out.extend(error_response(&error.to_fields()));
        self.state.mark_failed();
    }

    fn extended_failure(&mut self, out: &mut Vec<u8>, error: &DbError) {
        self.report_error(out, error);
        self.extended_error = true;
    }

    fn log_statement(&self, sql: &str) {
        let level = self.state.gucs.get("log_statement").unwrap_or("none");
        let first = sql
            .trim_start()
            .split(|character: char| character.is_whitespace() || character == '(')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let ddl = matches!(
            first.as_str(),
            "create"
                | "alter"
                | "drop"
                | "truncate"
                | "comment"
                | "grant"
                | "revoke"
                | "reindex"
                | "vacuum"
                | "analyze"
                | "cluster"
                | "refresh"
        );
        let modification = matches!(
            first.as_str(),
            "insert" | "update" | "delete" | "merge" | "copy" | "call" | "do"
        );
        let log = match level {
            "all" => true,
            "ddl" => ddl,
            "mod" => ddl || modification,
            _ => false,
        };
        if !log {
            return;
        }
        let display: String = sql.trim().chars().take(200).collect();
        eprintln!(
            "[rusty_server] pid {} query: {}",
            self.state.backend_pid, display
        );
    }
}

/// Returns the first concrete schema on a `search_path` value.
///
/// The `$user` placeholder and empty entries are skipped, and an empty path
/// defaults to `public`.
fn first_search_path_schema(search_path: &str) -> String {
    for raw in search_path.split(',') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let unquoted = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
            trimmed[1..trimmed.len() - 1].replace("\"\"", "\"")
        } else {
            trimmed.to_owned()
        };
        if !unquoted.is_empty() && unquoted != "$user" {
            return unquoted;
        }
    }
    "public".to_owned()
}

fn resolve_bind_param_oid(
    prepared: &PreparedStatement,
    parameters: &[Option<Vec<u8>>],
    index: usize,
) -> u32 {
    let declared = prepared.parameter_types.get(index).copied().unwrap_or(0);
    if declared > 0 {
        return u32::try_from(declared).unwrap_or(rusty_types::oid::OID_TEXT);
    }

    // Infer from described row/portal field types when the client left the
    // parameter type unspecified (e.g. `SELECT $1::int4` describes int4).
    let infer_from_fields = |fields: &[FieldDescription]| -> Option<u32> {
        let field = if fields.len() == parameters.len() {
            fields.get(index)
        } else if fields.len() == 1 && parameters.len() == 1 {
            fields.first()
        } else {
            None
        }?;
        let oid = u32::try_from(field.type_oid).unwrap_or(0);
        (oid != 0).then_some(oid)
    };

    if let Some(Some(fields)) = prepared.fields.as_ref()
        && let Some(oid) = infer_from_fields(fields.as_slice())
    {
        return oid;
    }

    rusty_types::oid::OID_TEXT
}


/// Parses `RESET name` and `RESET ALL`, which the SQL parser does not model.
fn parse_reset(sql: &str) -> Option<Result<Option<String>, DbError>> {
    let text = sql.trim().trim_end_matches(';').trim();
    let mut words = text.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("reset") {
        return None;
    }
    let rest: Vec<&str> = words.collect();
    if rest.is_empty() {
        return Some(Err(DbError::new(
            sqlstate::SYNTAX_ERROR,
            "RESET requires a parameter name or ALL",
        )));
    }
    if rest.len() == 1 && rest[0].eq_ignore_ascii_case("all") {
        return Some(Ok(None));
    }
    Some(Ok(Some(rest.join(" "))))
}

/// Whether `Describe` should ask the engine for the statement's row shape.
fn engine_describes(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Select(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Call(_)
            | Statement::Explain(_)
            | Statement::CreateTable(_)
            | Statement::CreateTableAs(_)
            | Statement::CreateMaterializedView(_)
            | Statement::RefreshMaterializedView(_)
            | Statement::CreateIndex(_)
            | Statement::CreateView(_)
            | Statement::CreateSchema(_)
            | Statement::CreateSequence(_)
            | Statement::CreateType(_)
            | Statement::CreateDomain(_)
            | Statement::AlterDomain(_)
            | Statement::CreateFunction(_)
            | Statement::CreateLanguage(_)
            | Statement::CreateTablespace(_)
            | Statement::CreateCast(_)
            | Statement::CreateTransform(_)
            | Statement::CreateForeignTable(_)
            | Statement::ImportForeignSchema(_)
            | Statement::CreateDatabase(_)
            | Statement::CreateRole(_)
            | Statement::Grant(_)
            | Statement::AlterDefaultPrivileges(_)
            | Statement::CreateTrigger(_)
            | Statement::CreatePolicy(_)
            | Statement::AlterTable(_)
            | Statement::AlterSchema(_)
            | Statement::AlterSequence(_)
            | Statement::AlterType(_)
            | Statement::AlterDatabase(_)
            | Statement::AlterRole(_)
            | Statement::AlterPolicy(_)
            | Statement::Truncate(_)
            | Statement::Lock(_)
            | Statement::Vacuum(_)
            | Statement::Analyze(_)
            | Statement::Cluster(_)
            | Statement::Reindex(_)
            | Statement::Comment(_)
            | Statement::SecurityLabel(_)
            | Statement::CreatePublication(_)
            | Statement::AlterPublication(_)
            | Statement::CreateSubscription(_)
            | Statement::AlterSubscription(_)
            | Statement::PrepareTransaction(_)
            | Statement::CommitPrepared(_)
            | Statement::RollbackPrepared(_)
            | Statement::Drop(_)
    ) || matches!(
        statement,
        Statement::Utility(utility)
            if matches!(
                utility.kind.as_str(),
                "REFRESH" | "CHECKPOINT" | "DROP OWNED" | "REASSIGN OWNED"
            )
    )
}

/// Whether a statement needs the storage engine instead of the constant
/// expression path.
fn needs_engine(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable(_)
        | Statement::CreateTableAs(_)
        | Statement::CreateMaterializedView(_)
        | Statement::RefreshMaterializedView(_)
        | Statement::CreateIndex(_)
        | Statement::CreateView(_)
        | Statement::CreateSchema(_)
        | Statement::CreateSequence(_)
        | Statement::CreateType(_)
        | Statement::CreateDomain(_)
        | Statement::AlterDomain(_)
        | Statement::CreateFunction(_)
        | Statement::CreateLanguage(_)
        | Statement::CreateTablespace(_)
        | Statement::AlterTablespace(_)
        | Statement::CreateCast(_)
        | Statement::CreateTransform(_)
        | Statement::CreateAggregate(_)
        | Statement::CreateEventTrigger(_)
        | Statement::AlterEventTrigger(_)
        | Statement::CreateOperator(_)
        | Statement::CreateOperatorClass(_)
        | Statement::CreateOperatorFamily(_)
        | Statement::CreateConversion(_)
        | Statement::CreateAccessMethod(_)
        | Statement::CreateExtension(_)
        | Statement::AlterExtension(_)
        | Statement::CreateTextSearch(_)
        | Statement::AlterTextSearch(_)
        | Statement::CreateForeignDataWrapper(_)
        | Statement::CreateServer(_)
        | Statement::AlterServer(_)
        | Statement::CreateUserMapping(_)
        | Statement::AlterUserMapping(_)
        | Statement::CreateForeignDataWrapper(_)
        | Statement::CreateServer(_)
        | Statement::AlterServer(_)
        | Statement::CreateUserMapping(_)
        | Statement::AlterUserMapping(_)
        | Statement::CreateForeignTable(_)
        | Statement::ImportForeignSchema(_)
        | Statement::CreateOperatorClass(_)
        | Statement::CreateOperatorFamily(_)
        | Statement::CreateDatabase(_)
        | Statement::CreateRole(_)
        | Statement::Grant(_)
        | Statement::AlterDefaultPrivileges(_)
        | Statement::CreateTrigger(_)
        | Statement::CreatePolicy(_)
        | Statement::AlterTable(_)
        | Statement::AlterSchema(_)
        | Statement::AlterSequence(_)
        | Statement::AlterType(_)
        | Statement::AlterDatabase(_)
        | Statement::AlterRole(_)
        | Statement::AlterPolicy(_)
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Explain(_)
        | Statement::Truncate(_)
        | Statement::Lock(_)
        | Statement::Vacuum(_)
        | Statement::Analyze(_)
        | Statement::Cluster(_)
        | Statement::Reindex(_)
        | Statement::Comment(_)
        | Statement::SecurityLabel(_)
        | Statement::CreatePublication(_)
        | Statement::AlterPublication(_)
        | Statement::CreateSubscription(_)
        | Statement::AlterSubscription(_)
        | Statement::CreateStatistics(_)
        | Statement::AlterStatistics(_)
        | Statement::CreateCollation(_)
        | Statement::AlterCollation(_) => true,
        Statement::Do(_) => true,
        Statement::Call(_) => true,
        Statement::Drop(_) => true,
        Statement::Merge(_) => true,
        Statement::PrepareTransaction(_)
        | Statement::CommitPrepared(_)
        | Statement::RollbackPrepared(_) => true,
        Statement::Utility(utility)
            if matches!(
                utility.kind.as_str(),
                "REFRESH" | "CHECKPOINT" | "DROP OWNED" | "REASSIGN OWNED"
            ) =>
        {
            true
        }
        Statement::Select(select) => {
            select_needs_engine(select)
                || select_uses_regclass(select)
                || crate::xml_table_functions::statement_uses_function(statement)
                || crate::srf_target::statement_has_target_srf(statement)
        }
        _ => false,
    }
}

/// Whether a constant SELECT needs the engine because it calls a
/// `has_*_privilege` inquiry that must evaluate against the live catalog.
fn select_uses_privilege_inquiry(select: &rusty_sql::ast::SelectStmt) -> bool {
    use rusty_sql::ast::{ExprKind, Statement};

    let mut probe = Statement::Select(select.clone());
    let mut found = false;
    let _ = crate::user_functions::walk_statement_mut(&mut probe, &mut |expr| {
        if let ExprKind::Function(call) = &expr.kind
            && let Some(part) = call.name.parts.last()
        {
            let name = part.value.to_ascii_lowercase();
            if name.starts_with("has_") && name.ends_with("_privilege") {
                found = true;
            }
        }
        Ok(())
    });
    found
}

/// Whether the statement contains any function-call expression.
///
/// The engine's user-function analysis walks the same AST and only inspects
/// function-call nodes, so a `false` result guarantees that the engine check
/// would also return `false`; callers can skip its channel round-trip.
fn statement_has_function_call(statement: &Statement) -> bool {
    use rusty_sql::ast::ExprKind;

    let mut probe = statement.clone();
    let mut found = false;
    let _ = crate::user_functions::walk_statement_mut(&mut probe, &mut |expr| {
        if matches!(expr.kind, ExprKind::Function(_)) {
            found = true;
        }
        Ok(())
    });
    found
}

/// Whether a constant SELECT calls a function with the given base name.
fn select_uses_function(select: &rusty_sql::ast::SelectStmt, target: &str) -> bool {
    use rusty_sql::ast::{ExprKind, Statement};

    let mut probe = Statement::Select(select.clone());
    let mut found = false;
    let _ = crate::user_functions::walk_statement_mut(&mut probe, &mut |expr| {
        if let ExprKind::Function(call) = &expr.kind
            && let Some(part) = call.name.parts.last()
            && part.value.eq_ignore_ascii_case(target)
        {
            found = true;
        }
        Ok(())
    });
    found
}

/// Whether a constant SELECT calls a JSON record conversion function, which
/// needs the planner to resolve the target record type.
fn select_uses_json_record_function(select: &rusty_sql::ast::SelectStmt) -> bool {
    use rusty_sql::ast::{ExprKind, Statement};

    const NAMES: [&str; 9] = [
        "json_populate_record",
        "jsonb_populate_record",
        "json_populate_recordset",
        "jsonb_populate_recordset",
        "jsonb_populate_record_valid",
        "json_to_record",
        "jsonb_to_record",
        "json_to_recordset",
        "jsonb_to_recordset",
    ];
    let mut probe = Statement::Select(select.clone());
    let mut found = false;
    let _ = crate::user_functions::walk_statement_mut(&mut probe, &mut |expr| {
        if let ExprKind::Function(call) = &expr.kind
            && let Some(part) = call.name.parts.last()
            && NAMES.contains(&part.value.to_ascii_lowercase().as_str())
        {
            found = true;
        }
        Ok(())
    });
    found
}

/// Whether a constant SELECT calls a statistics/catalog helper that needs the
/// engine's live provider state.
fn select_uses_stat_helper(select: &rusty_sql::ast::SelectStmt) -> bool {
    use rusty_sql::ast::{ExprKind, Statement};

    const NAMES: [&str; 62] = [
        "pg_stat_reset",
        "pg_stat_reset_single_table_counters",
        "pg_stat_reset_single_function_counters",
        "pg_stat_reset_shared",
        "pg_stat_reset_slru",
        "pg_stat_reset_replication_slot",
        "pg_stat_reset_subscription_stats",
        "pg_stat_reset_backend_stats",
        "pg_stat_get_activity",
        "pg_stat_get_archiver",
        "pg_stat_get_io",
        "pg_stat_get_wal",
        "pg_stat_get_wal_receiver",
        "pg_stat_get_wal_senders",
        "pg_stat_get_slru",
        "pg_stat_get_progress_info",
        "pg_stat_get_recovery_prefetch",
        "pg_stat_get_subscription",
        "pg_stat_get_subscription_stats",
        "pg_stat_get_replication_slot",
        "pg_stat_get_backend_io",
        "pg_stat_get_backend_subxact",
        "pg_stat_get_backend_wal",
        "pg_lock_status",
        "pg_prepared_xact",
        "pg_partition_tree",
        "pg_sequence_parameters",
        "pg_get_sequence_data",
        "pg_index_has_property",
        "pg_index_column_has_property",
        "pg_indexam_has_property",
        "pg_indexam_progress_phasename",
        "pg_xact_status",
        "pg_last_committed_xact",
        "pg_get_multixact_members",
        "pg_available_extension_versions",
        "pg_extension_update_paths",
        "pg_extension_config_dump",
        "pg_clear_relation_stats",
        "pg_clear_attribute_stats",
        "pg_restore_relation_stats",
        "pg_restore_attribute_stats",
        "pg_identify_object",
        "pg_identify_object_as_address",
        "pg_get_object_address",
        "pg_show_all_file_settings",
        "pg_xact_commit_timestamp",
        "pg_xact_commit_timestamp_origin",
        "pg_available_extensions",
        "pg_hba_file_rules",
        "pg_ident_file_mappings",
        "pg_tablespace_databases",
        "pg_nextoid",
        "satisfies_hash_partition",
        "postgresql_fdw_validator",
        "fmgr_sql_validator",
        "fmgr_internal_validator",
        "fmgr_c_validator",
        "amvalidate",
        "pg_available_wal_summaries",
        "pg_wal_summary_contents",
        "pg_get_wal_summarizer_state",
    ];
    let mut probe = Statement::Select(select.clone());
    let mut found = false;
    let _ = crate::user_functions::walk_statement_mut(&mut probe, &mut |expr| {
        if let ExprKind::Function(call) = &expr.kind
            && let Some(part) = call.name.parts.last()
        {
            let name = part.value.to_ascii_lowercase();
            if NAMES.contains(&name.as_str())
                || name == "pg_safe_snapshot_blocking_pids"
                || name == "pg_get_wait_events"
            {
                found = true;
            }
        }
        Ok(())
    });
    found
}

/// Whether a constant SELECT calls a text search function or casts to a text
/// search registry type, which may depend on DDL-created objects.
fn select_uses_text_search(select: &rusty_sql::ast::SelectStmt) -> bool {
    use rusty_sql::ast::{ExprKind, Statement};

    const NAMES: [&str; 13] = [
        "ts_lexize",
        "ts_parse",
        "ts_token_type",
        "ts_debug",
        "to_tsvector",
        "to_tsquery",
        "plainto_tsquery",
        "phraseto_tsquery",
        "websearch_to_tsquery",
        "setweight",
        "strip",
        "ts_rank",
        "ts_rank_cd",
    ];
    let mut probe = Statement::Select(select.clone());
    let mut found = false;
    let _ = crate::user_functions::walk_statement_mut(&mut probe, &mut |expr| {
        match &expr.kind {
            ExprKind::Function(call) => {
                if let Some(part) = call.name.parts.last() {
                    let name = part.value.to_ascii_lowercase();
                    if NAMES.contains(&name.as_str()) {
                        found = true;
                    }
                }
            }
            ExprKind::Cast { type_name, .. } => {
                if type_name.words.last().is_some_and(|word| {
                    word.eq_ignore_ascii_case("regconfig")
                        || word.eq_ignore_ascii_case("regdictionary")
                }) {
                    found = true;
                }
            }
            ExprKind::TypedLiteral(typed) => {
                if typed.type_name.words.last().is_some_and(|word| {
                    word.eq_ignore_ascii_case("regconfig")
                        || word.eq_ignore_ascii_case("regdictionary")
                }) {
                    found = true;
                }
            }
            _ => {}
        }
        Ok(())
    });
    found
}

/// Whether a constant SELECT needs the engine because it contains a
/// `regclass` cast or `to_regclass` call that must resolve live relations.
fn select_uses_regclass(select: &rusty_sql::ast::SelectStmt) -> bool {
    use rusty_sql::ast::{ExprKind, Statement};

    let mut probe = Statement::Select(select.clone());
    let mut found = false;
    let _ = crate::user_functions::walk_statement_mut(&mut probe, &mut |expr| {
        match &expr.kind {
            ExprKind::Cast { type_name, .. } => {
                if type_name
                    .words
                    .last()
                    .is_some_and(|word| word.eq_ignore_ascii_case("regclass"))
                {
                    found = true;
                }
            }
            ExprKind::TypedLiteral(typed) => {
                if typed
                    .type_name
                    .words
                    .last()
                    .is_some_and(|word| word.eq_ignore_ascii_case("regclass"))
                {
                    found = true;
                }
            }
            ExprKind::Function(call) => {
                if call
                    .name
                    .parts
                    .last()
                    .is_some_and(|part| part.value.eq_ignore_ascii_case("to_regclass"))
                {
                    found = true;
                }
            }
            _ => {}
        }
        Ok(())
    });
    found
}

fn select_needs_engine(select: &rusty_sql::ast::SelectStmt) -> bool {
    use rusty_sql::ast::{SelectBody, SelectItemKind};

    if crate::engine::select_uses_sequence_function(select) {
        return true;
    }
    if select_uses_privilege_inquiry(select) {
        return true;
    }
    if select_uses_function(select, "pg_get_acl") {
        return true;
    }
    if select_uses_stat_helper(select) {
        return true;
    }
    if select_uses_text_search(select) {
        return true;
    }
    if select_uses_function(select, "pg_get_publication_tables") {
        return true;
    }
    if select_uses_function(select, "pg_replication_origin_xact_setup") {
        return true;
    }
    if select_uses_json_record_function(select) {
        return true;
    }
    if !select.order_by.is_empty() || select.limit.is_some() || select.offset.is_some() {
        return true;
    }
    match &select.body {
        SelectBody::Simple(simple) => {
            simple.into.is_some()
                || !simple.from.is_empty()
                || simple.selection.is_some()
                || !simple.group_by.is_empty()
                || simple.having.is_some()
                || simple.distinct.is_some()
                || simple.targets.iter().any(|item| match &item.kind {
                    SelectItemKind::Expr(expr) => expr_has_window(expr) || expr_has_subquery(expr),
                    SelectItemKind::Wildcard { .. } => false,
                })
        }
        _ => true,
    }
}

/// Returns `true` when `expr` contains a subquery expression.
fn expr_has_subquery(expr: &rusty_sql::ast::Expr) -> bool {
    use rusty_sql::ast::{AnyAllRight, ExprKind};

    match &expr.kind {
        ExprKind::Subquery(_)
        | ExprKind::Exists(_)
        | ExprKind::InSubquery { .. }
        | ExprKind::ArraySubquery(_) => true,
        ExprKind::Function(call) => {
            call.args.iter().any(|arg| expr_has_subquery(arg.expr()))
                || call.filter.as_deref().is_some_and(expr_has_subquery)
        }
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::IsBool { expr, .. }
        | ExprKind::IsJson { expr, .. }
        | ExprKind::Cast { expr, .. }
        | ExprKind::Subscript { expr, .. }
        | ExprKind::FieldAccess { expr, .. }
        | ExprKind::Collate { expr, .. }
        | ExprKind::Nested(expr) => expr_has_subquery(expr),
        ExprKind::Binary { left, right, .. } | ExprKind::IsDistinctFrom { left, right, .. } => {
            expr_has_subquery(left) || expr_has_subquery(right)
        }
        ExprKind::Between {
            expr, low, high, ..
        } => expr_has_subquery(expr) || expr_has_subquery(low) || expr_has_subquery(high),
        ExprKind::InList { expr, list, .. } => {
            expr_has_subquery(expr) || list.iter().any(expr_has_subquery)
        }
        ExprKind::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_has_subquery(expr)
                || expr_has_subquery(pattern)
                || escape.as_deref().is_some_and(expr_has_subquery)
        }
        ExprKind::Case(case) => {
            case.operand.as_deref().is_some_and(expr_has_subquery)
                || case.whens.iter().any(|branch| {
                    expr_has_subquery(&branch.condition) || expr_has_subquery(&branch.result)
                })
                || case.else_result.as_deref().is_some_and(expr_has_subquery)
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Grouping(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => items.iter().any(expr_has_subquery),
        ExprKind::NullIf { left, right } => expr_has_subquery(left) || expr_has_subquery(right),
        ExprKind::AnyAll(any_all) => {
            expr_has_subquery(&any_all.left)
                || match &any_all.right {
                    AnyAllRight::Array(array) => expr_has_subquery(array),
                    AnyAllRight::Subquery(_) => true,
                }
        }
        ExprKind::JsonFunction(function) => {
            expr_has_subquery(&function.context)
                || expr_has_subquery(&function.path)
                || function
                    .on_empty
                    .as_ref()
                    .and_then(|behavior| behavior.expr.as_deref())
                    .is_some_and(expr_has_subquery)
                || function
                    .on_error
                    .as_ref()
                    .and_then(|behavior| behavior.expr.as_deref())
                    .is_some_and(expr_has_subquery)
        }
        _ => false,
    }
}

/// Returns `true` when `expr` contains a function call with an `OVER` clause.
fn expr_has_window(expr: &rusty_sql::ast::Expr) -> bool {
    use rusty_sql::ast::{AnyAllRight, ExprKind};

    match &expr.kind {
        ExprKind::Function(call) => {
            call.over.is_some()
                || call.args.iter().any(|arg| expr_has_window(arg.expr()))
                || call.filter.as_deref().is_some_and(expr_has_window)
        }
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::IsBool { expr, .. }
        | ExprKind::IsJson { expr, .. }
        | ExprKind::Cast { expr, .. }
        | ExprKind::Subscript { expr, .. }
        | ExprKind::FieldAccess { expr, .. }
        | ExprKind::Collate { expr, .. }
        | ExprKind::Nested(expr) => expr_has_window(expr),
        ExprKind::Binary { left, right, .. } | ExprKind::IsDistinctFrom { left, right, .. } => {
            expr_has_window(left) || expr_has_window(right)
        }
        ExprKind::Between {
            expr, low, high, ..
        } => expr_has_window(expr) || expr_has_window(low) || expr_has_window(high),
        ExprKind::InList { expr, list, .. } => {
            expr_has_window(expr) || list.iter().any(expr_has_window)
        }
        ExprKind::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_has_window(expr)
                || expr_has_window(pattern)
                || escape.as_deref().is_some_and(expr_has_window)
        }
        ExprKind::Case(case) => {
            case.operand.as_deref().is_some_and(expr_has_window)
                || case.whens.iter().any(|branch| {
                    expr_has_window(&branch.condition) || expr_has_window(&branch.result)
                })
                || case.else_result.as_deref().is_some_and(expr_has_window)
        }
        ExprKind::Coalesce(items)
        | ExprKind::Greatest(items)
        | ExprKind::Least(items)
        | ExprKind::Grouping(items)
        | ExprKind::Array(items)
        | ExprKind::Row(items) => items.iter().any(expr_has_window),
        ExprKind::AnyAll(any_all) => {
            expr_has_window(&any_all.left)
                || matches!(&any_all.right, AnyAllRight::Array(array) if expr_has_window(array))
        }
        _ => false,
    }
}

/// Chunk size for `CopyData` messages.
const COPY_CHUNK: usize = 64 * 1024;

/// Output buffer capacity kept across frontend messages. Larger responses
/// release their buffer instead of pinning the capacity for the connection's
/// lifetime.
const OUTPUT_BUFFER_MAX_RETAINED: usize = 4 * 1024 * 1024;

/// Frames a backend message with its length prefix.
fn copy_frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 5);
    out.push(tag);
    out.extend_from_slice(
        &(i32::try_from(payload.len())
            .unwrap_or(i32::MAX)
            .saturating_add(4))
        .to_be_bytes(),
    );
    out.extend_from_slice(payload);
    out
}

fn copy_data(payload: &[u8]) -> Vec<u8> {
    copy_frame(b'd', payload)
}

fn copy_done() -> Vec<u8> {
    copy_frame(b'c', &[])
}

/// Serializes a result for the simple-query path (with `RowDescription`) or
/// the extended path (without it: `Describe` already sent the shape).
fn encode_result(out: &mut Vec<u8>, result: &QueryResult, include_row_description: bool) {
    if include_row_description && !result.fields.is_empty() {
        row_description_into(out, &result.fields);
    }
    let mut scratch = String::new();
    for row in &result.rows {
        // Simple-query and non-portal paths use text format.
        if let Err(error) = encode_data_row(out, row, Some(&result.fields), &[], &mut scratch) {
            // This should not happen for text encoding; fall back to an empty row.
            let _ = error;
            data_row_into(out, &[]);
        }
    }
    if !result.tag.is_empty() {
        command_complete_into(out, &result.tag);
    }
}

/// Encodes one `DataRow`, rendering each value using the portal's result
/// format codes (text by default).
fn encode_data_row(
    out: &mut Vec<u8>,
    row: &[Datum],
    fields: Option<&[FieldDescription]>,
    result_formats: &[i16],
    scratch: &mut String,
) -> Result<(), DbError> {
    let count = row.len().min(i16::MAX as usize);
    let uniform_format = match result_formats.len() {
        0 => Some(0i16),
        1 => Some(result_formats[0]),
        _ => None,
    };
    let all_text = uniform_format == Some(0);

    if all_text {
        // Fast path: text-only rows are infallible and avoid per-row temp vectors.
        let start = out.len();
        out.push(b'D');
        out.extend_from_slice(&0i32.to_be_bytes()); // length placeholder
        out.extend_from_slice(&(count as i16).to_be_bytes());
        for datum in row.iter().take(count) {
            if datum.is_null() {
                out.extend_from_slice(&(-1i32).to_be_bytes());
                continue;
            }
            scratch.clear();
            let _ = std::fmt::Write::write_fmt(scratch, format_args!("{datum}"));
            let bytes = scratch.as_bytes();
            let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&bytes[..len as usize]);
        }
        let msg_len = i32::try_from(out.len() - start - 1).unwrap_or(i32::MAX);
        out[start + 1..start + 5].copy_from_slice(&msg_len.to_be_bytes());
        return Ok(());
    }

    // Binary/mixed formats: pre-encode so we don't emit a partial DataRow on error.
    let mut columns: Vec<Option<Vec<u8>>> = Vec::with_capacity(count);
    for index in 0..count {
        let datum = &row[index];
        if datum.is_null() {
            columns.push(None);
            continue;
        }
        let format = uniform_format.unwrap_or_else(|| result_formats.get(index).copied().unwrap_or(0));
        if format == 1 {
            let oid = fields
                .and_then(|f| f.get(index))
                .map(|field| field.type_oid as u32)
                .unwrap_or(0);
            let bytes = if oid == 0 {
                TypeIo::to_binary(datum)
            } else {
                TypeIo::to_binary_oid(oid, datum)
            }
            .map_err(|error| {
                DbError::new(sqlstate::INTERNAL_ERROR, error.to_string())
                    .with_detail(format!("column {index} oid {oid}"))
            })?;
            columns.push(Some(bytes));
        } else {
            scratch.clear();
            let _ = std::fmt::Write::write_fmt(scratch, format_args!("{datum}"));
            columns.push(Some(scratch.as_bytes().to_vec()));
        }
    }
    let refs: Vec<Option<&[u8]>> = columns.iter().map(|value| value.as_deref()).collect();
    data_row_into(out, &refs);
    Ok(())
}

/// Converts a SQL parse error into a protocol error with a 1-based position.
fn parse_error(sql: &str, error: &ParseError) -> DbError {
    let position = sql
        .get(..error.position)
        .map(|prefix| prefix.chars().count() + 1)
        .unwrap_or(1);
    let message = if error.near.is_empty() {
        "syntax error at end of input".to_owned()
    } else {
        format!("syntax error at or near \"{}\"", error.near)
    };
    DbError::new(sqlstate::SYNTAX_ERROR, message)
        .with_position(i32::try_from(position).unwrap_or(1))
        .with_detail(error.message.clone())
}

/// Decodes a `Bind` message payload.
#[allow(dead_code)]
fn decode_bind(payload: &[u8]) -> Result<BindData, DbError> {
    let mut reader = PayloadReader::new(payload);
    let portal = reader.cstring()?;
    let statement = reader.cstring()?;

    let format_count = reader.i16()?;
    if format_count < 0 {
        return Err(DbError::protocol_violation(
            "negative parameter format count in Bind",
        ));
    }
    let mut parameter_formats = Vec::with_capacity(format_count as usize);
    for _ in 0..format_count {
        parameter_formats.push(reader.i16()?);
    }

    let parameter_count = reader.i16()?;
    if parameter_count < 0 {
        return Err(DbError::protocol_violation(
            "negative parameter count in Bind",
        ));
    }
    let mut parameters = Vec::with_capacity(parameter_count as usize);
    for _ in 0..parameter_count {
        let length = reader.i32()?;
        if length < 0 {
            parameters.push(None);
        } else {
            let bytes = reader.take(length as usize)?;
            parameters.push(Some(bytes.to_vec()));
        }
    }

    let result_count = reader.i16()?;
    if result_count < 0 {
        return Err(DbError::protocol_violation(
            "negative result format count in Bind",
        ));
    }
    let mut result_formats = Vec::with_capacity(result_count as usize);
    for _ in 0..result_count {
        result_formats.push(reader.i16()?);
    }
    reader.finish()?;

    Ok(BindData {
        portal,
        statement,
        parameter_formats,
        parameters,
        result_formats,
    })
}

/// A bounds-checked cursor over a frontend message payload.
#[allow(dead_code)]
struct PayloadReader<'a> {
    data: &'a [u8],
}

#[allow(dead_code)]
impl<'a> PayloadReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], DbError> {
        if self.data.len() < len {
            return Err(DbError::protocol_violation(
                "truncated frontend message payload",
            ));
        }
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }

    fn i16(&mut self) -> Result<i16, DbError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| DbError::protocol_violation("truncated i16"))?;
        Ok(i16::from_be_bytes(bytes))
    }

    fn i32(&mut self) -> Result<i32, DbError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| DbError::protocol_violation("truncated i32"))?;
        Ok(i32::from_be_bytes(bytes))
    }

    fn cstring(&mut self) -> Result<String, DbError> {
        let end = self
            .data
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| DbError::protocol_violation("unterminated string in Bind"))?;
        let bytes = &self.data[..end];
        self.data = &self.data[end + 1..];
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| DbError::new("22021", "invalid UTF-8 in protocol string"))
    }

    fn finish(&self) -> Result<(), DbError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(DbError::protocol_violation(
                "trailing bytes in frontend message",
            ))
        }
    }
}
