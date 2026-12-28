//! End-to-end tests for `ROLLBACK TO SAVEPOINT` undoing row changes and
//! relation-creating DDL.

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
            "rusty_server_savepoint_rollback_{}_{}",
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

fn rows(result: &QueryResult) -> Vec<(String, String)> {
    (0..result.rows.len())
        .map(|row| {
            (
                text(result, row, 0).expect("first column"),
                text(result, row, 1).expect("second column"),
            )
        })
        .collect()
}

fn check_basic_dml(method: &str) {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        &format!("CREATE TABLE t (id int, v text) USING {method}"),
    );
    run(&mut client, "CREATE INDEX t_id ON t (id)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a')");

    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO t VALUES (2, 'b')");
    run(&mut client, "SAVEPOINT sp");
    run(&mut client, "INSERT INTO t VALUES (3, 'c')");
    run(&mut client, "UPDATE t SET v = 'z' WHERE id = 1");
    run(&mut client, "DELETE FROM t WHERE id = 2");

    let inside = run(&mut client, "SELECT id, v FROM t ORDER BY id");
    assert_eq!(
        rows(&inside[0]),
        vec![
            ("1".to_owned(), "z".to_owned()),
            ("3".to_owned(), "c".to_owned()),
        ]
    );

    run(&mut client, "ROLLBACK TO sp");
    run(&mut client, "INSERT INTO t VALUES (4, 'd')");
    run(&mut client, "COMMIT");

    let after = run(&mut client, "SELECT id, v FROM t ORDER BY id");
    assert_eq!(
        rows(&after[0]),
        vec![
            ("1".to_owned(), "a".to_owned()),
            ("2".to_owned(), "b".to_owned()),
            ("4".to_owned(), "d".to_owned()),
        ]
    );
    let indexed = run(&mut client, "SELECT id, v FROM t WHERE id = 1");
    assert_eq!(
        rows(&indexed[0]),
        vec![("1".to_owned(), "a".to_owned())]
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn basic_dml_rollback_on_columnar() {
    check_basic_dml("rustycolumnar");
}

#[test]
fn basic_dml_rollback_on_heap() {
    check_basic_dml("heap");
}

#[test]
fn nested_savepoints_rollback_only_inner_and_outer_changes() {
    for method in ["rustycolumnar", "heap"] {
        let cluster = Cluster::new();
        let handle = start_server(&cluster);
        let mut client = connect(&handle);

        run(
            &mut client,
            &format!("CREATE TABLE t (id int, v text) USING {method}"),
        );
        run(&mut client, "BEGIN");
        run(&mut client, "INSERT INTO t VALUES (10, 'x')");
        run(&mut client, "SAVEPOINT a");
        run(&mut client, "INSERT INTO t VALUES (11, 'y')");
        run(&mut client, "SAVEPOINT b");
        run(&mut client, "INSERT INTO t VALUES (12, 'z')");
        run(&mut client, "ROLLBACK TO b");
        run(&mut client, "INSERT INTO t VALUES (13, 'w')");
        run(&mut client, "ROLLBACK TO a");
        run(&mut client, "INSERT INTO t VALUES (14, 'v')");
        run(&mut client, "COMMIT");

        let result = run(&mut client, "SELECT id, v FROM t ORDER BY id");
        assert_eq!(
            rows(&result[0]),
            vec![
                ("10".to_owned(), "x".to_owned()),
                ("14".to_owned(), "v".to_owned()),
            ],
            "method {method}"
        );

        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }
}

#[test]
fn rollback_to_savepoint_after_failed_statement() {
    for method in ["rustycolumnar", "heap"] {
        let cluster = Cluster::new();
        let handle = start_server(&cluster);
        let mut client = connect(&handle);

        run(
            &mut client,
            &format!("CREATE TABLE t (id int, v text) USING {method}"),
        );
        run(&mut client, "BEGIN");
        run(&mut client, "INSERT INTO t VALUES (20, 'ok')");
        run(&mut client, "SAVEPOINT s");
        let error = client
            .simple_query("INSERT INTO t VALUES (1/0, 'bad')")
            .expect_err("division by zero fails");
        assert_eq!(error.sqlstate(), Some("22012"), "method {method}");
        run(&mut client, "ROLLBACK TO s");
        run(&mut client, "INSERT INTO t VALUES (21, 'after')");
        run(&mut client, "COMMIT");

        let result = run(&mut client, "SELECT id, v FROM t ORDER BY id");
        assert_eq!(
            rows(&result[0]),
            vec![
                ("20".to_owned(), "ok".to_owned()),
                ("21".to_owned(), "after".to_owned()),
            ],
            "method {method}"
        );

        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }
}

#[test]
fn rollback_to_savepoint_drops_created_relations() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "BEGIN");
    run(&mut client, "CREATE TABLE keep (id int)");
    run(&mut client, "SAVEPOINT s");
    run(&mut client, "CREATE TABLE dropme (id int)");
    run(&mut client, "INSERT INTO dropme VALUES (1)");
    run(&mut client, "ROLLBACK TO s");
    run(&mut client, "COMMIT");

    let kept = run(&mut client, "SELECT count(*) FROM keep");
    assert_eq!(text(&kept[0], 0, 0).as_deref(), Some("0"));

    let error = client
        .simple_query("SELECT * FROM dropme")
        .expect_err("table created after the savepoint is gone");
    assert_eq!(error.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn outer_rollback_removes_row_restored_by_inner_rollback() {
    for method in ["rustycolumnar", "heap"] {
        let cluster = Cluster::new();
        let handle = start_server(&cluster);
        let mut client = connect(&handle);

        run(
            &mut client,
            &format!("CREATE TABLE t (id int, v text) USING {method}"),
        );
        run(&mut client, "BEGIN");
        run(&mut client, "SAVEPOINT a");
        run(&mut client, "INSERT INTO t VALUES (30, 'x')");
        run(&mut client, "SAVEPOINT b");
        run(&mut client, "UPDATE t SET v = 'changed' WHERE id = 30");
        run(&mut client, "UPDATE t SET v = 'changed twice' WHERE id = 30");
        run(&mut client, "DELETE FROM t WHERE id = 30");
        run(&mut client, "ROLLBACK TO b");

        let restored = run(&mut client, "SELECT id, v FROM t ORDER BY id");
        assert_eq!(
            rows(&restored[0]),
            vec![("30".to_owned(), "x".to_owned())],
            "method {method}"
        );

        run(&mut client, "ROLLBACK TO a");
        run(&mut client, "INSERT INTO t VALUES (31, 'y')");
        run(&mut client, "COMMIT");

        let result = run(&mut client, "SELECT id, v FROM t ORDER BY id");
        assert_eq!(
            rows(&result[0]),
            vec![("31".to_owned(), "y".to_owned())],
            "method {method}"
        );

        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }
}

#[test]
fn copy_from_is_rolled_back_to_savepoint() {
    for method in ["rustycolumnar", "heap"] {
        let cluster = Cluster::new();
        let handle = start_server(&cluster);
        let mut client = connect(&handle);

        run(
            &mut client,
            &format!("CREATE TABLE c (id int, v text) USING {method}"),
        );
        run(&mut client, "INSERT INTO c VALUES (1, 'a')");
        run(&mut client, "BEGIN");
        run(&mut client, "SAVEPOINT sp");
        client
            .copy_in("COPY c FROM STDIN", b"2\tb\n3\tc\n")
            .expect("copy rows in");
        run(&mut client, "ROLLBACK TO sp");
        run(&mut client, "COMMIT");

        let result = run(&mut client, "SELECT id, v FROM c ORDER BY id");
        assert_eq!(
            rows(&result[0]),
            vec![("1".to_owned(), "a".to_owned())],
            "method {method}"
        );

        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }
}
