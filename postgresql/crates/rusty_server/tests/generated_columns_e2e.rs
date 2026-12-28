//! End-to-end tests for generated columns, identity columns and column
//! collations.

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
            "rusty_server_generated_columns_{}_{}",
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
fn generated_column_insert_select_default_and_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE g1 (a int, b int GENERATED ALWAYS AS (a * 2) STORED)",
    );
    run(&mut client, "INSERT INTO g1 (a) VALUES (5)");
    let results = run(&mut client, "SELECT a, b FROM g1");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("10"));

    run(&mut client, "INSERT INTO g1 (a) VALUES (6),(7)");
    let results = run(&mut client, "SELECT a, b FROM g1 ORDER BY a");
    assert_eq!(results[0].rows.len(), 3);
    for (row, (a, b)) in [(5, 10), (6, 12), (7, 14)].into_iter().enumerate() {
        assert_eq!(text(&results[0], row, 0).as_deref(), Some(a.to_string().as_str()));
        assert_eq!(text(&results[0], row, 1).as_deref(), Some(b.to_string().as_str()));
    }

    let error = client
        .simple_query("INSERT INTO g1 VALUES (8, 16)")
        .expect_err("explicit generated value is rejected");
    assert_eq!(error.sqlstate(), Some("428C9"));
    assert!(
        error
            .to_string()
            .contains("cannot insert a non-DEFAULT value into column \"b\""),
        "{error}"
    );

    run(&mut client, "INSERT INTO g1 VALUES (8, DEFAULT)");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM g1 WHERE a = 8").as_deref(),
        Some("16")
    );

    // INSERT ... RETURNING reports the computed value too.
    let results = run(&mut client, "INSERT INTO g1 (a) VALUES (9) RETURNING a, b");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("9"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("18"));

    run(
        &mut client,
        "CREATE TABLE gdef (a int DEFAULT 4, b int GENERATED ALWAYS AS (a * 2) STORED)",
    );
    run(&mut client, "INSERT INTO gdef DEFAULT VALUES");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM gdef").as_deref(),
        Some("8")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn generated_column_update_recomputes_and_rejects_explicit_assignment() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE g1 (a int, b int GENERATED ALWAYS AS (a * 2) STORED)",
    );
    run(&mut client, "INSERT INTO g1 (a) VALUES (5)");
    run(&mut client, "UPDATE g1 SET a = 10 WHERE a = 5");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM g1 WHERE a = 10").as_deref(),
        Some("20")
    );

    let error = client
        .simple_query("UPDATE g1 SET b = 1")
        .expect_err("updating a generated column is rejected");
    assert_eq!(error.sqlstate(), Some("428C9"));
    assert!(
        error
            .to_string()
            .contains("column \"b\" can only be updated to DEFAULT"),
        "{error}"
    );

    let results = run(&mut client, "UPDATE g1 SET a = 11 RETURNING a, b");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("11"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("22"));

    run(&mut client, "UPDATE g1 SET b = DEFAULT WHERE a = 11");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM g1 WHERE a = 11").as_deref(),
        Some("22")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn generated_column_with_multiple_columns_and_functions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE g2 (a int, b text, c text GENERATED ALWAYS AS (lower(b) || '-' || a::text) STORED)",
    );
    run(&mut client, "INSERT INTO g2 (a, b) VALUES (3, 'ABC')");
    let results = run(&mut client, "SELECT a, b, c FROM g2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("ABC"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("abc-3"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn generated_column_persists_across_restart() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(
            &mut client,
            "CREATE TABLE g1 (a int, b int GENERATED ALWAYS AS (a * 2) STORED)",
        );
        run(&mut client, "INSERT INTO g1 (a) VALUES (5)");
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "INSERT INTO g1 (a) VALUES (7)");
    let results = run(&mut client, "SELECT a, b FROM g1 ORDER BY a");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("10"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("14"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn generated_column_with_check_constraint() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE g3 (a int, b int GENERATED ALWAYS AS (a * 2) STORED CHECK (b > 0))",
    );
    run(&mut client, "INSERT INTO g3 (a) VALUES (5)");
    let error = client
        .simple_query("INSERT INTO g3 (a) VALUES (-1)")
        .expect_err("check constraint sees the generated value");
    assert_eq!(error.sqlstate(), Some("23514"));

    let results = run(&mut client, "SELECT a, b FROM g3");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("10"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn identity_columns_generate_values_and_enforce_always() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE tident (id int GENERATED ALWAYS AS IDENTITY, v text)",
    );
    run(&mut client, "INSERT INTO tident (v) VALUES ('a'),('b')");
    let results = run(&mut client, "SELECT id, v FROM tident ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));

    let error = client
        .simple_query("INSERT INTO tident (id, v) VALUES (10, 'c')")
        .expect_err("explicit identity value is rejected");
    assert_eq!(error.sqlstate(), Some("428C9"));
    assert!(
        error
            .to_string()
            .contains("cannot insert a non-DEFAULT value into column \"id\""),
        "{error}"
    );

    run(
        &mut client,
        "INSERT INTO tident (id, v) VALUES (DEFAULT, 'c')",
    );
    assert_eq!(
        scalar(&mut client, "SELECT id FROM tident WHERE v = 'c'").as_deref(),
        Some("3")
    );

    run(
        &mut client,
        "CREATE TABLE tident2 (id int GENERATED BY DEFAULT AS IDENTITY, v text)",
    );
    run(&mut client, "INSERT INTO tident2 (v) VALUES ('a')");
    run(&mut client, "INSERT INTO tident2 (id, v) VALUES (10, 'b')");
    let results = run(&mut client, "SELECT id, v FROM tident2 ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("10"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn collate_column_constraint_is_accepted_and_unknown_collations_are_rejected() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE tcol (a text COLLATE \"C\")");
    run(
        &mut client,
        "CREATE TABLE tcol_posix (a text COLLATE \"POSIX\")",
    );
    run(
        &mut client,
        "CREATE TABLE tcol_default (a text COLLATE \"default\")",
    );
    run(
        &mut client,
        "CREATE TABLE tcol_qualified (a text COLLATE pg_catalog.\"C\")",
    );
    run(&mut client, "INSERT INTO tcol (a) VALUES ('x')");
    assert_eq!(
        scalar(&mut client, "SELECT a FROM tcol").as_deref(),
        Some("x")
    );
    run(
        &mut client,
        "ALTER TABLE tcol ADD COLUMN b text COLLATE \"C\"",
    );

    let error = client
        .simple_query("CREATE TABLE tcol2 (a text COLLATE \"nosuch\")")
        .expect_err("unknown collation is rejected");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(
        error
            .to_string()
            .contains("collation \"nosuch\" for encoding \"UTF8\" does not exist"),
        "{error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn generated_column_alter_add_column_and_columnar_table() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE g4 (a int)");
    run(&mut client, "INSERT INTO g4 (a) VALUES (2)");
    run(
        &mut client,
        "ALTER TABLE g4 ADD COLUMN b int GENERATED ALWAYS AS (a + 1) STORED",
    );
    let results = run(&mut client, "SELECT a, b FROM g4");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("3"));
    run(&mut client, "INSERT INTO g4 (a) VALUES (5)");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM g4 WHERE a = 5").as_deref(),
        Some("6")
    );
    let error = client
        .simple_query("INSERT INTO g4 (a, b) VALUES (1, 2)")
        .expect_err("explicit generated value is rejected");
    assert_eq!(error.sqlstate(), Some("428C9"));

    run(
        &mut client,
        "CREATE TABLE gcol (a int, b int GENERATED ALWAYS AS (a * 3) STORED) USING rustycolumnar",
    );
    run(&mut client, "INSERT INTO gcol (a) VALUES (4)");
    let results = run(&mut client, "SELECT a, b FROM gcol");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("12"));
    run(&mut client, "UPDATE gcol SET a = 5");
    assert_eq!(
        scalar(&mut client, "SELECT b FROM gcol").as_deref(),
        Some("15")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn generated_column_validation_rejects_invalid_definitions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query(
            "CREATE TABLE bad1 (a int, b int GENERATED ALWAYS AS (nosuch * 2) STORED)",
        )
        .expect_err("unknown column is rejected");
    assert_eq!(error.sqlstate(), Some("42703"));

    let error = client
        .simple_query(
            "CREATE TABLE bad2 (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)",
        )
        .expect_err("virtual generated columns are not supported");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error
            .to_string()
            .contains("generated columns with VIRTUAL are not supported"),
        "{error}"
    );

    let error = client
        .simple_query(
            "CREATE TABLE bad3 (a int, b int GENERATED ALWAYS AS (sum(a)) STORED)",
        )
        .expect_err("aggregates are rejected");
    assert_eq!(error.sqlstate(), Some("0A000"));

    let error = client
        .simple_query(
            "CREATE TABLE bad4 (a int, b int GENERATED ALWAYS AS (row_number() OVER ()) STORED)",
        )
        .expect_err("window functions are rejected");
    assert_eq!(error.sqlstate(), Some("42P20"));

    let error = client
        .simple_query(
            "CREATE TABLE bad5 (a int, b int GENERATED ALWAYS AS (a + 1) STORED, c int GENERATED ALWAYS AS (b + 1) STORED)",
        )
        .expect_err("generated column cannot reference another generated column");
    assert_eq!(error.sqlstate(), Some("42P17"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn plain_tables_still_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE plain (a int, b text)");
    run(&mut client, "INSERT INTO plain VALUES (1, 'one'), (2, 'two')");
    let results = run(&mut client, "SELECT a, b FROM plain ORDER BY a");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("one"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("two"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
