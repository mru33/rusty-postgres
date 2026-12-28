//! End-to-end tests for run-time parameters, `SET LOCAL`, role changes and
//! the `USING` table access method clause.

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
        let directory =
            std::env::temp_dir().join(format!("rusty_server_guc_{}_{}", std::process::id(), id));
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

fn show(client: &mut Client, name: &str) -> Option<String> {
    let results = run(client, &format!("SHOW {name}"));
    text(&results[0], 0, 0)
}

#[test]
fn set_local_is_reverted_at_transaction_end() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET application_name = 'before'");
    run(&mut client, "BEGIN");
    run(&mut client, "SET LOCAL application_name = 'inside'");
    assert_eq!(
        show(&mut client, "application_name").as_deref(),
        Some("inside")
    );
    run(&mut client, "COMMIT");
    assert_eq!(
        show(&mut client, "application_name").as_deref(),
        Some("before")
    );

    run(&mut client, "BEGIN");
    run(&mut client, "SET LOCAL application_name = 'rolled back'");
    run(&mut client, "ROLLBACK");
    assert_eq!(
        show(&mut client, "application_name").as_deref(),
        Some("before")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn set_local_outside_a_transaction_does_not_persist() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET LOCAL application_name = 'ephemeral'");
    assert_eq!(show(&mut client, "application_name").as_deref(), Some(""));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn set_role_and_session_authorization() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE ROLE app_role");
    run(&mut client, "CREATE ROLE alice");
    run(&mut client, "SET ROLE app_role");
    assert_eq!(show(&mut client, "role").as_deref(), Some("app_role"));
    run(&mut client, "SET ROLE NONE");
    assert_eq!(show(&mut client, "role").as_deref(), Some("none"));

    run(&mut client, "SET SESSION AUTHORIZATION alice");
    assert_eq!(
        show(&mut client, "session_authorization").as_deref(),
        Some("alice")
    );
    // Changing the session authorization clears the current role.
    assert_eq!(show(&mut client, "role").as_deref(), Some("none"));

    run(&mut client, "SET SESSION AUTHORIZATION DEFAULT");
    assert_eq!(
        show(&mut client, "session_authorization").as_deref(),
        Some("postgres")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn integer_parameters_accept_units() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET statement_timeout = '1s'");
    assert_eq!(
        show(&mut client, "statement_timeout").as_deref(),
        Some("1000")
    );
    run(&mut client, "SET statement_timeout = '500ms'");
    assert_eq!(
        show(&mut client, "statement_timeout").as_deref(),
        Some("500")
    );
    run(&mut client, "SET work_mem = '64MB'");
    assert_eq!(show(&mut client, "work_mem").as_deref(), Some("65536"));

    let error = client
        .simple_query("SET work_mem = '12parsecs'")
        .expect_err("bad unit");
    assert_eq!(error.sqlstate(), Some("22023"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn boolean_spellings_and_search_path() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for (written, expected) in [
        ("on", "on"),
        ("off", "off"),
        ("true", "on"),
        ("false", "off"),
        ("yes", "on"),
        ("no", "off"),
        ("1", "on"),
        ("0", "off"),
    ] {
        run(&mut client, &format!("SET enable_seqscan = {written}"));
        assert_eq!(
            show(&mut client, "enable_seqscan").as_deref(),
            Some(expected),
            "SET enable_seqscan = {written}"
        );
    }

    run(&mut client, "SET search_path = public, pg_catalog");
    assert_eq!(
        show(&mut client, "search_path").as_deref(),
        Some("public, pg_catalog")
    );

    // Dotted names are user-defined parameters.
    run(&mut client, "SET plpgsql.extra_warnings = 'all'");
    assert_eq!(
        show(&mut client, "plpgsql.extra_warnings").as_deref(),
        Some("all")
    );
    let error = client
        .simple_query("SHOW never.defined")
        .expect_err("unknown custom parameter");
    assert_eq!(error.sqlstate(), Some("42704"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn set_transaction_modes_map_to_parameters() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "BEGIN");
    run(
        &mut client,
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    );
    assert_eq!(
        show(&mut client, "transaction_isolation").as_deref(),
        Some("repeatable read")
    );
    run(&mut client, "SET TRANSACTION READ ONLY");
    assert_eq!(
        show(&mut client, "transaction_read_only").as_deref(),
        Some("on")
    );
    run(&mut client, "COMMIT");

    run(
        &mut client,
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    );
    assert_eq!(
        show(&mut client, "transaction_isolation").as_deref(),
        Some("serializable")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_table_using_selects_the_access_method() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE by_default (id int)");
    run(&mut client, "CREATE TABLE by_heap (id int) USING heap");
    run(
        &mut client,
        "CREATE TABLE by_columnar (id int) USING rustycolumnar",
    );

    let results = run(
        &mut client,
        "SELECT c.relname::text, a.amname::text FROM pg_class c JOIN pg_am a ON a.oid = c.relam \
         WHERE c.relname::text IN ('by_default', 'by_heap', 'by_columnar') ORDER BY 1",
    );
    // Ordered by relation name: by_columnar, by_default, by_heap.
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("columnar"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("columnar"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("heap"));

    let error = client
        .simple_query("CREATE TABLE bad_am (id int) USING nope")
        .expect_err("unknown access method");
    assert_eq!(error.sqlstate(), Some("42704"));

    run(&mut client, "INSERT INTO by_heap VALUES (1)");
    let results = run(&mut client, "SELECT id FROM by_heap");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_to_and_from_a_server_file() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let file = cluster.path().join("copy_data.txt");
    let file = file.to_str().expect("utf-8 path");

    run(&mut client, "CREATE TABLE copied (id int, name text)");
    run(&mut client, "INSERT INTO copied VALUES (1, 'a'), (2, 'b')");
    run(&mut client, &format!("COPY copied TO '{file}'"));
    run(&mut client, "TRUNCATE copied");
    run(&mut client, &format!("COPY copied FROM '{file}'"));
    let results = run(&mut client, "SELECT count(*) FROM copied");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let error = client
        .simple_query("COPY copied FROM '/nonexistent/rusty-copy.txt'")
        .expect_err("missing file");
    assert_eq!(error.sqlstate(), Some("58P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn grant_and_revoke_are_accepted_noops() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE shared (id int)");
    let results = run(&mut client, "GRANT ALL ON TABLE shared TO PUBLIC");
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));
    let results = run(&mut client, "REVOKE ALL ON TABLE shared FROM PUBLIC");
    assert_eq!(results[0].command_tag.as_deref(), Some("REVOKE"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
