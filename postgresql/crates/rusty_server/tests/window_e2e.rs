//! End-to-end tests for window functions.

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
        let directory =
            std::env::temp_dir().join(format!("rusty_server_window_{}_{}", std::process::id(), id));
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

/// Starts a server with table `t (id int, g int)` holding
/// `(1,10), (2,10), (3,20)`.
fn seeded() -> (Client, ServerHandle, Cluster) {
    let cluster = Cluster::new();
    let server = start_server(&cluster);
    let mut client = connect(&server);
    run(&mut client, "CREATE TABLE t (id int, g int)");
    run(&mut client, "INSERT INTO t VALUES (1,10),(2,10),(3,20)");
    (client, server, cluster)
}

#[test]
fn row_number_without_window_spec() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(&mut client, "SELECT row_number() OVER () FROM t");
    let result = &results[0];
    assert_eq!(result.rows.len(), 3);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 2, 0).as_deref(), Some("3"));
}

#[test]
fn row_number_order_by_id() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT id, row_number() OVER (ORDER BY id) FROM t",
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
fn rank_partitioned_by_g_ordered_by_id() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT id, rank() OVER (PARTITION BY g ORDER BY id) FROM t",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 3);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("1"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 1).as_deref(), Some("2"));
    assert_eq!(text(result, 2, 0).as_deref(), Some("3"));
    assert_eq!(text(result, 2, 1).as_deref(), Some("1"));
}

#[test]
fn running_sum_over_order_by_id() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(&mut client, "SELECT id, sum(id) OVER (ORDER BY id) FROM t");
    let result = &results[0];
    assert_eq!(result.rows.len(), 3);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("1"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 1).as_deref(), Some("3"));
    assert_eq!(text(result, 2, 0).as_deref(), Some("3"));
    assert_eq!(text(result, 2, 1).as_deref(), Some("6"));
}

#[test]
fn count_star_over_partition_by_g() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT id, count(*) OVER (PARTITION BY g) FROM t",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 3);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 1).as_deref(), Some("2"));
    assert_eq!(text(result, 2, 0).as_deref(), Some("3"));
    assert_eq!(text(result, 2, 1).as_deref(), Some("1"));
}

#[test]
fn row_number_order_by_id_descending() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT id, row_number() OVER (ORDER BY id DESC) FROM t",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 3);
    assert_eq!(text(result, 0, 0).as_deref(), Some("3"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("1"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 1).as_deref(), Some("2"));
    assert_eq!(text(result, 2, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 2, 1).as_deref(), Some("3"));
}

#[test]
fn shared_window_spec_functions_share_columns() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT row_number() OVER (ORDER BY id), rank() OVER (ORDER BY id) FROM t",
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
fn different_window_specs_chain_aggs() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(
        &mut client,
        "SELECT id, row_number() OVER (ORDER BY id), \
         rank() OVER (PARTITION BY g ORDER BY id) FROM t",
    );
    let result = &results[0];
    assert_eq!(result.rows.len(), 3);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 1).as_deref(), Some("1"));
    assert_eq!(text(result, 0, 2).as_deref(), Some("1"));
    assert_eq!(text(result, 1, 0).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 1).as_deref(), Some("2"));
    assert_eq!(text(result, 1, 2).as_deref(), Some("2"));
    assert_eq!(text(result, 2, 0).as_deref(), Some("3"));
    assert_eq!(text(result, 2, 1).as_deref(), Some("3"));
    assert_eq!(text(result, 2, 2).as_deref(), Some("1"));
}

#[test]
fn row_number_without_from_clause() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(&mut client, "SELECT row_number() OVER ()");
    let result = &results[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(text(result, 0, 0).as_deref(), Some("1"));
}

#[test]
fn aggregates_without_over_still_work() {
    let (mut client, _server, _cluster) = seeded();
    let results = run(&mut client, "SELECT sum(id) FROM t");
    let result = &results[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(text(result, 0, 0).as_deref(), Some("6"));
}
