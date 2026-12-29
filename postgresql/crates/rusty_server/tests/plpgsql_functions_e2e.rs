//! End-to-end tests for user-defined PL/pgSQL scalar functions.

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
            "rusty_server_plpgsql_functions_{}_{}",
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
fn plpgsql_function_with_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_add(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END $$",
    );
    let results = run(&mut client, "SELECT p_add(2, 3)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    let results = run(&mut client, "SELECT p_add(10, -4)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("6"));
}

#[test]
fn plpgsql_function_with_if() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_abs(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN IF x < 0 THEN RETURN -x; END IF; RETURN x; END $$",
    );
    let results = run(&mut client, "SELECT p_abs(-7)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));
    let results = run(&mut client, "SELECT p_abs(5)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
}

#[test]
fn plpgsql_function_with_declare() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_mul(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ DECLARE total int; BEGIN total := a * b; RETURN total; END $$",
    );
    let results = run(&mut client, "SELECT p_mul(6, 7)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("42"));
}

#[test]
fn plpgsql_function_selects_into_variable() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1), (2)");
    run(
        &mut client,
        "CREATE FUNCTION p_count() RETURNS bigint LANGUAGE plpgsql AS $$ DECLARE n bigint; BEGIN SELECT count(*) INTO n FROM t; RETURN n; END $$",
    );
    let results = run(&mut client, "SELECT p_count()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
}

#[test]
fn plpgsql_function_with_constant_arguments_in_from_query() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_add(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END $$",
    );
    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1), (2)");
    let results = run(&mut client, "SELECT p_add(2, 3) FROM t");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("5"));
}

#[test]
fn create_or_replace_plpgsql_function_updates_body() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_add(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END $$",
    );
    let results = run(&mut client, "SELECT p_add(2, 3)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    run(
        &mut client,
        "CREATE OR REPLACE FUNCTION p_add(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a * b; END $$",
    );
    let results = run(&mut client, "SELECT p_add(2, 3)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("6"));
}

#[test]
fn recursive_plpgsql_function_hits_depth_guard() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_loop(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN p_loop(x + 1); END $$",
    );
    let error = client
        .simple_query("SELECT p_loop(1)")
        .expect_err("recursive function must error");
    assert_eq!(error.sqlstate(), Some("54001"));
}

#[test]
fn plpgsql_function_with_column_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_add(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END $$",
    );
    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1), (2)");
    let results = run(&mut client, "SELECT p_add(id, 1) FROM t ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("3"));
}

#[test]
fn plpgsql_function_return_types_and_loop() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION p_text(x text) RETURNS text LANGUAGE plpgsql AS $$ BEGIN RETURN x || '!'; END $$",
    );
    let results = run(&mut client, "SELECT p_text('hi')");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("hi!"));

    run(
        &mut client,
        "CREATE FUNCTION p_numeric(x numeric) RETURNS numeric LANGUAGE plpgsql AS $$ BEGIN RETURN x * 2; END $$",
    );
    let results = run(&mut client, "SELECT p_numeric(1.5)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3.0"));

    run(
        &mut client,
        "CREATE FUNCTION p_bool(x int) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN RETURN x > 0; END $$",
    );
    let results = run(&mut client, "SELECT p_bool(1)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    run(
        &mut client,
        "CREATE FUNCTION p_void() RETURNS void LANGUAGE plpgsql AS $$ BEGIN RETURN; END $$",
    );
    let results = run(&mut client, "SELECT p_void()");
    assert_eq!(text(&results[0], 0, 0), None);

    run(
        &mut client,
        "CREATE FUNCTION p_sum(n int) RETURNS int LANGUAGE plpgsql AS $$ DECLARE i int := 0; total int := 0; BEGIN WHILE i < n LOOP i := i + 1; total := total + i; END LOOP; RETURN total; END $$",
    );
    let results = run(&mut client, "SELECT p_sum(4)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("10"));
}
