//! End-to-end tests for named function arguments.
//!
//! Uses the shared test cluster/connection helpers from an ordinary Rusty
//! PostgreSQL test.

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
            "rusty_server_named_arguments_{}_{}",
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
fn builtin_string_functions_accept_named_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let lpad = run(
        &mut client,
        "SELECT lpad(string => 'x', length => 3, fill => '0')",
    );
    assert_eq!(text(&lpad[0], 0, 0).as_deref(), Some("00x"));

    let mixed = run(
        &mut client,
        "SELECT lpad('x', length => 3, fill => '0')",
    );
    assert_eq!(text(&mixed[0], 0, 0).as_deref(), Some("00x"));

    let reordered = run(
        &mut client,
        "SELECT lpad(length := 3, string := 'x', fill := '0')",
    );
    assert_eq!(text(&reordered[0], 0, 0).as_deref(), Some("00x"));

    let rpad = run(
        &mut client,
        "SELECT rpad(string => 'x', length => 3, fill => '0')",
    );
    assert_eq!(text(&rpad[0], 0, 0).as_deref(), Some("x00"));

    let substr = run(
        &mut client,
        "SELECT substr(string => 'abcdef', from => 2, count => 3)",
    );
    assert_eq!(text(&substr[0], 0, 0).as_deref(), Some("bcd"));

    let substr_mixed = run(
        &mut client,
        "SELECT substr('abcdef', from => 2, count => 3)",
    );
    assert_eq!(text(&substr_mixed[0], 0, 0).as_deref(), Some("bcd"));

    let substring = run(
        &mut client,
        "SELECT substring(string => 'abcdef', from => 2, for => 3)",
    );
    assert_eq!(text(&substring[0], 0, 0).as_deref(), Some("bcd"));

    let replace = run(
        &mut client,
        "SELECT replace(string => 'abcabc', from => 'b', to => 'X')",
    );
    assert_eq!(text(&replace[0], 0, 0).as_deref(), Some("aXcaXc"));

    let split_part = run(
        &mut client,
        "SELECT split_part(string => 'a,b,c', delimiter => ',', n => 2)",
    );
    assert_eq!(text(&split_part[0], 0, 0).as_deref(), Some("b"));

    let strpos = run(
        &mut client,
        "SELECT strpos(string => 'abcdef', substring => 'cd')",
    );
    assert_eq!(text(&strpos[0], 0, 0).as_deref(), Some("3"));

    let trim = run(
        &mut client,
        "SELECT trim(string => '  x  ', characters => ' ')",
    );
    assert_eq!(text(&trim[0], 0, 0).as_deref(), Some("x"));

    let repeat = run(
        &mut client,
        "SELECT repeat(string => 'ab', number => 3)",
    );
    assert_eq!(text(&repeat[0], 0, 0).as_deref(), Some("ababab"));

    let left = run(&mut client, "SELECT left(string => 'abcdef', n => 2)");
    assert_eq!(text(&left[0], 0, 0).as_deref(), Some("ab"));

    let right = run(&mut client, "SELECT right(string => 'abcdef', n => 2)");
    assert_eq!(text(&right[0], 0, 0).as_deref(), Some("ef"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn builtin_numeric_and_datetime_functions_accept_named_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let round = run(&mut client, "SELECT round(v => 3.14159, s => 2)");
    assert_eq!(text(&round[0], 0, 0).as_deref(), Some("3.14"));

    let trunc = run(&mut client, "SELECT trunc(v => 3.149, s => 1)");
    assert_eq!(text(&trunc[0], 0, 0).as_deref(), Some("3.1"));

    let power = run(
        &mut client,
        "SELECT power(a => 2::float8, b => 3::float8)",
    );
    assert_eq!(text(&power[0], 0, 0).as_deref(), Some("8"));

    let date_part = run(
        &mut client,
        "SELECT date_part(field => 'day', source => DATE '2020-01-15')",
    );
    assert_eq!(text(&date_part[0], 0, 0).as_deref(), Some("15"));

    let days = run(&mut client, "SELECT make_interval(days => 2)");
    assert_eq!(text(&days[0], 0, 0).as_deref(), Some("2 days"));

    let hours_days = run(
        &mut client,
        "SELECT make_interval(hours => 1, days => 2)",
    );
    assert_eq!(
        text(&hours_days[0], 0, 0).as_deref(),
        Some("2 days 01:00:00")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn user_defined_functions_accept_named_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION add2(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b'",
    );

    let reversed = run(&mut client, "SELECT add2(b => 2, a => 3)");
    assert_eq!(text(&reversed[0], 0, 0).as_deref(), Some("5"));

    let ordered = run(&mut client, "SELECT add2(a => 3, b => 2)");
    assert_eq!(text(&ordered[0], 0, 0).as_deref(), Some("5"));

    let colon = run(&mut client, "SELECT add2(a := 3, b := 2)");
    assert_eq!(text(&colon[0], 0, 0).as_deref(), Some("5"));

    let mixed = run(&mut client, "SELECT add2(3, b => 2)");
    assert_eq!(text(&mixed[0], 0, 0).as_deref(), Some("5"));

    run(
        &mut client,
        "CREATE FUNCTION fdef(a int, b int DEFAULT 10) RETURNS int LANGUAGE sql AS 'SELECT a + b'",
    );

    let with_default = run(&mut client, "SELECT fdef(a => 1)");
    assert_eq!(text(&with_default[0], 0, 0).as_deref(), Some("11"));

    let both_named = run(&mut client, "SELECT fdef(b => 5, a => 1)");
    assert_eq!(text(&both_named[0], 0, 0).as_deref(), Some("6"));

    let missing_required = client
        .simple_query("SELECT fdef(b => 5)")
        .expect_err("a has no default");
    assert_eq!(missing_required.sqlstate(), Some("42883"));

    let duplicate = client
        .simple_query("SELECT add2(a => 1, a => 2)")
        .expect_err("duplicate argument name");
    assert_eq!(duplicate.sqlstate(), Some("42601"));
    assert!(
        duplicate.to_string().contains("argument name \"a\" used more than once"),
        "{duplicate}"
    );

    let unknown = client
        .simple_query("SELECT add2(c => 1, a => 2)")
        .expect_err("unknown argument name");
    assert_eq!(unknown.sqlstate(), Some("42883"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn plpgsql_functions_accept_named_arguments() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION padd(a int, b int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN a + b; END $$",
    );

    let result = run(&mut client, "SELECT padd(b => 2, a => 3)");
    assert_eq!(text(&result[0], 0, 0).as_deref(), Some("5"));

    run(
        &mut client,
        "CREATE FUNCTION pcall() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN padd(b => 2, a => 3); END $$",
    );
    let inner = run(&mut client, "SELECT pcall()");
    assert_eq!(text(&inner[0], 0, 0).as_deref(), Some("5"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn named_argument_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let unknown_builtin = client
        .simple_query("SELECT lpad(foo => 'x', length => 3)")
        .expect_err("unknown builtin argument name");
    assert_eq!(unknown_builtin.sqlstate(), Some("42883"));

    let duplicate_builtin = client
        .simple_query("SELECT lpad(string => 'x', string => 'y', length => 3)")
        .expect_err("duplicate builtin argument name");
    assert_eq!(duplicate_builtin.sqlstate(), Some("42601"));
    assert!(
        duplicate_builtin
            .to_string()
            .contains("argument name \"string\" used more than once"),
        "{duplicate_builtin}"
    );

    let positional_after_named = client
        .simple_query("SELECT lpad(string => 'x', 3)")
        .expect_err("positional argument after named argument");
    assert_eq!(positional_after_named.sqlstate(), Some("42601"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
