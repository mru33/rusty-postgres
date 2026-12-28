//! End-to-end tests for SQL behavior polish fixes.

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
            "rusty_server_sql_polish_{}_{}",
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
fn recursive_cte_terminates() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n < 3) SELECT * FROM r",
    );
    assert_eq!(results[0].rows.len(), 3);
    for (index, expected) in ["1", "2", "3"].into_iter().enumerate() {
        assert_eq!(text(&results[0], index, 0).as_deref(), Some(expected));
    }

    let results = run(
        &mut client,
        "WITH RECURSIVE r(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM r WHERE n < 3) SELECT * FROM r",
    );
    assert_eq!(results[0].rows.len(), 3);
    for (index, expected) in ["1", "2", "3"].into_iter().enumerate() {
        assert_eq!(text(&results[0], index, 0).as_deref(), Some(expected));
    }

    let results = run(
        &mut client,
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT n+1 FROM r WHERE n < 3) SELECT * FROM r",
    );
    assert_eq!(results[0].rows.len(), 3);

    let results = run(
        &mut client,
        "WITH plain AS (SELECT 42 AS answer) SELECT answer FROM plain",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("42"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn nextval_is_evaluated_per_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SEQUENCE s1");
    let results = run(
        &mut client,
        "SELECT nextval('s1') FROM (VALUES (1),(2),(3)) AS v(x) ORDER BY x",
    );
    assert_eq!(results[0].rows.len(), 3);
    for (index, expected) in ["1", "2", "3"].into_iter().enumerate() {
        assert_eq!(text(&results[0], index, 0).as_deref(), Some(expected));
    }

    assert_eq!(scalar(&mut client, "SELECT currval('s1')").as_deref(), Some("3"));
    assert_eq!(scalar(&mut client, "SELECT lastval()").as_deref(), Some("3"));

    run(
        &mut client,
        "CREATE TABLE seq_defaults (id bigint DEFAULT nextval('s1'))",
    );
    run(
        &mut client,
        "INSERT INTO seq_defaults VALUES (DEFAULT), (DEFAULT), (DEFAULT)",
    );
    let results = run(&mut client, "SELECT id FROM seq_defaults ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    for (index, expected) in ["4", "5", "6"].into_iter().enumerate() {
        assert_eq!(text(&results[0], index, 0).as_deref(), Some(expected));
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_add_and_drop_unique_constraint() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "INSERT INTO t VALUES (5)");

    let results = run(&mut client, "ALTER TABLE t ADD CONSTRAINT uq UNIQUE (id)");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));

    let results = run(
        &mut client,
        "SELECT contype FROM pg_constraint WHERE conname = 'uq'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("u"));

    let error = client
        .simple_query("INSERT INTO t VALUES (5)")
        .expect_err("duplicate id violates the unique constraint");
    assert_eq!(error.sqlstate(), Some("23505"));
    assert!(error.to_string().contains("uq"), "{error}");

    let results = run(&mut client, "ALTER TABLE t DROP CONSTRAINT uq");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));

    let results = run(&mut client, "INSERT INTO t VALUES (5)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let error = client
        .simple_query("ALTER TABLE t DROP CONSTRAINT uq")
        .expect_err("constraint was dropped");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(
        error
            .to_string()
            .contains("constraint \"uq\" of relation \"t\" does not exist"),
        "{error}"
    );

    let results = run(&mut client, "ALTER TABLE t DROP CONSTRAINT IF EXISTS uq");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));

    // Adding a unique constraint over existing duplicate rows fails with
    // unique_violation and leaves no constraint behind.
    let error = client
        .simple_query("ALTER TABLE t ADD CONSTRAINT uq UNIQUE (id)")
        .expect_err("existing duplicate rows violate the new unique constraint");
    assert_eq!(error.sqlstate(), Some("23505"));
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_constraint WHERE conname = 'uq'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    // Duplicate rows still prevent another unique constraint, but a second
    // named constraint on clean data succeeds.
    run(&mut client, "CREATE TABLE clean (id int)");
    run(&mut client, "INSERT INTO clean VALUES (1)");
    let results = run(&mut client, "ALTER TABLE clean ADD CONSTRAINT clean_uq UNIQUE (id)");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));
    let error = client
        .simple_query("ALTER TABLE clean ADD CONSTRAINT clean_uq UNIQUE (id)")
        .expect_err("constraint name already exists");
    assert_eq!(error.sqlstate(), Some("42710"));
    let results = run(&mut client, "ALTER TABLE clean DROP CONSTRAINT clean_uq");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));

    // Primary key constraints work through the same path.
    run(&mut client, "CREATE TABLE p (id int)");
    run(&mut client, "INSERT INTO p VALUES (1)");
    let results = run(&mut client, "ALTER TABLE p ADD CONSTRAINT pk PRIMARY KEY (id)");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));
    let error = client
        .simple_query("INSERT INTO p VALUES (1)")
        .expect_err("duplicate primary key");
    assert_eq!(error.sqlstate(), Some("23505"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn bpchar_and_varchar_casts() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT 'x'::char(5)");
    assert_eq!(results[0].rows.len(), 1);
    assert!(text(&results[0], 0, 0).is_some());
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("x    "));

    let results = run(&mut client, "SELECT 'x'::char(5) FROM (VALUES (1)) AS v(x)");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("x    "));

    let results = run(&mut client, "SELECT 'x'::varchar(5)");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("x"));

    let results = run(&mut client, "SELECT 'x'::varchar(5) FROM (VALUES (1)) AS v(x)");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("x"));

    let results = run(&mut client, "SELECT 'abcdef'::char(3)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("abc"));

    let results = run(&mut client, "SELECT 'abcdef'::varchar(3)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("abc"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
