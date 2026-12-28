//! End-to-end tests for heap WAL recovery in the engine-backed server.
//!
//! Each test creates a fresh cluster with `rusty_initdb`, starts the server on
//! an ephemeral port, talks to it with `rusty_client`, and restarts it on the
//! same data directory to exercise WAL replay.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
            "rusty_server_engine_wal_{}_{}",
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

fn stop(handle: ServerHandle) {
    handle.shutdown();
    handle.wait();
}

fn table_oid(client: &mut Client, name: &str) -> u32 {
    let results = run(
        client,
        &format!("SELECT oid FROM pg_class WHERE relname = '{name}'"),
    );
    text(&results[0], 0, 0)
        .expect("relation oid")
        .parse()
        .expect("numeric oid")
}

fn rows(client: &mut Client, sql: &str) -> Vec<(String, String)> {
    let results = run(client, sql);
    let result = &results[0];
    (0..result.rows.len())
        .map(|row| {
            (
                text(result, row, 0).expect("id"),
                text(result, row, 1).expect("value"),
            )
        })
        .collect()
}

fn wal_dir_has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|entry| entry.path().is_file())
        })
        .unwrap_or(false)
}

fn remove_relation_files(data_dir: &Path, oid: u32) {
    let path = data_dir.join("base").join(oid.to_string());
    let _ = std::fs::remove_file(&path);
    for suffix in [".fsm", ".vm", ".toast"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[test]
fn heap_rows_are_recovered_from_wal_after_data_file_loss() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE t (id int, v text) USING heap; \
         INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    );
    let oid = table_oid(&mut client, "t");
    drop(client);
    stop(handle);

    let data_dir = cluster.path();
    let wal_dir = data_dir.join("pg_wal").join(oid.to_string());
    assert!(
        wal_dir_has_files(&wal_dir),
        "per-table WAL directory {} must contain WAL files",
        wal_dir.display()
    );
    assert!(
        data_dir.join("base").join(oid.to_string()).exists(),
        "heap data file must exist before the simulated crash"
    );

    // Simulate lost/unflushed data pages: remove the heap and all its forks.
    remove_relation_files(data_dir, oid);

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "b".to_owned()),
        ],
        "rows must be rebuilt from the table's WAL"
    );

    // New writes still work after recovery, and survive another restart.
    run(&mut client, "INSERT INTO t VALUES (3, 'c')");
    drop(client);
    stop(handle);

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "b".to_owned()),
            ("3".to_owned(), "c".to_owned()),
        ]
    );
}

#[test]
fn heap_rows_are_recovered_when_data_file_is_truncated() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE t (id int, v text) USING heap; \
         INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    );
    let oid = table_oid(&mut client, "t");
    drop(client);
    stop(handle);

    let data_dir = cluster.path();
    let path = data_dir.join("base").join(oid.to_string());
    assert!(path.exists(), "heap data file must exist");
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .expect("truncate heap data file");
    for suffix in [".fsm", ".vm", ".toast"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "b".to_owned()),
        ],
        "rows must be replayed into the truncated heap"
    );
}

#[test]
fn normal_restart_keeps_rows_without_duplicates() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE t (id int, v text) USING heap; \
         INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    );
    drop(client);
    stop(handle);

    // Restart without losing the data file: replay must be idempotent.
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "b".to_owned()),
        ]
    );
    run(&mut client, "INSERT INTO t VALUES (3, 'c')");
    drop(client);
    stop(handle);

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "b".to_owned()),
            ("3".to_owned(), "c".to_owned()),
        ]
    );
}

#[test]
fn dropping_a_table_removes_its_wal_directory() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE t (id int, v text) USING heap; INSERT INTO t VALUES (1, 'a')",
    );
    let oid = table_oid(&mut client, "t");
    let wal_dir = cluster.path().join("pg_wal").join(oid.to_string());
    assert!(wal_dir.exists(), "WAL directory is created for the table");
    run(&mut client, "DROP TABLE t");
    assert!(
        !wal_dir.exists(),
        "dropping the table removes its WAL directory"
    );
    drop(client);
    stop(handle);
}
