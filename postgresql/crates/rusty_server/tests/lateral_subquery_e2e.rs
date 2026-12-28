//! End-to-end tests for no-FROM subquery selects and LATERAL set-returning
//! functions in `FROM`.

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
            "rusty_server_lateral_subquery_{}_{}",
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

fn first_value(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    text(&results[0], 0, 0)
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

#[test]
fn no_from_select_with_subqueries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(2)");

    assert_eq!(
        first_value(&mut client, "SELECT (SELECT count(*) FROM t)").as_deref(),
        Some("2")
    );
    assert_eq!(
        first_value(&mut client, "SELECT (SELECT count(*) FROM t) + 1").as_deref(),
        Some("3")
    );
    assert_eq!(
        first_value(&mut client, "SELECT EXISTS (SELECT 1 FROM t)").as_deref(),
        Some("t")
    );
    assert_eq!(
        first_value(&mut client, "SELECT 1 IN (SELECT id FROM t)").as_deref(),
        Some("t")
    );
    assert_eq!(
        first_value(&mut client, "SELECT ARRAY(SELECT id FROM t)").as_deref(),
        Some("{1,2}")
    );

    let results = run(
        &mut client,
        "SET work_mem = '12MB'; SELECT (SELECT count(*) FROM t), current_user, current_setting('work_mem')",
    );
    let result = results.last().expect("SELECT result");
    assert_eq!(
        rows(result),
        vec![vec![
            Some("2".to_owned()),
            Some("postgres".to_owned()),
            Some("12288".to_owned()),
        ]]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn lateral_generate_series_in_from() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(2)");

    let results = run(
        &mut client,
        "SELECT * FROM t, LATERAL generate_series(1, t.id) AS g(x) ORDER BY t.id, x",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("1".to_owned())],
            vec![Some("2".to_owned()), Some("1".to_owned())],
            vec![Some("2".to_owned()), Some("2".to_owned())],
        ]
    );

    let results = run(
        &mut client,
        "SELECT t.id, g.x FROM t CROSS JOIN LATERAL generate_series(1, t.id) AS g(x) ORDER BY t.id, g.x",
    );
    assert_eq!(
        rows(&results[0]),
        vec![
            vec![Some("1".to_owned()), Some("1".to_owned())],
            vec![Some("2".to_owned()), Some("1".to_owned())],
            vec![Some("2".to_owned()), Some("2".to_owned())],
        ]
    );

    // A constant set-returning function in FROM still works.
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
