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

fn scalar(client: &mut Client, sql: &str) -> String {
    let results = run(client, sql);
    text(&results[0], 0, 0).unwrap_or_else(|| panic!("expected one scalar from: {sql}"))
}

fn row_count(client: &mut Client, sql: &str) -> usize {
    run(client, sql)[0].rows.len()
}

#[test]
fn committed_batch_update_delete_and_index_survive_data_file_loss() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(
        &mut client,
        "CREATE TABLE batch_crash (id int primary key, v int, note text)",
    );
    run(
        &mut client,
        "CREATE INDEX batch_crash_v_idx ON batch_crash (v)",
    );

    // One 200-row INSERT, then a batch update and a batch delete.
    let values = (1..=200)
        .map(|id| format!("({id}, {}, 'n{id}')", id * 10))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &mut client,
        &format!("INSERT INTO batch_crash VALUES {values}"),
    );
    run(
        &mut client,
        "UPDATE batch_crash SET v = v + 1000 WHERE id <= 40",
    );
    run(&mut client, "DELETE FROM batch_crash WHERE id > 160");

    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM batch_crash"),
        "160"
    );
    assert_eq!(
        scalar(&mut client, "SELECT sum(v) FROM batch_crash"),
        "168800"
    );
    assert_eq!(
        scalar(&mut client, "SELECT v FROM batch_crash WHERE id = 20"),
        "1200"
    );
    assert_eq!(
        scalar(&mut client, "SELECT v FROM batch_crash WHERE id = 100"),
        "1000"
    );
    assert_eq!(
        scalar(&mut client, "SELECT note FROM batch_crash WHERE id = 7"),
        "n7"
    );
    assert_eq!(
        row_count(&mut client, "SELECT id FROM batch_crash WHERE id = 180"),
        0
    );
    // The secondary index narrows to exactly one row (id 100, v = 1000).
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM batch_crash WHERE v = 1000"
        ),
        "1"
    );

    let oid = table_oid(&mut client, "batch_crash");
    drop(client);
    stop(handle);

    let data_dir = cluster.path();
    assert!(
        wal_dir_has_files(&data_dir.join("pg_wal").join(oid.to_string())),
        "batch WAL must exist before the crash"
    );
    // Lose the heap data file and every fork while the WAL survives.
    remove_relation_files(data_dir, oid);

    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // The full committed batch, including update/delete effects, is rebuilt.
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM batch_crash"),
        "160"
    );
    assert_eq!(
        scalar(&mut client, "SELECT sum(v) FROM batch_crash"),
        "168800"
    );
    assert_eq!(
        scalar(&mut client, "SELECT v FROM batch_crash WHERE id = 1"),
        "1010"
    );
    assert_eq!(
        scalar(&mut client, "SELECT v FROM batch_crash WHERE id = 40"),
        "1400"
    );
    assert_eq!(
        scalar(&mut client, "SELECT v FROM batch_crash WHERE id = 41"),
        "410"
    );
    assert_eq!(
        scalar(&mut client, "SELECT v FROM batch_crash WHERE id = 160"),
        "1600"
    );
    assert_eq!(
        scalar(&mut client, "SELECT note FROM batch_crash WHERE id = 7"),
        "n7"
    );
    for missing in [161, 180, 200] {
        assert_eq!(
            row_count(
                &mut client,
                &format!("SELECT id FROM batch_crash WHERE id = {missing}")
            ),
            0,
            "deleted id {missing} must not reappear after recovery"
        );
    }
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM batch_crash WHERE v = 1000"
        ),
        "1",
        "secondary index entries must still resolve to the recovered tids"
    );
    // The recovered relation stays writable and its index stays consistent.
    run(
        &mut client,
        "INSERT INTO batch_crash VALUES (201, 2010, 'n201')",
    );
    assert_eq!(
        scalar(&mut client, "SELECT v FROM batch_crash WHERE id = 201"),
        "2010"
    );
    run(&mut client, "DELETE FROM batch_crash WHERE id = 201");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM batch_crash"),
        "160"
    );

    drop(client);
    stop(handle);

    // A second restart keeps the recovered state without duplicates.
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM batch_crash"),
        "160"
    );
    assert_eq!(
        scalar(&mut client, "SELECT sum(v) FROM batch_crash"),
        "168800"
    );
    drop(client);
    stop(handle);
}

#[test]
fn rolled_back_batch_is_absent_after_data_file_loss() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE rb_crash (id int primary key, v int)");
    // One committed row, then a large rolled-back batch.
    run(&mut client, "INSERT INTO rb_crash VALUES (1, 10)");
    run(&mut client, "BEGIN");
    let values = (2..=101)
        .map(|id| format!("({id}, {id})"))
        .collect::<Vec<_>>()
        .join(", ");
    run(&mut client, &format!("INSERT INTO rb_crash VALUES {values}"));
    run(&mut client, "ROLLBACK");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM rb_crash"), "1");
    assert_eq!(
        scalar(&mut client, "SELECT v FROM rb_crash WHERE id = 1"),
        "10"
    );
    assert_eq!(
        row_count(&mut client, "SELECT id FROM rb_crash WHERE id = 50"),
        0
    );

    let oid = table_oid(&mut client, "rb_crash");
    drop(client);
    stop(handle);

    remove_relation_files(cluster.path(), oid);

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM rb_crash"),
        "1",
        "only the committed row survives recovery"
    );
    assert_eq!(
        scalar(&mut client, "SELECT v FROM rb_crash WHERE id = 1"),
        "10"
    );
    for missing in [2, 50, 101] {
        assert_eq!(
            row_count(
                &mut client,
                &format!("SELECT id FROM rb_crash WHERE id = {missing}")
            ),
            0,
            "rolled-back id {missing} must stay absent after recovery"
        );
    }
    // A new committed transaction works on the recovered relation.
    run(&mut client, "INSERT INTO rb_crash VALUES (200, 200)");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM rb_crash"),
        "2"
    );
    drop(client);
    stop(handle);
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
