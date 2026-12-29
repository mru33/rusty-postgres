//! End-to-end tests for planner/support function name registration.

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
            "rusty_server_support_funcs_{}_{}",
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

const SUPPORT_FUNCS: &[&str] = &[
    "array_append_support",
    "array_prepend_support",
    "array_unnest_support",
    "elem_contained_by_range_support",
    "generate_series_int4_support",
    "generate_series_int8_support",
    "generate_series_numeric_support",
    "generate_series_timestamp_support",
    "int8inc_support",
    "interval_support",
    "network_subset_support",
    "numeric_support",
    "text_starts_with_support",
    "texticlike_support",
    "texticregexeq_support",
    "textlike_support",
    "textregexeq_support",
    "time_support",
    "timestamp_support",
    "varbit_support",
    "varchar_support",
    "window_cume_dist_support",
    "window_dense_rank_support",
    "window_ntile_support",
    "window_percent_rank_support",
    "window_rank_support",
    "window_row_number_support",
];

#[test]
fn support_functions_are_registered_in_pg_proc() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for name in SUPPORT_FUNCS {
        let q = format!(
            "SELECT proname, prorettype, proargtypes FROM pg_proc WHERE proname = '{}' LIMIT 1",
            name
        );
        let res = run(&mut client, &q);
        let rows = &res[0].rows;
        assert!(!rows.is_empty(), "missing pg_proc row for {name}");
        assert_eq!(text(&res[0], 0, 0).as_deref(), Some(*name));
        assert_eq!(text(&res[0], 0, 1).as_deref(), Some("2281"), "{name} prorettype should be internal");
        assert_eq!(text(&res[0], 0, 2).as_deref(), Some("2281"), "{name} proargtypes should be internal");
    }

    handle.shutdown();
}
