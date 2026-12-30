//! End-to-end tests for the direct index-to-heap point-select execution path.
//!
//! The fast path handles single-table equality lookups on an indexed column
//! without the planner/executor. These tests pin its result shape, projection
//! order, MVCC visibility, parameter binding and fallback behavior.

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
            "rusty_server_fast_point_{}_{}",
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

fn cell(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn setup_point_table(client: &mut Client) {
    run(client, "SET default_table_access_method = 'heap'");
    run(client, "DROP TABLE IF EXISTS fp");
    run(
        client,
        "CREATE TABLE fp (id int primary key, name text, v int)",
    );
    run(
        client,
        "INSERT INTO fp VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30), (100, 'z', 999)",
    );
}

#[test]
fn point_select_returns_projected_columns_in_order() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup_point_table(&mut client);

    let result = &run(&mut client, "SELECT id, name, v FROM fp WHERE id = 2")[0];
    assert_eq!(
        result.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
        vec!["id", "name", "v"]
    );
    assert_eq!(result.rows.len(), 1);
    assert_eq!(cell(result, 0, 0).as_deref(), Some("2"));
    assert_eq!(cell(result, 0, 1).as_deref(), Some("b"));
    assert_eq!(cell(result, 0, 2).as_deref(), Some("20"));

    let result = &run(&mut client, "SELECT v, name FROM fp WHERE id = 3")[0];
    assert_eq!(
        result.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
        vec!["v", "name"]
    );
    assert_eq!(cell(result, 0, 0).as_deref(), Some("30"));
    assert_eq!(cell(result, 0, 1).as_deref(), Some("c"));

    let result = &run(&mut client, "SELECT * FROM fp WHERE id = 100")[0];
    assert_eq!(
        result.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
        vec!["id", "name", "v"]
    );
    assert_eq!(result.rows.len(), 1);
    assert_eq!(cell(result, 0, 1).as_deref(), Some("z"));

    let result = &run(&mut client, "SELECT name FROM fp WHERE id = 999")[0];
    assert_eq!(result.rows.len(), 0);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn point_select_observes_mvcc_changes() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup_point_table(&mut client);

    run(&mut client, "UPDATE fp SET v = 21 WHERE id = 2");
    let result = &run(&mut client, "SELECT v FROM fp WHERE id = 2")[0];
    assert_eq!(cell(result, 0, 0).as_deref(), Some("21"));

    run(&mut client, "DELETE FROM fp WHERE id = 3");
    let result = &run(&mut client, "SELECT id FROM fp WHERE id = 3")[0];
    assert_eq!(result.rows.len(), 0);

    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO fp VALUES (50, 'tmp', 5)");
    let result = &run(&mut client, "SELECT id FROM fp WHERE id = 50")[0];
    assert_eq!(result.rows.len(), 1);
    run(&mut client, "ROLLBACK");
    let result = &run(&mut client, "SELECT id FROM fp WHERE id = 50")[0];
    assert_eq!(result.rows.len(), 0);

    run(&mut client, "INSERT INTO fp VALUES (51, 'keep', 6)");
    let result = &run(&mut client, "SELECT name FROM fp WHERE id = 51")[0];
    assert_eq!(cell(result, 0, 0).as_deref(), Some("keep"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn point_select_accepts_extended_protocol_parameter() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup_point_table(&mut client);

    let result = client
        .execute("SELECT name FROM fp WHERE id = $1", &[Some("3")])
        .expect("parameterized point select");
    assert_eq!(result.rows.len(), 1);
    assert_eq!(cell(&result, 0, 0).as_deref(), Some("c"));

    let result = client
        .execute("SELECT v FROM fp WHERE id = $1", &[Some("1")])
        .expect("parameterized point select");
    assert_eq!(cell(&result, 0, 0).as_deref(), Some("10"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn point_select_works_with_unique_text_index_and_null_key() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup_point_table(&mut client);

    run(&mut client, "CREATE TABLE fp_text (code text unique, n int)");
    run(&mut client, "INSERT INTO fp_text VALUES ('x', 1), ('y', 2)");

    let result = &run(&mut client, "SELECT n FROM fp_text WHERE code = 'y'")[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(cell(result, 0, 0).as_deref(), Some("2"));

    let result = &run(&mut client, "SELECT id FROM fp WHERE id = NULL")[0];
    assert_eq!(result.rows.len(), 0);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn non_point_shapes_fall_back_to_normal_path() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    setup_point_table(&mut client);

    let result = &run(&mut client, "SELECT id FROM fp WHERE name = 'b'")[0];
    assert_eq!(result.rows.len(), 1);
    assert_eq!(cell(result, 0, 0).as_deref(), Some("2"));

    let result =
        &run(&mut client, "SELECT id FROM fp WHERE id > 2 ORDER BY id")[0];
    assert_eq!(result.rows.len(), 2);
    assert_eq!(cell(result, 0, 0).as_deref(), Some("3"));
    assert_eq!(cell(result, 1, 0).as_deref(), Some("100"));

    let result = &run(&mut client, "SELECT count(*) FROM fp")[0];
    assert_eq!(cell(result, 0, 0).as_deref(), Some("4"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
