//! End-to-end tests for SELECT INTO, COPY of a query and function default arguments.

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
            "rusty_server_select_into_copy_{}_{}",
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
fn select_into_creates_table_and_temp_table() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");

    let results = run(&mut client, "SELECT * INTO t2 FROM t");
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 2"));
    assert!(results[0].rows.is_empty());

    let results = run(&mut client, "SELECT id, v FROM t2 ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));

    let err = client
        .simple_query("SELECT * INTO t2 FROM t")
        .expect_err("relation already exists");
    assert_eq!(err.sqlstate(), Some("42P07"));

    let results = run(&mut client, "SELECT id INTO t3 FROM t");
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 2"));
    let results = run(&mut client, "SELECT * FROM t3 ORDER BY id");
    assert_eq!(results[0].columns.len(), 1);
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));

    let results = run(&mut client, "SELECT * INTO TEMP ttmp FROM t");
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 2"));
    let results = run(&mut client, "SELECT id, v FROM ttmp ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));

    let results = run(&mut client, "SELECT 1 AS one INTO t4");
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 1"));
    let results = run(&mut client, "SELECT one FROM t4");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    let mut reopened = connect(&handle);
    let err = reopened
        .simple_query("SELECT * FROM ttmp")
        .expect_err("temp table is gone after disconnect");
    assert_eq!(err.sqlstate(), Some("42P01"));
    reopened.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_query_to_stdout_and_file() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");

    let copy = client
        .copy_out("COPY (SELECT id, v FROM t ORDER BY id) TO STDOUT")
        .expect("copy query to stdout");
    assert_eq!(copy.data, b"1\ta\n2\tb\n");
    assert_eq!(copy.command_tag.as_deref(), Some("COPY 2"));

    let copy = client
        .copy_out("COPY (SELECT id FROM t WHERE id = 1) TO STDOUT WITH (FORMAT csv)")
        .expect("copy csv query to stdout");
    assert_eq!(copy.data, b"1\n");
    assert_eq!(copy.command_tag.as_deref(), Some("COPY 1"));

    let path = std::env::temp_dir().join(format!(
        "rusty_copy_query_{}_{}.txt",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let sql = format!(
        "COPY (SELECT id, v FROM t ORDER BY id) TO '{}'",
        path.display()
    );
    let results = run(&mut client, &sql);
    assert_eq!(results.last().unwrap().command_tag.as_deref(), Some("COPY 2"));
    let written = std::fs::read(&path).expect("copy file was written");
    assert_eq!(written, b"1\ta\n2\tb\n");
    let _ = std::fs::remove_file(&path);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn function_default_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION fdef(a int, b int DEFAULT 10) RETURNS int LANGUAGE sql AS 'SELECT a + b'",
    );

    let results = run(&mut client, "SELECT fdef(1)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("11"));

    let results = run(&mut client, "SELECT fdef(1, 2)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    let err = client
        .simple_query("SELECT fdef()")
        .expect_err("missing required argument");
    assert_eq!(err.sqlstate(), Some("42883"));

    run(
        &mut client,
        "CREATE FUNCTION fdef_expr(a int, b int DEFAULT 2 * 5) RETURNS int LANGUAGE sql AS 'SELECT a + b'",
    );
    let results = run(&mut client, "SELECT fdef_expr(1)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("11"));

    let results = run(&mut client, "SELECT fdef(id) FROM (VALUES (1)) AS v(id)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("11"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(&mut client, "SELECT fdef(1)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("11"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
