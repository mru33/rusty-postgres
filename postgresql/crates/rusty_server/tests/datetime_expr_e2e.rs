//! End-to-end tests for SQL datetime value expressions.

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
            "rusty_server_datetime_expr_{}_{}",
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

fn assert_date(value: &str) {
    let bytes = value.as_bytes();
    assert_eq!(bytes.len(), 10, "date {value:?} is not YYYY-MM-DD");
    assert!(
        bytes[..4].iter().all(|byte| byte.is_ascii_digit())
            && bytes[4] == b'-'
            && bytes[5..7].iter().all(|byte| byte.is_ascii_digit())
            && bytes[7] == b'-'
            && bytes[8..].iter().all(|byte| byte.is_ascii_digit()),
        "date {value:?} is not YYYY-MM-DD"
    );
}

fn assert_time(value: &str, suffix: &str) {
    assert!(
        value.contains(':'),
        "time {value:?} has no time-of-day fields"
    );
    assert!(
        value.ends_with(suffix),
        "value {value:?} does not end with {suffix:?}"
    );
}

#[test]
fn datetime_value_expressions_return_expected_types_and_values() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT CURRENT_DATE");
    assert_eq!(results[0].columns.len(), 1);
    assert_eq!(results[0].columns[0].name, "current_date");
    assert_eq!(results[0].columns[0].type_oid, 1082);
    assert_date(&text(&results[0], 0, 0).expect("CURRENT_DATE is not null"));

    let results = run(&mut client, "SELECT CURRENT_TIMESTAMP");
    assert_eq!(results[0].columns.len(), 1);
    assert_eq!(results[0].columns[0].name, "current_timestamp");
    assert_eq!(results[0].columns[0].type_oid, 1184);
    assert_time(
        &text(&results[0], 0, 0).expect("CURRENT_TIMESTAMP is not null"),
        "+00",
    );

    let results = run(&mut client, "SELECT CURRENT_TIME");
    assert_eq!(results[0].columns.len(), 1);
    assert_eq!(results[0].columns[0].name, "current_time");
    assert_eq!(results[0].columns[0].type_oid, 1266);
    assert_time(
        &text(&results[0], 0, 0).expect("CURRENT_TIME is not null"),
        "+00",
    );

    let results = run(&mut client, "SELECT LOCALTIMESTAMP");
    assert_eq!(results[0].columns.len(), 1);
    assert_eq!(results[0].columns[0].name, "localtimestamp");
    assert_eq!(results[0].columns[0].type_oid, 1114);
    assert_time(
        &text(&results[0], 0, 0).expect("LOCALTIMESTAMP is not null"),
        "",
    );

    let results = run(&mut client, "SELECT LOCALTIME");
    assert_eq!(results[0].columns.len(), 1);
    assert_eq!(results[0].columns[0].name, "localtime");
    assert_eq!(results[0].columns[0].type_oid, 1083);
    assert_time(
        &text(&results[0], 0, 0).expect("LOCALTIME is not null"),
        "",
    );

    let results = run(&mut client, "SELECT CURRENT_TIMESTAMP(3)");
    assert_eq!(results[0].columns.len(), 1);
    assert_eq!(results[0].columns[0].name, "current_timestamp");
    assert_eq!(results[0].columns[0].type_oid, 1184);
    assert_time(
        &text(&results[0], 0, 0).expect("CURRENT_TIMESTAMP(3) is not null"),
        "+00",
    );

    let results = run(&mut client, "SELECT CURRENT_TIME(3)");
    assert_eq!(results[0].columns[0].type_oid, 1266);
    assert_time(
        &text(&results[0], 0, 0).expect("CURRENT_TIME(3) is not null"),
        "+00",
    );

    let results = run(&mut client, "SELECT pg_typeof(CURRENT_DATE)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("date"));
    let results = run(&mut client, "SELECT pg_typeof(CURRENT_TIME)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("time with time zone"));
    let results = run(&mut client, "SELECT pg_typeof(CURRENT_TIMESTAMP)");
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("timestamp with time zone")
    );
    let results = run(&mut client, "SELECT pg_typeof(LOCALTIME)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("time without time zone"));
    let results = run(&mut client, "SELECT pg_typeof(LOCALTIMESTAMP)");
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("timestamp without time zone")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn datetime_value_expressions_work_in_engine_queries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE clock_rows (id int)");
    run(&mut client, "INSERT INTO clock_rows VALUES (1)");

    let results = run(
        &mut client,
        "SELECT CURRENT_DATE, CURRENT_TIME, CURRENT_TIMESTAMP, LOCALTIME, LOCALTIMESTAMP \
         FROM clock_rows",
    );
    let oids: Vec<i32> = results[0]
        .columns
        .iter()
        .map(|column| column.type_oid)
        .collect();
    assert_eq!(oids, vec![1082, 1266, 1184, 1083, 1114]);
    assert_date(&text(&results[0], 0, 0).expect("CURRENT_DATE is not null"));
    assert_time(
        &text(&results[0], 0, 1).expect("CURRENT_TIME is not null"),
        "+00",
    );
    assert_time(
        &text(&results[0], 0, 2).expect("CURRENT_TIMESTAMP is not null"),
        "+00",
    );
    assert_time(
        &text(&results[0], 0, 3).expect("LOCALTIME is not null"),
        "",
    );
    assert_time(
        &text(&results[0], 0, 4).expect("LOCALTIMESTAMP is not null"),
        "",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
