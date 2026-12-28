//! End-to-end tests for large object functions, `pg_lsn` arithmetic and
//! explicit casts to `pg_lsn`, `regclass` and range types.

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
            "rusty_server_large_object_{}_{}",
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
    text(&results[0], 0, 0)
}

#[test]
fn large_object_functions_execute_over_sql() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let created = scalar(
        &mut client,
        "SELECT lo_from_bytea(0, '\\x0102'::bytea)",
    )
    .expect("lo_from_bytea returns an oid");
    let loid: u32 = created.parse().expect("numeric oid");
    assert!(loid >= 16384, "allocated oid {loid}");

    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT encode(lo_get({loid}), 'hex')"),
        )
        .as_deref(),
        Some("0102")
    );

    let put = run(
        &mut client,
        &format!("SELECT lo_put({loid}, 0, '\\x03'::bytea)"),
    );
    assert!(text(&put[0], 0, 0).is_none());

    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT encode(lo_get({loid}), 'hex')"),
        )
        .as_deref(),
        Some("0302")
    );

    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT encode(lo_get({loid}, 1, 1), 'hex')"),
        )
        .as_deref(),
        Some("02")
    );

    assert_eq!(
        scalar(&mut client, &format!("SELECT lo_unlink({loid})")).as_deref(),
        Some("1")
    );
    let error = client
        .simple_query(&format!("SELECT lo_get({loid})"))
        .expect_err("unlinked object is gone");
    assert_eq!(error.sqlstate(), Some("42704"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_lsn_regclass_and_range_casts_in_constant_selects() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT '0/200'::pg_lsn").as_deref(),
        Some("0/200")
    );
    assert_eq!(
        scalar(&mut client, "SELECT '0/200'::pg_lsn::text").as_deref(),
        Some("0/200")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_lsn_mi('0/200'::pg_lsn, '0/100'::pg_lsn)"
        )
        .as_deref(),
        Some("256")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_lsn_pli('0/100'::pg_lsn, 16)"
        )
        .as_deref(),
        Some("0/110")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_lsn_mii('0/200'::pg_lsn, 16)"
        )
        .as_deref(),
        Some("0/1F0")
    );
    assert_eq!(
        scalar(&mut client, "SELECT '[1,3)'::int4range").as_deref(),
        Some("[1,3)")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT '[2024-01-01 00:00:00+00,2024-01-02 00:00:00+00)'::tstzrange"
        )
        .as_deref(),
        Some("[\"2024-01-01 00:00:00+00\",\"2024-01-02 00:00:00+00\")")
    );
    assert_eq!(
        scalar(&mut client, "SELECT 'pg_class'::regclass").as_deref(),
        Some("1259")
    );
    assert_eq!(
        scalar(&mut client, "SELECT '1259'::regclass").as_deref(),
        Some("1259")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn casts_work_in_selects_with_from() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT '0/200'::pg_lsn FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("0/200")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT '0/200'::pg_lsn::text FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("0/200")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_lsn_mi('0/200'::pg_lsn, '0/100'::pg_lsn) FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("256")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT '[1,3)'::int4range FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("[1,3)")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT '[2024-01-01 00:00:00+00,2024-01-02 00:00:00+00)'::tstzrange FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("[\"2024-01-01 00:00:00+00\",\"2024-01-02 00:00:00+00\")")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT 'pg_class'::regclass FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("1259")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT 'pg_class'::regclass::text FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("1259")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

