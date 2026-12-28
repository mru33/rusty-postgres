//! End-to-end tests for the virtual `pg_catalog` system views.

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
            "rusty_server_system_views_{}_{}",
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
fn fresh_server_exposes_system_views() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for view in [
        "pg_tables",
        "pg_views",
        "pg_matviews",
        "pg_indexes",
        "pg_roles",
        "pg_settings",
        "pg_sequences",
        "pg_operator",
        "pg_opclass",
        "pg_cast",
    ] {
        let results = run(&mut client, &format!("SELECT count(*) FROM {view}"));
        assert!(
            text(&results[0], 0, 0).is_some(),
            "SELECT count(*) FROM {view} returns a value"
        );
    }

    let results = run(&mut client, "SELECT count(*) FROM pg_roles");
    let role_count = text(&results[0], 0, 0)
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    assert!(role_count > 0, "bootstrap roles are visible");

    let results = run(
        &mut client,
        "SELECT rolname, rolsuper, rolcanlogin, rolpassword FROM pg_roles WHERE rolname = 'postgres'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("postgres"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("********"));

    // `work_mem`'s compiled-in default is 4096 kB in this server's GUC table.
    let results = run(
        &mut client,
        "SELECT setting FROM pg_settings WHERE name = 'work_mem'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4096"));

    let results = run(&mut client, "SELECT count(*) FROM pg_settings");
    let setting_count = text(&results[0], 0, 0)
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    assert!(setting_count > 0, "settings are populated");

    // Virtual system views are protected from DDL and DML.
    let error = client
        .simple_query("DROP TABLE pg_tables")
        .expect_err("system view cannot be dropped");
    assert_eq!(error.sqlstate(), Some("42501"));
    let error = client
        .simple_query("INSERT INTO pg_tables VALUES ('a','b','c',NULL,false,false,false,false)")
        .expect_err("system view is not writable");
    assert_eq!(error.sqlstate(), Some("42501"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn system_views_reflect_ddl_objects() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE public.t1 (id int)");
    run(&mut client, "CREATE INDEX t1_id_idx ON public.t1 (id)");
    run(
        &mut client,
        "CREATE VIEW public.v1 AS SELECT id FROM public.t1",
    );
    run(
        &mut client,
        "CREATE MATERIALIZED VIEW public.mv1 AS SELECT id FROM public.t1",
    );
    run(&mut client, "CREATE SEQUENCE public.s1");

    let results = run(
        &mut client,
        "SELECT schemaname, tablename, tableowner, hasindexes FROM pg_tables WHERE tablename = 't1'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t1"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("postgres"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT schemaname, viewname, viewowner, definition FROM pg_views WHERE viewname = 'v1'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("v1"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("postgres"));
    let definition = text(&results[0], 0, 3).unwrap_or_default();
    assert!(
        definition.to_uppercase().contains("SELECT"),
        "view definition contains SELECT: {definition}"
    );

    let results = run(
        &mut client,
        "SELECT schemaname, matviewname, matviewowner, ispopulated FROM pg_matviews WHERE matviewname = 'mv1'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("mv1"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("postgres"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT schemaname, tablename, indexname, indexdef FROM pg_indexes WHERE tablename = 't1'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t1"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t1_id_idx"));
    let indexdef = text(&results[0], 0, 3).unwrap_or_default();
    assert!(
        indexdef.contains("t1_id_idx"),
        "indexdef names the index: {indexdef}"
    );
    assert!(
        indexdef.contains("t1"),
        "indexdef names the table: {indexdef}"
    );

    let results = run(
        &mut client,
        "SELECT schemaname, sequencename, start_value, increment_by, last_value FROM pg_sequences WHERE sequencename = 's1'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("s1"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 4), None);

    run(&mut client, "SET work_mem = '12MB'");
    let results = run(
        &mut client,
        "SELECT setting FROM pg_settings WHERE name = 'work_mem'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("12288"));

    let results = run(
        &mut client,
        "SELECT * FROM information_schema.tables WHERE table_name = 't1'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
