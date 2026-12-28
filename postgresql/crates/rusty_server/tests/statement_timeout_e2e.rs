//! End-to-end tests for `statement_timeout` and in-progress query
//! cancellation.

use std::io::{Cursor, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_pgwire::{
    encode_cancel_request, encode_query, encode_startup, encode_terminate,
};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "rusty_server_statement_timeout_{}_{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&directory);
        let mut options = Options::with_pgdata(&directory);
        options.username = Some("postgres".to_owned());
        options.auth_local = AuthMethod::Trust;
        options.auth_host = AuthMethod::Trust;
        options.no_locale = true;
        let mut input = Cursor::new(Vec::new());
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

fn start_server(cluster: &Cluster) -> ServerHandle {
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
    Server::start(config).expect("server starts")
}

fn connect(handle: &ServerHandle) -> Client {
    let port = handle.local_addr().expect("TCP listener").port();
    let options = ClientOptions::new("postgres")
        .with_host("127.0.0.1")
        .with_port(port)
        .with_database("postgres")
        .with_sslmode(SslMode::Disable);
    Client::connect(options).expect("client connects")
}

fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

#[test]
fn statement_timeout_interrupts_pg_sleep_and_recovers() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET statement_timeout = '100ms'");
    let started = Instant::now();
    let error = client
        .simple_query("SELECT pg_sleep(1)")
        .expect_err("statement times out");
    let elapsed = started.elapsed();
    assert_eq!(error.sqlstate(), Some("57014"), "error: {error}");
    assert!(
        error.to_string().contains("statement timeout"),
        "error: {error}"
    );
    assert!(
        elapsed < Duration::from_millis(900),
        "elapsed {elapsed:?}"
    );

    // The next statement runs normally after the timeout.
    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    // Zero disables the timeout.
    run(&mut client, "SET statement_timeout = 0");
    let results = run(&mut client, "SELECT pg_sleep(0.02)");
    assert_eq!(results.len(), 1);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn statement_timeout_interrupts_long_scan() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET statement_timeout = '50ms'");
    let started = Instant::now();
    let error = client
        .simple_query(
            "SELECT count(*) FROM generate_series(1, 20000) a, generate_series(1, 20000) b",
        )
        .expect_err("statement times out");
    let elapsed = started.elapsed();
    assert_eq!(error.sqlstate(), Some("57014"), "error: {error}");
    assert!(
        error.to_string().contains("statement timeout"),
        "error: {error}"
    );
    assert!(
        elapsed < Duration::from_millis(2000),
        "elapsed {elapsed:?}"
    );

    run(&mut client, "SET statement_timeout = 0");
    let results = run(&mut client, "SELECT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn set_local_statement_timeout_applies_until_transaction_end() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "BEGIN");
    run(&mut client, "SET LOCAL statement_timeout = '100ms'");
    let error = client
        .simple_query("SELECT pg_sleep(1)")
        .expect_err("statement times out inside the transaction");
    assert_eq!(error.sqlstate(), Some("57014"), "error: {error}");
    assert!(
        error.to_string().contains("statement timeout"),
        "error: {error}"
    );

    run(&mut client, "COMMIT");

    // After COMMIT the local setting is gone and the timeout is disabled.
    let results = run(&mut client, "SELECT pg_sleep(0.05)");
    assert_eq!(results.len(), 1);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn extended_protocol_execute_honors_statement_timeout() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET statement_timeout = '100ms'");
    let started = Instant::now();
    let error = client
        .execute("SELECT pg_sleep(1)", &[])
        .expect_err("extended execute times out");
    let elapsed = started.elapsed();
    assert_eq!(error.sqlstate(), Some("57014"), "error: {error}");
    assert!(
        error.to_string().contains("statement timeout"),
        "error: {error}"
    );
    assert!(
        elapsed < Duration::from_millis(900),
        "elapsed {elapsed:?}"
    );

    let result = client
        .execute("SELECT 1", &[])
        .expect("next extended execute succeeds");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("1"));

    run(&mut client, "SET statement_timeout = '100ms'");
    client
        .prepare("sleep_stmt", "SELECT pg_sleep(1)", &[])
        .expect("prepare succeeds");
    let error = client
        .execute_prepared("sleep_stmt", &[])
        .expect_err("prepared execute times out");
    assert_eq!(error.sqlstate(), Some("57014"), "error: {error}");
    assert!(
        error.to_string().contains("statement timeout"),
        "error: {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

// -- raw wire helpers for in-progress CancelRequest -------------------------

fn read_message(stream: &mut TcpStream) -> (u8, Vec<u8>) {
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

fn read_until_ready(stream: &mut TcpStream) -> Vec<(u8, Vec<u8>)> {
    let mut messages = Vec::new();
    loop {
        let message = read_message(stream);
        let tag = message.0;
        messages.push(message);
        if tag == b'Z' {
            return messages;
        }
    }
}

fn backend_key_data(messages: &[(u8, Vec<u8>)]) -> Option<(i32, i32)> {
    for (tag, payload) in messages {
        if *tag == b'K' && payload.len() == 8 {
            let pid = i32::from_be_bytes(payload[0..4].try_into().ok()?);
            let secret = i32::from_be_bytes(payload[4..8].try_into().ok()?);
            return Some((pid, secret));
        }
    }
    None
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

fn raw_connect(handle: &ServerHandle) -> TcpStream {
    let address = handle.local_addr().expect("TCP address");
    let stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    stream
}

#[test]
fn cancel_request_interrupts_running_pg_sleep() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);

    let mut stream = raw_connect(&handle);
    stream
        .write_all(&encode_startup(&[
            ("user", "postgres"),
            ("database", "postgres"),
        ]))
        .expect("startup");
    let messages = read_until_ready(&mut stream);
    let (pid, secret) = backend_key_data(&messages).expect("BackendKeyData");

    stream
        .write_all(&encode_query("SELECT pg_sleep(5)"))
        .expect("query");
    let started = Instant::now();

    // Let the query enter pg_sleep before cancelling it.
    std::thread::sleep(Duration::from_millis(150));
    let mut cancel = raw_connect(&handle);
    cancel
        .write_all(&encode_cancel_request(pid, secret))
        .expect("cancel request");
    cancel.flush().expect("cancel flush");

    let messages = read_until_ready(&mut stream);
    let elapsed = started.elapsed();
    let error = messages
        .iter()
        .find(|(tag, _)| *tag == b'E')
        .expect("query canceled error");
    assert_eq!(error_field(&error.1, b'C').as_deref(), Some("57014"));
    assert_eq!(
        error_field(&error.1, b'M').as_deref(),
        Some("canceling statement due to user request")
    );
    assert!(elapsed < Duration::from_secs(2), "elapsed {elapsed:?}");

    // The next query succeeds after the cancel was consumed.
    stream
        .write_all(&encode_query("SELECT 1"))
        .expect("query");
    let messages = read_until_ready(&mut stream);
    assert!(!messages.iter().any(|(tag, _)| *tag == b'E'));

    let _ = stream.write_all(&encode_terminate());
    handle.shutdown();
    handle.wait();
}

#[test]
fn lock_timeout_and_statement_timeout_while_waiting_for_a_lock() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut holder = connect(&handle);
    let mut waiter = connect(&handle);

    run(&mut holder, "CREATE TABLE lock_target (id int)");
    run(&mut holder, "BEGIN");
    run(&mut holder, "LOCK TABLE lock_target IN ACCESS EXCLUSIVE MODE");

    run(&mut waiter, "SET lock_timeout = '100ms'");
    let started = Instant::now();
    let error = waiter
        .simple_query("SELECT * FROM lock_target")
        .expect_err("lock wait times out");
    let elapsed = started.elapsed();
    assert_eq!(error.sqlstate(), Some("55P03"), "error: {error}");
    assert!(
        error.to_string().contains("lock timeout"),
        "error: {error}"
    );
    assert!(
        elapsed < Duration::from_millis(900),
        "elapsed {elapsed:?}"
    );

    run(&mut waiter, "SET lock_timeout = 0");
    run(&mut waiter, "SET statement_timeout = '100ms'");
    let started = Instant::now();
    let error = waiter
        .simple_query("SELECT * FROM lock_target")
        .expect_err("statement wait times out");
    let elapsed = started.elapsed();
    assert_eq!(error.sqlstate(), Some("57014"), "error: {error}");
    assert!(
        error.to_string().contains("statement timeout"),
        "error: {error}"
    );
    assert!(
        elapsed < Duration::from_millis(900),
        "elapsed {elapsed:?}"
    );

    run(&mut holder, "ROLLBACK");
    run(&mut waiter, "SET statement_timeout = 0");
    let results = run(&mut waiter, "SELECT count(*) FROM lock_target");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    holder.close().expect("clean termination");
    waiter.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
