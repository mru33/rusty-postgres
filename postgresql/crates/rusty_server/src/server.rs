//! TCP and Unix-domain listeners, connection threads and shutdown.
//!
//! [`Server::start`] binds the configured addresses and returns a
//! [`ServerHandle`]. The handle can request a graceful shutdown
//! ([`ServerHandle::shutdown`]) and join the accept threads
//! ([`ServerHandle::wait`]); connection threads finish on their own when their
//! clients disconnect.
//!
//! ## Signals
//!
//! `std` cannot install a `SIGINT`/`SIGTERM` handler without `unsafe` or a
//! platform crate, and `rusty_sys` is not yet a dependency of this crate.
//! The binary therefore relies on the default signal disposition (the process
//! exits on Ctrl-C/SIGTERM) and offers graceful shutdown through the
//! programmatic handle and a `quit` line on stdin. Signal-driven graceful
//! shutdown is not implemented yet.

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusty_tls::{AnonymousIdentity, CertificateKey, ServerIdentity};
use rusty_vacuum::AutoVacuumConfig;

use rusty_txn::{PreparedTransactions, SharedTransactions};

use crate::auth::{self, AuthConfig};
use crate::config::Config;
use crate::engine::Engine;
use crate::notifications::NotificationHub;
use crate::session::{self, ConnectionInfo};
use crate::stats::{StatsHandle, StatsShared};

/// How often the accept loops check for shutdown while idle.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Signals and key data registered for one live backend.
struct BackendEntry {
    /// Secret key presented in `CancelRequest` packets.
    secret_key: i32,
    /// Set to abort the statement currently running in the backend.
    cancel: Arc<AtomicBool>,
    /// Set to terminate the backend's connection.
    terminate: Arc<AtomicBool>,
}

/// Shared state visible to every connection.
pub(crate) struct ServerState {
    /// Server-wide configuration (each session clones its GUC map).
    pub(crate) config: Config,
    /// Shared engine, present when the server runs over a data directory.
    engine: Option<Arc<Engine>>,
    /// Locks, serializable conflict tracking and prepared transactions.
    transactions: Arc<SharedTransactions>,
    /// Authentication rules and stored verifiers.
    auth: AuthConfig,
    /// Whether TLS is enabled.
    ssl: bool,
    /// Identity presented during a TLS handshake.
    tls_identity: ServerIdentity,
    /// CA bundle for optional client certificate validation.
    tls_client_ca: Option<Vec<u8>>,
    /// `tls-server-end-point` data for the server certificate.
    tls_channel_binding: Option<Vec<u8>>,
    /// Set when the server should stop accepting connections.
    shutdown: Arc<AtomicBool>,
    /// Base for the `BackendKeyData` process id.
    base_pid: i32,
    /// Monotonic per-connection counter.
    next_backend: AtomicI32,
    /// Server-wide statistics shared by sessions and the engine.
    stats: StatsHandle,
    /// Active backend control entries, keyed by process id.
    cancel_registry: Mutex<BTreeMap<i32, BackendEntry>>,
    /// LISTEN/NOTIFY listener routing shared by every session.
    notifications: Arc<NotificationHub>,
}

impl ServerState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: Config,
        shutdown: Arc<AtomicBool>,
        engine: Option<Arc<Engine>>,
        transactions: Arc<SharedTransactions>,
        auth: AuthConfig,
        ssl: bool,
        tls_identity: ServerIdentity,
        tls_client_ca: Option<Vec<u8>>,
        tls_channel_binding: Option<Vec<u8>>,
        stats: StatsHandle,
    ) -> Self {
        Self {
            config,
            engine,
            transactions,
            auth,
            ssl,
            tls_identity,
            tls_client_ca,
            tls_channel_binding,
            shutdown,
            base_pid: (std::process::id() as i32) & 0x3fff_ffff,
            next_backend: AtomicI32::new(0),
            stats,
            cancel_registry: Mutex::new(BTreeMap::new()),
            notifications: Arc::new(NotificationHub::new()),
        }
    }

    /// Returns the server's LISTEN/NOTIFY router.
    pub(crate) fn notifications(&self) -> Arc<NotificationHub> {
        Arc::clone(&self.notifications)
    }

    /// Returns the server-wide statistics handle.
    pub(crate) fn stats(&self) -> &StatsHandle {
        &self.stats
    }

    /// Returns the shared engine, if this server has a data directory.
    pub(crate) fn engine(&self) -> Option<Arc<Engine>> {
        self.engine.clone()
    }

    /// Returns the shared transaction services.
    pub(crate) fn transactions(&self) -> Arc<SharedTransactions> {
        Arc::clone(&self.transactions)
    }

    /// Returns the authentication configuration.
    pub(crate) fn auth(&self) -> &AuthConfig {
        &self.auth
    }

    /// Whether TLS is enabled.
    pub(crate) fn ssl_enabled(&self) -> bool {
        self.ssl
    }

    /// Returns the identity to present during a TLS handshake.
    pub(crate) fn tls_identity(&self) -> ServerIdentity {
        self.tls_identity.clone()
    }

    /// Returns the CA bundle used to verify client certificates, if any.
    pub(crate) fn tls_client_ca(&self) -> Option<&[u8]> {
        self.tls_client_ca.as_deref()
    }

    /// Returns the `tls-server-end-point` channel-binding data, if a
    /// certificate is configured.
    pub(crate) fn tls_channel_binding(&self) -> Option<&[u8]> {
        self.tls_channel_binding.as_deref()
    }

    /// Whether a shutdown was requested.
    fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    /// Allocates the process id and secret key for a new backend.
    pub(crate) fn next_backend_key(&self) -> (i32, i32) {
        let counter = self.next_backend.fetch_add(1, Ordering::Relaxed);
        let pid = (self.base_pid.wrapping_add(counter) & 0x3fff_ffff).max(1);
        (pid, generate_secret(pid))
    }

    /// Registers an active backend's cancel key and signal flags.
    pub(crate) fn register_cancel(
        &self,
        pid: i32,
        secret_key: i32,
        cancel: Arc<AtomicBool>,
        terminate: Arc<AtomicBool>,
    ) {
        self.cancel_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                pid,
                BackendEntry {
                    secret_key,
                    cancel,
                    terminate,
                },
            );
    }

    /// Removes an active backend from the cancel registry.
    pub(crate) fn unregister_cancel(&self, pid: i32) {
        self.cancel_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&pid);
    }

    /// Requests cancellation for a backend if the secret key matches.
    ///
    /// Returns `true` when a matching active backend was found.
    pub(crate) fn request_cancel(&self, pid: i32, secret_key: i32) -> bool {
        let guard = self
            .cancel_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.get(&pid) {
            Some(entry) if entry.secret_key == secret_key => {
                entry.cancel.store(true, Ordering::SeqCst);
                true
            }
            _ => false,
        }
    }

    /// Cancels the statement running in `pid`, like `pg_cancel_backend(pid)`.
    ///
    /// Returns `true` when an active backend with that process id was found.
    pub(crate) fn cancel_backend(&self, pid: i32) -> bool {
        let guard = self
            .cancel_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.get(&pid) {
            Some(entry) => {
                entry.cancel.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    /// Terminates the backend `pid`, like `pg_terminate_backend(pid)`.
    ///
    /// Sets both the cancel and terminate flags so a running statement stops
    /// promptly and the session loop closes the connection. Returns `true`
    /// when an active backend with that process id was found.
    pub(crate) fn terminate_backend(&self, pid: i32) -> bool {
        let guard = self
            .cancel_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.get(&pid) {
            Some(entry) => {
                entry.terminate.store(true, Ordering::SeqCst);
                entry.cancel.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }
}

/// Derives an unpredictable-but-deterministic secret for `BackendKeyData`.
///
/// The `RandomState` default constructor is seeded by the operating system, so
/// hashing the process id and the current time yields a value a client cannot
/// guess. This is not a cryptographic generator; it will be replaced by an OS
/// CSPRNG when the authentication work lands.
fn generate_secret(backend_pid: i32) -> i32 {
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_i32(backend_pid);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    hasher.write_u128(nanos);
    (hasher.finish() as u32 & 0x7fff_ffff) as i32
}

/// A cloneable handle that can request shutdown without owning the server.
#[derive(Clone, Debug)]
pub struct ShutdownHandle {
    flag: Arc<AtomicBool>,
}

impl ShutdownHandle {
    /// Requests a graceful shutdown.
    pub fn shutdown(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    /// Whether shutdown was already requested.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// A running server.
pub struct ServerHandle {
    shutdown: Arc<AtomicBool>,
    /// Wakes the autovacuum thread from its naptime on shutdown.
    autovacuum_wake: Option<Sender<()>>,
    local_addr: Option<SocketAddr>,
    socket_path: Option<PathBuf>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl ServerHandle {
    /// The bound TCP address, if TCP is enabled.
    #[must_use]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// The bound TCP port, if TCP is enabled.
    #[must_use]
    pub fn port(&self) -> Option<u16> {
        self.local_addr.map(|address| address.port())
    }

    /// The Unix socket path, if one was created.
    #[must_use]
    pub fn socket_path(&self) -> Option<&Path> {
        self.socket_path.as_deref()
    }

    /// Requests a graceful shutdown of the accept loops.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(wake) = &self.autovacuum_wake {
            let _ = wake.send(());
        }
    }

    /// Whether shutdown was already requested.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    /// Returns a cloneable shutdown handle.
    #[must_use]
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle {
            flag: Arc::clone(&self.shutdown),
        }
    }

    /// Waits for the accept threads to finish and removes the Unix socket.
    ///
    /// This does not wait for connection threads: each one ends when its
    /// client disconnects.
    pub fn wait(&self) {
        let handles = {
            let mut guard = self
                .threads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.join();
        }
        if let Some(path) = &self.socket_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Entry point for binding and running the server.
pub struct Server;

impl Server {
    /// Binds the configured listeners and starts accepting connections.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the data directory cannot be created, a TCP
    /// address cannot be bound, or an address cannot be parsed. Unix socket
    /// failures are logged and ignored (best effort).
    pub fn start(config: Config) -> io::Result<ServerHandle> {
        let stats = StatsShared::new();
        let prepared = match config.data_dir() {
            Some(directory) => {
                std::fs::create_dir_all(&directory)?;
                PreparedTransactions::open(directory.join("pg_twophase"))
                    .map_err(|error| io::Error::other(error.to_string()))?
            }
            None => PreparedTransactions::in_memory(),
        };
        let transactions = Arc::new(SharedTransactions::new(prepared));
        let engine = match config.data_dir() {
            Some(directory) => Some(Arc::new(
                Engine::open(directory, Arc::clone(&transactions), Arc::clone(&stats))
                    .map_err(|error| io::Error::other(error.to_string()))?,
            )),
            None => None,
        };

        let requested_ssl = config.gucs().get("ssl") == Some("on");
        let tls13_enabled = tls13_protocol_enabled(&config)?;
        let ssl = requested_ssl && tls13_enabled;
        if requested_ssl && !tls13_enabled {
            eprintln!(
                "[rusty_server] ssl is on but ssl_min_protocol_version/ssl_max_protocol_version \
                 excludes TLSv1.3; SSLRequest will be declined"
            );
        }
        let auth = load_auth_config(&config)?;
        let tls = load_tls_config(&config, ssl)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(ServerState::new(
            config,
            Arc::clone(&shutdown),
            engine,
            transactions,
            auth,
            ssl,
            tls.identity,
            tls.client_ca,
            tls.channel_binding,
            stats,
        ));
        let mut threads = Vec::new();
        let mut autovacuum_wake = None;
        if state.config.gucs().get("autovacuum") == Some("on")
            && let Some(engine) = state.engine()
        {
            let (wake_tx, wake_rx) = std::sync::mpsc::channel();
            let config = state.config.clone();
            let shutdown = Arc::clone(&shutdown);
            threads.push(thread::spawn(move || {
                autovacuum_loop(engine, config, shutdown, wake_rx);
            }));
            autovacuum_wake = Some(wake_tx);
        }
        let mut local_addr = None;
        let mut port = state.config.port();

        for (index, address) in state.config.listen_addresses().iter().enumerate() {
            let ip = parse_listen_address(address)?;
            let listener = TcpListener::bind(SocketAddr::new(ip, port))?;
            let bound = listener.local_addr()?;
            if index == 0 {
                port = bound.port();
                local_addr = Some(bound);
            }
            listener.set_nonblocking(true)?;
            let state = Arc::clone(&state);
            threads.push(thread::spawn(move || accept_tcp(listener, state)));
        }

        let mut socket_path = None;
        #[cfg(unix)]
        if let Some(directory) = state.config.socket_dir() {
            match bind_unix(&directory, port) {
                Ok((listener, path)) => {
                    socket_path = Some(path);
                    let state = Arc::clone(&state);
                    threads.push(thread::spawn(move || accept_unix(listener, state)));
                }
                Err(error) => {
                    eprintln!(
                        "[rusty_server] could not create Unix socket in {}: {error}",
                        directory.display()
                    );
                }
            }
        }

        Ok(ServerHandle {
            shutdown,
            autovacuum_wake,
            local_addr,
            socket_path,
            threads: Mutex::new(threads),
        })
    }
}

/// Background autovacuum loop: every `autovacuum_naptime` runs one engine
/// cycle with the server-wide GUCs. The wait is woken early on shutdown.
fn autovacuum_loop(
    engine: Arc<Engine>,
    config: Config,
    shutdown: Arc<AtomicBool>,
    wake: Receiver<()>,
) {
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let autovacuum_config = autovacuum_config(&config);
        let _ = engine.run_autovacuum_cycle(&autovacuum_config);
        match wake.recv_timeout(autovacuum_config.naptime) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Builds the autovacuum configuration from the server GUCs.
fn autovacuum_config(config: &Config) -> AutoVacuumConfig {
    let gucs = config.gucs();
    let mut settings = AutoVacuumConfig::default();
    settings.naptime = gucs
        .get("autovacuum_naptime")
        .and_then(parse_duration)
        .unwrap_or(settings.naptime)
        .max(Duration::from_millis(10));
    settings.vacuum_threshold = gucs
        .get("autovacuum_vacuum_threshold")
        .and_then(|value| value.parse().ok())
        .unwrap_or(settings.vacuum_threshold);
    settings.vacuum_scale_factor = gucs
        .get("autovacuum_vacuum_scale_factor")
        .and_then(|value| value.parse().ok())
        .unwrap_or(settings.vacuum_scale_factor);
    settings.analyze_threshold = gucs
        .get("autovacuum_analyze_threshold")
        .and_then(|value| value.parse().ok())
        .unwrap_or(settings.analyze_threshold);
    settings.analyze_scale_factor = gucs
        .get("autovacuum_analyze_scale_factor")
        .and_then(|value| value.parse().ok())
        .unwrap_or(settings.analyze_scale_factor);
    settings
}

/// Parses a duration such as `60s`, `100ms` or `2min`.
fn parse_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let split = value
        .find(|character: char| !(character.is_ascii_digit() || character == '.'))
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let number: f64 = number.parse().ok()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    let unit = unit.trim().to_ascii_lowercase();
    let seconds = match unit.as_str() {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => number,
        "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => number / 1_000.0,
        "us" | "usec" | "usecs" | "microsecond" | "microseconds" => number / 1_000_000.0,
        "min" | "mins" | "minute" | "minutes" | "m" => number * 60.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => number * 3_600.0,
        "d" | "day" | "days" => number * 86_400.0,
        _ => return None,
    };
    Some(Duration::from_secs_f64(seconds))
}

/// Loads the HBA rule table and the stored password verifiers.
fn load_auth_config(config: &Config) -> io::Result<AuthConfig> {
    let explicit = config
        .gucs()
        .get("hba_file")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let path = explicit.or_else(|| config.data_dir().map(|dir| dir.join("pg_hba.conf")));
    let rules = match path {
        Some(path) if path.exists() => {
            let text = std::fs::read_to_string(&path)?;
            auth::parse_hba(&text).map_err(io::Error::other)?
        }
        _ => Vec::new(),
    };
    let credentials = match config.data_dir() {
        Some(directory) => {
            let snapshot = directory.join("global").join(rusty_initdb::SNAPSHOT_FILE);
            if snapshot.exists() {
                let snapshot = rusty_initdb::read_snapshot(&snapshot)
                    .map_err(|error| io::Error::other(error.to_string()))?;
                snapshot
                    .credentials
                    .into_iter()
                    .map(|credential| (credential.role, credential.verifier))
                    .collect::<BTreeMap<_, _>>()
            } else {
                BTreeMap::new()
            }
        }
        None => BTreeMap::new(),
    };
    Ok(AuthConfig { rules, credentials })
}

/// TLS material loaded at server startup.
struct TlsMaterial {
    identity: ServerIdentity,
    client_ca: Option<Vec<u8>>,
    channel_binding: Option<Vec<u8>>,
}

/// Maps a PostgreSQL `ssl_*_protocol_version` spelling to an ordinal.
fn protocol_version_rank(value: &str) -> Option<u8> {
    match value {
        "TLSv1" => Some(1),
        "TLSv1.1" => Some(2),
        "TLSv1.2" => Some(3),
        "TLSv1.3" => Some(4),
        _ => None,
    }
}

/// Checks that the configured TLS version range is valid and contains
/// TLSv1.3, the only protocol version implemented.
fn tls13_protocol_enabled(config: &Config) -> io::Result<bool> {
    let minimum_text = config
        .gucs()
        .get("ssl_min_protocol_version")
        .unwrap_or("TLSv1.2");
    let maximum_text = config.gucs().get("ssl_max_protocol_version").unwrap_or("");
    let minimum = protocol_version_rank(minimum_text).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid ssl_min_protocol_version {minimum_text:?}"),
        )
    })?;
    let maximum = if maximum_text.is_empty() {
        4
    } else {
        protocol_version_rank(maximum_text).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid ssl_max_protocol_version {maximum_text:?}"),
            )
        })?
    };
    if maximum < minimum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "ssl_max_protocol_version ({maximum_text}) is lower than ssl_min_protocol_version ({minimum_text})"
            ),
        ));
    }
    Ok(minimum <= 4 && maximum >= 4)
}

/// Resolves a TLS file setting relative to the data directory.
fn resolve_tls_path(config: &Config, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else if let Some(directory) = config.data_dir() {
        directory.join(path)
    } else {
        path
    }
}

/// Loads the TLS identity and optional client CA bundle.
fn load_tls_config(config: &Config, ssl: bool) -> io::Result<TlsMaterial> {
    if !ssl {
        return Ok(TlsMaterial {
            identity: ServerIdentity::Anonymous(AnonymousIdentity),
            client_ca: None,
            channel_binding: None,
        });
    }
    let certificate = config.gucs().get("ssl_cert_file").unwrap_or("");
    let key = config.gucs().get("ssl_key_file").unwrap_or("");
    if certificate.is_empty() || key.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ssl_cert_file and ssl_key_file must be set when ssl is on",
        ));
    }
    let certificate_path = resolve_tls_path(config, certificate);
    let key_path = resolve_tls_path(config, key);
    let certificate_pem = std::fs::read_to_string(&certificate_path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "could not read ssl_cert_file {}: {error}",
                certificate_path.display()
            ),
        )
    })?;
    let key_pem = std::fs::read_to_string(&key_path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "could not read ssl_key_file {}: {error}",
                key_path.display()
            ),
        )
    })?;
    let identity = CertificateKey::from_pem(&certificate_pem, &key_pem)
        .map(ServerIdentity::Certificate)
        .map_err(io::Error::other)?;
    let channel_binding = match &identity {
        ServerIdentity::Certificate(material) => material
            .certificate_chain
            .first()
            .map(|leaf| rusty_crypto::tls_server_end_point(leaf).map_err(io::Error::other))
            .transpose()?,
        ServerIdentity::Anonymous(_) => None,
    };
    let ca_name = config.gucs().get("ssl_ca_file").unwrap_or("");
    let client_ca = if ca_name.is_empty() {
        None
    } else {
        let ca_path = resolve_tls_path(config, ca_name);
        Some(std::fs::read(&ca_path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("could not read ssl_ca_file {}: {error}", ca_path.display()),
            )
        })?)
    };
    Ok(TlsMaterial {
        identity,
        client_ca,
        channel_binding,
    })
}

/// Parses one `listen_addresses` entry.
fn parse_listen_address(address: &str) -> io::Result<IpAddr> {
    match address {
        "localhost" => Ok(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        "*" | "all" => Ok(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        other => other.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid listen address {other:?}"),
            )
        }),
    }
}

/// Accept loop for one TCP listener.
fn accept_tcp(listener: TcpListener, state: Arc<ServerState>) {
    loop {
        if state.is_shutting_down() {
            break;
        }
        match listener.accept() {
            Ok((stream, address)) => {
                let local = stream.local_addr().ok();
                let info = ConnectionInfo {
                    peer: address.to_string(),
                    local: false,
                    address: Some(address.ip()),
                    client_port: Some(i32::from(address.port())),
                    server_address: local.map(|addr| addr.ip()),
                    server_port: local.map(|addr| i32::from(addr.port())),
                };
                spawn_connection(session::TcpConnection::new(stream), info, Arc::clone(&state));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => {
                eprintln!("[rusty_server] TCP accept error: {error}");
                if state.is_shutting_down() {
                    break;
                }
                thread::sleep(POLL_INTERVAL);
            }
        }
    }
}

/// Accept loop for the Unix-domain listener.
#[cfg(unix)]
fn accept_unix(listener: std::os::unix::net::UnixListener, state: Arc<ServerState>) {
    loop {
        if state.is_shutting_down() {
            break;
        }
        match listener.accept() {
            Ok((stream, _address)) => {
                let info = ConnectionInfo {
                    peer: "unix socket".to_owned(),
                    local: true,
                    address: None,
                    client_port: None,
                    server_address: None,
                    server_port: None,
                };
                spawn_connection(session::UnixConnection::new(stream), info, Arc::clone(&state));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => {
                eprintln!("[rusty_server] Unix accept error: {error}");
                if state.is_shutting_down() {
                    break;
                }
                thread::sleep(POLL_INTERVAL);
            }
        }
    }
}

/// Binds `.s.PGSQL.<port>` in `directory`, cleaning up a stale socket first.
#[cfg(unix)]
fn bind_unix(
    directory: &Path,
    port: u16,
) -> io::Result<(std::os::unix::net::UnixListener, PathBuf)> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    std::fs::create_dir_all(directory)?;
    let path = directory.join(format!(".s.PGSQL.{port}"));
    if path.exists() {
        // If something is still listening, leave it alone; otherwise it is a
        // leftover from a crashed server and can be removed.
        if UnixStream::connect(&path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("socket {} is already in use", path.display()),
            ));
        }
        let _ = std::fs::remove_file(&path);
    }
    let listener = UnixListener::bind(&path)?;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
    listener.set_nonblocking(true)?;
    Ok((listener, path))
}

/// Starts a detached thread running one connection.
fn spawn_connection<Stream>(stream: Stream, info: ConnectionInfo, state: Arc<ServerState>)
where
    Stream: session::Connection + 'static,
{
    thread::spawn(move || {
        if let Err(error) = session::run(stream, info, state) {
            eprintln!("[rusty_server] session error: {error}");
        }
    });
}
