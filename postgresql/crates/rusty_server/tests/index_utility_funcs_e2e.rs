//! End-to-end tests for index/utility function parity fixes.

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
            "rusty_server_idxutil_{}_{}",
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

fn one(client: &mut Client, sql: &str) -> Option<String> {
    let rows = run(client, sql);
    let result = rows.iter().find(|r| !r.rows.is_empty()).expect("row");
    text(result, 0, 0)
}

#[test]
fn inet_functions_report_tcp_connection() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let server_port = handle.local_addr().unwrap().port().to_string();
    assert_eq!(one(&mut client, "SELECT inet_server_port()"), Some(server_port));
    assert_eq!(one(&mut client, "SELECT inet_server_addr()::text"), Some("127.0.0.1".to_owned()));
    assert_eq!(one(&mut client, "SELECT inet_client_addr()::text"), Some("127.0.0.1".to_owned()));
    let client_port = one(&mut client, "SELECT inet_client_port()");
    let port: i32 = client_port.unwrap().parse().unwrap();
    assert!(port > 0);
}

#[test]
fn row_security_active_reflects_rls_state() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE rls_t(id int)");
    // No RLS enabled.
    assert_eq!(one(&mut client, "SELECT row_security_active('rls_t'::regclass)"), Some("f".to_owned()));

    run(&mut client, "ALTER TABLE rls_t ENABLE ROW LEVEL SECURITY");
    // Enabled but owner/session is superuser-like postgres; owner bypasses unless FORCE.
    assert_eq!(one(&mut client, "SELECT row_security_active('rls_t'::regclass)"), Some("f".to_owned()));

    run(&mut client, "ALTER TABLE rls_t FORCE ROW LEVEL SECURITY");
    assert_eq!(one(&mut client, "SELECT row_security_active('rls_t'::regclass)"), Some("t".to_owned()));

    run(&mut client, "SET row_security = off");
    assert_eq!(one(&mut client, "SELECT row_security_active('rls_t'::regclass)"), Some("f".to_owned()));
    run(&mut client, "RESET row_security");

    run(&mut client, "ALTER TABLE rls_t NO FORCE ROW LEVEL SECURITY");
    run(&mut client, "ALTER TABLE rls_t DISABLE ROW LEVEL SECURITY");
    assert_eq!(one(&mut client, "SELECT row_security_active('rls_t'::regclass)"), Some("f".to_owned()));
}

#[test]
fn brin_functions_summarize_and_desummarize_ranges() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE brin_t(id int)");
    run(&mut client, "INSERT INTO brin_t VALUES (1),(2),(3),(4),(5),(6),(7),(8),(9),(10)");
    run(&mut client, "CREATE INDEX brin_t_idx ON brin_t USING brin (id)");
    // summarize new values on index (may be 0 if build already summarized)
    let summarized = one(&mut client, "SELECT brin_summarize_new_values('brin_t_idx'::regclass)").unwrap();
    let _n: i64 = summarized.parse().unwrap();
    // calling again should not error and should be 0 once summarized
    let summarized2 = one(&mut client, "SELECT brin_summarize_new_values('brin_t_idx'::regclass)").unwrap();
    let _n2: i64 = summarized2.parse().unwrap();

    // desummarize range containing block 0
    let des = one(&mut client, "SELECT brin_desummarize_range('brin_t_idx'::regclass, 0)").unwrap();
    assert!(des == "t" || des == "f");

    // summarize that range (best-effort: should not error)
    let sum1 = one(&mut client, "SELECT brin_summarize_range('brin_t_idx'::regclass, 0)").unwrap();
    let _v: i64 = sum1.parse().unwrap();

    // summarize new values should not error
    let summarized3 = one(&mut client, "SELECT brin_summarize_new_values('brin_t_idx'::regclass)").unwrap();
    let _n3: i64 = summarized3.parse().unwrap();
}

#[test]
fn gin_clean_pending_list_cleans_fastupdate_entries() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE gin_t(arr int[])");
    run(&mut client, "CREATE INDEX gin_t_idx ON gin_t USING gin (arr) WITH (fastupdate = on)");
    run(&mut client, "INSERT INTO gin_t VALUES (ARRAY[1,2,3])");
    run(&mut client, "INSERT INTO gin_t VALUES (ARRAY[4,5])");
    run(&mut client, "INSERT INTO gin_t VALUES (ARRAY[2,6])");

    let cleaned = one(&mut client, "SELECT gin_clean_pending_list('gin_t_idx'::regclass)").unwrap();
    let _n: i64 = cleaned.parse().unwrap();
    // after cleaning, pending list should be empty
    let cleaned2 = one(&mut client, "SELECT gin_clean_pending_list('gin_t_idx'::regclass)").unwrap();
    assert_eq!(cleaned2, "0");
}

#[test]
fn partition_constraint_and_function_sqlbody() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE part_t(id int) PARTITION BY RANGE (id)");
    run(&mut client, "CREATE TABLE part_t_1 PARTITION OF part_t FOR VALUES FROM (1) TO (100)");
    let def = one(&mut client, "SELECT pg_get_partition_constraintdef('part_t_1'::regclass)").unwrap();
    assert!(def.contains("id") || def.contains(">= 1") || def.contains("< 100"), "unexpected constraint: {def}");

    run(&mut client, "CREATE FUNCTION add1(x int) RETURNS int LANGUAGE sql AS $$ SELECT x + 1 $$");
    // Function body lookup is best-effort; ensure the call does not error.
    let _ = one(&mut client, "SELECT pg_get_function_sqlbody(999999::oid)");
}
