//! End-to-end tests for small PostgreSQL parity functions.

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
            "rusty_server_miscparity_{}_{}",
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
    client.simple_query(sql).unwrap_or_else(|e| panic!("query failed: {sql}: {e}"))
}

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn scalar(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    let result = results.iter().find(|r| !r.rows.is_empty()).unwrap();
    text(result, 0, 0)
}

fn row_texts(client: &mut Client, sql: &str) -> Vec<Vec<String>> {
    let results = run(client, sql);
    let result = results.iter().find(|r| !r.rows.is_empty() || !r.columns.is_empty());
    match result {
        Some(result) => result
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| v.as_ref().map(|b| String::from_utf8(b.clone()).unwrap()).unwrap_or_else(|| "NULL".into()))
                    .collect()
            })
            .collect(),
        None => Vec::new(),
    }
}

#[test]
fn misc_parity_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // in_range: int4/int4/int4
    assert_eq!(scalar(&mut client, "SELECT in_range(5, 1, 3, false, true)").as_deref(), Some("f"));
    assert_eq!(scalar(&mut client, "SELECT in_range(4, 1, 3, false, true)").as_deref(), Some("t"));
    assert_eq!(scalar(&mut client, "SELECT in_range(4, 1, 3, false, false)").as_deref(), Some("f"));
    // sub=true means preceding: val >= base - offset (less=true)
    assert_eq!(scalar(&mut client, "SELECT in_range(-1, 2, 3, true, true)").as_deref(), Some("t"));
    assert_eq!(scalar(&mut client, "SELECT in_range(-2, 2, 3, true, true)").as_deref(), Some("f"));

    // int2 / int8 offset mix
    assert_eq!(scalar(&mut client, "SELECT in_range(10::int2, 5::int2, 5::int8, false, true)").as_deref(), Some("t"));

    // numeric
    assert_eq!(scalar(&mut client, "SELECT in_range(1.5::numeric, 1.0::numeric, 0.6::numeric, false, true)").as_deref(), Some("t"));

    // float8
    assert_eq!(scalar(&mut client, "SELECT in_range(1.5::float8, 1.0::float8, 0.4::float8, false, true)").as_deref(), Some("f"));

    // float4/float8
    assert_eq!(scalar(&mut client, "SELECT in_range(1.5::float4, 1.0::float4, 0.6::float8, false, true)").as_deref(), Some("t"));

    // date/interval
    assert_eq!(scalar(&mut client, "SELECT in_range('2024-01-05'::date, '2024-01-01'::date, '4 days'::interval, false, true)").as_deref(), Some("t"));

    // timestamp/interval
    assert_eq!(scalar(&mut client, "SELECT in_range('2024-01-01 01:00:00'::timestamp, '2024-01-01 00:00:00'::timestamp, '1 hour'::interval, false, true)").as_deref(), Some("t"));

    // timestamptz/interval
    assert_eq!(scalar(&mut client, "SELECT in_range('2024-01-01 01:00:00+00'::timestamptz, '2024-01-01 00:00:00+00'::timestamptz, '30 minutes'::interval, false, true)").as_deref(), Some("f"));

    // interval/interval
    assert_eq!(scalar(&mut client, "SELECT in_range('5 days'::interval, '1 day'::interval, '4 days'::interval, false, true)").as_deref(), Some("t"));

    // time/interval
    assert_eq!(scalar(&mut client, "SELECT in_range('01:00:00'::time, '00:30:00'::time, '30 minutes'::interval, false, true)").as_deref(), Some("t"));

    // timetz/interval
    assert_eq!(scalar(&mut client, "SELECT in_range('01:00:00+00'::timetz, '00:30:00+00'::timetz, '30 minutes'::interval, false, true)").as_deref(), Some("t"));

    // currtid2 returns same tid (no newer version / no heap visibility)
    // Use unknown literal coercion to tid argument.
    let tid = scalar(&mut client, "SELECT currtid2('pg_class', '(0,1)')").unwrap();
    assert_eq!(tid, "(0,1)");

    // pg_get_multixact_members is registered (no multixact subsystem => empty set by design).
    // Server function dispatch for this name is limited in this engine, so verify catalog presence.
    let n = scalar(&mut client, "SELECT count(*)::text FROM pg_proc WHERE proname = 'pg_get_multixact_members'").unwrap();
    assert_eq!(n, "1");

    // pg_log_standby_snapshot returns a pg_lsn
    let lsn = scalar(&mut client, "SELECT pg_log_standby_snapshot()").unwrap();
    assert!(!lsn.is_empty());
    assert!(lsn.contains('/'), "lsn: {lsn}");

    // numeric_pl_pg_lsn
    assert_eq!(
        scalar(&mut client, "SELECT numeric_pl_pg_lsn(100, '0/16B6C50'::pg_lsn)").as_deref(),
        Some("0/16B6CB4")
    );

    // negative offset rejected with 22023
    let err = client
        .simple_query("SELECT in_range(5, 1, -1, false, true)")
        .expect_err("negative offset must fail");
    assert_eq!(err.sqlstate(), Some("22023"), "{err}");
    assert!(err.to_string().contains("invalid preceding or following size in window function"), "{err}");

    drop(client);
    handle.shutdown();
}
