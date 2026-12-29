//! End-to-end tests for remaining real-shaped PostgreSQL functions.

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
            "rusty_server_utility_{}_{}",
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
    let result = results.iter().find(|r| !r.rows.is_empty()).unwrap();
    text(result, 0, 0)
}

fn column(client: &mut Client, sql: &str) -> Vec<String> {
    let results = run(client, sql);
    if results.is_empty() {
        return Vec::new();
    }
    (0..results[0].rows.len())
        .map(|row| text(&results[0], row, 0).unwrap_or_default())
        .collect()
}

#[test]
fn remaining_real_funcs_exist_and_return_real_shapes() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // pg_stop_making_pinned_objects(): void, safe no-op.
    let stop = scalar(&mut client, "SELECT pg_stop_making_pinned_objects() IS NULL");
    assert_eq!(stop.as_deref(), Some("t"));

    // pg_sync_replication_slots(): void, safe no-op.
    let sync = scalar(&mut client, "SELECT pg_sync_replication_slots() IS NULL");
    assert_eq!(sync.as_deref(), Some("t"));

    // pg_get_statisticsobjdef_columns(oid): NULL when object missing.
    let cols = scalar(&mut client, "SELECT pg_get_statisticsobjdef_columns(0::oid) IS NULL");
    assert_eq!(cols.as_deref(), Some("t"));

    // pg_get_statisticsobjdef_expressions(oid): NULL when object missing.
    let exprs = scalar(&mut client, "SELECT pg_get_statisticsobjdef_expressions(0::oid) IS NULL");
    assert_eq!(exprs.as_deref(), Some("t"));

    // Set-returning introspection functions: empty result sets (real-shaped).
    for name in [
        "pg_get_wal_resource_managers",
        "pg_get_loaded_modules",
        "pg_get_aios",
        "pg_get_backend_memory_contexts",
        "pg_get_shmem_allocations",
        "pg_get_shmem_allocations_numa",
    ] {
        let rows = column(&mut client, &format!("SELECT * FROM {name}()"));
        assert!(rows.is_empty(), "{name} should return empty set, got {rows:?}");

        // Also present in pg_proc.
        let n = scalar(
            &mut client,
            &format!("SELECT count(*)::text FROM pg_proc WHERE proname = '{name}'"),
        )
        .unwrap();
        assert_eq!(n, "1", "{name} missing from pg_proc");
    }

    // Sanity: previously-added targets still present.
    let multixact = scalar(
        &mut client,
        "SELECT count(*)::text FROM pg_proc WHERE proname = 'pg_get_multixact_members'",
    )
    .unwrap();
    assert_eq!(multixact, "1");

    let snapshot = scalar(&mut client, "SELECT pg_log_standby_snapshot()").unwrap();
    assert!(snapshot.contains('/'), "lsn: {snapshot}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
