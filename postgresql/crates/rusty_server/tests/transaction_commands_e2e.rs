//! End-to-end tests for transaction command aliases and SET TRANSACTION.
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
        let directory = std::env::temp_dir().join(format!("rusty_txn_cmd_{}_{}", std::process::id(), id));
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
fn start_transaction_alias_works() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE t (id int)");

    let results = run(&mut client, "START TRANSACTION");
    assert_eq!(results[0].command_tag.as_deref(), Some("BEGIN"));
    run(&mut client, "INSERT INTO t VALUES (1)");
    run(&mut client, "COMMIT");
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    run(&mut client, "START TRANSACTION ISOLATION LEVEL SERIALIZABLE");
    let results = run(&mut client, "SHOW transaction_isolation");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("serializable"));
    run(&mut client, "ROLLBACK");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn set_transaction_read_only_is_enforced() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (1)");

    run(&mut client, "BEGIN");
    run(&mut client, "SET TRANSACTION READ ONLY");
    let results = run(&mut client, "SHOW transaction_read_only");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("on"));
    let error = client
        .simple_query("INSERT INTO t VALUES (2)")
        .expect_err("insert must fail in read-only transaction");
    assert_eq!(error.sqlstate(), Some("25006"));
    assert!(error.to_string().contains("read-only transaction"));
    run(&mut client, "ROLLBACK");
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    run(&mut client, "BEGIN");
    run(&mut client, "SET TRANSACTION READ WRITE");
    run(&mut client, "INSERT INTO t VALUES (3)");
    run(&mut client, "COMMIT");
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "BEGIN");
    run(&mut client, "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ");
    let results = run(&mut client, "SHOW transaction_isolation");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("repeatable read"));
    run(&mut client, "ROLLBACK");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn set_role_rejects_unknown_roles() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query("SET ROLE nosuchrole")
        .expect_err("unknown role must fail");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("role \"nosuchrole\" does not exist"));

    run(&mut client, "SET ROLE postgres");
    run(&mut client, "RESET ROLE");
    run(&mut client, "SET ROLE none");
    let results = run(&mut client, "SELECT current_user");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("postgres"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
