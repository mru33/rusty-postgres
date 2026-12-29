//! End-to-end tests for PostgreSQL record image comparison operators.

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
            "rusty_server_record_image_ops_{}_{}",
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
fn record_image_comparison_operators() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let out = run(&mut client, "SELECT ROW(1,2) *= ROW(1,2)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("t"));

    let out = run(&mut client, "SELECT ROW(1,2) *= ROW(1,3)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("f"));

    let out = run(&mut client, "SELECT ROW(1,2) *<> ROW(1,3)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("t"));

    let out = run(&mut client, "SELECT ROW(1,2) *<> ROW(1,2)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("f"));

    let out = run(&mut client, "SELECT ROW(1,2) *< ROW(1,3)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("t"));

    let out = run(&mut client, "SELECT ROW(1,3) *< ROW(1,2)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("f"));

    let out = run(&mut client, "SELECT ROW(1,3) *> ROW(1,2)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("t"));

    let out = run(&mut client, "SELECT ROW(1,2) *> ROW(1,3)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("f"));

    let out = run(&mut client, "SELECT ROW(1,2) *<= ROW(1,2)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("t"));

    let out = run(&mut client, "SELECT ROW(1,2) *<= ROW(1,3)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("t"));

    let out = run(&mut client, "SELECT ROW(1,3) *<= ROW(1,2)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("f"));

    let out = run(&mut client, "SELECT ROW(1,2) *>= ROW(1,2)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("t"));

    let out = run(&mut client, "SELECT ROW(1,3) *>= ROW(1,2)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("t"));

    let out = run(&mut client, "SELECT ROW(1,2) *>= ROW(1,3)");
    assert_eq!(text(&out[0], 0, 0).as_deref(), Some("f"));
}
