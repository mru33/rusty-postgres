//! End-to-end tests for `pg_class.relpages` and `pg_class.reltuples`.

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
            "rusty_server_pgclass_stats_{}_{}",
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

fn insert_rows(client: &mut Client, table: &str, start: i32, end: i32) {
    let values: Vec<String> = (start..end).map(|id| format!("({id})")).collect();
    run(
        client,
        &format!("INSERT INTO {table} VALUES {}", values.join(", ")),
    );
}

#[test]
fn analyze_populates_pg_class_stats_and_persists() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // New tables report PostgreSQL's "never analyzed" defaults.
    run(&mut client, "CREATE TABLE t (id int)");
    let results = run(
        &mut client,
        "SELECT relpages, reltuples FROM pg_class WHERE relname = 't'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("-1"));

    insert_rows(&mut client, "t", 1, 101);
    run(&mut client, "ANALYZE t");
    let results = run(
        &mut client,
        "SELECT relpages, reltuples FROM pg_class WHERE relname = 't'",
    );
    assert_eq!(results[0].rows.len(), 1);
    let pages = text(&results[0], 0, 0)
        .expect("relpages is not null")
        .parse::<i64>()
        .expect("relpages is an integer");
    assert!(pages >= 1, "relpages should be at least 1, got {pages}");
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("100"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    // The analyzed values survive a server restart.
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(
        &mut client,
        "SELECT relpages, reltuples FROM pg_class WHERE relname = 't'",
    );
    assert_eq!(results[0].rows.len(), 1);
    let expected_pages = pages.to_string();
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some(expected_pages.as_str()));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("100"));

    // VACUUM ANALYZE refreshes the statistics after more rows arrive.
    insert_rows(&mut client, "t", 101, 151);
    run(&mut client, "VACUUM ANALYZE t");
    let results = run(
        &mut client,
        "SELECT relpages, reltuples FROM pg_class WHERE relname = 't'",
    );
    assert_eq!(results[0].rows.len(), 1);
    let refreshed_pages = text(&results[0], 0, 0)
        .expect("relpages is not null")
        .parse::<i64>()
        .expect("relpages is an integer");
    assert!(
        refreshed_pages >= pages,
        "relpages should not shrink, got {refreshed_pages}"
    );
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("150"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_class_stats_are_queryable_through_joins_and_select_star() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE joined (id int, label text)");
    insert_rows(&mut client, "joined", 1, 41);
    run(&mut client, "ANALYZE joined");

    let results = run(
        &mut client,
        "SELECT relname, relpages, reltuples FROM pg_class WHERE relname = 'joined'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("joined"));
    let pages = text(&results[0], 0, 1)
        .expect("relpages is not null")
        .parse::<i64>()
        .expect("relpages is an integer");
    assert!(pages >= 1, "relpages should be at least 1, got {pages}");
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("40"));

    // Joining pg_class with another catalog still exposes the new columns.
    let results = run(
        &mut client,
        "SELECT c.relname, c.relpages, c.reltuples FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname = 'joined' AND n.nspname = 'public'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("joined"));
    let expected_pages = pages.to_string();
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some(expected_pages.as_str()));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("40"));

    // The wider pg_class row can still be selected in full.
    let results = run(&mut client, "SELECT * FROM pg_class LIMIT 1");
    assert_eq!(results[0].rows.len(), 1);
    assert!(results[0].columns.iter().any(|column| column.name == "relpages"));
    assert!(results[0].columns.iter().any(|column| column.name == "reltuples"));
    assert_eq!(results[0].rows[0].len(), results[0].columns.len());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
