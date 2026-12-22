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

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::config::Config;
use crate::engine::Engine;
use crate::session::{self, ConnectionInfo};

/// How often the accept loops check for shutdown while idle.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Shared state visible to every connection.
pub(crate) struct ServerState {
    /// Server-wide configuration (each session clones its GUC map).
    pub(crate) config: Config,
    /// Shared engine, present when the server runs over a data directory.
    engine: Option<Arc<Engine>>,
    /// Set when the server should stop accepting connections.
    shutdown: Arc<AtomicBool>,
    /// Base for the `BackendKeyData` process id.
    base_pid: i32,
    /// Monotonic per-connection counter.
    next_backend: AtomicI32,
}

impl ServerState {
    fn new(config: Config, shutdown: Arc<AtomicBool>, engine: Option<Arc<Engine>>) -> Self {
        Self {
            config,
            engine,
            shutdown,
            base_pid: (std::process::id() as i32) & 0x3fff_ffff,
            next_backend: AtomicI32::new(0),
        }
    }

    /// Returns the shared engine, if this server has a data directory.
    pub(crate) fn engine(&self) -> Option<Arc<Engine>> {
        self.engine.clone()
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
        let engine = match config.data_dir() {
            Some(directory) => {
                std::fs::create_dir_all(&directory)?;
                Some(Arc::new(
                    Engine::open(directory).map_err(|error| io::Error::other(error.to_string()))?,
                ))
            }
            None => None,
        };

        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(ServerState::new(config, Arc::clone(&shutdown), engine));
        let mut threads = Vec::new();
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
            local_addr,
            socket_path,
            threads: Mutex::new(threads),
        })
    }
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
                let info = ConnectionInfo {
                    peer: address.to_string(),
                    local: address.ip().is_loopback(),
                };
                spawn_connection(stream, info, Arc::clone(&state));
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
                };
                spawn_connection(stream, info, Arc::clone(&state));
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
    Stream: Read + Write + Send + 'static,
{
    thread::spawn(move || {
        if let Err(error) = session::run(stream, info, state) {
            eprintln!("[rusty_server] session error: {error}");
        }
    });
}
