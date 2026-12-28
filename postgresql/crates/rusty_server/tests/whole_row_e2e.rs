//! End-to-end tests for whole-row references.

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
            "rusty_server_whole_row_{}_{}",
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
fn whole_row_select_cast_and_field_access() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (a int, b text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'x'), (2, 'y')");

    let results = run(&mut client, "SELECT t FROM t ORDER BY a");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("(1,x)"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("(2,y)"));
    assert_eq!(results[0].columns[0].name, "t");

    let results = run(&mut client, "SELECT t::text FROM t ORDER BY a");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("(1,x)"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("(2,y)"));

    let results = run(&mut client, "SELECT (t).a, (t).b FROM t ORDER BY a");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("x"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("y"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn whole_row_json_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (a int, b text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'x'), (2, 'y')");

    let results = run(&mut client, "SELECT row_to_json(t) FROM t ORDER BY a");
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("{\"a\":1,\"b\":\"x\"}")
    );
    assert_eq!(
        text(&results[0], 1, 0).as_deref(),
        Some("{\"a\":2,\"b\":\"y\"}")
    );

    let results = run(&mut client, "SELECT to_json(t) FROM t ORDER BY a");
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("{\"a\":1,\"b\":\"x\"}")
    );
    assert_eq!(
        text(&results[0], 1, 0).as_deref(),
        Some("{\"a\":2,\"b\":\"y\"}")
    );

    let results = run(&mut client, "SELECT to_jsonb(t) FROM t ORDER BY a");
    let first = text(&results[0], 0, 0).expect("jsonb value");
    assert_eq!(first, "{\"a\": 1, \"b\": \"x\"}");
    let second = text(&results[0], 1, 0).expect("jsonb value");
    assert_eq!(second, "{\"a\": 2, \"b\": \"y\"}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn whole_row_derived_table_and_where() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT row_to_json(t) FROM (SELECT 1 AS a, 'x' AS b) t",
    );
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("{\"a\":1,\"b\":\"x\"}")
    );

    run(&mut client, "CREATE TABLE t (a int, b text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'x'), (2, 'y')");
    let results = run(
        &mut client,
        "SELECT row_to_json(t) FROM t WHERE (t).a = 2",
    );
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("{\"a\":2,\"b\":\"y\"}")
    );

    let results = run(
        &mut client,
        "SELECT row_to_json(t) FROM t WHERE t IS NOT NULL ORDER BY a",
    );
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("{\"a\":1,\"b\":\"x\"}")
    );
    assert_eq!(
        text(&results[0], 1, 0).as_deref(),
        Some("{\"a\":2,\"b\":\"y\"}")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn column_name_takes_precedence_over_table_name() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE u (t text, a int)");
    run(&mut client, "INSERT INTO u VALUES ('col', 1)");
    let results = run(&mut client, "SELECT t FROM u");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("col"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn whole_row_is_not_null() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (a int, b text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'x'), (2, 'y')");
    let results = run(&mut client, "SELECT t IS NOT NULL FROM t ORDER BY a");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("t"));

    // PostgreSQL row IS NULL is true only when every field is NULL.
    run(&mut client, "INSERT INTO t VALUES (NULL, NULL)");
    let results = run(&mut client, "SELECT t IS NULL FROM t ORDER BY a NULLS LAST");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("t"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn row_constructor_control_still_works() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT ROW(1,2) FROM (VALUES (1)) AS v(x)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{1,2}"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
