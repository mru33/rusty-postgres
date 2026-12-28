//! End-to-end tests for built-in and user functions in `pg_proc`.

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
            "rusty_server_pg_proc_{}_{}",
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
fn builtins_are_visible_in_pg_proc() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT count(*) FROM pg_proc");
    let count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(count > 1000, "expected built-ins in pg_proc, got {count}");

    let results = run(
        &mut client,
        "SELECT proname, prorettype, proisstrict FROM pg_proc WHERE proname = 'int4pl'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("int4pl"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("23"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT pronamespace FROM pg_proc WHERE proname = 'int4pl'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("11"));

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE proname = 'abs'",
    );
    let abs_count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(abs_count >= 1);

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE proname = 'generate_series'",
    );
    let series_count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(series_count >= 1);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn user_functions_appear_and_disappear_in_pg_proc() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION my_func(a int) RETURNS int LANGUAGE sql AS 'SELECT a + 1'",
    );

    let results = run(
        &mut client,
        "SELECT proname, pronamespace FROM pg_proc WHERE proname = 'my_func'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("my_func"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("2200"));

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE proname = 'my_func'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    run(&mut client, "DROP FUNCTION my_func(int)");

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE proname = 'my_func'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn builtin_functions_cannot_be_dropped() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query("DROP FUNCTION int4pl(int4,int4)")
        .expect_err("built-in functions are not in the user catalog");
    assert_eq!(error.sqlstate(), Some("42883"));

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE proname = 'int4pl'",
    );
    let count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(count >= 1);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_proc_supports_limit_and_kinds() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT * FROM pg_proc LIMIT 1");
    assert_eq!(results[0].rows.len(), 1);

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE prokind = 'a'",
    );
    let aggregates: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(aggregates >= 1);

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE prokind = 'w'",
    );
    let windows: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(windows >= 1);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn system_views_still_work_with_pg_proc_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE items (id int)");

    let results = run(&mut client, "SELECT count(*) FROM pg_tables");
    let tables: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(tables >= 1);

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_catalog.pg_proc WHERE proname = 'int4pl'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
