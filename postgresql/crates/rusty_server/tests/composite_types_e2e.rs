//! End-to-end tests for composite types.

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
            "rusty_server_composite_{}_{}",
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
fn composite_type_create_insert_select_and_field_access() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE ct AS (a int, b text)");
    run(&mut client, "CREATE TABLE tc (c ct)");
    run(&mut client, "INSERT INTO tc VALUES (ROW(1, 'x'))");

    let results = run(&mut client, "SELECT c FROM tc");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("(1,x)"));

    let results = run(&mut client, "SELECT (c).a, (c).b FROM tc");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("x"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn composite_multiple_rows_and_null_field() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE ct AS (a int, b text)");
    run(&mut client, "CREATE TABLE tc (c ct)");
    run(&mut client, "INSERT INTO tc VALUES (ROW(1, 'x'))");
    run(
        &mut client,
        "INSERT INTO tc VALUES (ROW(2, NULL)), (ROW(3, 'y'))",
    );

    let results = run(&mut client, "SELECT (c).a, (c).b FROM tc ORDER BY (c).a");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("x"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1), None);
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("y"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn composite_field_special_characters_are_quoted() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE ct AS (a int, b text)");
    run(&mut client, "CREATE TABLE tc (c ct)");
    run(&mut client, "INSERT INTO tc VALUES (ROW(4, 'a,b'))");

    let results = run(&mut client, "SELECT c FROM tc");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("(4,\"a,b\")"));

    let results = run(&mut client, "SELECT (c).a, (c).b FROM tc");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a,b"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn composite_literal_and_row_explicit_casts() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE ct AS (a int, b text)");
    run(&mut client, "CREATE TABLE tc (c ct)");
    run(&mut client, "INSERT INTO tc VALUES (ROW(7, 'q')::ct)");
    run(&mut client, "INSERT INTO tc VALUES ('(8,\"a,b\")')");

    let results = run(
        &mut client,
        "SELECT (c).a, (c).b FROM tc ORDER BY (c).a",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("q"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("8"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("a,b"));

    let results = run(
        &mut client,
        "SELECT (ROW(1, 'x')::ct).a FROM (VALUES (1)) AS v(x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn composite_update_with_field_predicate() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE ct AS (a int, b text)");
    run(&mut client, "CREATE TABLE tc (c ct)");
    run(
        &mut client,
        "INSERT INTO tc VALUES (ROW(1, 'x')), (ROW(2, NULL)), (ROW(3, 'y'))",
    );
    run(&mut client, "UPDATE tc SET c = ROW(5, 'z') WHERE (c).a = 1");

    let results = run(&mut client, "SELECT (c).a, (c).b FROM tc ORDER BY (c).a");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 1), None);
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("y"));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("z"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn composite_where_filter_and_returning() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE ct AS (a int, b text)");
    run(&mut client, "CREATE TABLE tc (c ct)");
    run(
        &mut client,
        "INSERT INTO tc VALUES (ROW(1, 'x')), (ROW(2, NULL)), (ROW(3, 'y')), (ROW(4, 'a,b'))",
    );

    let results = run(
        &mut client,
        "SELECT (c).a FROM tc WHERE (c).a > 3 ORDER BY (c).a",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));

    let results = run(
        &mut client,
        "INSERT INTO tc VALUES (ROW(5, 'z')) RETURNING (c).a, (c).b",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("z"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn composite_type_survives_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TYPE ct AS (a int, b text)");
    run(&mut client, "CREATE TABLE tc (c ct)");
    run(&mut client, "INSERT INTO tc VALUES (ROW(5, 'z'))");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(&mut client, "SELECT (c).a FROM tc WHERE (c).a = 5");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn row_constructor_in_values_query_still_works() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT ROW(1,2) FROM (VALUES (1)) AS v(x)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{1,2}"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
