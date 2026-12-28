//! End-to-end tests for set-returning functions in `SELECT` target lists.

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
            "rusty_server_srf_target_{}_{}",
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
fn generate_series_in_target_list() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT generate_series(1, 3)");
    assert_eq!(results.len(), 1);
    assert_eq!(column_names(&results[0]), vec!["generate_series"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("2"), Some("3")]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn target_list_srf_preserves_other_columns_and_order() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT generate_series(1, 2), 'x'");
    assert_eq!(
        column_names(&results[0]),
        vec!["generate_series", "?column?"]
    );
    assert_eq!(
        rows(&results[0]),
        vec![vec![Some("1"), Some("x")], vec![Some("2"), Some("x")],]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn target_list_srf_alias_names_column() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT generate_series(1, 3) AS n");
    assert_eq!(column_names(&results[0]), vec!["n"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("2"), Some("3")]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn unnest_and_string_to_table_in_target_list() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT unnest(ARRAY[10, 20])");
    assert_eq!(column_names(&results[0]), vec!["unnest"]);
    assert_eq!(results[0].columns[0].type_oid, 23);
    assert_eq!(one_column(&results[0], 0), vec![Some("10"), Some("20")]);

    let results = run(&mut client, "SELECT string_to_table('a,b', ',')");
    assert_eq!(column_names(&results[0]), vec!["string_to_table"]);
    assert_eq!(one_column(&results[0], 0), vec![Some("a"), Some("b")]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn target_list_srf_expands_per_input_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1), (2)");
    let results = run(
        &mut client,
        "SELECT id, generate_series(1, id) FROM t ORDER BY id",
    );
    assert_eq!(column_names(&results[0]), vec!["id", "generate_series"]);
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1"), Some("1")],
            vec![Some("2"), Some("1")],
            vec![Some("2"), Some("2")],
        ]
    );

    let results = run(
        &mut client,
        "SELECT generate_series(1, 2) FROM (VALUES (1), (2)) AS v(x)",
    );
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("2"), Some("1"), Some("2")]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn target_list_srf_in_subquery() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT count(*) FROM (SELECT generate_series(1, 3)) s",
    );
    assert_eq!(one_column(&results[0], 0), vec![Some("3")]);

    let results = run(
        &mut client,
        "SELECT * FROM (SELECT generate_series(1, 3)) s",
    );
    assert_eq!(column_names(&results[0]), vec!["generate_series"]);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("2"), Some("3")]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn multiple_target_list_srfs_zip() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT generate_series(1, 2), unnest(ARRAY['a', 'b', 'c'])",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1"), Some("a")],
            vec![Some("2"), Some("b")],
            vec![None, Some("c")],
        ]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn extended_protocol_describes_target_list_srf() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let statement = client
        .prepare("srf_target", "SELECT generate_series(1, 2) AS n", &[])
        .expect("statement prepares");
    assert_eq!(statement.columns.len(), 1);
    assert_eq!(statement.columns[0].name, "n");
    assert_eq!(statement.columns[0].type_oid, 23);
    let result = client
        .execute_prepared("srf_target", &[])
        .expect("prepared statement executes");
    assert_eq!(one_column(&result, 0), vec![Some("1"), Some("2")]);
    client
        .close_prepared("srf_target")
        .expect("statement closes");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn from_srf_and_constant_selects_still_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT * FROM generate_series(1, 3)");
    assert_eq!(column_names(&results[0]), vec!["generate_series"]);
    assert_eq!(
        one_column(&results[0], 0),
        vec![Some("1"), Some("2"), Some("3")]
    );

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1), (2)");
    let results = run(
        &mut client,
        "SELECT * FROM t, LATERAL generate_series(1, t.id) AS g(x) ORDER BY t.id, x",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1"), Some("1")],
            vec![Some("2"), Some("1")],
            vec![Some("2"), Some("2")],
        ]
    );

    let results = run(&mut client, "SELECT 1");
    assert_eq!(one_column(&results[0], 0), vec![Some("1")]);

    let results = run(&mut client, "SELECT current_user");
    assert_eq!(results[0].rows.len(), 1);

    let results = run(&mut client, "SELECT current_setting('work_mem')");
    assert_eq!(results[0].rows.len(), 1);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
