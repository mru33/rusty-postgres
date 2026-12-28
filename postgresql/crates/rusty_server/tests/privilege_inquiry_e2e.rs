//! End-to-end tests for `has_*_privilege` catalog-backed inquiry functions.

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
            "rusty_server_privilege_inquiry_{}_{}",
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

fn assert_query_error(client: &mut Client, sql: &str, code: &str, message: &str) {
    let error = client
        .simple_query(sql)
        .expect_err("statement must be rejected");
    assert_eq!(error.sqlstate(), Some(code), "{sql}: {error}");
    assert!(
        error.to_string().contains(message),
        "{sql}: unexpected error: {error}"
    );
}

#[test]
fn table_privilege_inquiry_follows_role_and_grants() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int); \
         CREATE ROLE app LOGIN; \
         CREATE ROLE app2 LOGIN;",
    );

    assert_eq!(
        scalar(&mut client, "SELECT has_table_privilege('t', 'SELECT')").as_deref(),
        Some("t")
    );

    run(&mut client, "SET ROLE app");
    assert_eq!(
        scalar(&mut client, "SELECT has_table_privilege('t', 'SELECT')").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_table_privilege('postgres', 't', 'SELECT')"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_table_privilege('app', 't', 'SELECT')"
        )
        .as_deref(),
        Some("f")
    );
    run(&mut client, "RESET ROLE");

    run(&mut client, "GRANT SELECT ON t TO app; SET ROLE app");
    assert_eq!(
        scalar(&mut client, "SELECT has_table_privilege('t', 'SELECT')").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT has_table_privilege('t', 'INSERT')").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_table_privilege('t', 'SELECT, INSERT')"
        )
        .as_deref(),
        Some("f")
    );

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT INSERT ON t TO app");
    run(&mut client, "SET ROLE app");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_table_privilege('t', 'SELECT, INSERT')"
        )
        .as_deref(),
        Some("t")
    );
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn column_and_any_column_privileges_are_reported() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE tc (id int, secret text); \
         CREATE ROLE app2 LOGIN; \
         GRANT SELECT (id) ON tc TO app2; \
         SET ROLE app2;",
    );

    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_column_privilege('tc', 'id', 'SELECT')"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_column_privilege('tc', 'secret', 'SELECT')"
        )
        .as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT has_table_privilege('tc', 'SELECT')").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_any_column_privilege('tc', 'SELECT')"
        )
        .as_deref(),
        Some("t")
    );
    assert_query_error(
        &mut client,
        "SELECT has_column_privilege('tc', 'nosuch', 'SELECT')",
        "42703",
        "column \"nosuch\" of relation \"tc\" does not exist",
    );
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn schema_privileges_are_reported() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SCHEMA s1; \
         CREATE ROLE app2 LOGIN; \
         GRANT USAGE ON SCHEMA s1 TO app2; \
         SET ROLE app2;",
    );

    assert_eq!(
        scalar(&mut client, "SELECT has_schema_privilege('s1', 'USAGE')").as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(&mut client, "SELECT has_schema_privilege('s1', 'CREATE')").as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(&mut client, "SELECT has_schema_privilege('public', 'USAGE')").as_deref(),
        Some("t")
    );
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn function_execute_privileges_are_reported() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE FUNCTION f1(a int) RETURNS int LANGUAGE sql AS 'SELECT a + 1'; \
         SET ROLE app;",
    );

    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_function_privilege('f1', 'EXECUTE')"
        )
        .as_deref(),
        Some("t")
    );

    run(&mut client, "RESET ROLE");
    run(
        &mut client,
        "REVOKE EXECUTE ON FUNCTION f1(int) FROM PUBLIC",
    );
    run(&mut client, "SET ROLE app");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_function_privilege('f1', 'EXECUTE')"
        )
        .as_deref(),
        Some("f")
    );

    run(&mut client, "RESET ROLE");
    run(
        &mut client,
        "GRANT EXECUTE ON FUNCTION f1(int) TO app",
    );
    run(&mut client, "SET ROLE app");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_function_privilege('f1', 'EXECUTE')"
        )
        .as_deref(),
        Some("t")
    );
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn database_privileges_are_reported() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE ROLE app LOGIN;");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_database_privilege('postgres', 'postgres', 'CONNECT')"
        )
        .as_deref(),
        Some("t")
    );

    run(&mut client, "SET ROLE app");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_database_privilege('postgres', 'CONNECT')"
        )
        .as_deref(),
        Some("t")
    );
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn privilege_inquiries_report_unknown_objects_roles_and_keywords() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int); \
         CREATE ROLE app LOGIN;",
    );

    assert_query_error(
        &mut client,
        "SELECT has_database_privilege('nosuchdb', 'CONNECT')",
        "3F000",
        "database \"nosuchdb\" does not exist",
    );
    assert_query_error(
        &mut client,
        "SELECT has_table_privilege('nosuchrole', 't', 'SELECT')",
        "42704",
        "role \"nosuchrole\" does not exist",
    );
    assert_query_error(
        &mut client,
        "SELECT has_table_privilege('t', 'BOGUS')",
        "22023",
        "unrecognized privilege type",
    );
    assert_query_error(
        &mut client,
        "SELECT has_table_privilege('nosuchtable', 'SELECT')",
        "42P01",
        "relation \"nosuchtable\" does not exist",
    );

    assert_eq!(
        scalar(
            &mut client,
            "SELECT has_table_privilege((SELECT oid FROM pg_class WHERE relname = 't'), 'SELECT')"
        )
        .as_deref(),
        Some("t")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
