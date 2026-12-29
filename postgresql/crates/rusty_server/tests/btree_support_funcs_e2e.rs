//! End-to-end tests for btree sortsupport/skipsupport helper function names.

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
            "rusty_server_btree_support_{}_{}",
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

const BT_SUPPORT_FUNCS: &[&str] = &[
    "bpchar_sortsupport",
    "btboolskipsupport",
    "btbpchar_pattern_sortsupport",
    "btcharskipsupport",
    "btfloat4sortsupport",
    "btfloat8sortsupport",
    "btint2skipsupport",
    "btint2sortsupport",
    "btint4skipsupport",
    "btint4sortsupport",
    "btint8skipsupport",
    "btint8sortsupport",
    "btnamesortsupport",
    "btoidskipsupport",
    "btoidsortsupport",
    "bttext_pattern_sortsupport",
    "bttextsortsupport",
];

#[test]
fn btree_support_functions_are_registered() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for name in BT_SUPPORT_FUNCS {
        let q = format!(
            "SELECT proname, prorettype, proargtypes FROM pg_proc WHERE proname = '{}' LIMIT 1",
            name
        );
        let res = run(&mut client, &q);
        let rows = &res[0].rows;
        assert!(!rows.is_empty(), "missing pg_proc row for {name}");
        assert_eq!(text(&res[0], 0, 0).as_deref(), Some(*name));
        assert_eq!(
            text(&res[0], 0, 1).as_deref(),
            Some("2278"),
            "{name} prorettype should be void"
        );
        assert_eq!(
            text(&res[0], 0, 2).as_deref(),
            Some("2281"),
            "{name} proargtypes should be internal"
        );
    }

    handle.shutdown();
}
