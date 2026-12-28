//! End-to-end tests for window functions inside subqueries, CTEs and views.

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
            "rusty_server_window_subquery_{}_{}",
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

fn seeded() -> (Client, ServerHandle, Cluster) {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE a (id int, v text)");
    run(
        &mut client,
        "INSERT INTO a VALUES (1,'x'),(2,'y'),(3,'x')",
    );
    (client, handle, cluster)
}

#[test]
fn derived_table_without_outer_filter() {
    let (mut client, _handle, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT * FROM (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM a) s",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 3);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("1"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 1).as_deref(), Some("2"));
    assert_eq!(text(result, 2, 0).as_deref(), Some("3"));
    assert_eq!(text(result, 2, 1).as_deref(), Some("3"));
}

#[test]
fn outer_filter_on_window_column_in_derived_table() {
    let (mut client, _handle, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT * FROM (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM a) s WHERE rn = 1",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("1"));
}

#[test]
fn outer_filter_on_window_column_in_cte() {
    let (mut client, _handle, _cluster) = seeded();
    let results = run(
        &mut client,
        "WITH w AS (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM a) \
         SELECT * FROM w WHERE rn = 1",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("1"));
}

#[test]
fn outer_filter_on_window_column_in_view() {
    let (mut client, _handle, _cluster) = seeded();
    run(
        &mut client,
        "CREATE VIEW vw AS SELECT id, row_number() OVER (ORDER BY id) AS rn FROM a",
    );
    let results = run(&mut client, "SELECT * FROM vw WHERE rn = 1");
    let result = &results[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("1"));
}

#[test]
fn qualified_outer_filter_on_window_column() {
    let (mut client, _handle, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT s.id FROM (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM a) s \
         WHERE s.rn = 2",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(text(result, 0, 0).as_deref(), Some("2"));
}

#[test]
fn select_window_columns_from_derived_table_ordered() {
    let (mut client, _handle, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT id, rn FROM (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM a) s \
         ORDER BY id",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 3);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("1"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 1).as_deref(), Some("2"));
    assert_eq!(text(result, 2, 0).as_deref(), Some("3"));
    assert_eq!(text(result, 2, 1).as_deref(), Some("3"));
}

#[test]
fn outer_filter_greater_than_on_window_column() {
    let (mut client, _handle, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT * FROM (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM a) s \
         WHERE rn > 1 ORDER BY id",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 2);
    assert_eq!(text(result, 0, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("3"));
    assert_eq!(text(result, 1, 1).as_deref(), Some("3"));
}

#[test]
fn outer_filter_on_window_column_and_base_column() {
    let (mut client, _handle, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT * FROM (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM a) s \
         WHERE rn = 1 AND id > 100",
    );
    assert!(results[0].rows.is_empty());
}

#[test]
fn outer_filter_on_running_sum_window() {
    let (mut client, _handle, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT * FROM (SELECT id, sum(id) OVER (ORDER BY id) AS running FROM a) s \
         WHERE running > 1 ORDER BY id",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 2);
    assert_eq!(text(result, 0, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("3"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("3"));
    assert_eq!(text(result, 1, 1).as_deref(), Some("6"));
}

#[test]
fn outer_filter_on_base_column_keeps_window_values() {
    let (mut client, _handle, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT * FROM (SELECT id, row_number() OVER (ORDER BY id) AS rn FROM a) s \
         WHERE id = 2",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(text(result, 0, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("2"));
}

#[test]
fn window_function_in_same_query_where_is_rejected() {
    let (mut client, _handle, _cluster) = seeded();
    let error = client
        .simple_query("SELECT id FROM a WHERE row_number() OVER (ORDER BY id) = 1")
        .expect_err("window functions are not allowed in WHERE");
    assert_eq!(error.sqlstate(), Some("42P20"));
    assert!(
        error.to_string().contains("window functions are not allowed in WHERE"),
        "unexpected error: {error}"
    );
}
