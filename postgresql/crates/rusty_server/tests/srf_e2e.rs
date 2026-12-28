//! End-to-end tests for set-returning functions in `FROM` clauses.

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
            "rusty_server_srf_{}_{}",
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

fn text(result: &QueryResult, row: usize, column: usize) -> Option<&str> {
    result.rows[row][column]
        .as_deref()
        .map(|bytes| std::str::from_utf8(bytes).expect("utf-8 value"))
}

fn column_names(result: &QueryResult) -> Vec<&str> {
    result
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect()
}

fn one_column(result: &QueryResult, column: usize) -> Vec<Option<&str>> {
    (0..result.rows.len())
        .map(|row| text(result, row, column))
        .collect()
}

fn rows(result: &QueryResult) -> Vec<Vec<Option<&str>>> {
    (0..result.rows.len())
        .map(|row| {
            (0..result.rows[row].len())
                .map(|column| text(result, row, column))
                .collect()
        })
        .collect()
}

#[test]
fn generate_series_in_from_clause() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT * FROM generate_series(1, 3)");
    assert_eq!(column_names(&results[0]), vec!["generate_series"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("2"), Some("3")]
    );

    let results = run(&mut client, "SELECT * FROM generate_series(1, 6, 2)");
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("3"), Some("5")]
    );

    let results = run(&mut client, "SELECT * FROM generate_series(5, 1, -2)");
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("5"), Some("3"), Some("1")]
    );

    let results = run(&mut client, "SELECT * FROM generate_series(1, 0)");
    assert_eq!(column_names(&results[0]), vec!["generate_series"]);
    assert_eq!(results[0].rows.len(), 0);

    let results = run(
        &mut client,
        "SELECT * FROM pg_catalog.generate_series(1, 2)",
    );
    assert_eq!(one_column(&results[0], 0), vec![Some("1"), Some("2")]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn aliases_and_column_names() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT x FROM generate_series(1, 3) AS g(x)",
    );
    assert_eq!(column_names(&results[0]), vec!["x"]);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("2"), Some("3")]
    );

    let results = run(&mut client, "SELECT * FROM generate_series(1, 3) AS g");
    assert_eq!(column_names(&results[0]), vec!["generate_series"]);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("2"), Some("3")]
    );

    let results = run(
        &mut client,
        "SELECT * FROM generate_series(1, 3) WITH ORDINALITY",
    );
    assert_eq!(
        column_names(&results[0]),
        vec!["generate_series", "ordinality"]
    );
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(results[0].columns[1].type_oid, 20);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1"), Some("1")],
            vec![Some("2"), Some("2")],
            vec![Some("3"), Some("3")],
        ]
    );

    let results = run(
        &mut client,
        "SELECT * FROM generate_series(1, 3) WITH ORDINALITY AS g(x, n)",
    );
    assert_eq!(column_names(&results[0]), vec!["x", "n"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1"), Some("1")],
            vec![Some("2"), Some("2")],
            vec![Some("3"), Some("3")],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn unnest_string_to_table_and_regexp_split_to_table() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT * FROM unnest(ARRAY[10, 20])");
    assert_eq!(column_names(&results[0]), vec!["unnest"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("10"), Some("20")]
    );

    let results = run(&mut client, "SELECT * FROM unnest(ARRAY['a', 'b'])");
    assert_eq!(column_names(&results[0]), vec!["unnest"]);
    assert_eq!(results[0].columns[0].type_oid, 25);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("a"), Some("b")]
    );

    let results = run(&mut client, "SELECT * FROM string_to_table('a,b,c', ',')");
    assert_eq!(column_names(&results[0]), vec!["string_to_table"]);
    assert_eq!(results[0].columns[0].type_oid, 25);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("a"), Some("b"), Some("c")]
    );

    let results = run(
        &mut client,
        "SELECT * FROM regexp_split_to_table('a,b,c', ',')",
    );
    assert_eq!(column_names(&results[0]), vec!["regexp_split_to_table"]);
    assert_eq!(results[0].columns[0].type_oid, 25);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("a"), Some("b"), Some("c")]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn filters_and_aggregates_over_set_returning_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT * FROM generate_series(1, 2) AS g(x) WHERE x > 1",
    );
    assert_eq!(column_names(&results[0]), vec!["x"]);
    assert_eq!(one_column(&results[0], 0), vec![Some("2")]);

    let results = run(&mut client, "SELECT count(*) FROM generate_series(1, 3)");
    assert_eq!(one_column(&results[0], 0), vec![Some("3")]);

    let results = run(
        &mut client,
        "SELECT sum(x) FROM generate_series(1, 3) AS g(x)",
    );
    assert_eq!(one_column(&results[0], 0), vec![Some("6")]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn set_returning_functions_join_with_tables() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1), (2)");

    let results = run(
        &mut client,
        "SELECT t.id, g.x FROM t, generate_series(1, 2) AS g(x) ORDER BY t.id, g.x",
    );
    assert_eq!(column_names(&results[0]), vec!["id", "x"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1"), Some("1")],
            vec![Some("1"), Some("2")],
            vec![Some("2"), Some("1")],
            vec![Some("2"), Some("2")],
        ]
    );

    let results = run(
        &mut client,
        "SELECT t.id, g.x FROM t CROSS JOIN generate_series(1, 2) AS g(x) WHERE t.id = 2 ORDER BY g.x",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("2"), Some("1")],
            vec![Some("2"), Some("2")],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn rows_from_combines_multiple_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT * FROM ROWS FROM (generate_series(1, 2), unnest(ARRAY['a', 'b']))",
    );
    assert_eq!(
        column_names(&results[0]),
        vec!["generate_series", "unnest"]
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1"), Some("a")],
            vec![Some("2"), Some("b")],
        ]
    );

    let results = run(
        &mut client,
        "SELECT * FROM ROWS FROM (generate_series(1, 3), unnest(ARRAY['a'])) AS r(n, label)",
    );
    assert_eq!(column_names(&results[0]), vec!["n", "label"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1"), Some("a")],
            vec![Some("2"), None],
            vec![Some("3"), None],
        ]
    );

    let results = run(
        &mut client,
        "SELECT * FROM ROWS FROM (generate_series(1, 2)) WITH ORDINALITY AS r(n, ord)",
    );
    assert_eq!(column_names(&results[0]), vec!["n", "ord"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1"), Some("1")],
            vec![Some("2"), Some("2")],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn lateral_function_expands_per_outer_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (2)");
    let results = run(
        &mut client,
        "SELECT * FROM t, LATERAL generate_series(1, t.id)",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("2"), Some("1")],
            vec![Some("2"), Some("2")],
        ]
    );

    let results = run(&mut client, "SELECT * FROM generate_series(1, 2)");
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("2")]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
