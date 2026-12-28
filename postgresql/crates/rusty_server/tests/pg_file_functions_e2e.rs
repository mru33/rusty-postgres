//! End-to-end tests for the server-side file functions `pg_read_file`,
//! `pg_read_binary_file` and `pg_ls_dir`.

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
            "rusty_server_file_funcs_{}_{}",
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

fn prepare_probe_files(cluster: &Cluster) {
    std::fs::write(cluster.path().join("probe.txt"), "hello world")
        .expect("write probe file");
    let directory = cluster.path().join("probe_dir");
    std::fs::create_dir_all(&directory).expect("create probe dir");
    std::fs::write(directory.join("b.txt"), "b").expect("write b.txt");
    std::fs::write(directory.join("a.txt"), "a").expect("write a.txt");
}

#[test]
fn pg_read_file_reads_text_and_ranges() {
    let cluster = Cluster::new();
    prepare_probe_files(&cluster);
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(&mut client, "SELECT pg_read_file('probe.txt')").as_deref(),
        Some("hello world")
    );
    assert_eq!(
        scalar(&mut client, "SELECT pg_read_file('probe.txt', 0, 5)").as_deref(),
        Some("hello")
    );
    assert_eq!(
        scalar(&mut client, "SELECT pg_read_file('probe.txt', 6, 5)").as_deref(),
        Some("world")
    );
    assert_eq!(
        scalar(&mut client, "SELECT pg_read_file('probe.txt', 100, 5)").as_deref(),
        Some("")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_read_file('probe.txt', 0, 5, false)"
        )
        .as_deref(),
        Some("hello")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_read_file('probe.txt', 0, 5, true)"
        )
        .as_deref(),
        Some("hello")
    );

    let error = client
        .simple_query("SELECT pg_read_file('missing.txt')")
        .expect_err("missing file is an error");
    assert_eq!(error.sqlstate(), Some("58P01"));
    assert!(error.to_string().contains("could not open file"));
    assert!(error.to_string().contains("No such file or directory"));

    assert_eq!(
        scalar(&mut client, "SELECT pg_read_file('missing.txt', 0, 1, true)"),
        None
    );
    let error = client
        .simple_query("SELECT pg_read_file('probe.txt', -1, 1)")
        .expect_err("negative offset is an error");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(error.to_string().contains("requested starting offset cannot be negative"));
    let error = client
        .simple_query("SELECT pg_read_file('probe.txt', 0, -1)")
        .expect_err("negative length is an error");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(error.to_string().contains("requested length cannot be negative"));

    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_read_file('probe.txt') FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("hello world")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_read_file('probe.txt', 0, 5) FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("hello")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_read_binary_file_reads_bytes_and_ranges() {
    let cluster = Cluster::new();
    prepare_probe_files(&cluster);
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT encode(pg_read_binary_file('probe.txt'), 'hex')"
        )
        .as_deref(),
        Some("68656c6c6f20776f726c64")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT encode(pg_read_binary_file('probe.txt', 6, 5), 'hex')"
        )
        .as_deref(),
        Some("776f726c64")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT encode(pg_read_binary_file('probe.txt', 100, 5), 'hex')"
        )
        .as_deref(),
        Some("")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_read_binary_file('missing.txt', 0, 1, true)"
        ),
        None
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT encode(pg_read_binary_file('probe.txt') , 'hex') FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("68656c6c6f20776f726c64")
    );

    let error = client
        .simple_query("SELECT pg_read_binary_file('missing.txt')")
        .expect_err("missing file is an error");
    assert_eq!(error.sqlstate(), Some("58P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_ls_dir_lists_entries_and_options() {
    let cluster = Cluster::new();
    prepare_probe_files(&cluster);
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    assert_eq!(
        scalar(
            &mut client,
            "SELECT 'a.txt' = ANY(pg_ls_dir('probe_dir'))"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT array_length(pg_ls_dir('probe_dir'), 1)"
        )
        .as_deref(),
        Some("2")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_ls_dir('probe_dir')::text"
        )
        .as_deref(),
        Some("{a.txt,b.txt}")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT '.' = ANY(pg_ls_dir('probe_dir', true, true))"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_ls_dir('probe_dir', true, true)::text"
        )
        .as_deref(),
        Some("{.,..,a.txt,b.txt}")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT array_length(pg_ls_dir('missing_dir', true, false), 1) IS NULL"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_ls_dir('missing_dir', true, false)::text"
        )
        .as_deref(),
        Some("{}")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT array_length(pg_ls_dir('probe_dir'), 1) FROM (VALUES (1)) AS v(x)"
        )
        .as_deref(),
        Some("2")
    );

    let error = client
        .simple_query("SELECT pg_ls_dir('missing_dir')")
        .expect_err("missing directory is an error");
    assert_eq!(error.sqlstate(), Some("58P01"));
    assert!(error.to_string().contains("could not open directory"));

    let error = client
        .simple_query("SELECT pg_ls_dir('probe.txt')")
        .expect_err("regular file is not a directory");
    assert_eq!(error.sqlstate(), Some("58P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
