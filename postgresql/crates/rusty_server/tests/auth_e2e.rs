//! End-to-end authentication and transport tests.
//!
//! Clusters are created with `rusty_initdb`, the server runs on an ephemeral
//! port, and `rusty_client` drives SCRAM-SHA-256. TLS is exercised with
//! `rusty_tls` directly because the client library has no TLS path.

use std::io::{Cursor, Read, Write};
use std::net::{IpAddr, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rusty_client::{Client, ClientOptions, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_pgwire::{encode_ssl_request, encode_startup};
use rusty_server::{Config, Server, ServerHandle};
use rusty_tls::TlsConnector;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new(auth_local: AuthMethod, auth_host: AuthMethod, password: Option<&str>) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("rusty_server_auth_{}_{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&directory);
        let mut options = Options::with_pgdata(&directory);
        options.username = Some("postgres".to_owned());
        options.auth_local = auth_local;
        options.auth_host = auth_host;
        options.no_locale = true;
        options.pwprompt = password.is_some();
        let mut input = Cursor::new(
            password
                .map(|password| format!("{password}\n"))
                .unwrap_or_default()
                .into_bytes(),
        );
        let mut out = Vec::new();
        let mut err = Vec::new();
        initialize(&options, &mut input, &mut out, &mut err).expect("initdb creates the cluster");
        Self { directory }
    }

    fn path(&self) -> &Path {
        &self.directory
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn start_server(cluster: &Cluster, ssl: bool) -> ServerHandle {
    let mut config = Config::new();
    config.set("port", "0").expect("ephemeral port");
    config
        .set("listen_addresses", "127.0.0.1")
        .expect("loopback");
    config
        .set("unix_socket_directories", "")
        .expect("no unix socket");
    config
        .set(
            "data_directory",
            cluster.path().to_str().expect("utf-8 path"),
        )
        .expect("data directory");
    config.set("log_statement", "none").expect("quiet logs");
    if ssl {
        config.set("ssl", "on").expect("ssl on");
    }
    Server::start(config).expect("server starts")
}

fn connect(
    handle: &ServerHandle,
    user: &str,
    password: Option<&str>,
) -> Result<Client, rusty_client::ClientError> {
    let port = handle.local_addr().expect("TCP listener").port();
    let mut options = ClientOptions::new(user)
        .with_host("127.0.0.1")
        .with_port(port)
        .with_database("postgres")
        .with_sslmode(SslMode::Disable);
    if let Some(password) = password {
        options = options.with_password(password);
    }
    Client::connect(options)
}

fn read_message<R: Read>(stream: &mut R) -> (u8, Vec<u8>) {
    let mut tag = [0u8; 1];
    stream.read_exact(&mut tag).expect("message tag");
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).expect("message length");
    let length = i32::from_be_bytes(length);
    assert!(length >= 4, "invalid message length {length}");
    let mut payload = vec![0u8; (length - 4) as usize];
    stream.read_exact(&mut payload).expect("message payload");
    (tag[0], payload)
}

fn read_until_ready<R: Read>(stream: &mut R) -> Vec<(u8, Vec<u8>)> {
    let mut messages = Vec::new();
    loop {
        let message = read_message(stream);
        let tag = message.0;
        messages.push(message);
        if tag == b'Z' || tag == b'E' {
            return messages;
        }
    }
}

fn error_field(payload: &[u8], wanted: u8) -> Option<String> {
    let mut index = 0;
    while index < payload.len() {
        let field = payload[index];
        index += 1;
        if field == 0 {
            break;
        }
        let end = payload[index..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| index + offset)?;
        if field == wanted {
            return Some(String::from_utf8_lossy(&payload[index..end]).into_owned());
        }
        index = end + 1;
    }
    None
}

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&(i32::try_from(payload.len()).unwrap() + 4).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn sasl_initial(mechanism: &str, data: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(mechanism.as_bytes());
    payload.push(0);
    payload.extend_from_slice(&i32::try_from(data.len()).unwrap().to_be_bytes());
    payload.extend_from_slice(data);
    frame(b'p', &payload)
}

#[test]
fn scram_accepts_the_correct_password() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::ScramSha256, Some("secret"));
    let handle = start_server(&cluster, false);
    let mut client = connect(&handle, "postgres", Some("secret")).expect("SCRAM succeeds");
    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn scram_rejects_a_wrong_password() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::ScramSha256, Some("secret"));
    let handle = start_server(&cluster, false);
    let error = connect(&handle, "postgres", Some("wrong")).expect_err("wrong password fails");
    assert_eq!(error.sqlstate(), Some("28P01"));
    handle.shutdown();
    handle.wait();
}

#[test]
fn scram_rejects_an_unknown_user_without_revealing_it() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::ScramSha256, Some("secret"));
    let handle = start_server(&cluster, false);
    let error = connect(&handle, "nobody", Some("secret")).expect_err("unknown user fails");
    assert_eq!(error.sqlstate(), Some("28P01"));
    let message = error.to_string();
    assert!(
        message.contains("password authentication failed"),
        "{message}"
    );
    assert!(!message.contains("does not exist"), "{message}");
    handle.shutdown();
    handle.wait();
}

#[test]
fn malformed_sasl_is_a_protocol_error() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::ScramSha256, Some("secret"));
    let handle = start_server(&cluster, false);
    let address = handle.local_addr().expect("TCP address");
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(&encode_startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
        ]))
        .unwrap();
    let (tag, _) = read_message(&mut stream);
    assert_eq!(tag, b'R');
    stream
        .write_all(&sasl_initial("SCRAM-SHA-256", b"not-a-scram-message"))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    let error = messages
        .iter()
        .find(|(tag, _)| *tag == b'E')
        .expect("error response");
    assert_eq!(error_field(&error.1, b'C').as_deref(), Some("08P01"));
    handle.shutdown();
    handle.wait();
}

#[test]
fn ssl_request_gets_s_when_enabled() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    let handle = start_server(&cluster, true);
    let address = handle.local_addr().expect("TCP address");
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(&encode_ssl_request()).unwrap();
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"S");
    handle.shutdown();
    handle.wait();
}

#[test]
fn tls_handshake_then_startup_succeeds() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    let handle = start_server(&cluster, true);
    let address = handle.local_addr().expect("TCP address");
    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(&encode_ssl_request()).unwrap();
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"S");

    let mut tls = TlsConnector::connect(stream, "localhost", None).expect("TLS handshake");
    tls.write_all(&encode_startup(&[
        ("user", "postgres"),
        ("database", "postgres"),
    ]))
    .unwrap();
    let messages = read_until_ready(&mut tls);
    assert_eq!(messages[0].0, b'R');
    assert_eq!(messages[0].1, [0, 0, 0, 0], "trust authentication");
    assert_eq!(messages.last().map(|message| message.0), Some(b'Z'));
    handle.shutdown();
    handle.wait();
}

#[test]
fn non_loopback_without_tls_is_refused() {
    let Some(address) = non_loopback_address() else {
        eprintln!("no non-loopback address available; skipping");
        return;
    };
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    let mut config = Config::new();
    config.set("port", "0").unwrap();
    config.set("listen_addresses", "0.0.0.0").unwrap();
    config.set("unix_socket_directories", "").unwrap();
    config
        .set("data_directory", cluster.path().to_str().unwrap())
        .unwrap();
    let handle = Server::start(config).expect("server starts");
    let port = handle.local_addr().expect("TCP address").port();
    let Ok(mut stream) = TcpStream::connect((address, port)) else {
        eprintln!("could not connect to {address}; skipping");
        handle.shutdown();
        handle.wait();
        return;
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(&encode_startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
        ]))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    let error = messages
        .iter()
        .find(|(tag, _)| *tag == b'E')
        .expect("error response");
    assert_eq!(error_field(&error.1, b'C').as_deref(), Some("28000"));
    handle.shutdown();
    handle.wait();
}

fn non_loopback_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let address = socket.local_addr().ok()?.ip();
    (!address.is_loopback()).then_some(address)
}

#[cfg(unix)]
#[test]
fn unix_socket_trust_is_honored() {
    use std::os::unix::net::UnixStream;

    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    let sockets = std::env::temp_dir().join(format!(
        "rusty_server_auth_socket_{}_{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut config = Config::new();
    config.set("port", "0").unwrap();
    config.set("listen_addresses", "127.0.0.1").unwrap();
    config
        .set("unix_socket_directories", sockets.to_str().unwrap())
        .unwrap();
    config
        .set("data_directory", cluster.path().to_str().unwrap())
        .unwrap();
    let handle = Server::start(config).expect("server starts");
    let path = handle.socket_path().expect("unix socket").to_path_buf();
    let mut stream = UnixStream::connect(path).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(&encode_startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
        ]))
        .unwrap();
    let messages = read_until_ready(&mut stream);
    assert_eq!(messages[0].0, b'R');
    assert_eq!(messages[0].1, [0, 0, 0, 0], "trust authentication");
    handle.shutdown();
    handle.wait();
    let _ = std::fs::remove_dir_all(sockets);
}
