//! End-to-end tests for `pg_operator` rows and the `pg_policies` view.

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
            "rusty_server_catalog_views2_{}_{}",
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
fn operator_view_is_populated_from_builtin_registry() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT count(*) FROM pg_operator");
    let operator_count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(
        operator_count > 0,
        "expected operators in pg_operator, got {operator_count}"
    );

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_operator WHERE oprname = '+'",
    );
    let plus_count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(plus_count >= 1, "expected + operator, got {plus_count}");

    let results = run(
        &mut client,
        "SELECT oprname FROM pg_operator WHERE oprname = '||' ORDER BY oprname LIMIT 1",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("||"));

    let results = run(&mut client, "SELECT count(*) FROM pg_opclass");
    let opclass_count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(
        opclass_count > 0,
        "expected opclasses in pg_opclass, got {opclass_count}"
    );

    let results = run(&mut client, "SELECT count(*) FROM pg_cast");
    let cast_count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(
        cast_count > 0,
        "expected casts in pg_cast, got {cast_count}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_policies_exposes_rls_policies() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, owner text); \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY p1 ON t FOR SELECT USING (id > 0); \
         CREATE POLICY p2 ON t AS RESTRICTIVE FOR SELECT USING (id < 100); \
         CREATE ROLE app LOGIN; \
         CREATE POLICY p3 ON t FOR INSERT TO app WITH CHECK (id > 10);",
    );

    let results = run(
        &mut client,
        "SELECT schemaname, tablename, policyname, permissive, cmd, qual, with_check \
         FROM pg_policies ORDER BY policyname",
    );
    assert_eq!(results[0].rows.len(), 3);

    let rows: Vec<(String, String, String, String, String, Option<String>, Option<String>)> = (0
        ..results[0].rows.len())
        .map(|row| {
            (
                text(&results[0], row, 0).expect("schemaname"),
                text(&results[0], row, 1).expect("tablename"),
                text(&results[0], row, 2).expect("policyname"),
                text(&results[0], row, 3).expect("permissive"),
                text(&results[0], row, 4).expect("cmd"),
                text(&results[0], row, 5),
                text(&results[0], row, 6),
            )
        })
        .collect();

    assert_eq!(rows[0].0, "public");
    assert_eq!(rows[0].1, "t");
    assert_eq!(rows[0].2, "p1");
    assert_eq!(rows[0].3, "PERMISSIVE");
    assert_eq!(rows[0].4, "SELECT");
    assert!(
        rows[0]
            .5
            .as_deref()
            .is_some_and(|qual| qual.contains("id > 0")),
        "unexpected p1 qual: {:?}",
        rows[0].5
    );
    assert_eq!(rows[0].6, None);

    assert_eq!(rows[1].2, "p2");
    assert_eq!(rows[1].3, "RESTRICTIVE");
    assert_eq!(rows[1].4, "SELECT");
    assert!(
        rows[1]
            .5
            .as_deref()
            .is_some_and(|qual| qual.contains("id < 100")),
        "unexpected p2 qual: {:?}",
        rows[1].5
    );

    assert_eq!(rows[2].2, "p3");
    assert_eq!(rows[2].3, "PERMISSIVE");
    assert_eq!(rows[2].4, "INSERT");
    assert_eq!(rows[2].5, None);
    assert!(
        rows[2]
            .6
            .as_deref()
            .is_some_and(|check| check.contains("id > 10")),
        "unexpected p3 with_check: {:?}",
        rows[2].6
    );

    let results = run(
        &mut client,
        "SELECT roles::text FROM pg_policies WHERE policyname = 'p3'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{app}"));

    let results = run(
        &mut client,
        "SELECT roles::text FROM pg_policies WHERE policyname = 'p1'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{public}"));

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_policies WHERE schemaname = 'public' AND tablename = 't'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn dropping_policy_removes_it_from_pg_policies() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int); \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY p1 ON t FOR SELECT USING (id > 0); \
         CREATE POLICY p2 ON t FOR SELECT USING (id < 100);",
    );

    let before = run(
        &mut client,
        "SELECT count(*) FROM pg_policies WHERE tablename = 't'",
    );
    assert_eq!(text(&before[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "DROP POLICY p1 ON t");

    let after = run(
        &mut client,
        "SELECT count(*) FROM pg_policies WHERE tablename = 't'",
    );
    assert_eq!(text(&after[0], 0, 0).as_deref(), Some("1"));

    let remaining = run(
        &mut client,
        "SELECT policyname FROM pg_policies WHERE tablename = 't'",
    );
    assert_eq!(remaining[0].rows.len(), 1);
    assert_eq!(text(&remaining[0], 0, 0).as_deref(), Some("p2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
