//! End-to-end tests for virtual generated columns.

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
            "rusty_server_virtual_generated_columns_{}_{}",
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
    assert_eq!(results.len(), 1, "one result for {sql}");
    assert_eq!(results[0].rows.len(), 1, "one row for {sql}");
    text(&results[0], 0, 0)
}

#[test]
fn virtual_generated_column_basic_operations() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE vg (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    run(&mut client, "INSERT INTO vg (a) VALUES (5)");

    let results = run(&mut client, "SELECT a, b FROM vg");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("10"));

    run(&mut client, "UPDATE vg SET a = 7");
    let results = run(&mut client, "SELECT a, b FROM vg");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("14"));

    let results = run(&mut client, "SELECT a FROM vg WHERE b = 14");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));

    let results = run(&mut client, "INSERT INTO vg (a) VALUES (6) RETURNING a, b");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("6"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("12"));

    let results = run(&mut client, "SELECT a, b FROM vg ORDER BY a");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("6"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("12"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("14"));

    let results = run(&mut client, "SELECT a, b FROM vg ORDER BY b");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("6"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("7"));

    // Subqueries and aggregates see computed virtual values too.
    assert_eq!(
        scalar(&mut client, "SELECT sum(b) FROM (SELECT * FROM vg) s").as_deref(),
        Some("26")
    );

    let results = run(&mut client, "UPDATE vg SET a = 8 WHERE a = 6 RETURNING a, b");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("8"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("16"));

    let results = run(&mut client, "DELETE FROM vg WHERE a = 8 RETURNING a, b");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("8"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("16"));

    run(&mut client, "INSERT INTO vg VALUES (9, DEFAULT)");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM vg WHERE a = 9").as_deref(),
        Some("18")
    );
    run(&mut client, "UPDATE vg SET b = DEFAULT WHERE a = 9");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM vg WHERE a = 9").as_deref(),
        Some("18")
    );

    run(&mut client, "CREATE VIEW vg_view AS SELECT a, b FROM vg");
    let results = run(&mut client, "SELECT a, b FROM vg_view ORDER BY a");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("14"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("9"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("18"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn virtual_generated_column_rejects_explicit_values() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE vg (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    let error = client
        .simple_query("INSERT INTO vg VALUES (1, 99)")
        .expect_err("explicit insert value is rejected");
    assert_eq!(error.sqlstate(), Some("428C9"));
    assert!(
        error
            .to_string()
            .contains("cannot insert a non-DEFAULT value into column \"b\""),
        "{error}"
    );

    run(&mut client, "INSERT INTO vg (a) VALUES (5)");
    let error = client
        .simple_query("UPDATE vg SET b = 1")
        .expect_err("explicit update value is rejected");
    assert_eq!(error.sqlstate(), Some("428C9"));
    assert!(
        error
            .to_string()
            .contains("column \"b\" can only be updated to DEFAULT"),
        "{error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn stored_and_virtual_generated_columns_coexist() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE mix (a int, \
         s int GENERATED ALWAYS AS (a + 1) STORED, \
         v int GENERATED ALWAYS AS (a * 10) VIRTUAL)",
    );
    run(&mut client, "INSERT INTO mix (a) VALUES (2)");
    let results = run(&mut client, "SELECT * FROM mix");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("20"));

    run(&mut client, "UPDATE mix SET a = 4");
    let results = run(&mut client, "SELECT * FROM mix");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("40"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn virtual_generated_column_with_text_expression() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE vg2 (name text, upper_name text GENERATED ALWAYS AS (upper(name)) VIRTUAL)",
    );
    run(&mut client, "INSERT INTO vg2 (name) VALUES ('bob')");
    let results = run(&mut client, "SELECT name, upper_name FROM vg2");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("bob"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("BOB"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn virtual_generated_column_heap_and_alter_add_column() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE vgh (a int, b int GENERATED ALWAYS AS (a + 100) VIRTUAL) USING heap",
    );
    run(&mut client, "INSERT INTO vgh (a) VALUES (1)");
    let results = run(&mut client, "SELECT a, b FROM vgh");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("101"));

    run(&mut client, "CREATE TABLE added (a int)");
    run(&mut client, "INSERT INTO added (a) VALUES (3)");
    run(
        &mut client,
        "ALTER TABLE added ADD COLUMN b int GENERATED ALWAYS AS (a * 5) VIRTUAL",
    );
    let results = run(&mut client, "SELECT a, b FROM added");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("15"));

    // Dropping the virtual column removes its metadata too.
    run(&mut client, "ALTER TABLE added DROP COLUMN b");
    run(&mut client, "ALTER TABLE added ADD COLUMN b int");
    run(&mut client, "INSERT INTO added (a, b) VALUES (4, 99)");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM added WHERE a = 4").as_deref(),
        Some("99")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn virtual_generated_column_persists_across_restart() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(
            &mut client,
            "CREATE TABLE vg (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
        );
        run(&mut client, "INSERT INTO vg (a) VALUES (5)");
        run(&mut client, "INSERT INTO vg (a) VALUES (6)");
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(&mut client, "SELECT a, b FROM vg ORDER BY a");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("10"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("6"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("12"));

    run(&mut client, "UPDATE vg SET a = 7 WHERE a = 5");
    let results = run(&mut client, "SELECT a, b FROM vg ORDER BY a");
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("12"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("14"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn virtual_generated_column_copy_from_and_to() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE vg (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
    );
    client
        .copy_in("COPY vg (a) FROM STDIN", b"1\n2\n")
        .expect("copy into base column succeeds");

    let results = run(&mut client, "SELECT a, b FROM vg ORDER BY a, b");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("4"));

    let out = client
        .copy_out("COPY vg TO STDOUT")
        .expect("copy out succeeds");
    let output = String::from_utf8(out.data).expect("utf-8 copy output");
    assert!(output.contains("1\t2\n"), "copy output was {output:?}");
    assert!(output.contains("2\t4\n"), "copy output was {output:?}");

    let error = client
        .copy_in("COPY vg FROM STDIN", b"3\t9\n")
        .expect_err("explicit copy value for virtual column is rejected");
    assert_eq!(error.sqlstate(), Some("428C9"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
