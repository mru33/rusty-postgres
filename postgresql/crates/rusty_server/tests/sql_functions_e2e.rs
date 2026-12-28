//! End-to-end tests for user-defined SQL functions and CALL procedures.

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
            "rusty_server_sql_functions_{}_{}",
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
fn sql_function_with_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f_add(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b'",
    );
    let results = run(&mut client, "SELECT f_add(2, 3)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    let results = run(&mut client, "SELECT f_add(10, -4)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("6"));
}

#[test]
fn sql_function_without_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f_const() RETURNS int LANGUAGE sql AS 'SELECT 42'",
    );
    let results = run(&mut client, "SELECT f_const()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("42"));
}

#[test]
fn sql_function_over_table_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f_add(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b'",
    );
    run(&mut client, "CREATE TABLE a (id int)");
    run(&mut client, "INSERT INTO a VALUES (1), (2), (3)");
    let results = run(&mut client, "SELECT id, f_add(id, 1) FROM a ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("4"));
    let results = run(
        &mut client,
        "SELECT id FROM a WHERE f_add(id, 1) > 3 ORDER BY id",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
}

#[test]
fn sql_function_body_without_select() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f_inc(x int) RETURNS int LANGUAGE sql AS 'x + 1'",
    );
    let results = run(&mut client, "SELECT f_inc(4)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
}

#[test]
fn sql_function_schema_qualified() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f_add(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b'",
    );
    let results = run(&mut client, "SELECT public.f_add(1, 2)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
}

#[test]
fn recursive_sql_function_fails_with_depth_error() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f_loop(x int) RETURNS int LANGUAGE sql AS 'SELECT f_loop(x)'",
    );
    let error = client
        .simple_query("SELECT f_loop(1)")
        .expect_err("recursive function must error");
    assert!(
        matches!(error.sqlstate(), Some("54001") | Some("0A000")),
        "unexpected SQLSTATE: {:?}",
        error.sqlstate()
    );
}

#[test]
fn call_sql_procedure() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE PROCEDURE p_noop() LANGUAGE sql AS 'SELECT 1'",
    );
    let results = run(&mut client, "CALL p_noop()");
    assert_eq!(results[0].command_tag.as_deref(), Some("CALL"));
}

#[test]
fn call_plpgsql_procedure_inserts_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE p_log (v text)");
    run(
        &mut client,
        "CREATE PROCEDURE p_insert() LANGUAGE plpgsql AS $$ BEGIN INSERT INTO p_log VALUES ('x'); END $$",
    );
    let results = run(&mut client, "CALL p_insert()");
    assert_eq!(results[0].command_tag.as_deref(), Some("CALL"));
    let results = run(&mut client, "SELECT v FROM p_log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("x"));
}

#[test]
fn call_sql_procedure_inserts_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE p_log (v text)");
    run(
        &mut client,
        "CREATE PROCEDURE p_sql_insert() LANGUAGE sql AS $$ INSERT INTO p_log VALUES ('y') $$",
    );
    let results = run(&mut client, "CALL p_sql_insert()");
    assert_eq!(results[0].command_tag.as_deref(), Some("CALL"));
    let results = run(&mut client, "SELECT v FROM p_log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("y"));
}

#[test]
fn sql_function_with_from_clause() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE a (id int)");
    run(&mut client, "INSERT INTO a VALUES (1), (2), (3)");
    run(
        &mut client,
        "CREATE FUNCTION f_max() RETURNS int LANGUAGE sql AS 'SELECT max(id) FROM a'",
    );
    let results = run(&mut client, "SELECT f_max()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
}

#[test]
fn create_or_replace_function_updates_body() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f_val() RETURNS int LANGUAGE sql AS 'SELECT 1'",
    );
    let results = run(&mut client, "SELECT f_val()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    run(
        &mut client,
        "CREATE OR REPLACE FUNCTION f_val() RETURNS int LANGUAGE sql AS 'SELECT 2'",
    );
    let results = run(&mut client, "SELECT f_val()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
}

#[test]
fn call_missing_procedure_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query("CALL missing_proc()")
        .expect_err("missing procedure must error");
    assert_eq!(error.sqlstate(), Some("42883"));
}

#[test]
fn builtin_constant_expressions_still_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT 1 + 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    let results = run(&mut client, "SELECT abs(-3)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
}
