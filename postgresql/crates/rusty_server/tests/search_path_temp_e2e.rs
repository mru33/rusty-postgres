//! End-to-end tests for `search_path` resolution, temporary table `ON COMMIT`
//! actions and `regclass` casts.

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
            "rusty_server_search_path_temp_{}_{}",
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
fn search_path_controls_relation_resolution_and_creation() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SCHEMA s1");
    run(&mut client, "CREATE TABLE s1.t1 (id int)");
    run(&mut client, "INSERT INTO s1.t1 VALUES (1)");
    run(&mut client, "CREATE TABLE public.t1 (id int)");
    run(&mut client, "INSERT INTO public.t1 VALUES (2)");

    run(&mut client, "SET search_path TO s1, public");
    assert_eq!(scalar(&mut client, "SELECT id FROM t1").as_deref(), Some("1"));

    run(
        &mut client,
        "SET search_path TO s1; CREATE TABLE t2 (id int); INSERT INTO t2 VALUES (5)",
    );
    assert_eq!(
        scalar(&mut client, "SELECT id FROM s1.t2").as_deref(),
        Some("5")
    );
    assert_eq!(scalar(&mut client, "SELECT id FROM t2").as_deref(), Some("5"));
    let error = client
        .simple_query("SELECT * FROM public.t2")
        .expect_err("public.t2 does not exist");
    assert_eq!(error.sqlstate(), Some("42P01"));

    run(&mut client, "RESET search_path");
    assert_eq!(scalar(&mut client, "SELECT id FROM t1").as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn temp_table_on_commit_drop_is_dropped_at_commit() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "BEGIN");
    run(
        &mut client,
        "CREATE TEMP TABLE tt (id int) ON COMMIT DROP",
    );
    run(&mut client, "INSERT INTO tt VALUES (1)");
    assert_eq!(scalar(&mut client, "SELECT id FROM tt").as_deref(), Some("1"));
    run(&mut client, "COMMIT");

    let error = client
        .simple_query("SELECT * FROM tt")
        .expect_err("table is dropped on commit");
    assert_eq!(error.sqlstate(), Some("42P01"));
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_class WHERE relname::text = 'tt'"
        )
        .as_deref(),
        Some("0")
    );

    // Outside an explicit transaction, the implicit transaction ends right
    // after the CREATE statement, so the table is dropped immediately.
    run(
        &mut client,
        "CREATE TEMP TABLE tt_auto (id int) ON COMMIT DROP",
    );
    let error = client
        .simple_query("SELECT * FROM tt_auto")
        .expect_err("autocommit ON COMMIT DROP table is gone");
    assert_eq!(error.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn temp_table_on_commit_delete_rows_is_cleared_at_commit() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "BEGIN");
    run(
        &mut client,
        "CREATE TEMP TABLE tt2 (id int) ON COMMIT DELETE ROWS",
    );
    run(&mut client, "INSERT INTO tt2 VALUES (1)");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM tt2").as_deref(),
        Some("1")
    );
    run(&mut client, "COMMIT");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM tt2").as_deref(),
        Some("0")
    );

    // The table survives and can be used again; its rows are cleared at the
    // end of each transaction, including an autocommit INSERT.
    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO tt2 VALUES (2)");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM tt2").as_deref(),
        Some("1")
    );
    run(&mut client, "COMMIT");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM tt2").as_deref(),
        Some("0")
    );
    run(&mut client, "INSERT INTO tt2 VALUES (3)");
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM tt2").as_deref(),
        Some("0")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn temp_table_without_on_commit_persists_across_commit() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TEMP TABLE tt_keep (id int)");
    run(&mut client, "INSERT INTO tt_keep VALUES (1)");
    assert_eq!(
        scalar(&mut client, "SELECT id FROM tt_keep").as_deref(),
        Some("1")
    );

    run(&mut client, "BEGIN");
    run(&mut client, "CREATE TEMP TABLE tt_keep2 (id int)");
    run(&mut client, "INSERT INTO tt_keep2 VALUES (2)");
    run(&mut client, "COMMIT");
    assert_eq!(
        scalar(&mut client, "SELECT id FROM tt_keep2").as_deref(),
        Some("2")
    );
    assert_eq!(
        scalar(&mut client, "SELECT id FROM tt_keep").as_deref(),
        Some("1")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn temp_table_on_commit_preserve_rows_is_the_default() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "BEGIN");
    run(
        &mut client,
        "CREATE TEMP TABLE tt_preserve (id int) ON COMMIT PRESERVE ROWS",
    );
    run(&mut client, "INSERT INTO tt_preserve VALUES (1)");
    run(&mut client, "COMMIT");
    assert_eq!(
        scalar(&mut client, "SELECT id FROM tt_preserve").as_deref(),
        Some("1")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn regclass_cast_resolves_user_relations_and_reports_missing_names() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t2 (a int)");
    run(&mut client, "CREATE SCHEMA s1");
    run(&mut client, "CREATE TABLE s1.t1 (id int)");

    let t2_oid = scalar(
        &mut client,
        "SELECT oid FROM pg_class WHERE relname::text = 't2'",
    )
    .expect("t2 oid");
    let t1_oid = scalar(
        &mut client,
        "SELECT oid FROM pg_class WHERE relname::text = 't1'",
    )
    .expect("t1 oid");

    assert_eq!(scalar(&mut client, "SELECT 't2'::regclass").as_deref(), Some(t2_oid.as_str()));
    assert_eq!(
        scalar(&mut client, "SELECT 'public.t2'::regclass").as_deref(),
        Some(t2_oid.as_str())
    );
    assert_eq!(
        scalar(&mut client, "SELECT 's1.t1'::regclass").as_deref(),
        Some(t1_oid.as_str())
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'pg_class'::regclass").as_deref(),
        Some("1259")
    );

    // Unqualified regclass casts follow search_path too.
    run(&mut client, "SET search_path TO s1");
    assert_eq!(
        scalar(&mut client, "SELECT 't1'::regclass").as_deref(),
        Some(t1_oid.as_str())
    );
    let error = client
        .simple_query("SELECT 't2'::regclass")
        .expect_err("t2 is not on the search_path");
    assert_eq!(error.sqlstate(), Some("42P01"));
    run(&mut client, "RESET search_path");

    let error = client
        .simple_query("SELECT 'missing_rel'::regclass")
        .expect_err("missing relation");
    assert_eq!(error.sqlstate(), Some("42P01"));
    let error = client
        .simple_query("SELECT 'missing_rel'::regclass FROM (VALUES (1)) AS v(x)")
        .expect_err("missing relation in planned query");
    assert_eq!(error.sqlstate(), Some("42P01"));

    let size = scalar(&mut client, "SELECT pg_relation_size('t2'::regclass)")
        .expect("pg_relation_size result");
    assert!(size.parse::<i64>().expect("integer size") >= 0);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
