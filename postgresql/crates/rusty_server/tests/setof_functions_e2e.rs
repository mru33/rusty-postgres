//! End-to-end tests for user-defined set-returning SQL functions and CALL
//! procedure arguments.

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
            "rusty_server_setof_{}_{}",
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

fn rows(result: &QueryResult) -> Vec<Vec<Option<String>>> {
    (0..result.rows.len())
        .map(|row| {
            (0..result.rows[row].len())
                .map(|column| text(result, row, column))
                .collect()
        })
        .collect()
}

fn column_names(result: &QueryResult) -> Vec<String> {
    result
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect()
}

#[test]
fn returns_table_single_column_with_argument() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION ft(n int) RETURNS TABLE (x int) LANGUAGE sql AS 'SELECT n'",
    );

    let results = run(&mut client, "SELECT x FROM ft(3)");
    assert_eq!(column_names(&results[0]), vec!["x"]);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    let results = run(&mut client, "SELECT * FROM ft(3)");
    assert_eq!(column_names(&results[0]), vec!["x"]);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    let results = run(&mut client, "SELECT * FROM ft(3) AS f(y)");
    assert_eq!(column_names(&results[0]), vec!["y"]);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returns_table_multiple_columns_over_union() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION ft2() RETURNS TABLE (a int, b text) LANGUAGE sql AS 'SELECT 1, ''x'' UNION ALL SELECT 2, ''y'''",
    );

    let results = run(&mut client, "SELECT a, b FROM ft2() ORDER BY a");
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("x".to_owned())],
            vec![Some("2".to_owned()), Some("y".to_owned())],
        ]
    );

    let results = run(&mut client, "SELECT * FROM ft2() ORDER BY a");
    assert_eq!(column_names(&results[0]), vec!["a", "b"]);
    assert_eq!(results[0].rows.len(), 2);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returns_setof_values_and_alias() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION fs() RETURNS SETOF int LANGUAGE sql AS 'VALUES (1),(2),(3)'",
    );

    let results = run(&mut client, "SELECT fs FROM fs() ORDER BY fs");
    assert_eq!(column_names(&results[0]), vec!["fs"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned())],
            vec![Some("2".to_owned())],
            vec![Some("3".to_owned())],
        ]
    );

    let results = run(&mut client, "SELECT * FROM fs() AS f(v) ORDER BY v");
    assert_eq!(column_names(&results[0]), vec!["v"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned())],
            vec![Some("2".to_owned())],
            vec![Some("3".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returns_table_lateral_column_argument() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(2)");
    run(
        &mut client,
        "CREATE FUNCTION ft_col(n int) RETURNS TABLE (x int) LANGUAGE sql AS 'SELECT n + 1'",
    );

    let results = run(
        &mut client,
        "SELECT t.id, f.x FROM t, ft_col(t.id) AS f(x) ORDER BY t.id",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("2".to_owned())],
            vec![Some("2".to_owned()), Some("3".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returns_table_body_reads_table() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(2)");
    run(
        &mut client,
        "CREATE FUNCTION ftw() RETURNS TABLE (x int) LANGUAGE sql AS 'SELECT id FROM t ORDER BY id'",
    );

    let results = run(&mut client, "SELECT x FROM ftw()");
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("1".to_owned())], vec![Some("2".to_owned())]]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn call_procedure_with_arguments_and_side_effects() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE log (v int)");
    run(
        &mut client,
        "CREATE PROCEDURE p_add(a int, b int) LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (a + b); END $$",
    );
    let results = run(&mut client, "CALL p_add(2, 3)");
    assert_eq!(results[0].command_tag.as_deref(), Some("CALL"));
    let results = run(&mut client, "SELECT v FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));

    run(
        &mut client,
        "CREATE PROCEDURE p_noop() LANGUAGE sql AS 'SELECT 1'",
    );
    let results = run(&mut client, "CALL p_noop()");
    assert_eq!(results[0].command_tag.as_deref(), Some("CALL"));

    run(
        &mut client,
        "CREATE PROCEDURE p_sql_add(a int, b int) LANGUAGE sql AS $$ INSERT INTO log VALUES (a + b) $$",
    );
    let results = run(&mut client, "CALL p_sql_add(4, 5)");
    assert_eq!(results[0].command_tag.as_deref(), Some("CALL"));
    let results = run(&mut client, "SELECT v FROM log ORDER BY v");
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("5".to_owned())], vec![Some("9".to_owned())]]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn scalar_functions_and_builtin_srf_regressions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f_add(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b'",
    );
    let results = run(&mut client, "SELECT f_add(2, 3)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));

    run(
        &mut client,
        "CREATE FUNCTION p_inc(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN x + 1; END $$",
    );
    let results = run(&mut client, "SELECT p_inc(4)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));

    let results = run(&mut client, "SELECT * FROM generate_series(1, 3)");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned())],
            vec![Some("2".to_owned())],
            vec![Some("3".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returns_table_metadata_survives_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(2)");
    run(
        &mut client,
        "CREATE FUNCTION ftw() RETURNS TABLE (x int) LANGUAGE sql AS 'SELECT id FROM t ORDER BY id'",
    );
    let results = run(&mut client, "SELECT x FROM ftw()");
    assert_eq!(results[0].rows.len(), 2);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(&mut client, "SELECT x FROM ftw()");
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("1".to_owned())], vec![Some("2".to_owned())]]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
