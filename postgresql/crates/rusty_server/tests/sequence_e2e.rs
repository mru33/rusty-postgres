//! End-to-end tests for sequence functions.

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
            "rusty_server_sequence_{}_{}",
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
    assert_eq!(results.len(), 1, "one result for {sql}");
    assert_eq!(results[0].rows.len(), 1, "one row for {sql}");
    text(&results[0], 0, 0)
}

#[test]
fn nextval_currval_and_lastval() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SEQUENCE s1");

    assert_eq!(scalar(&mut client, "SELECT nextval('s1')").as_deref(), Some("1"));
    assert_eq!(scalar(&mut client, "SELECT nextval('s1')").as_deref(), Some("2"));
    assert_eq!(scalar(&mut client, "SELECT currval('s1')").as_deref(), Some("2"));
    assert_eq!(scalar(&mut client, "SELECT lastval()").as_deref(), Some("2"));

    // The regclass and oid argument forms work too.
    assert_eq!(
        scalar(&mut client, "SELECT nextval('s1'::regclass)").as_deref(),
        Some("3")
    );
    let oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname::text = 's1'",
    )
    .expect("sequence oid");
    assert_eq!(
        scalar(&mut client, &format!("SELECT nextval('{oid}')")).as_deref(),
        Some("4")
    );

    // A SELECT with FROM still evaluates the sequence function.
    assert_eq!(
        scalar(&mut client, "SELECT nextval('s1') FROM (VALUES (1)) AS v(x)").as_deref(),
        Some("5")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sequence_functions_work_through_prepared_statements() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SEQUENCE s1");
    client
        .prepare("seq_ps", "SELECT nextval('s1'::regclass)", &[])
        .expect("statement prepares");
    let result = client
        .execute_prepared("seq_ps", &[])
        .expect("prepared statement executes");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("1"));
    let result = client
        .execute_prepared("seq_ps", &[])
        .expect("prepared statement executes again");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn nextval_respects_increment_direction() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SEQUENCE s_down INCREMENT -1 MINVALUE 1 MAXVALUE 3 START 3",
    );
    assert_eq!(
        scalar(&mut client, "SELECT nextval('s_down')").as_deref(),
        Some("3")
    );
    assert_eq!(
        scalar(&mut client, "SELECT nextval('s_down')").as_deref(),
        Some("2")
    );
    assert_eq!(
        scalar(&mut client, "SELECT nextval('s_down')").as_deref(),
        Some("1")
    );
    let error = client
        .simple_query("SELECT nextval('s_down')")
        .expect_err("descending sequence is exhausted");
    assert_eq!(error.sqlstate(), Some("2200H"));
    assert!(
        error.to_string().contains("reached minimum value"),
        "{error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn nextval_reports_maximum_value_error() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SEQUENCE s2 INCREMENT 2 MINVALUE 1 MAXVALUE 5",
    );
    assert_eq!(scalar(&mut client, "SELECT nextval('s2')").as_deref(), Some("1"));
    assert_eq!(scalar(&mut client, "SELECT nextval('s2')").as_deref(), Some("3"));
    assert_eq!(scalar(&mut client, "SELECT nextval('s2')").as_deref(), Some("5"));
    let error = client
        .simple_query("SELECT nextval('s2')")
        .expect_err("sequence is exhausted");
    assert_eq!(error.sqlstate(), Some("2200H"));
    assert!(
        error.to_string().contains(
            "nextval: reached maximum value of sequence \"s2\" (5)"
        ),
        "{error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn nextval_cycles_when_configured() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SEQUENCE s3 INCREMENT 2 MINVALUE 1 MAXVALUE 5 CYCLE",
    );
    assert_eq!(scalar(&mut client, "SELECT nextval('s3')").as_deref(), Some("1"));
    assert_eq!(scalar(&mut client, "SELECT nextval('s3')").as_deref(), Some("3"));
    assert_eq!(scalar(&mut client, "SELECT nextval('s3')").as_deref(), Some("5"));
    assert_eq!(scalar(&mut client, "SELECT nextval('s3')").as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn setval_sets_value_and_called_flag() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SEQUENCE s1");
    assert_eq!(scalar(&mut client, "SELECT setval('s1', 42)").as_deref(), Some("42"));
    assert_eq!(scalar(&mut client, "SELECT nextval('s1')").as_deref(), Some("43"));
    assert_eq!(
        scalar(&mut client, "SELECT setval('s1', 100, false)").as_deref(),
        Some("100")
    );
    assert_eq!(scalar(&mut client, "SELECT nextval('s1')").as_deref(), Some("100"));
    assert_eq!(scalar(&mut client, "SELECT nextval('s1')").as_deref(), Some("101"));

    run(
        &mut client,
        "CREATE SEQUENCE bounded MINVALUE 1 MAXVALUE 5",
    );
    let error = client
        .simple_query("SELECT setval('bounded', 6)")
        .expect_err("value is out of bounds");
    assert_eq!(error.sqlstate(), Some("22003"));
    assert!(
        error.to_string().contains(
            "setval: value 6 is out of bounds for sequence \"bounded\" (1..5)"
        ),
        "{error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn currval_and_lastval_are_undefined_in_a_fresh_session() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SEQUENCE never_used");
    let error = client
        .simple_query("SELECT currval('never_used')")
        .expect_err("currval is not defined yet");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(
        error
            .to_string()
            .contains("currval of sequence \"never_used\" is not yet defined in this session"),
        "{error}"
    );

    let mut fresh = connect(&handle);
    let error = fresh
        .simple_query("SELECT lastval()")
        .expect_err("lastval is not defined yet");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(
        error.to_string().contains("lastval is not yet defined in this session"),
        "{error}"
    );

    fresh.close().expect("clean termination");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sequence_functions_report_missing_and_wrong_relations() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query("SELECT nextval('missing_seq')")
        .expect_err("sequence does not exist");
    assert_eq!(error.sqlstate(), Some("42P01"));
    assert!(
        error.to_string().contains("relation \"missing_seq\" does not exist"),
        "{error}"
    );

    run(&mut client, "CREATE TABLE not_a_seq (id int)");
    let error = client
        .simple_query("SELECT nextval('not_a_seq')")
        .expect_err("relation is not a sequence");
    assert_eq!(error.sqlstate(), Some("42809"));
    assert!(error.to_string().contains("\"not_a_seq\" is not a sequence"), "{error}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sequence_position_persists_across_restart() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(&mut client, "CREATE SEQUENCE persisted");
        assert_eq!(
            scalar(&mut client, "SELECT nextval('persisted')").as_deref(),
            Some("1")
        );
        assert_eq!(
            scalar(&mut client, "SELECT nextval('persisted')").as_deref(),
            Some("2")
        );
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    let handle = start_server(&cluster);
    // Session-local state is not persisted across server restart.
    let mut fresh = connect(&handle);
    let error = fresh
        .simple_query("SELECT lastval()")
        .expect_err("fresh session after restart");
    assert_eq!(error.sqlstate(), Some("55000"));
    fresh.close().expect("clean termination");

    let mut client = connect(&handle);
    assert_eq!(
        scalar(&mut client, "SELECT nextval('persisted')").as_deref(),
        Some("3")
    );
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn column_default_can_call_nextval() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SEQUENCE s1");
    run(
        &mut client,
        "CREATE TABLE t (id bigint DEFAULT nextval('s1'))",
    );
    run(&mut client, "INSERT INTO t DEFAULT VALUES");
    assert_eq!(scalar(&mut client, "SELECT id FROM t").as_deref(), Some("1"));
    run(&mut client, "INSERT INTO t VALUES (DEFAULT)");
    let results = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn schema_qualified_sequence_names() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SCHEMA app");
    run(&mut client, "CREATE SEQUENCE public.s4");
    assert_eq!(
        scalar(&mut client, "SELECT nextval('public.s4')").as_deref(),
        Some("1")
    );
    run(&mut client, "CREATE SEQUENCE app.s5");
    assert_eq!(
        scalar(&mut client, "SELECT nextval('app.s5')").as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT nextval('app.s5')").as_deref(),
        Some("2")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
