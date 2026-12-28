//! End-to-end tests for bitwise, exponentiation, bit casts, date-only
//! timestamps, ANY/ALL arrays, ROW expressions and `age` overloads.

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
            "rusty_server_expr2_{}_{}",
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

fn scalar(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    text(&results[0], 0, 0)
}

fn assert_both(client: &mut Client, expression: &str, expected: Option<&str>) {
    let constant = format!("SELECT {expression}");
    assert_eq!(
        scalar(client, &constant).as_deref(),
        expected,
        "{constant}"
    );
    let engine = format!("SELECT {expression} FROM (VALUES (1)) AS v(x)");
    assert_eq!(scalar(client, &engine).as_deref(), expected, "{engine}");
}

#[test]
fn bitwise_integer_operators() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for (expression, expected) in [
        ("5 & 3", "1"),
        ("5 | 3", "7"),
        ("5 # 3", "6"),
        ("~5", "-6"),
        ("1 << 2", "4"),
        ("8 >> 1", "4"),
        ("5::bigint & 3::bigint", "1"),
        ("5::bigint | 3::bigint", "7"),
        ("5::bigint # 3::bigint", "6"),
        ("~(5::bigint)", "-6"),
        ("1::bigint << 2", "4"),
        ("8::bigint >> 1", "4"),
        ("5::smallint & 3::smallint", "1"),
        ("~(5::smallint)", "-6"),
    ] {
        assert_both(&mut client, expression, Some(expected));
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn exponentiation_uses_power_for_integers() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_both(&mut client, "2 ^ 3", Some("8"));
    assert_both(&mut client, "2::bigint ^ 3::bigint", Some("8"));
    assert_both(&mut client, "2.0 ^ 3.0", Some("8.0000000000000000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn bit_string_casts_to_integers() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for expression in [
        "b'101'::int",
        "'101'::bit(3)::int",
        "b'101'::bigint",
        "'101'::bit(3)::bigint",
        "b'101'::int2",
        "'101'::bit(3)::int2",
    ] {
        assert_both(&mut client, expression, Some("5"));
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn timestamp_accepts_date_only_input() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for sql in [
        "SELECT timestamp '2000-01-01'",
        "SELECT timestamp '2000-01-01' FROM (VALUES (1)) AS v(x)",
    ] {
        let value = scalar(&mut client, sql).expect("timestamp is not null");
        assert!(
            value.starts_with("2000-01-01 00:00:00"),
            "{sql}: {value:?}"
        );
    }
    for sql in [
        "SELECT timestamptz '2000-01-01'",
        "SELECT timestamptz '2000-01-01' FROM (VALUES (1)) AS v(x)",
    ] {
        let value = scalar(&mut client, sql).expect("timestamptz is not null");
        assert!(
            value.starts_with("2000-01-01 00:00:00"),
            "{sql}: {value:?}"
        );
    }
    for sql in [
        "SELECT timestamp 'not-a-date'",
        "SELECT timestamp 'not-a-date' FROM (VALUES (1)) AS v(x)",
    ] {
        let error = client
            .simple_query(sql)
            .expect_err("invalid timestamp is rejected");
        assert_eq!(error.sqlstate(), Some("22007"), "{sql}");
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn any_all_over_arrays() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for (expression, expected) in [
        ("1 = ANY(ARRAY[1,2])", Some("t")),
        ("3 = ANY(ARRAY[1,2])", Some("f")),
        ("3 = ALL(ARRAY[1,2])", Some("f")),
        ("1 = ALL(ARRAY[1,1])", Some("t")),
        ("1 = ANY(ARRAY[1, NULL])", Some("t")),
        ("3 = ANY(ARRAY[1, NULL])", None),
        ("3 = ALL(ARRAY[1, NULL])", Some("f")),
        ("1 = ALL(ARRAY[1, NULL])", None),
        ("'a' = ANY(ARRAY['a','b'])", Some("t")),
        ("'c' = ANY(ARRAY['a','b'])", Some("f")),
        ("1 < ANY(ARRAY[0,2])", Some("t")),
        ("1 < ALL(ARRAY[2,4])", Some("t")),
        ("2 <> ALL(ARRAY[1,3])", Some("t")),
    ] {
        assert_both(&mut client, expression, expected);
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn row_expressions_and_comparisons() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for expression in ["(1,2)", "ROW(1,2)"] {
        assert_both(&mut client, expression, Some("{1,2}"));
    }
    for (expression, expected) in [
        ("(1,2) < (1,3)", Some("t")),
        ("(1,2) = (1,2)", Some("t")),
        ("(1,2) = (1,3)", Some("f")),
        ("(1,3) > (1,2)", Some("t")),
        ("(1,2) <= (1,2)", Some("t")),
    ] {
        assert_both(&mut client, expression, expected);
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn age_accepts_now_and_misc_checks_still_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for expression in [
        "age(now(), timestamp '2000-01-01')",
        "age(now(), timestamptz '2000-01-01')",
        "age(now())",
    ] {
        for sql in [
            format!("SELECT {expression}"),
            format!("SELECT {expression} FROM (VALUES (1)) AS v(x)"),
        ] {
            let value = scalar(&mut client, &sql).expect("age returns an interval");
            assert!(!value.is_empty(), "{sql}: empty interval");
        }
    }

    assert_both(&mut client, "10::numeric / 3", Some("3.3333333333333333"));
    assert_both(
        &mut client,
        "extract(year from date '2024-01-01')",
        Some("2024"),
    );
    assert_both(&mut client, "ARRAY[1,2,3][1]", Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
