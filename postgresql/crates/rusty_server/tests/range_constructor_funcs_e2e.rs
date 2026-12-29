//! End-to-end tests for range/multirange constructors, canonical/subdiff,
//! tsquery boolean function names, and selected type constructors.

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
            "rusty_server_rangefuncs_{}_{}",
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

fn err_text(client: &mut Client, sql: &str) -> String {
    match client.simple_query(sql) {
        Ok(_) => panic!("expected error for: {sql}"),
        Err(err) => err.to_string(),
    }
}

#[test]
fn range_constructors_canonical_and_subdiff() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let q = run(&mut client, "SELECT tstzrange('2001-01-01 00:00:00+00'::timestamptz, '2001-01-02 00:00:00+00'::timestamptz)::text;");
    let v = text(&q[0], 0, 0).unwrap();
    assert!(v.starts_with('[') && v.ends_with(')'));
    assert!(v.contains("2001-01-01") && v.contains("2001-01-02"));

    let q = run(&mut client, "SELECT tstzrange('2001-01-01 00:00:00+00'::timestamptz, '2001-01-02 00:00:00+00'::timestamptz, '(]')::text;");
    let v = text(&q[0], 0, 0).unwrap();
    assert!(v.starts_with('(') && v.ends_with(']'));

    let q = run(&mut client, "SELECT tstzrange(NULL::timestamptz, '2001-01-02 00:00:00+00'::timestamptz)::text;");
    let v = text(&q[0], 0, 0).unwrap();
    assert!(v.starts_with("(,") && v.contains("2001-01-02"));

    let q = run(&mut client, "SELECT tstzmultirange()::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("{}"));

    let q = run(&mut client, "SELECT tstzmultirange(tstzrange('2001-01-01 00:00:00+00'::timestamptz, '2001-01-02 00:00:00+00'::timestamptz))::text;");
    let v = text(&q[0], 0, 0).unwrap();
    assert!(v.starts_with("{[") && v.ends_with(")}"));
    assert!(v.contains("2001-01-01"));

    let q = run(&mut client, "SELECT int4range_canonical(int4range(1, 5, '(]'))::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("[2,6)"));

    let q = run(&mut client, "SELECT int8range_canonical(int8range(1, 5, '(]'))::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("[2,6)"));

    let q = run(&mut client, "SELECT daterange_canonical(daterange('2001-01-01'::date, '2001-01-05'::date, '(]'))::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("[2001-01-02,2001-01-06)"));

    let q = run(&mut client, "SELECT int4range_subdiff(5, 2);");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("3"));

    let q = run(&mut client, "SELECT int8range_subdiff(10::int8, 3::int8);");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("7"));

    let q = run(&mut client, "SELECT numrange_subdiff(5.5::numeric, 2.0::numeric);");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("3.5"));

    let q = run(&mut client, "SELECT daterange_subdiff('2001-01-10'::date, '2001-01-01'::date);");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("9"));

    let q = run(&mut client, "SELECT tsrange_subdiff('2001-01-01 00:00:10'::timestamp, '2001-01-01 00:00:00'::timestamp);");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("10"));

    let q = run(&mut client, "SELECT tstzrange_subdiff('2001-01-01 00:00:10+00'::timestamptz, '2001-01-01 00:00:00+00'::timestamptz);");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("10"));

    let msg = err_text(&mut client, "SELECT daterange_canonical(int4range(1,2));");
    assert!(msg.to_lowercase().contains("daterange") || msg.to_lowercase().contains("expected"));
}

#[test]
fn tsquery_boolean_function_names() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let q = run(&mut client, "SELECT tsquery_and('a'::tsquery, 'b'::tsquery)::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("'a' & 'b'"));

    let q = run(&mut client, "SELECT tsquery_or('a'::tsquery, 'b'::tsquery)::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("'a' | 'b'"));

    let q = run(&mut client, "SELECT tsquery_not('a'::tsquery)::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("!'a'"));

    let q = run(&mut client, "SELECT tsquery_and(tsquery_or('a'::tsquery, 'b'::tsquery), tsquery_not('c'::tsquery))::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("('a' | 'b') & !'c'"));
}

#[test]
fn type_constructor_function_names() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let q = run(&mut client, "SELECT money(123)::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("$123.00"));

    let q = run(&mut client, "SELECT money(123::int8)::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("$123.00"));

    let q = run(&mut client, "SELECT money(12.34::numeric)::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("$12.34"));

    let q = run(&mut client, "SELECT cidr('192.168.1.5/24'::inet)::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("192.168.1.0/24"));

    let q = run(&mut client, "SELECT cidr('192.168.1.0/24'::inet)::text;");
    assert_eq!(text(&q[0], 0, 0).as_deref(), Some("192.168.1.0/24"));
}
