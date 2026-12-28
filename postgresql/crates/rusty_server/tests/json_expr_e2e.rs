//! End-to-end tests for the SQL/JSON query functions `JSON_EXISTS`,
//! `JSON_VALUE` and `JSON_QUERY`.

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
            "rusty_server_json_expr_{}_{}",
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
fn json_functions_on_constants() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let result = run(&mut client, "SELECT JSON_EXISTS('{\"a\":1}', '$.a')");
    assert_eq!(result[0].columns[0].name, "json_exists");
    assert_eq!(result[0].columns[0].type_oid, 16);
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("t"));

    let result = run(&mut client, "SELECT JSON_EXISTS('{\"a\":1}', '$.b')");
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("f"));

    let result = run(&mut client, "SELECT JSON_VALUE('{\"a\":1}', '$.a')");
    assert_eq!(result[0].columns[0].name, "json_value");
    assert_eq!(result[0].columns[0].type_oid, 25);
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("1"));

    let result = run(&mut client, "SELECT JSON_VALUE('{\"a\":\"x\"}', '$.a')");
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("x"));

    let result = run(&mut client, "SELECT JSON_VALUE('{\"a\":1}', '$.b')");
    assert_eq!(text(&result[0], 0, 0), None);

    let result = run(&mut client, "SELECT JSON_QUERY('{\"a\":1}', '$.a')");
    assert_eq!(result[0].columns[0].name, "json_query");
    assert_eq!(result[0].columns[0].type_oid, 3802);
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("1"));

    let result = run(&mut client, "SELECT JSON_QUERY('{\"a\":[1,2]}', '$.a')");
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("[1,2]"));

    let result = run(&mut client, "SELECT JSON_QUERY('{\"a\":1}', '$.b')");
    assert_eq!(text(&result[0], 0, 0), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn json_functions_support_returning_and_behaviors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let result = run(
        &mut client,
        "SELECT JSON_VALUE('{\"a\":1}', '$.a' RETURNING int)",
    );
    assert_eq!(result[0].columns[0].type_oid, 23);
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("1"));

    let result = run(
        &mut client,
        "SELECT JSON_VALUE('{\"a\":1}', '$.b' DEFAULT 7 ON EMPTY)",
    );
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("7"));

    let result = run(&mut client, "SELECT JSON_VALUE('{\"a\":[1,2]}', '$.a')");
    assert_eq!(text(&result[0], 0, 0), None);

    let error = client
        .simple_query("SELECT JSON_VALUE('{\"a\":[1,2]}', '$.a' ERROR ON ERROR)")
        .expect_err("non-scalar JSON_VALUE errors");
    assert_eq!(error.sqlstate(), Some("22023"));

    let result = run(
        &mut client,
        "SELECT JSON_QUERY('{\"a\":1}', '$.b' EMPTY ARRAY ON EMPTY)",
    );
    assert_eq!(result[0].columns[0].type_oid, 3802);
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("[]"));

    let result = run(&mut client, "SELECT JSON_EXISTS('{\"a\":1}', 'strict $.b')");
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("f"));

    let result = run(
        &mut client,
        "SELECT JSON_EXISTS('{\"a\":1}', 'strict $.b' TRUE ON ERROR)",
    );
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("t"));

    let error = client
        .simple_query("SELECT JSON_EXISTS('not json', '$.a')")
        .expect_err("invalid JSON reports an error");
    assert_eq!(error.sqlstate(), Some("22023"));

    let error = client
        .simple_query("SELECT JSON_EXISTS('{\"a\":1}', '$[')")
        .expect_err("invalid path reports an error");
    assert_eq!(error.sqlstate(), Some("22023"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn json_functions_in_from_queries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let result = run(
        &mut client,
        "SELECT JSON_VALUE(j, '$.a') FROM (VALUES ('{\"a\":42}')) AS v(j)",
    );
    assert_eq!(result[0].columns[0].type_oid, 25);
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("42"));

    let result = run(
        &mut client,
        "SELECT JSON_VALUE(j, '$.a' RETURNING int) FROM (VALUES ('{\"a\":42}')) AS v(j)",
    );
    assert_eq!(result[0].columns[0].type_oid, 23);
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("42"));

    let result = run(
        &mut client,
        "SELECT JSON_VALUE(j, '$.missing' DEFAULT 0 ON EMPTY) FROM (VALUES ('{\"a\":42}')) AS v(j)",
    );
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("0"));

    let error = client
        .simple_query(
            "SELECT JSON_VALUE(j, '$.a' ERROR ON ERROR) FROM (VALUES ('{\"a\":[1,2]}')) AS v(j)",
        )
        .expect_err("non-scalar JSON_VALUE errors in FROM query");
    assert_eq!(error.sqlstate(), Some("22023"));

    run(&mut client, "CREATE TABLE json_docs (id int, doc jsonb)");
    run(
        &mut client,
        "INSERT INTO json_docs VALUES (1, '{\"a\":\"x\",\"arr\":[1,2]}'), (2, '{\"b\":true}')",
    );

    let result = run(
        &mut client,
        "SELECT JSON_EXISTS(doc, '$.a') FROM json_docs WHERE id = 1",
    );
    assert_eq!(result[0].columns[0].type_oid, 16);
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("t"));

    let result = run(
        &mut client,
        "SELECT JSON_VALUE(doc, '$.a') FROM json_docs WHERE id = 1",
    );
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("x"));

    let result = run(
        &mut client,
        "SELECT JSON_QUERY(doc, '$.arr') FROM json_docs WHERE id = 1",
    );
    assert_eq!(result[0].columns[0].type_oid, 3802);
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("[1,2]"));

    let result = run(
        &mut client,
        "SELECT JSON_VALUE(doc, '$.a') FROM json_docs ORDER BY id",
    );
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("x"));
    assert_eq!(text(&result[0], 1, 0), None);

    let result = run(
        &mut client,
        "SELECT JSON_VALUE(doc, '$.b') FROM json_docs WHERE id = 2",
    );
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("true"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
