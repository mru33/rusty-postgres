//! End-to-end tests for `pg_statistic` and the `pg_stats` view.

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
            "rusty_server_pg_stats_{}_{}",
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
fn pg_stats_and_pg_statistic_expose_analyze_results() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // Before ANALYZE there are no statistics.
    let results = run(&mut client, "SELECT count(*) FROM pg_statistic");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(
        &mut client,
        "INSERT INTO t VALUES (1, 'a'), (1, 'b'), (2, 'c')",
    );
    run(&mut client, "ANALYZE t");

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_stats WHERE tablename = 't'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(
        &mut client,
        "SELECT attname, null_frac, n_distinct FROM pg_stats WHERE tablename = 't' ORDER BY attname",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("id"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("0"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("v"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("0"));
    assert_eq!(text(&results[0], 1, 2).as_deref(), Some("3"));

    let results = run(
        &mut client,
        "SELECT most_common_vals, most_common_freqs FROM pg_stats WHERE tablename = 't' AND attname = 'id'",
    );
    assert_eq!(results[0].rows.len(), 1);
    let mcv_values = text(&results[0], 0, 0).expect("most_common_vals is present");
    assert!(mcv_values.contains('1'), "{mcv_values}");
    assert!(mcv_values.contains('2'), "{mcv_values}");
    assert!(
        text(&results[0], 0, 1).is_some(),
        "most_common_freqs is present"
    );

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_statistic WHERE starelid = (SELECT oid FROM pg_class WHERE relname = 't')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(
        &mut client,
        "SELECT staattnum, stakind1, stanumbers1, stavalues1, stakind2, stavalues2 FROM pg_statistic WHERE starelid = (SELECT oid FROM pg_class WHERE relname = 't') ORDER BY staattnum",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1"));
    let stavalues1 = text(&results[0], 0, 3).expect("stavalues1 is present");
    assert!(stavalues1.contains('1'), "{stavalues1}");
    assert!(stavalues1.contains('2'), "{stavalues1}");
    assert!(text(&results[0], 0, 2).is_some(), "stanumbers1 is present");
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("2"));
    assert!(
        text(&results[0], 0, 5).is_some(),
        "stavalues2 histogram bounds are present"
    );

    // Both system relations are read-only.
    let error = client
        .simple_query("INSERT INTO pg_statistic (starelid, staattnum) VALUES (1, 1)")
        .expect_err("pg_statistic is not writable");
    assert_eq!(error.sqlstate(), Some("42501"));
    let error = client
        .simple_query(
            "INSERT INTO pg_stats (schemaname, tablename, attname) VALUES ('a', 'b', 'c')",
        )
        .expect_err("pg_stats is not writable");
    assert_eq!(error.sqlstate(), Some("42501"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_table_clears_statistics() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(
        &mut client,
        "INSERT INTO t VALUES (1, 'a'), (1, 'b'), (2, 'c')",
    );
    run(&mut client, "ANALYZE t");

    let results = run(&mut client, "SELECT oid FROM pg_class WHERE relname = 't'");
    let table_oid = text(&results[0], 0, 0).expect("table oid");

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_stats WHERE tablename = 't'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "DROP TABLE t");

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_stats WHERE tablename = 't'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let results = run(
        &mut client,
        &format!("SELECT count(*) FROM pg_statistic WHERE starelid::text = '{table_oid}'"),
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn statistics_persist_across_restart() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(&mut client, "CREATE TABLE t (id int, v text)");
        run(
            &mut client,
            "INSERT INTO t VALUES (1, 'a'), (1, 'b'), (2, 'c')",
        );
        run(&mut client, "ANALYZE t");
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_stats WHERE tablename = 't'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_statistic WHERE starelid = (SELECT oid FROM pg_class WHERE relname = 't')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(
        &mut client,
        "SELECT attname, n_distinct FROM pg_stats WHERE tablename = 't' ORDER BY attname",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("id"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("v"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("3"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn truncate_clears_statistics() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(
        &mut client,
        "INSERT INTO t VALUES (1, 'a'), (1, 'b'), (2, 'c')",
    );
    run(&mut client, "ANALYZE t");

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_stats WHERE tablename = 't'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "TRUNCATE t");

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_stats WHERE tablename = 't'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_statistic WHERE starelid = (SELECT oid FROM pg_class WHERE relname = 't')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
