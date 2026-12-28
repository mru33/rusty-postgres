//! End-to-end tests for the engine plan cache across data, DDL and
//! `search_path` changes.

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
            "rusty_server_plan_cache_{}_{}",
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
fn prepared_reads_stay_correct_across_data_and_ddl_changes() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, v text); INSERT INTO t VALUES (1, 'a'), (2, 'b');",
    );

    client
        .prepare("p_select", "SELECT id, v FROM t WHERE id = $1", &[23])
        .expect("prepared statement is created");

    let result = client
        .execute_prepared("p_select", &[Some("1")])
        .expect("prepared select 1");
    assert_eq!(result.rows.len(), 1);
    assert_eq!(text(&result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&result, 0, 1).as_deref(), Some("a"));

    let result = client
        .execute_prepared("p_select", &[Some("2")])
        .expect("prepared select 2");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&result, 0, 1).as_deref(), Some("b"));

    // New rows are visible through the cached plan.
    run(&mut client, "INSERT INTO t VALUES (3, 'c')");
    let result = client
        .execute_prepared("p_select", &[Some("3")])
        .expect("prepared select 3");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&result, 0, 1).as_deref(), Some("c"));

    let result = client
        .execute_prepared("p_select", &[Some("1")])
        .expect("prepared select 1 again");
    assert_eq!(text(&result, 0, 1).as_deref(), Some("a"));

    // Schema changes invalidate cached plans.
    run(&mut client, "ALTER TABLE t ADD COLUMN w int");
    let result = client
        .execute_prepared("p_select", &[Some("2")])
        .expect("prepared select after alter");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&result, 0, 1).as_deref(), Some("b"));

    client
        .prepare("p_all", "SELECT * FROM t WHERE id = $1", &[23])
        .expect("prepared star select is created");
    let result = client
        .execute_prepared("p_all", &[Some("1")])
        .expect("prepared star select");
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].len(), 3);
    assert_eq!(text(&result, 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&result, 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&result, 0, 2), None);

    // Repeated extended-protocol queries stay correct as indexes come and go.
    let result = client
        .execute("SELECT id, v FROM t WHERE id = $1::int", &[Some("2")])
        .expect("extended select");
    assert_eq!(text(&result, 0, 1).as_deref(), Some("b"));

    run(&mut client, "CREATE INDEX t_id ON t (id)");
    let result = client
        .execute_prepared("p_select", &[Some("1")])
        .expect("prepared select with index");
    assert_eq!(text(&result, 0, 1).as_deref(), Some("a"));

    run(&mut client, "DROP INDEX t_id");
    let result = client
        .execute("SELECT id, v FROM t WHERE id = $1::int", &[Some("3")])
        .expect("extended select after drop index");
    assert_eq!(text(&result, 0, 1).as_deref(), Some("c"));

    // Dropping the table must produce 42P01 for the cached statement, not a
    // stale plan or a crash.
    run(&mut client, "DROP TABLE t");
    let error = client
        .execute_prepared("p_select", &[Some("1")])
        .expect_err("dropped table is reported");
    assert_eq!(error.sqlstate(), Some("42P01"));
    let error = client
        .execute("SELECT id, v FROM t WHERE id = $1::int", &[Some("1")])
        .expect_err("dropped table is reported");
    assert_eq!(error.sqlstate(), Some("42P01"));

    // Recreating the table with a new OID must not use the old plan.
    run(
        &mut client,
        "CREATE TABLE t (id int, v text); INSERT INTO t VALUES (7, 'z');",
    );
    let result = client
        .execute_prepared("p_select", &[Some("7")])
        .expect("prepared select after recreate");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("7"));
    assert_eq!(text(&result, 0, 1).as_deref(), Some("z"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sql_prepare_and_execute_across_data_and_ddl_changes() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, v text); INSERT INTO t VALUES (1, 'a'), (2, 'b');",
    );
    run(&mut client, "PREPARE p AS SELECT id, v FROM t WHERE id = $1");

    let results = run(&mut client, "EXECUTE p(1)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    let results = run(&mut client, "EXECUTE p(2)");
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("b"));

    run(&mut client, "INSERT INTO t VALUES (3, 'c')");
    let results = run(&mut client, "EXECUTE p(3)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("c"));

    run(&mut client, "ALTER TABLE t ADD COLUMN w int");
    let results = run(&mut client, "EXECUTE p(1)");
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));

    run(&mut client, "CREATE INDEX t_id ON t (id)");
    let results = run(&mut client, "EXECUTE p(2)");
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("b"));
    run(&mut client, "DROP INDEX t_id");

    run(&mut client, "DROP TABLE t");
    let error = client.simple_query("EXECUTE p(1)").expect_err("dropped table");
    assert_eq!(error.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn search_path_changes_select_the_right_table() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SCHEMA s1; \
         CREATE TABLE s1.t (id int, v text); \
         CREATE TABLE public.t (id int, v text); \
         INSERT INTO s1.t VALUES (1, 's1'); \
         INSERT INTO public.t VALUES (1, 'public');",
    );

    run(&mut client, "SET search_path = s1, public");
    client
        .prepare("p_path", "SELECT v FROM t", &[])
        .expect("prepared search_path query");
    let result = client.execute_prepared("p_path", &[]).expect("prepared in s1");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("s1"));

    let result = client
        .execute("SELECT v FROM t", &[])
        .expect("extended query in s1");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("s1"));

    run(&mut client, "SET search_path = public");
    let result = client
        .execute_prepared("p_path", &[])
        .expect("prepared in public");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("public"));
    let result = client
        .execute("SELECT v FROM t", &[])
        .expect("extended query in public");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("public"));

    run(&mut client, "SET search_path = s1, public");
    let result = client
        .execute_prepared("p_path", &[])
        .expect("prepared back in s1");
    assert_eq!(text(&result, 0, 0).as_deref(), Some("s1"));

    // The SQL-level PREPARE/EXECUTE path follows the current search_path too.
    run(&mut client, "PREPARE p_sql AS SELECT v FROM t");
    let results = run(&mut client, "EXECUTE p_sql");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("s1"));
    run(&mut client, "SET search_path = public");
    let results = run(&mut client, "EXECUTE p_sql");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
