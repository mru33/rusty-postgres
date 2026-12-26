//! End-to-end authentication and transport tests.
//!
//! Clusters are created with `rusty_initdb`, the server runs on an ephemeral
//! port, and `rusty_client` drives TLS and SCRAM-SHA-256.

use std::fs;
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
    connect_with_mode(handle, user, password, SslMode::Disable)
}

fn connect_with_mode(
    handle: &ServerHandle,
    user: &str,
    password: Option<&str>,
    sslmode: SslMode,
) -> Result<Client, rusty_client::ClientError> {
    let port = handle.local_addr().expect("TCP listener").port();
    let mut options = ClientOptions::new(user)
        .with_host("127.0.0.1")
        .with_port(port)
        .with_database("postgres")
        .with_sslmode(sslmode);
    if let Some(password) = password {
        options = options.with_password(password);
    }
    Client::connect(options)
}

fn write_hba(cluster: &Cluster, contents: &str) {
    fs::write(cluster.path().join("pg_hba.conf"), contents).expect("write pg_hba.conf");
}

fn hostssl_only_hba(method: &str) -> String {
    format!("local all all trust\nhostssl all all 127.0.0.1/32 {method}\n")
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

    let certificate = fs::read(cluster.path().join("server.crt")).expect("server certificate");
    let mut tls =
        TlsConnector::connect(stream, "localhost", Some(&certificate)).expect("TLS handshake");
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

#[test]
fn client_connects_with_sslmode_require() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    let handle = start_server(&cluster, true);
    let mut client = connect_with_mode(&handle, "postgres", None, SslMode::Require)
        .expect("sslmode=require connects");
    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    assert_eq!(client.parameter("server_version"), Some("18.0"));
    assert_eq!(client.parameter("scram_iterations"), Some("4096"));
    assert_eq!(client.parameter("in_hot_standby"), Some("off"));
    assert_eq!(
        client.parameter("default_transaction_read_only"),
        Some("off")
    );
    assert_eq!(client.parameter("search_path"), Some("\"$user\", public"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn client_connects_with_sslmode_prefer() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    let handle = start_server(&cluster, true);
    let mut client = connect_with_mode(&handle, "postgres", None, SslMode::Prefer)
        .expect("sslmode=prefer connects");
    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn client_connects_with_sslmode_verify_full() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    let handle = start_server(&cluster, true);
    let port = handle.local_addr().expect("TCP listener").port();
    let mut client = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(port)
            .with_database("postgres")
            .with_sslmode(SslMode::VerifyFull)
            .with_sslrootcert(cluster.path().join("server.crt")),
    )
    .expect("sslmode=verify-full connects with the generated certificate");
    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    assert_eq!(client.parameter("server_version"), Some("18.0"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn verify_full_rejects_a_wrong_ca() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    let handle = start_server(&cluster, true);
    let port = handle.local_addr().expect("TCP listener").port();
    let other = rusty_crypto::self_signed_certificate(
        &[0x55; 32],
        "localhost",
        &["localhost"],
        &[],
        unix_now(),
        unix_now() + 86_400,
    )
    .expect("other certificate");
    let other_path = std::env::temp_dir().join(format!(
        "rusty_wrong_ca_{}_{}.crt",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&other_path, other.certificate_pem()).expect("write wrong CA");
    let result = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(port)
            .with_database("postgres")
            .with_sslmode(SslMode::VerifyFull)
            .with_sslrootcert(&other_path),
    );
    let _ = fs::remove_file(&other_path);
    let error = result.expect_err("verify-full must reject an untrusted server");
    assert!(
        matches!(error, rusty_client::ClientError::Tls(_)),
        "got {error:?}"
    );
    handle.shutdown();
    handle.wait();
}

#[test]
fn plaintext_is_refused_when_hba_requires_ssl() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    write_hba(&cluster, &hostssl_only_hba("trust"));
    let handle = start_server(&cluster, true);

    let error = connect_with_mode(&handle, "postgres", None, SslMode::Disable)
        .expect_err("plaintext must be refused by a hostssl-only rule");
    assert_eq!(error.sqlstate(), Some("28000"), "got {error}");
    assert!(
        error.to_string().contains("no pg_hba.conf entry"),
        "got {error}"
    );

    let mut client = connect_with_mode(&handle, "postgres", None, SslMode::Require)
        .expect("TLS satisfies the hostssl rule");
    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sslmode_allow_retries_with_tls_after_plaintext_refusal() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    write_hba(&cluster, &hostssl_only_hba("trust"));
    let handle = start_server(&cluster, true);

    let mut client = connect_with_mode(&handle, "postgres", None, SslMode::Allow)
        .expect("sslmode=allow retries with TLS");
    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn channel_binding_plus_is_offered_and_used_over_tls() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::ScramSha256, Some("secret"));
    write_hba(&cluster, &hostssl_only_hba("scram-sha-256"));
    let handle = start_server(&cluster, true);
    let address = handle.local_addr().expect("TCP address");
    let certificate = fs::read(cluster.path().join("server.crt")).expect("server certificate");

    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(&encode_ssl_request()).unwrap();
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"S");
    let mut tls =
        TlsConnector::connect(stream, "localhost", Some(&certificate)).expect("TLS handshake");
    tls.write_all(&encode_startup(&[
        ("user", "postgres"),
        ("database", "postgres"),
    ]))
    .unwrap();
    let (tag, payload) = read_message(&mut tls);
    assert_eq!(tag, b'R');
    assert_eq!(&payload[..4], &[0, 0, 0, 10], "AuthenticationSASL");
    let mechanisms = &payload[4..];
    assert!(
        mechanisms
            .split(|byte| *byte == 0)
            .any(|name| name == b"SCRAM-SHA-256-PLUS"),
        "server must advertise SCRAM-SHA-256-PLUS over TLS"
    );
    assert!(
        mechanisms
            .split(|byte| *byte == 0)
            .any(|name| name == b"SCRAM-SHA-256"),
        "server must also advertise SCRAM-SHA-256"
    );
    drop(tls);

    let mut client = connect_with_mode(&handle, "postgres", Some("secret"), SslMode::Require)
        .expect("channel-binding SCRAM exchange succeeds");
    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn ssl_ca_file_validates_the_client_certificate() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    let handle = {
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
        config.set("ssl", "on").expect("ssl on");
        config
            .set(
                "ssl_ca_file",
                cluster
                    .path()
                    .join("server.crt")
                    .to_str()
                    .expect("utf-8 path"),
            )
            .expect("ssl_ca_file");
        Server::start(config).expect("server starts")
    };
    let port = handle.local_addr().expect("TCP listener").port();
    let certificate_path = cluster.path().join("server.crt");
    let key_path = cluster.path().join("server.key");

    let other = rusty_crypto::self_signed_certificate(
        &[0x77; 32],
        "localhost",
        &["localhost"],
        &[],
        unix_now(),
        unix_now() + 86_400,
    )
    .expect("untrusted client certificate");
    let other_cert = std::env::temp_dir().join(format!(
        "rusty_bad_client_cert_{}_{}.crt",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let other_key = std::env::temp_dir().join(format!(
        "rusty_bad_client_key_{}_{}.key",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&other_cert, other.certificate_pem()).expect("write cert");
    fs::write(&other_key, other.private_key_pem()).expect("write key");

    let rejected = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(port)
            .with_database("postgres")
            .with_sslmode(SslMode::VerifyFull)
            .with_sslrootcert(&certificate_path)
            .with_sslcert(&other_cert)
            .with_sslkey(&other_key),
    );
    let _ = fs::remove_file(&other_cert);
    let _ = fs::remove_file(&other_key);
    assert!(
        rejected.is_err(),
        "an untrusted client certificate must fail"
    );

    let mut client = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(port)
            .with_database("postgres")
            .with_sslmode(SslMode::VerifyFull)
            .with_sslrootcert(&certificate_path)
            .with_sslcert(&certificate_path)
            .with_sslkey(&key_path),
    )
    .expect("trusted client certificate is accepted");
    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn ssl_protocol_version_range_controls_ssl_request() {
    for (setting, expected) in [("TLSv1.2", b"N"), ("TLSv1.3", b"S")] {
        let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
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
        config.set("ssl", "on").expect("ssl on");
        config
            .set("ssl_max_protocol_version", setting)
            .expect("protocol version");
        let handle = Server::start(config).expect("server starts");
        let address = handle.local_addr().expect("TCP address");
        let mut stream = TcpStream::connect(address).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.write_all(&encode_ssl_request()).unwrap();
        let mut answer = [0u8; 1];
        stream.read_exact(&mut answer).unwrap();
        assert_eq!(answer[0], expected[0], "ssl_max_protocol_version={setting}");
        handle.shutdown();
        handle.wait();
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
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

#[test]
fn cert_hba_authenticates_matching_client_certificate_cn() {
    let cluster = Cluster::new(AuthMethod::Trust, AuthMethod::Trust, None);
    // Require cert auth over TLS for loopback.
    std::fs::write(
        cluster.path().join("pg_hba.conf"),
        "hostssl all all 127.0.0.1/32 cert\n",
    )
    .expect("write hba");

    // Create a client certificate whose CN matches the user name.
    let client_cert = rusty_crypto::self_signed_certificate(
        &[0x55; 32],
        "postgres",
        &["localhost"],
        &[],
        unix_now(),
        unix_now() + 86_400,
    )
    .expect("client certificate");
    let client_cert_path = cluster.path().join("client.crt");
    let client_key_path = cluster.path().join("client.key");
    std::fs::write(&client_cert_path, client_cert.certificate_pem()).expect("write client cert");
    std::fs::write(&client_key_path, client_cert.private_key_pem()).expect("write client key");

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
    config.set("ssl", "on").expect("ssl on");
    // Trust the client cert as a CA for client verification.
    config
        .set(
            "ssl_ca_file",
            client_cert_path.to_str().expect("utf-8 path"),
        )
        .expect("ssl_ca_file");
    let handle = Server::start(config).expect("server starts");
    let port = handle.local_addr().expect("TCP listener").port();
    let server_cert = cluster.path().join("server.crt");

    let mut client = Client::connect(
        ClientOptions::new("postgres")
            .with_host("127.0.0.1")
            .with_port(port)
            .with_database("postgres")
            .with_sslmode(SslMode::VerifyFull)
            .with_sslrootcert(&server_cert)
            .with_sslcert(&client_cert_path)
            .with_sslkey(&client_key_path),
    )
    .expect("cert auth should succeed when CN matches user");
    let results = client.simple_query("SELECT 1").expect("query runs");
    assert_eq!(results[0].rows[0][0].as_deref(), Some(&b"1"[..]));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
