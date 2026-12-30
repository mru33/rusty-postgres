//! End-to-end tests for expression evaluation polish in SELECT.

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
            "rusty_server_expr_polish_{}_{}",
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

#[test]
fn extract_parses_fields_and_preserves_other_special_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT EXTRACT(YEAR FROM DATE '2024-03-15')"
        )
        .as_deref(),
        Some("2024")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT EXTRACT(MONTH FROM DATE '2024-03-15')"
        )
        .as_deref(),
        Some("3")
    );
    assert_eq!(
        scalar(&mut client, "SELECT EXTRACT(DAY FROM DATE '2024-03-15')").as_deref(),
        Some("15")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT EXTRACT(YEAR FROM d) FROM (VALUES (DATE '2024-03-15')) AS v(d)"
        )
        .as_deref(),
        Some("2024")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT EXTRACT(MONTH FROM d) FROM (VALUES (DATE '2024-03-15')) AS v(d)"
        )
        .as_deref(),
        Some("3")
    );

    assert_eq!(
        scalar(&mut client, "SELECT SUBSTRING('hello' FROM 2 FOR 3)").as_deref(),
        Some("ell")
    );
    assert_eq!(
        scalar(&mut client, "SELECT POSITION('b' IN 'abc')").as_deref(),
        Some("2")
    );
    assert_eq!(
        scalar(&mut client, "SELECT TRIM('  x  ')").as_deref(),
        Some("x")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT OVERLAY('abcdef' PLACING 'XX' FROM 2 FOR 3)"
        )
        .as_deref(),
        Some("aXXef")
    );

    // TRIM's SQL-standard form reorders (characters FROM string) and maps
    // the direction keyword to btrim/ltrim/rtrim.
    assert_eq!(
        scalar(&mut client, "SELECT TRIM('x' FROM 'xxaxx')").as_deref(),
        Some("a")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT TRIM(LEADING 'x' FROM 'xxaxx')"
        )
        .as_deref(),
        Some("axx")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT TRIM(TRAILING 'x' FROM 'xxaxx')"
        )
        .as_deref(),
        Some("xxa")
    );
    assert_eq!(
        scalar(&mut client, "SELECT TRIM(LEADING FROM '  x  ')").as_deref(),
        Some("x  ")
    );
    assert_eq!(
        scalar(&mut client, "SELECT TRIM('ab' FROM 'aXbYb')").as_deref(),
        Some("XbY")
    );

    // A negative OVERLAY length shifts the suffix start instead of erroring.
    assert_eq!(
        scalar(
            &mut client,
            "SELECT OVERLAY('hello' PLACING 'x' FROM 2 FOR -1)"
        )
        .as_deref(),
        Some("hxhello")
    );
    let overlay_start_error = client
        .simple_query("SELECT OVERLAY('hello' PLACING 'x' FROM 0 FOR 3)")
        .expect_err("non-positive overlay start is rejected");
    assert_eq!(overlay_start_error.sqlstate(), Some("22011"));
    let overlay_overflow_error = client
        .simple_query(
            "SELECT OVERLAY('abcdef' PLACING 'X' FROM 2147483647 FOR 1)",
        )
        .expect_err("overlay start plus length overflow is rejected");
    assert_eq!(overlay_overflow_error.sqlstate(), Some("22003"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn numeric_division_and_modulo_match_engine_path() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for expression in ["10::numeric / 3", "10::numeric % 3"] {
        let constant = scalar(&mut client, &format!("SELECT {expression}"));
        let engine = scalar(
            &mut client,
            &format!("SELECT {expression} FROM (VALUES (1)) AS v(x)"),
        );
        assert!(constant.is_some(), "{expression} returned NULL");
        assert_eq!(constant, engine, "{expression} differs between paths");
    }
    assert_eq!(
        scalar(&mut client, "SELECT 10::numeric / 3").as_deref(),
        Some("3.3333333333333333")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 10::numeric % 3").as_deref(),
        Some("1")
    );

    assert_eq!(scalar(&mut client, "SELECT 10 / 3").as_deref(), Some("3"));
    assert_eq!(
        scalar(&mut client, "SELECT 10::float8 / 4").as_deref(),
        Some("2.5")
    );

    let error = client
        .simple_query("SELECT 10::numeric / 0")
        .expect_err("division by zero");
    assert_eq!(error.sqlstate(), Some("22012"));
    let error = client
        .simple_query("SELECT 10::numeric % 0")
        .expect_err("modulo by zero");
    assert_eq!(error.sqlstate(), Some("22012"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn date_arithmetic_works_in_both_paths() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for (sql, expected) in [
        ("SELECT DATE '2024-01-01' + 1", "2024-01-02"),
        ("SELECT 1 + DATE '2024-01-01'", "2024-01-02"),
        ("SELECT DATE '2024-01-02' - 1", "2024-01-01"),
        ("SELECT DATE '2024-01-03' - DATE '2024-01-01'", "2"),
    ] {
        assert_eq!(scalar(&mut client, sql).as_deref(), Some(expected), "{sql}");
        let engine_sql = format!("{sql} FROM (VALUES (1)) AS v(x)");
        assert_eq!(
            scalar(&mut client, &engine_sql).as_deref(),
            Some(expected),
            "{engine_sql}"
        );
    }

    let constant = scalar(&mut client, "SELECT current_date + 1");
    let engine = scalar(
        &mut client,
        "SELECT current_date + 1 FROM (VALUES (1)) AS v(x)",
    );
    assert!(constant.is_some());
    assert_eq!(constant, engine);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn date_and_timestamp_casts_work_in_both_paths() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for (sql, expected) in [
        (
            "SELECT DATE '2024-01-02'::timestamp",
            "2024-01-02 00:00:00",
        ),
        (
            "SELECT DATE '2024-01-02'::timestamptz",
            "2024-01-02 00:00:00+00",
        ),
        (
            "SELECT TIMESTAMP '2024-01-02 03:04:05'::date",
            "2024-01-02",
        ),
        (
            "SELECT TIMESTAMP '2024-01-02 03:04:05'::time",
            "03:04:05",
        ),
        (
            "SELECT TIMESTAMPTZ '2024-01-02 03:04:05+00'::timestamp",
            "2024-01-02 03:04:05",
        ),
        (
            "SELECT TIMESTAMPTZ '2024-01-02 03:04:05+00'::date",
            "2024-01-02",
        ),
        (
            "SELECT TIMESTAMPTZ '2024-01-02 03:04:05+00'::time",
            "03:04:05",
        ),
    ] {
        assert_eq!(scalar(&mut client, sql).as_deref(), Some(expected), "{sql}");
        let engine_sql = format!("{sql} FROM (VALUES (1)) AS v(x)");
        assert_eq!(
            scalar(&mut client, &engine_sql).as_deref(),
            Some(expected),
            "{engine_sql}"
        );
    }

    for sql in [
        "SELECT now()::date",
        "SELECT now()::timestamp",
        "SELECT now()::time",
    ] {
        let value = scalar(&mut client, sql).expect("non-null now cast");
        assert!(!value.is_empty(), "{sql}");
        let engine_sql = format!("{sql} FROM (VALUES (1)) AS v(x)");
        let engine = scalar(&mut client, &engine_sql).expect("non-null engine now cast");
        assert!(!engine.is_empty(), "{engine_sql}");
    }
    let today = scalar(&mut client, "SELECT now()::date").expect("today");
    assert_eq!(today.len(), 10, "now()::date is {today:?}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn array_subscripts_and_slices_evaluate_in_constant_select() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for (sql, expected) in [
        ("SELECT ARRAY[1,2,3][1]", Some("1")),
        ("SELECT ARRAY[1,2,3][3]", Some("3")),
        ("SELECT ARRAY[1,2,3][4]", None),
        ("SELECT ARRAY[1,2,3][0]", None),
        ("SELECT ARRAY[1,2,3][-1]", None),
        ("SELECT (ARRAY[1,2,3])[1:2]", Some("{1,2}")),
        ("SELECT ARRAY[1,2,3][2:]", Some("{2,3}")),
        ("SELECT ARRAY[1,2,3][:2]", Some("{1,2}")),
        ("SELECT ARRAY[1,2,3][2:10]", Some("{2,3}")),
        ("SELECT ARRAY[1,2,3][3:2]", Some("{}")),
        ("SELECT (ARRAY['a','b'])[2]", Some("b")),
        ("SELECT (ARRAY['a','b'])[3]", None),
    ] {
        assert_eq!(
            scalar(&mut client, sql).as_deref(),
            expected,
            "{sql}"
        );
    }

    assert_eq!(
        scalar(
            &mut client,
            "SELECT (ARRAY[1,2,3])[2] FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("2")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT (ARRAY[1,2,3])[1:2] FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("{1,2}")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn mode_within_group_parses_and_evaluates() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE mode_values (v text)");
    run(
        &mut client,
        "INSERT INTO mode_values VALUES ('a'), ('b'), ('b')",
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT mode() WITHIN GROUP (ORDER BY v) FROM mode_values"
        )
        .as_deref(),
        Some("b")
    );

    run(&mut client, "CREATE TABLE distinct_values (v text)");
    run(
        &mut client,
        "INSERT INTO distinct_values VALUES ('a'), ('b'), ('c')",
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT mode() WITHIN GROUP (ORDER BY v) FROM distinct_values"
        )
        .as_deref(),
        Some("a")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn user_defined_enum_casts_work_with_enum_helpers() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')",
    );

    let results = run(&mut client, "SELECT * FROM enum_range(NULL::mood)");
    let labels: Vec<Option<String>> = (0..results[0].rows.len())
        .map(|row| text(&results[0], row, 0))
        .collect();
    assert_eq!(
        labels,
        vec![
            Some("sad".to_owned()),
            Some("ok".to_owned()),
            Some("happy".to_owned())
        ]
    );
    let results = run(&mut client, "SELECT enum_range(NULL::mood)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{sad,ok,happy}"));
    let results = run(
        &mut client,
        "SELECT enum_first(NULL::mood), enum_last(NULL::mood)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("sad"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("happy"));
    let results = run(
        &mut client,
        "SELECT enum_first(NULL::mood), enum_last(NULL::mood) FROM (VALUES (1)) AS v(x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("sad"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("happy"));
    assert_eq!(scalar(&mut client, "SELECT NULL::mood"), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

