//! End-to-end tests for the autovacuum background daemon.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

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
            "rusty_server_autovacuum_{}_{}",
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

fn start_server(cluster: &Cluster, settings: &[(&str, &str)]) -> ServerHandle {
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
    for (name, value) in settings {
        config.set(name, value).expect("setting is accepted");
    }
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

fn reltuples(client: &mut Client, table: &str) -> f64 {
    let results = run(
        client,
        &format!("SELECT reltuples FROM pg_class WHERE relname = '{table}'"),
    );
    assert_eq!(results[0].rows.len(), 1, "table row exists");
    text(&results[0], 0, 0)
        .expect("reltuples is not null")
        .parse()
        .expect("reltuples is a number")
}

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(50));
    }
}

#[test]
fn autovacuum_analyzes_modified_tables() {
    let cluster = Cluster::new();
    let handle = start_server(
        &cluster,
        &[
            ("autovacuum_naptime", "50ms"),
            ("autovacuum_analyze_threshold", "1"),
            ("autovacuum_analyze_scale_factor", "0"),
        ],
    );
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE av (id int)");
    run(
        &mut client,
        "INSERT INTO av VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10)",
    );

    assert!(
        wait_until(Duration::from_secs(5), || {
            reltuples(&mut client, "av") == 10.0
        }),
        "autovacuum updates reltuples"
    );
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_stats WHERE tablename = 'av'",
    );
    let count: i64 = text(&results[0], 0, 0)
        .expect("count present")
        .parse()
        .expect("count is a number");
    assert!(count >= 1, "autovacuum populates pg_stats");

    handle.shutdown();
    handle.wait();
}

#[test]
fn autovacuum_off_does_not_analyze() {
    let cluster = Cluster::new();
    let handle = start_server(
        &cluster,
        &[
            ("autovacuum", "off"),
            ("autovacuum_naptime", "50ms"),
            ("autovacuum_analyze_threshold", "1"),
            ("autovacuum_analyze_scale_factor", "0"),
        ],
    );
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE av (id int)");
    run(
        &mut client,
        "INSERT INTO av VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10)",
    );
    sleep(Duration::from_millis(300));
    assert_eq!(reltuples(&mut client, "av"), -1.0);

    handle.shutdown();
    handle.wait();
}

#[test]
fn autovacuum_vacuums_dead_tuples() {
    let cluster = Cluster::new();
    let handle = start_server(
        &cluster,
        &[
            ("autovacuum_naptime", "1s"),
            ("autovacuum_vacuum_threshold", "1"),
            ("autovacuum_vacuum_scale_factor", "0"),
            ("autovacuum_analyze_threshold", "1000"),
            ("autovacuum_analyze_scale_factor", "0"),
        ],
    );
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE av (id int)");
    run(
        &mut client,
        "INSERT INTO av VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10)",
    );
    run(&mut client, "DELETE FROM av");

    let results = run(
        &mut client,
        "SELECT n_dead_tup FROM pg_stat_all_tables WHERE relname = 'av'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("10"));

    assert!(
        wait_until(Duration::from_secs(5), || {
            let results = run(
                &mut client,
                "SELECT n_dead_tup FROM pg_stat_all_tables WHERE relname = 'av'",
            );
            text(&results[0], 0, 0).as_deref() == Some("0")
        }),
        "autovacuum reclaims dead tuples"
    );
    let results = run(
        &mut client,
        "SELECT n_live_tup FROM pg_stat_all_tables WHERE relname = 'av'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    handle.shutdown();
    handle.wait();
}

#[test]
fn autovacuum_gucs_have_postgresql_defaults() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster, &[]);
    let mut client = connect(&handle);

    let results = run(&mut client, "SHOW autovacuum");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("on"));
    let results = run(&mut client, "SHOW autovacuum_naptime");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("60s"));
    let results = run(&mut client, "SHOW autovacuum_vacuum_threshold");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("50"));
    let results = run(&mut client, "SHOW autovacuum_vacuum_scale_factor");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0.2"));

    handle.shutdown();
    handle.wait();
}
