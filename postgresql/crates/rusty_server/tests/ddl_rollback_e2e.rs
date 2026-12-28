//! End-to-end tests for transactional DDL rollback on `ROLLBACK` and
//! `ROLLBACK TO SAVEPOINT`.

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
            "rusty_server_ddl_rollback_{}_{}",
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
fn alter_table_add_column_is_rolled_back() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE keep (id int)");
    run(&mut client, "INSERT INTO keep VALUES (1)");

    run(&mut client, "BEGIN");
    run(&mut client, "ALTER TABLE keep ADD COLUMN z int DEFAULT 9");
    let inside = run(&mut client, "SELECT id, z FROM keep");
    assert_eq!(text(&inside[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&inside[0], 0, 1).as_deref(), Some("9"));
    run(&mut client, "ROLLBACK");

    let err = client
        .simple_query("SELECT z FROM keep")
        .expect_err("rolled back column must not exist");
    assert_eq!(err.sqlstate(), Some("42703"));
    let restored = run(&mut client, "SELECT * FROM keep");
    assert_eq!(text(&restored[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_drop_column_is_rolled_back() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a')");

    run(&mut client, "BEGIN");
    run(&mut client, "ALTER TABLE t DROP COLUMN v");
    let inside = run(&mut client, "SELECT id FROM t");
    assert_eq!(text(&inside[0], 0, 0).as_deref(), Some("1"));
    run(&mut client, "ROLLBACK");

    let restored = run(&mut client, "SELECT id, v FROM t");
    assert_eq!(text(&restored[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&restored[0], 0, 1).as_deref(), Some("a"));
    run(&mut client, "INSERT INTO t VALUES (2, 'b')");
    let inserted = run(&mut client, "SELECT id, v FROM t ORDER BY id");
    assert_eq!(inserted[0].rows.len(), 2);
    assert_eq!(text(&inserted[0], 1, 1).as_deref(), Some("b"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_table_is_rolled_back_with_rows_and_indexes() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    run(&mut client, "CREATE INDEX idx_t ON t (id)");

    run(&mut client, "BEGIN");
    run(&mut client, "DROP TABLE t");
    let err = client
        .simple_query("SELECT * FROM t")
        .expect_err("dropped table is gone inside the transaction");
    assert_eq!(err.sqlstate(), Some("42P01"));
    run(&mut client, "ROLLBACK");

    let rows = run(&mut client, "SELECT id, v FROM t ORDER BY id");
    assert_eq!(rows[0].rows.len(), 2);
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&rows[0], 1, 1).as_deref(), Some("b"));
    let by_index = run(&mut client, "SELECT id FROM t WHERE id = 2");
    assert_eq!(text(&by_index[0], 0, 0).as_deref(), Some("2"));
    let indexes = run(
        &mut client,
        "SELECT indexname FROM pg_indexes WHERE indexname = 'idx_t'",
    );
    assert_eq!(indexes[0].rows.len(), 1);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_index_is_rolled_back() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1)");

    run(&mut client, "BEGIN");
    run(&mut client, "CREATE INDEX idx_t ON t (id)");
    let inside = run(
        &mut client,
        "SELECT indexname FROM pg_indexes WHERE indexname = 'idx_t'",
    );
    assert_eq!(inside[0].rows.len(), 1);
    run(&mut client, "ROLLBACK");

    let indexes = run(
        &mut client,
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'idx_t'",
    );
    assert_eq!(text(&indexes[0], 0, 0).as_deref(), Some("0"));
    let classes = run(
        &mut client,
        "SELECT count(*) FROM pg_class WHERE relname = 'idx_t'",
    );
    assert_eq!(text(&classes[0], 0, 0).as_deref(), Some("0"));
    let rows = run(&mut client, "SELECT id FROM t");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_index_is_rolled_back() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1)");
    run(&mut client, "CREATE INDEX idx_t ON t (id)");

    run(&mut client, "BEGIN");
    run(&mut client, "DROP INDEX idx_t");
    let inside = run(
        &mut client,
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'idx_t'",
    );
    assert_eq!(text(&inside[0], 0, 0).as_deref(), Some("0"));
    run(&mut client, "ROLLBACK");

    let indexes = run(
        &mut client,
        "SELECT indexname FROM pg_indexes WHERE indexname = 'idx_t'",
    );
    assert_eq!(indexes[0].rows.len(), 1);
    assert_eq!(text(&indexes[0], 0, 0).as_deref(), Some("idx_t"));
    let classes = run(
        &mut client,
        "SELECT count(*) FROM pg_class WHERE relname = 'idx_t'",
    );
    assert_eq!(text(&classes[0], 0, 0).as_deref(), Some("1"));
    let found = run(&mut client, "SELECT id FROM t WHERE id = 1");
    assert_eq!(text(&found[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn savepoint_rolls_back_alter_and_drop_on_existing_relations() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1)");
    run(&mut client, "CREATE TABLE t2 (id int)");
    run(&mut client, "INSERT INTO t2 VALUES (42)");

    run(&mut client, "BEGIN");
    run(&mut client, "ALTER TABLE t ADD COLUMN keep int DEFAULT 7");
    run(&mut client, "SAVEPOINT s");
    run(&mut client, "ALTER TABLE t ADD COLUMN dropme int DEFAULT 9");
    run(&mut client, "DROP TABLE t2");
    let inside = run(&mut client, "SELECT id, keep, dropme FROM t");
    assert_eq!(text(&inside[0], 0, 1).as_deref(), Some("7"));
    assert_eq!(text(&inside[0], 0, 2).as_deref(), Some("9"));
    run(&mut client, "ROLLBACK TO SAVEPOINT s");
    run(&mut client, "COMMIT");

    let kept = run(&mut client, "SELECT id, keep FROM t");
    assert_eq!(text(&kept[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&kept[0], 0, 1).as_deref(), Some("7"));
    let err = client
        .simple_query("SELECT dropme FROM t")
        .expect_err("dropped column must not exist after savepoint rollback");
    assert_eq!(err.sqlstate(), Some("42703"));
    let restored = run(&mut client, "SELECT id FROM t2");
    assert_eq!(text(&restored[0], 0, 0).as_deref(), Some("42"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn savepoint_rolls_back_index_ddl() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1)");
    run(&mut client, "CREATE INDEX idx_t ON t (id)");

    run(&mut client, "BEGIN");
    run(&mut client, "SAVEPOINT s");
    run(&mut client, "DROP INDEX idx_t");
    run(&mut client, "CREATE INDEX idx_new ON t (id)");
    run(&mut client, "ROLLBACK TO SAVEPOINT s");
    run(&mut client, "COMMIT");

    let old_index = run(
        &mut client,
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'idx_t'",
    );
    assert_eq!(text(&old_index[0], 0, 0).as_deref(), Some("1"));
    let new_index = run(
        &mut client,
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'idx_new'",
    );
    assert_eq!(text(&new_index[0], 0, 0).as_deref(), Some("0"));
    let new_class = run(
        &mut client,
        "SELECT count(*) FROM pg_class WHERE relname = 'idx_new'",
    );
    assert_eq!(text(&new_class[0], 0, 0).as_deref(), Some("0"));
    let old_class = run(
        &mut client,
        "SELECT count(*) FROM pg_class WHERE relname = 'idx_t'",
    );
    assert_eq!(text(&old_class[0], 0, 0).as_deref(), Some("1"));
    let found = run(&mut client, "SELECT id FROM t WHERE id = 1");
    assert_eq!(text(&found[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn committed_alter_persists_across_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1)");
    run(&mut client, "BEGIN");
    run(&mut client, "ALTER TABLE t ADD COLUMN z int DEFAULT 5");
    run(&mut client, "COMMIT");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let rows = run(&mut client, "SELECT id, z FROM t");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&rows[0], 0, 1).as_deref(), Some("5"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
