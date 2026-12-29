//! End-to-end tests for JSON/JSONB aggregate component and subscript handler functions.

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
            "rusty_server_json_support_{}_{}",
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
fn json_agg_transition_and_final_functions_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let rows = run(&mut client, "SELECT json_agg_finalfn(json_agg_transfn(json_agg_transfn(NULL::bytea, 1), 'x'::text))::text");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("[1,\"x\"]"));

    let rows = run(&mut client, "SELECT json_agg_finalfn(json_agg_strict_transfn(json_agg_strict_transfn(NULL::bytea, NULL::int4), 2))::text");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("[2]"));

    let rows = run(&mut client, "SELECT jsonb_agg_finalfn(jsonb_agg_transfn(jsonb_agg_transfn(NULL::bytea, 1), 2))::text");
    let v = text(&rows[0], 0, 0).unwrap();
    assert!(v == "[1,2]" || v == "[1, 2]", "{v}");

    let rows = run(&mut client, "SELECT jsonb_agg_finalfn(jsonb_agg_strict_transfn(jsonb_agg_strict_transfn(NULL::bytea, NULL::int4), 3))::text");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("[3]"));

    let rows = run(&mut client, "SELECT json_agg_finalfn(NULL::bytea) IS NULL");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("t"));
}

#[test]
fn json_object_agg_transition_and_final_functions_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let rows = run(&mut client, "SELECT json_object_agg_finalfn(json_object_agg_transfn(NULL::bytea, 'a', 1))::text");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("{\"a\":1}"));

    let rows = run(&mut client, "SELECT json_object_agg_finalfn(json_object_agg_strict_transfn(json_object_agg_strict_transfn(NULL::bytea, 'a', NULL::int4), 'b', 2))::text");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("{\"b\":2}"));

    let rows = run(&mut client, "SELECT json_object_agg_finalfn(json_object_agg_unique_transfn(NULL::bytea, 'a', 1))::text");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("{\"a\":1}"));

    let rows = run(&mut client, "SELECT json_object_agg_finalfn(json_object_agg_unique_strict_transfn(json_object_agg_unique_strict_transfn(NULL::bytea, 'a', NULL::int4), 'b', 2))::text");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("{\"b\":2}"));

    let rows = run(&mut client, "SELECT jsonb_object_agg_finalfn(jsonb_object_agg_transfn(NULL::bytea, 'a', 1))::text");
    let v = text(&rows[0], 0, 0).unwrap();
    assert!(v == "{\"a\":1}" || v == "{\"a\": 1}", "{v}");

    let rows = run(&mut client, "SELECT jsonb_object_agg_finalfn(jsonb_object_agg_strict_transfn(jsonb_object_agg_strict_transfn(NULL::bytea, 'a', NULL::int4), 'b', 2))::text");
    let v = text(&rows[0], 0, 0).unwrap();
    assert!(v == "{\"b\":2}" || v == "{\"b\": 2}", "{v}");

    let rows = run(&mut client, "SELECT jsonb_object_agg_finalfn(jsonb_object_agg_unique_transfn(NULL::bytea, 'a', 1))::text");
    let v = text(&rows[0], 0, 0).unwrap();
    assert!(v == "{\"a\":1}" || v == "{\"a\": 1}", "{v}");

    let rows = run(&mut client, "SELECT jsonb_object_agg_finalfn(jsonb_object_agg_unique_strict_transfn(jsonb_object_agg_unique_strict_transfn(NULL::bytea, 'a', NULL::int4), 'b', 2))::text");
    let v = text(&rows[0], 0, 0).unwrap();
    assert!(v == "{\"b\":2}" || v == "{\"b\": 2}", "{v}");
}

#[test]
fn subscript_handler_functions_are_callable() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let rows = run(&mut client, "SELECT jsonb_subscript_handler(NULL) IS NULL");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("t"));
    let rows = run(&mut client, "SELECT array_subscript_handler(NULL) IS NULL");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("t"));
    let rows = run(&mut client, "SELECT raw_array_subscript_handler(NULL) IS NULL");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("t"));
    let rows = run(&mut client, "SELECT array_subscript_handler_support(NULL) IS NULL");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("t"));
}
