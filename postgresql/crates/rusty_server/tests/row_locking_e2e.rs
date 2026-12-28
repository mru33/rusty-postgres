//! End-to-end tests for row-level locking across sessions.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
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
            "rusty_server_row_locking_{}_{}",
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

fn setup_items() -> (Cluster, ServerHandle, Client, Client) {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut c1 = connect(&handle);
    let c2 = connect(&handle);
    run(&mut c1, "CREATE TABLE items (id int, v text)");
    run(&mut c1, "INSERT INTO items VALUES (1, 'a'), (2, 'b')");
    (cluster, handle, c1, c2)
}

fn finish(cluster: Cluster, handle: ServerHandle, c1: Client, c2: Client) {
    c1.close().expect("clean termination");
    c2.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
    drop(cluster);
}

#[test]
fn select_for_update_nowait_reports_locked_row() {
    let (cluster, handle, mut c1, mut c2) = setup_items();

    run(&mut c1, "BEGIN");
    run(&mut c1, "UPDATE items SET v = 'c1' WHERE id = 1");

    let error = c2
        .simple_query("SELECT id, v FROM items WHERE id = 1 FOR UPDATE NOWAIT")
        .expect_err("row is locked by c1");
    assert_eq!(error.sqlstate(), Some("55P03"), "error: {error}");
    assert!(
        error.to_string().contains("could not obtain lock on row"),
        "error: {error}"
    );

    run(&mut c1, "COMMIT");
    let results = run(
        &mut c2,
        "SELECT id, v FROM items WHERE id = 1 FOR UPDATE NOWAIT",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("c1"));

    finish(cluster, handle, c1, c2);
}

#[test]
fn select_for_update_skip_locked_omits_locked_row() {
    let (cluster, handle, mut c1, mut c2) = setup_items();

    run(&mut c1, "BEGIN");
    run(&mut c1, "UPDATE items SET v = 'c1' WHERE id = 1");

    let results = run(
        &mut c2,
        "SELECT id FROM items ORDER BY id FOR UPDATE SKIP LOCKED",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut c1, "COMMIT");
    let results = run(&mut c2, "SELECT id FROM items ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);

    finish(cluster, handle, c1, c2);
}

#[test]
fn select_for_update_waits_for_lock_holder() {
    let (cluster, handle, mut c1, mut c2) = setup_items();

    run(&mut c1, "BEGIN");
    run(&mut c1, "UPDATE items SET v = 'c1' WHERE id = 1");

    let waiter = thread::spawn(move || {
        let result = c2.simple_query("SELECT id, v FROM items WHERE id = 1 FOR UPDATE");
        (c2, result)
    });
    thread::sleep(Duration::from_millis(150));
    run(&mut c1, "COMMIT");

    let (c2, result) = waiter.join().expect("waiter thread finishes");
    let results = result.expect("select for update succeeds after c1 commits");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("c1"));

    // The autocommit SELECT ... FOR UPDATE released its lock on commit.
    run(&mut c1, "BEGIN");
    run(&mut c1, "SELECT * FROM items WHERE id = 1 FOR UPDATE NOWAIT");
    run(&mut c1, "COMMIT");

    finish(cluster, handle, c1, c2);
}

#[test]
fn heap_rows_obey_row_locks() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut c1 = connect(&handle);
    let mut c2 = connect(&handle);
    run(&mut c1, "SET default_table_access_method = 'heap'");
    run(&mut c1, "CREATE TABLE items (id int, v text)");
    run(&mut c1, "INSERT INTO items VALUES (1, 'a'), (2, 'b')");

    run(&mut c1, "BEGIN");
    run(&mut c1, "UPDATE items SET v = 'c1' WHERE id = 1");

    let error = c2
        .simple_query("SELECT id, v FROM items WHERE id = 1 FOR UPDATE NOWAIT")
        .expect_err("heap row is locked by c1");
    assert_eq!(error.sqlstate(), Some("55P03"), "error: {error}");

    let results = run(
        &mut c2,
        "SELECT id FROM items ORDER BY id FOR UPDATE SKIP LOCKED",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut c1, "COMMIT");
    let results = run(
        &mut c2,
        "SELECT id, v FROM items WHERE id = 1 FOR UPDATE NOWAIT",
    );
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("c1"));

    finish(cluster, handle, c1, c2);
}

#[test]
fn update_waits_for_lock_holder_and_sees_committed_row() {
    let (cluster, handle, mut c1, mut c2) = setup_items();

    run(&mut c1, "BEGIN");
    run(&mut c1, "UPDATE items SET v = 'c1' WHERE id = 1");

    let waiter = thread::spawn(move || {
        let result = c2.simple_query("UPDATE items SET v = 'c2' WHERE id = 1");
        (c2, result)
    });
    thread::sleep(Duration::from_millis(150));
    run(&mut c1, "COMMIT");

    let (mut c2, result) = waiter.join().expect("waiter thread finishes");
    result.expect("update succeeds after c1 commits");

    let results = run(&mut c2, "SELECT v FROM items WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("c2"));

    finish(cluster, handle, c1, c2);
}

#[test]
fn lock_timeout_on_row_lock_reports_lock_timeout() {
    let (cluster, handle, mut c1, mut c2) = setup_items();

    run(&mut c1, "BEGIN");
    run(&mut c1, "UPDATE items SET v = 'c1' WHERE id = 1");
    run(&mut c2, "SET lock_timeout = '100ms'");

    let error = c2
        .simple_query("UPDATE items SET v = 'c3' WHERE id = 1")
        .expect_err("lock times out while c1 holds the row");
    assert_eq!(error.sqlstate(), Some("55P03"), "error: {error}");
    assert!(
        error.to_string().contains("lock timeout"),
        "error: {error}"
    );

    run(&mut c1, "COMMIT");
    let results = run(&mut c2, "SELECT v FROM items WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("c1"));

    finish(cluster, handle, c1, c2);
}

#[test]
fn statement_timeout_on_row_lock_reports_statement_timeout() {
    let (cluster, handle, mut c1, mut c2) = setup_items();

    run(&mut c1, "BEGIN");
    run(&mut c1, "UPDATE items SET v = 'c1' WHERE id = 1");
    run(&mut c2, "SET statement_timeout = '100ms'");

    let error = c2
        .simple_query("UPDATE items SET v = 'c3' WHERE id = 1")
        .expect_err("statement times out while c1 holds the row");
    assert_eq!(error.sqlstate(), Some("57014"), "error: {error}");
    assert!(
        error.to_string().contains("statement timeout"),
        "error: {error}"
    );

    run(&mut c1, "COMMIT");
    let results = run(&mut c2, "SELECT v FROM items WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("c1"));

    finish(cluster, handle, c1, c2);
}

#[test]
fn rollback_releases_row_locks() {
    let (cluster, handle, mut c1, mut c2) = setup_items();

    run(&mut c1, "BEGIN");
    run(&mut c1, "UPDATE items SET v = 'c1' WHERE id = 1");
    run(&mut c1, "ROLLBACK");

    let results = run(
        &mut c2,
        "SELECT id, v FROM items WHERE id = 1 FOR UPDATE NOWAIT",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));

    finish(cluster, handle, c1, c2);
}

#[test]
fn select_for_update_lock_is_held_until_commit() {
    let (cluster, handle, mut c1, mut c2) = setup_items();

    run(&mut c1, "BEGIN");
    run(
        &mut c1,
        "SELECT * FROM items WHERE id = 1 FOR UPDATE NOWAIT",
    );

    let error = c2
        .simple_query("SELECT * FROM items WHERE id = 1 FOR UPDATE NOWAIT")
        .expect_err("c1 holds the row lock");
    assert_eq!(error.sqlstate(), Some("55P03"), "error: {error}");

    run(&mut c1, "COMMIT");
    let results = run(
        &mut c2,
        "SELECT * FROM items WHERE id = 1 FOR UPDATE NOWAIT",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    finish(cluster, handle, c1, c2);
}
