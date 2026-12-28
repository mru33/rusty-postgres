//! End-to-end tests for session-dependent functions and GUCs in engine queries.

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
            "rusty_server_session_context_{}_{}",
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

fn first_value(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    text(&results[0], 0, 0)
}

#[test]
fn session_functions_resolve_in_engine_queries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(2)");

    for (sql, expected) in [
        ("SELECT current_user FROM t", "postgres"),
        ("SELECT session_user FROM t", "postgres"),
        ("SELECT user FROM t", "postgres"),
        ("SELECT current_role FROM t", "postgres"),
        ("SELECT current_schema FROM t", "public"),
        ("SELECT current_catalog FROM t", "postgres"),
        ("SELECT current_database FROM t", "postgres"),
    ] {
        assert_eq!(first_value(&mut client, sql).as_deref(), Some(expected), "{sql}");
    }

    // Works in WHERE clauses and subqueries too.
    let filtered = run(
        &mut client,
        "SELECT id FROM t WHERE current_user = 'postgres' ORDER BY id",
    );
    assert_eq!(filtered[0].rows.len(), 2);
    assert_eq!(text(&filtered[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&filtered[0], 1, 0).as_deref(), Some("2"));

    let subquery = run(
        &mut client,
        "SELECT (SELECT current_user FROM t LIMIT 1) FROM t LIMIT 1",
    );
    assert_eq!(text(&subquery[0], 0, 0).as_deref(), Some("postgres"));

    // The backend pid matches the constant path in the same connection.
    let pid_with_from = first_value(&mut client, "SELECT pg_backend_pid() FROM t")
        .expect("backend pid from engine query")
        .parse::<i32>()
        .expect("numeric backend pid");
    let pid_without_from = first_value(&mut client, "SELECT pg_backend_pid()")
        .expect("backend pid from constant query")
        .parse::<i32>()
        .expect("numeric backend pid");
    assert!(pid_with_from > 0);
    assert_eq!(pid_with_from, pid_without_from);

    // current_date still works with a FROM clause.
    let dates = run(&mut client, "SELECT current_date FROM t");
    assert_eq!(dates[0].rows.len(), 2);
    assert!(text(&dates[0], 0, 0).is_some());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn guc_settings_resolve_in_engine_queries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1),(2)");

    run(&mut client, "SET work_mem = '12MB'");
    assert_eq!(
        first_value(&mut client, "SELECT current_setting('work_mem') FROM t").as_deref(),
        Some("12288")
    );
    assert_eq!(
        first_value(&mut client, "SELECT current_setting('work_mem')").as_deref(),
        Some("12288")
    );

    // SET LOCAL applies inside the transaction and is restored on commit.
    run(&mut client, "BEGIN");
    run(&mut client, "SET LOCAL work_mem = '16MB'");
    assert_eq!(
        first_value(&mut client, "SELECT current_setting('work_mem') FROM t").as_deref(),
        Some("16384")
    );
    run(&mut client, "COMMIT");
    assert_eq!(
        first_value(&mut client, "SELECT current_setting('work_mem') FROM t").as_deref(),
        Some("12288")
    );

    // missing_ok returns NULL for an unknown parameter.
    let missing_ok = run(
        &mut client,
        "SELECT current_setting('no_such_param', true) FROM t",
    );
    assert_eq!(missing_ok[0].rows.len(), 2);
    assert!(text(&missing_ok[0], 0, 0).is_none());

    // Unknown parameter without missing_ok matches the constant path's SQLSTATE.
    let engine_error = client
        .simple_query("SELECT current_setting('no_such_param') FROM t")
        .expect_err("unknown parameter fails in engine query");
    let constant_error = client
        .simple_query("SELECT current_setting('no_such_param')")
        .expect_err("unknown parameter fails in constant query");
    assert_eq!(engine_error.sqlstate(), Some("42704"));
    assert_eq!(engine_error.sqlstate(), constant_error.sqlstate());

    // Combined query using all session-dependent pieces at once.
    let pid = first_value(&mut client, "SELECT pg_backend_pid() FROM t")
        .expect("backend pid");
    let combined = run(
        &mut client,
        "SELECT current_user, current_setting('work_mem'), pg_backend_pid() FROM t LIMIT 1",
    );
    assert_eq!(combined[0].rows.len(), 1);
    assert_eq!(text(&combined[0], 0, 0).as_deref(), Some("postgres"));
    assert_eq!(text(&combined[0], 0, 1).as_deref(), Some("12288"));
    assert_eq!(text(&combined[0], 0, 2), Some(pid));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
