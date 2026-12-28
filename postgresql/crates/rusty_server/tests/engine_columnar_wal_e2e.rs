//! End-to-end tests for columnar WAL recovery in the engine-backed server.
//!
//! Each test creates a fresh cluster with `rusty_initdb`, starts the server on
//! an ephemeral port, talks to it with `rusty_client`, and restarts it on the
//! same data directory after losing or damaging the columnar data directory.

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
            "rusty_server_columnar_wal_{}_{}",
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

fn columnar_dir(data_dir: &Path, oid: u32) -> PathBuf {
    data_dir
        .join("base")
        .join(format!("{oid}_columnar"))
}

fn wal_dir(data_dir: &Path, oid: u32) -> PathBuf {
    data_dir.join("pg_wal").join(oid.to_string())
}

#[test]
fn default_columnar_rows_are_recovered_after_columnar_dir_loss() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE t (id int, v text); \
         INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    );
    let relam = run(&mut client, "SELECT relam FROM pg_class WHERE relname = 't'");
    assert_eq!(
        text(&relam[0], 0, 0).as_deref(),
        Some("8000"),
        "default table access method is columnar"
    );
    let oid = table_oid(&mut client, "t");
    drop(client);
    stop(handle);

    let data_dir = cluster.path();
    let wal = wal_dir(data_dir, oid);
    let columnar = columnar_dir(data_dir, oid);
    assert!(
        wal_dir_has_files(&wal),
        "per-table WAL directory {} must contain WAL files",
        wal.display()
    );
    assert!(
        columnar.exists(),
        "columnar data directory {} must exist before the simulated crash",
        columnar.display()
    );

    std::fs::remove_dir_all(&columnar).expect("remove columnar directory");

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "b".to_owned()),
        ],
        "columnar rows must be rebuilt from the table's WAL"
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
    drop(client);
    stop(handle);
}

#[test]
fn explicit_columnar_rows_are_recovered_when_parts_and_metadata_are_damaged() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE t (id int, v text) USING rustycolumnar; \
         INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    );
    let oid = table_oid(&mut client, "t");
    drop(client);
    stop(handle);

    let data_dir = cluster.path();
    let columnar = columnar_dir(data_dir, oid);
    assert!(
        wal_dir_has_files(&wal_dir(data_dir, oid)),
        "columnar table must have WAL"
    );

    // Remove only the part files and corrupt the table metadata. The table
    // directory still exists, but opening it must fall back to WAL recovery.
    let mut removed_parts = 0;
    for entry in std::fs::read_dir(&columnar).expect("read columnar directory") {
        let entry = entry.expect("entry");
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("part-") {
            std::fs::remove_file(entry.path()).expect("remove part");
            removed_parts += 1;
        }
    }
    assert!(removed_parts > 0, "expected at least one part file");
    std::fs::write(columnar.join("table.meta"), b"garbage").expect("corrupt table metadata");

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "b".to_owned()),
        ],
        "damaged columnar files must be replaced from WAL"
    );
    drop(client);
    stop(handle);
}

#[test]
fn normal_restart_keeps_columnar_rows_without_duplicates_and_accepts_dml() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE t (id int, v text); \
         INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    );
    drop(client);
    stop(handle);

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "b".to_owned()),
        ],
        "normal replay must not duplicate rows"
    );
    run(
        &mut client,
        "INSERT INTO t VALUES (3, 'c'); DELETE FROM t WHERE id = 1",
    );
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("2".to_owned(), "b".to_owned()),
            ("3".to_owned(), "c".to_owned()),
        ]
    );
    drop(client);
    stop(handle);

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("2".to_owned(), "b".to_owned()),
            ("3".to_owned(), "c".to_owned()),
        ]
    );
    drop(client);
    stop(handle);
}

#[test]
fn columnar_updates_and_deletes_are_recovered_from_wal() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE t (id int, v text); \
         INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'); \
         UPDATE t SET v = 'bb' WHERE id = 2; \
         DELETE FROM t WHERE id = 3",
    );
    let oid = table_oid(&mut client, "t");
    drop(client);
    stop(handle);

    let columnar = columnar_dir(cluster.path(), oid);
    std::fs::remove_dir_all(&columnar).expect("remove columnar directory");

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "bb".to_owned()),
        ],
        "updated and deleted rows must preserve MVCC state"
    );
    let count = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "UPDATE t SET v = 'ccc' WHERE id = 1");
    drop(client);
    stop(handle);

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        rows(&mut client, "SELECT id, v FROM t ORDER BY id"),
        vec![
            ("1".to_owned(), "ccc".to_owned()),
            ("2".to_owned(), "bb".to_owned()),
        ]
    );
    drop(client);
    stop(handle);
}

#[test]
fn dropping_a_columnar_table_removes_its_wal_directory_without_resurrection() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE t (id int, v text); INSERT INTO t VALUES (1, 'a')",
    );
    let oid = table_oid(&mut client, "t");
    let wal = wal_dir(cluster.path(), oid);
    let columnar = columnar_dir(cluster.path(), oid);
    assert!(wal_dir_has_files(&wal), "WAL is created for the table");
    run(&mut client, "DROP TABLE t");
    assert!(
        !wal.exists(),
        "dropping the table removes its WAL directory"
    );
    assert!(
        !columnar.exists(),
        "dropping the table removes its columnar directory"
    );
    drop(client);
    stop(handle);

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let error = client
        .simple_query("SELECT * FROM t")
        .expect_err("dropped table must not be resurrected");
    assert_eq!(error.sqlstate(), Some("42P01"));
    drop(client);
    stop(handle);
}
