//! End-to-end tests for two-phase commit: `PREPARE TRANSACTION`,
//! `COMMIT PREPARED`, `ROLLBACK PREPARED` and `pg_prepared_xacts`.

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
            "rusty_server_twophase_{}_{}",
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
fn prepared_ddl_is_hidden_until_commit() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let mut observer = connect(&handle);

    let results = run(
        &mut client,
        "BEGIN; CREATE TABLE pt (id int); INSERT INTO pt VALUES (1); PREPARE TRANSACTION 'g1'",
    );
    assert_eq!(
        results.last().and_then(|result| result.command_tag.as_deref()),
        Some("PREPARE TRANSACTION")
    );

    let error = observer
        .simple_query("SELECT * FROM pt")
        .expect_err("uncommitted relation is not visible");
    assert_eq!(error.sqlstate(), Some("42P01"));

    let results = run(&mut client, "COMMIT PREPARED 'g1'");
    assert_eq!(results[0].command_tag.as_deref(), Some("COMMIT PREPARED"));

    let results = run(&mut client, "SELECT * FROM pt");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    observer.close().expect("clean termination");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn prepared_dml_is_hidden_until_commit() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let mut observer = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    let results = run(
        &mut client,
        "BEGIN; INSERT INTO t VALUES (1); PREPARE TRANSACTION 'g2'",
    );
    assert_eq!(
        results.last().and_then(|result| result.command_tag.as_deref()),
        Some("PREPARE TRANSACTION")
    );

    let results = run(&mut observer, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "COMMIT PREPARED 'g2'");
    let results = run(&mut observer, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    observer.close().expect("clean termination");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn rollback_prepared_discards_changes() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1)");
    let results = run(
        &mut client,
        "BEGIN; INSERT INTO t VALUES (2); PREPARE TRANSACTION 'g3'",
    );
    assert_eq!(
        results.last().and_then(|result| result.command_tag.as_deref()),
        Some("PREPARE TRANSACTION")
    );
    let results = run(&mut client, "ROLLBACK PREPARED 'g3'");
    assert_eq!(results[0].command_tag.as_deref(), Some("ROLLBACK PREPARED"));

    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn two_phase_errors_use_postgres_sqlstates() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query("PREPARE TRANSACTION 'g4'")
        .expect_err("PREPARE TRANSACTION needs a transaction block");
    assert_eq!(error.sqlstate(), Some("25P01"));

    run(&mut client, "CREATE TABLE t (id int)");
    run(
        &mut client,
        "BEGIN; INSERT INTO t VALUES (3); PREPARE TRANSACTION 'g5'",
    );

    run(&mut client, "BEGIN; INSERT INTO t VALUES (4)");
    let error = client
        .simple_query("PREPARE TRANSACTION 'g5'")
        .expect_err("duplicate gid");
    assert_eq!(error.sqlstate(), Some("42710"));
    assert!(
        error.to_string().contains("transaction identifier \"g5\" is already in use"),
        "{error}"
    );
    run(&mut client, "ROLLBACK");

    let error = client
        .simple_query("COMMIT PREPARED 'missing'")
        .expect_err("unknown gid");
    assert_eq!(error.sqlstate(), Some("42704"));
    let error = client
        .simple_query("ROLLBACK PREPARED 'missing'")
        .expect_err("unknown gid");
    assert_eq!(error.sqlstate(), Some("42704"));

    run(&mut client, "BEGIN");
    let error = client
        .simple_query("COMMIT PREPARED 'gx'")
        .expect_err("COMMIT PREPARED cannot run in a transaction block");
    assert_eq!(error.sqlstate(), Some("25P01"));
    run(&mut client, "ROLLBACK");

    run(&mut client, "BEGIN");
    let error = client
        .simple_query("ROLLBACK PREPARED 'gx'")
        .expect_err("ROLLBACK PREPARED cannot run in a transaction block");
    assert_eq!(error.sqlstate(), Some("25P01"));
    run(&mut client, "ROLLBACK");

    run(&mut client, "ROLLBACK PREPARED 'g5'");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_prepared_xacts_lists_and_removes_prepared_transactions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(
        &mut client,
        "BEGIN; INSERT INTO t VALUES (1); PREPARE TRANSACTION 'g5'",
    );

    let results = run(
        &mut client,
        "SELECT gid, \"owner\", \"database\", prepared IS NOT NULL FROM pg_prepared_xacts",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("g5"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("postgres"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("postgres"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("t"));

    run(&mut client, "ROLLBACK PREPARED 'g5'");
    let results = run(&mut client, "SELECT gid FROM pg_prepared_xacts");
    assert_eq!(results[0].rows.len(), 0);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn prepared_transaction_survives_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "BEGIN; CREATE TABLE r (id int); INSERT INTO r VALUES (7); PREPARE TRANSACTION 'gr'",
    );
    assert_eq!(
        results.last().and_then(|result| result.command_tag.as_deref()),
        Some("PREPARE TRANSACTION")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(&mut client, "SELECT gid FROM pg_prepared_xacts");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("gr"));

    let results = run(&mut client, "COMMIT PREPARED 'gr'");
    assert_eq!(results[0].command_tag.as_deref(), Some("COMMIT PREPARED"));
    let results = run(&mut client, "SELECT * FROM r");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn ordinary_transactions_and_savepoints_still_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE reg (id int)");
    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO reg VALUES (1)");
    run(&mut client, "SAVEPOINT s");
    run(&mut client, "INSERT INTO reg VALUES (2)");
    run(&mut client, "RELEASE SAVEPOINT s");
    run(&mut client, "COMMIT");
    let results = run(&mut client, "SELECT count(*) FROM reg");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO reg VALUES (3)");
    run(&mut client, "ROLLBACK");
    let results = run(&mut client, "SELECT count(*) FROM reg");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
