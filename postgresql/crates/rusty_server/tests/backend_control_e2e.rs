//! End-to-end tests for `pg_cancel_backend` and `pg_terminate_backend`.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rusty_client::{Client, ClientError, ClientOptions, QueryResult, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "rusty_server_backend_control_{}_{}",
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

fn backend_pid(client: &mut Client) -> i32 {
    let results = run(client, "SELECT pg_backend_pid()");
    text(&results[0], 0, 0)
        .expect("pid is not null")
        .parse()
        .expect("pid is an integer")
}

#[test]
fn unknown_pids_report_false() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT pg_cancel_backend(999999)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    let results = run(&mut client, "SELECT pg_terminate_backend(999999)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    // Both int4 and int8 overloads are registered.
    let results = run(&mut client, "SELECT pg_cancel_backend(999999::bigint)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    let results = run(&mut client, "SELECT pg_terminate_backend(999999::bigint)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    // Both functions are strict: NULL input yields NULL.
    let results = run(&mut client, "SELECT pg_cancel_backend(NULL)");
    assert_eq!(text(&results[0], 0, 0), None);
    let results = run(&mut client, "SELECT pg_terminate_backend(NULL)");
    assert_eq!(text(&results[0], 0, 0), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn cancel_backend_interrupts_running_query() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut target = connect(&handle);
    let mut controller = connect(&handle);
    let target_pid = backend_pid(&mut target);

    let target_thread = std::thread::spawn(move || target.simple_query("SELECT pg_sleep(5)"));

    std::thread::sleep(Duration::from_millis(150));
    let results = run(
        &mut controller,
        &format!("SELECT pg_cancel_backend({target_pid})"),
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let error = target_thread
        .join()
        .expect("target thread finishes")
        .expect_err("running query is cancelled");
    assert_eq!(error.sqlstate(), Some("57014"), "error: {error}");
    assert!(
        error
            .to_string()
            .contains("canceling statement due to user request"),
        "error: {error}"
    );

    controller.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn cancel_backend_leaves_connection_usable() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut target = connect(&handle);
    let mut controller = connect(&handle);
    let target_pid = backend_pid(&mut target);

    let target_thread = std::thread::spawn(move || {
        let error = target
            .simple_query("SELECT pg_sleep(5)")
            .expect_err("running query is cancelled");
        assert_eq!(error.sqlstate(), Some("57014"), "error: {error}");
        assert!(
            error
                .to_string()
                .contains("canceling statement due to user request"),
            "error: {error}"
        );
        let results = target
            .simple_query("SELECT 1")
            .expect("connection remains usable after cancel");
        let value = text(&results[0], 0, 0);
        target.close().expect("clean termination");
        value
    });

    std::thread::sleep(Duration::from_millis(150));
    let results = run(
        &mut controller,
        &format!("SELECT pg_cancel_backend({target_pid})"),
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let value = target_thread.join().expect("target thread finishes");
    assert_eq!(value.as_deref(), Some("1"));

    controller.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn terminate_backend_closes_idle_connection() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut target = connect(&handle);
    let mut controller = connect(&handle);
    let target_pid = backend_pid(&mut target);

    let results = run(
        &mut controller,
        &format!("SELECT pg_terminate_backend({target_pid})"),
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let error = target
        .simple_query("SELECT 1")
        .expect_err("terminated connection fails its next query");
    assert!(
        error.sqlstate() == Some("57P01") || matches!(error, ClientError::Io(_)),
        "error: {error}"
    );

    // The terminated backend is removed from the registry.
    let mut gone = false;
    for _ in 0..100 {
        let results = run(
            &mut controller,
            &format!("SELECT pg_cancel_backend({target_pid})"),
        );
        if text(&results[0], 0, 0).as_deref() == Some("f") {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(gone, "terminated backend should be unregistered");

    controller.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn terminate_backend_closes_connection_running_query() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut target = connect(&handle);
    let mut controller = connect(&handle);
    let target_pid = backend_pid(&mut target);

    let target_thread = std::thread::spawn(move || target.simple_query("SELECT pg_sleep(5)"));

    std::thread::sleep(Duration::from_millis(150));
    let results = run(
        &mut controller,
        &format!("SELECT pg_terminate_backend({target_pid})"),
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let error = target_thread
        .join()
        .expect("target thread finishes")
        .expect_err("running query is terminated");
    assert!(
        error.sqlstate() == Some("57P01")
            || error.sqlstate() == Some("57014")
            || matches!(error, ClientError::Io(_)),
        "error: {error}"
    );

    let mut gone = false;
    for _ in 0..100 {
        let results = run(
            &mut controller,
            &format!("SELECT pg_cancel_backend({target_pid})"),
        );
        if text(&results[0], 0, 0).as_deref() == Some("f") {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(gone, "terminated backend should be unregistered");

    controller.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
