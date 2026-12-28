//! End-to-end tests for `set_config`.
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
struct Cluster { directory: PathBuf }
impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!("rusty_set_config_{}_{}", std::process::id(), id));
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
    fn path(&self) -> &Path { &self.directory }
}
impl Drop for Cluster { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.directory); } }
fn start_server(cluster: &Cluster) -> ServerHandle {
    let mut config = Config::new();
    config.set("port", "0").unwrap();
    config.set("listen_addresses", "127.0.0.1").unwrap();
    config.set("unix_socket_directories", "").unwrap();
    config.set("data_directory", cluster.path().to_str().unwrap()).unwrap();
    config.set("log_statement", "none").unwrap();
    Server::start(config).unwrap()
}
fn connect(handle: &ServerHandle) -> Client {
    let port = handle.local_addr().unwrap().port();
    let options = ClientOptions::new("postgres").with_host("127.0.0.1").with_port(port).with_database("postgres").with_sslmode(SslMode::Disable);
    Client::connect(options).unwrap()
}
fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}
fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column].as_ref().map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}
#[test]
fn set_config_updates_session_settings() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT set_config('work_mem', '8MB', false)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("8192"));
    let results = run(&mut client, "SHOW work_mem");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("8192"));
    let results = run(&mut client, "SELECT current_setting('work_mem')");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("8192"));

    let results = run(&mut client, "SELECT set_config('application_name', 'myapp', false)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("myapp"));
    let results = run(&mut client, "SHOW application_name");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("myapp"));

    let results = run(
        &mut client,
        "SELECT set_config('work_mem', '16MB', false), current_setting('work_mem')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("16384"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("16384"));

    let results = run(&mut client, "SELECT set_config(NULL, 'x', false)");
    assert_eq!(text(&results[0], 0, 0), None);
    let results = run(&mut client, "SHOW work_mem");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("16384"));

    let error = client
        .simple_query("SELECT set_config('nosuch_param', 'x', false)")
        .expect_err("unknown parameter");
    assert_eq!(error.sqlstate(), Some("42704"));
    let error = client
        .simple_query("SELECT set_config('work_mem', 'abc', false)")
        .expect_err("invalid value");
    assert_eq!(error.sqlstate(), Some("22023"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn set_config_local_applies_until_commit() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET work_mem = '8MB'");
    run(&mut client, "BEGIN");
    let results = run(&mut client, "SELECT set_config('work_mem', '16MB', true)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("16384"));
    let results = run(&mut client, "SHOW work_mem");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("16384"));
    run(&mut client, "COMMIT");
    let results = run(&mut client, "SHOW work_mem");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("8192"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
