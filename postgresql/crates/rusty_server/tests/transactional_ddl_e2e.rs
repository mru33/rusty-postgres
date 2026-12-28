//! End-to-end tests for transaction rollback of relation-creating DDL.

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
            "rusty_server_transactional_ddl_{}_{}",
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
fn created_tables_are_rolled_back() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "BEGIN");
    run(&mut client, "CREATE TABLE rolled_back (id int)");
    run(&mut client, "INSERT INTO rolled_back VALUES (1)");
    run(&mut client, "ROLLBACK");

    let err = client
        .simple_query("SELECT * FROM rolled_back")
        .expect_err("rolled back table must not exist");
    assert_eq!(err.sqlstate(), Some("42P01"));

    run(&mut client, "BEGIN");
    run(&mut client, "CREATE TABLE kept (id int)");
    run(&mut client, "COMMIT");
    let results = run(&mut client, "SELECT count(*) FROM kept");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn created_views_sequences_and_ctas_are_rolled_back() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "BEGIN");
    run(&mut client, "CREATE VIEW rolled_back_view AS SELECT 1 AS x");
    run(&mut client, "CREATE SEQUENCE rolled_back_seq");
    run(&mut client, "CREATE TABLE rolled_back_ctas AS SELECT 1 AS x");
    run(&mut client, "ROLLBACK");

    let err = client
        .simple_query("SELECT * FROM rolled_back_view")
        .expect_err("rolled back view must not exist");
    assert_eq!(err.sqlstate(), Some("42P01"));

    let err = client
        .simple_query("SELECT nextval('rolled_back_seq')")
        .expect_err("rolled back sequence must not exist");
    assert_eq!(err.sqlstate(), Some("42P01"));

    let err = client
        .simple_query("SELECT * FROM rolled_back_ctas")
        .expect_err("rolled back CTAS table must not exist");
    assert_eq!(err.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
