//! End-to-end tests for PL/pgSQL set-returning functions in FROM.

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
            "rusty_server_plpgsql_srf_{}_{}",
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
fn returns_setof_with_return_next() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION fpn(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$ BEGIN RETURN NEXT n; RETURN NEXT n + 1; END $$",
    );

    let results = run(&mut client, "SELECT * FROM fpn(1)");
    assert_eq!(column_names(&results[0]), vec!["fpn"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned())],
            vec![Some("2".to_owned())],
        ]
    );

    // Constant expression argument.
    let results = run(&mut client, "SELECT * FROM fpn(1 + 1)");
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("2".to_owned())],
            vec![Some("3".to_owned())],
        ]
    );

    // Alias with column list.
    let results = run(&mut client, "SELECT * FROM fpn(1) AS f(v) ORDER BY v DESC");
    assert_eq!(column_names(&results[0]), vec!["v"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("2".to_owned())],
            vec![Some("1".to_owned())],
        ]
    );

    // Filtering and aggregation over the generated relation.
    let results = run(&mut client, "SELECT v FROM fpn(1) AS f(v) WHERE v > 1");
    assert_eq!(rows(&results[0]), vec![vec![Some("2".to_owned())]]);

    let results = run(&mut client, "SELECT count(*) FROM fpn(1)");
    assert_eq!(rows(&results[0]), vec![vec![Some("2".to_owned())]]);

    // Naming the function itself as a column.
    let results = run(&mut client, "SELECT fpn FROM fpn(10) ORDER BY fpn");
    assert_eq!(column_names(&results[0]), vec!["fpn"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("10".to_owned())],
            vec![Some("11".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returns_setof_with_return_query() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION fq(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY SELECT generate_series(1, n); END $$",
    );

    let results = run(&mut client, "SELECT * FROM fq(3)");
    assert_eq!(column_names(&results[0]), vec!["fq"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned())],
            vec![Some("2".to_owned())],
            vec![Some("3".to_owned())],
        ]
    );

    let results = run(&mut client, "SELECT count(*) FROM fq(4)");
    assert_eq!(rows(&results[0]), vec![vec![Some("4".to_owned())]]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returns_table_with_return_query() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION ft() RETURNS TABLE (x int, y text) LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY SELECT 1, 'a' UNION ALL SELECT 2, 'b'; END $$",
    );

    let results = run(&mut client, "SELECT * FROM ft()");
    assert_eq!(column_names(&results[0]), vec!["x", "y"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(results[0].columns[1].type_oid, 25);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("a".to_owned())],
            vec![Some("2".to_owned()), Some("b".to_owned())],
        ]
    );

    let results = run(&mut client, "SELECT y FROM ft() WHERE x = 2");
    assert_eq!(column_names(&results[0]), vec!["y"]);
    assert_eq!(rows(&results[0]), vec![vec![Some("b".to_owned())]]);

    let results = run(&mut client, "SELECT * FROM ft() AS f(a, b) ORDER BY a DESC");
    assert_eq!(column_names(&results[0]), vec!["a", "b"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("2".to_owned()), Some("b".to_owned())],
            vec![Some("1".to_owned()), Some("a".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn zero_rows_return_and_return_query() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION f_empty_ret(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$ BEGIN RETURN; END $$",
    );
    run(
        &mut client,
        "CREATE FUNCTION f_empty_query(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY SELECT n WHERE false; END $$",
    );
    run(
        &mut client,
        "CREATE FUNCTION f_empty_table(n int) RETURNS TABLE (x int, y text) LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY SELECT n, 'z' WHERE false; END $$",
    );

    let results = run(&mut client, "SELECT * FROM f_empty_ret(1)");
    assert_eq!(column_names(&results[0]), vec!["f_empty_ret"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert!(results[0].rows.is_empty());

    let results = run(&mut client, "SELECT f_empty_ret FROM f_empty_ret(2)");
    assert_eq!(column_names(&results[0]), vec!["f_empty_ret"]);
    assert!(results[0].rows.is_empty());

    let results = run(&mut client, "SELECT * FROM f_empty_query(5) WHERE f_empty_query > 0");
    assert_eq!(column_names(&results[0]), vec!["f_empty_query"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert!(results[0].rows.is_empty());

    let results = run(&mut client, "SELECT count(*) FROM f_empty_query(5)");
    assert_eq!(rows(&results[0]), vec![vec![Some("0".to_owned())]]);

    let results = run(&mut client, "SELECT * FROM f_empty_table(7)");
    assert_eq!(column_names(&results[0]), vec!["x", "y"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(results[0].columns[1].type_oid, 25);
    assert!(results[0].rows.is_empty());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn non_constant_column_argument_errors_with_feature_not_supported() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION fpn(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$ BEGIN RETURN NEXT n; RETURN NEXT n + 1; END $$",
    );
    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1), (2)");

    let error = client
        .simple_query("SELECT * FROM t, fpn(t.id)")
        .expect_err("non-constant argument must error");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error.to_string().contains("non-constant arguments"),
        "unexpected message: {error}"
    );

    // The connection still works and constant calls still succeed.
    let results = run(&mut client, "SELECT * FROM fpn(3) ORDER BY fpn");
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("3".to_owned())],
            vec![Some("4".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn extended_protocol_describe_and_execute_with_parameter() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION fpn(n int) RETURNS SETOF int LANGUAGE plpgsql AS $$ BEGIN RETURN NEXT n; RETURN NEXT n + 1; END $$",
    );

    let statement = client
        .prepare("fpn_param", "SELECT * FROM fpn($1::int)", &[23])
        .expect("statement prepares");
    assert_eq!(statement.columns.len(), 1);
    assert_eq!(statement.columns[0].name, "fpn");
    assert_eq!(statement.columns[0].type_oid, 23);

    let result = client
        .execute_prepared("fpn_param", &[Some("2")])
        .expect("prepared statement executes");
    assert_eq!(
        rows(&result),
        vec![
            vec![Some("2".to_owned())],
            vec![Some("3".to_owned())],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
