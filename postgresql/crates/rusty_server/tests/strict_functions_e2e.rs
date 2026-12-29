//! End-to-end tests for STRICT / RETURNS NULL ON NULL INPUT user functions.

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
            "rusty_server_strict_functions_{}_{}",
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
fn sql_strict_function_skips_body_for_null_argument() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION sf(x int) RETURNS int LANGUAGE sql STRICT AS 'SELECT 1/0'",
    );

    let results = run(&mut client, "SELECT sf(NULL)");
    assert_eq!(text(&results[0], 0, 0), None);

    let error = client
        .simple_query("SELECT sf(1)")
        .expect_err("strict function with non-null argument evaluates the body");
    assert_eq!(error.sqlstate(), Some("22012"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sql_strict_function_over_table_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION sok(x int) RETURNS int LANGUAGE sql STRICT AS 'SELECT x + 1'",
    );
    let results = run(&mut client, "SELECT sok(NULL)");
    assert_eq!(text(&results[0], 0, 0), None);
    let results = run(&mut client, "SELECT sok(1)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(NULL)");
    let results = run(&mut client, "SELECT sok(id) FROM t ORDER BY id NULLS LAST");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 0), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sql_strict_function_with_multiple_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION sok2(a int, b int) RETURNS int LANGUAGE sql STRICT AS 'SELECT a + b'",
    );
    let results = run(&mut client, "SELECT sok2(1, NULL)");
    assert_eq!(text(&results[0], 0, 0), None);
    let results = run(&mut client, "SELECT sok2(1, 2)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    let results = run(&mut client, "SELECT sok2(NULL, NULL)");
    assert_eq!(text(&results[0], 0, 0), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn plpgsql_strict_function_does_not_run_body_for_null() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION pstrict(x int) RETURNS int LANGUAGE plpgsql STRICT AS $$ BEGIN RAISE EXCEPTION 'should not run'; END $$",
    );
    let results = run(&mut client, "SELECT pstrict(NULL)");
    assert_eq!(text(&results[0], 0, 0), None);

    let error = client
        .simple_query("SELECT pstrict(1)")
        .expect_err("non-null argument runs the body");
    assert_eq!(error.sqlstate(), Some("P0001"));
    assert!(
        error.to_string().contains("should not run"),
        "unexpected message: {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn plpgsql_strict_function_with_body_and_non_constant_argument() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION pdouble(x int) RETURNS int LANGUAGE plpgsql STRICT AS $$ BEGIN RETURN x * 2; END $$",
    );
    let results = run(&mut client, "SELECT pdouble(NULL)");
    assert_eq!(text(&results[0], 0, 0), None);
    let results = run(&mut client, "SELECT pdouble(4)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("8"));

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(NULL)");
    let results = run(&mut client, "SELECT pdouble(id) FROM t");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 0), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returns_null_on_null_input_is_strict() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION sf_syn(x int) RETURNS int LANGUAGE sql RETURNS NULL ON NULL INPUT AS 'SELECT 1/0'",
    );
    let results = run(&mut client, "SELECT sf_syn(NULL)");
    assert_eq!(text(&results[0], 0, 0), None);
    let error = client
        .simple_query("SELECT sf_syn(1)")
        .expect_err("non-null argument evaluates the body");
    assert_eq!(error.sqlstate(), Some("22012"));

    let results = run(
        &mut client,
        "SELECT proisstrict FROM pg_proc WHERE proname = 'sf_syn'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_or_replace_updates_strictness() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f(x int) RETURNS int LANGUAGE sql AS 'SELECT 1'",
    );
    let results = run(&mut client, "SELECT f(NULL)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    run(
        &mut client,
        "CREATE OR REPLACE FUNCTION f(x int) RETURNS int LANGUAGE sql STRICT AS 'SELECT 1'",
    );
    let results = run(&mut client, "SELECT f(NULL)");
    assert_eq!(text(&results[0], 0, 0), None);

    run(
        &mut client,
        "CREATE OR REPLACE FUNCTION f(x int) RETURNS int LANGUAGE sql AS 'SELECT 1'",
    );
    let results = run(&mut client, "SELECT f(NULL)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sql_strict_set_returning_function_in_from() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION sfs(x int) RETURNS SETOF int LANGUAGE sql STRICT AS 'SELECT generate_series(1, 3)'",
    );

    let results = run(&mut client, "SELECT count(*) FROM sfs(NULL)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let results = run(&mut client, "SELECT count(*) FROM sfs(1)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
