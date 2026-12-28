//! End-to-end tests for ALTER DOMAIN and XMLEXISTS PASSING syntax.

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
            "rusty_server_domain_xml_{}_{}",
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
fn alter_domain_add_and_drop_check_constraint() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE DOMAIN d1 AS int CHECK (VALUE > 0)");
    run(&mut client, "CREATE TABLE td (x d1)");
    run(&mut client, "INSERT INTO td VALUES (1)");

    let results = run(
        &mut client,
        "ALTER DOMAIN d1 ADD CONSTRAINT c2 CHECK (VALUE < 100)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DOMAIN"));

    // Duplicate constraint names are rejected.
    let error = client
        .simple_query("ALTER DOMAIN d1 ADD CONSTRAINT c2 CHECK (VALUE < 200)")
        .expect_err("duplicate constraint name");
    assert_eq!(error.sqlstate(), Some("42710"));

    let error = client
        .simple_query("INSERT INTO td VALUES (200)")
        .expect_err("200 violates c2");
    assert_eq!(error.sqlstate(), Some("23514"));
    assert!(error.to_string().contains("domain d1"));
    assert!(error.to_string().contains("c2"));

    run(&mut client, "INSERT INTO td VALUES (50)");

    let results = run(&mut client, "ALTER DOMAIN d1 DROP CONSTRAINT c2");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DOMAIN"));

    run(&mut client, "INSERT INTO td VALUES (200)");
    let results = run(&mut client, "SELECT count(*) FROM td");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    let error = client
        .simple_query("ALTER DOMAIN d1 DROP CONSTRAINT missing")
        .expect_err("missing constraint");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(error.to_string().contains("missing"));
    assert!(error.to_string().contains("domain \"d1\""));

    let results = run(
        &mut client,
        "ALTER DOMAIN d1 DROP CONSTRAINT IF EXISTS missing",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DOMAIN"));

    // ALTER DOMAIN on a missing or non-domain type reports PostgreSQL codes.
    let error = client
        .simple_query("ALTER DOMAIN nope SET NOT NULL")
        .expect_err("missing domain");
    assert_eq!(error.sqlstate(), Some("42704"));
    run(&mut client, "CREATE TYPE mood AS ENUM ('a')");
    let error = client
        .simple_query("ALTER DOMAIN mood SET NOT NULL")
        .expect_err("not a domain");
    assert_eq!(error.sqlstate(), Some("42809"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_domain_not_null() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE DOMAIN d1 AS int CHECK (VALUE > 0)");
    run(&mut client, "CREATE TABLE td (x d1)");

    let results = run(&mut client, "ALTER DOMAIN d1 SET NOT NULL");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DOMAIN"));

    let error = client
        .simple_query("INSERT INTO td VALUES (NULL)")
        .expect_err("NULL violates NOT NULL domain");
    assert_eq!(error.sqlstate(), Some("23502"));
    assert!(error.to_string().contains("domain d1"));

    run(&mut client, "INSERT INTO td VALUES (1)");

    let results = run(&mut client, "ALTER DOMAIN d1 DROP NOT NULL");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DOMAIN"));

    run(&mut client, "INSERT INTO td VALUES (NULL)");
    let results = run(&mut client, "SELECT count(*) FROM td");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_domain_default() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE DOMAIN d1 AS int");
    run(&mut client, "CREATE TABLE td (x d1)");

    let results = run(&mut client, "ALTER DOMAIN d1 SET DEFAULT 7");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DOMAIN"));

    run(&mut client, "INSERT INTO td DEFAULT VALUES");
    let results = run(&mut client, "SELECT x FROM td ORDER BY x NULLS FIRST");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));

    let results = run(&mut client, "ALTER DOMAIN d1 DROP DEFAULT");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER DOMAIN"));

    run(&mut client, "INSERT INTO td DEFAULT VALUES");
    let results = run(&mut client, "SELECT x FROM td ORDER BY x NULLS FIRST");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0), None);
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("7"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn domain_constraints_enforced_on_table_insert() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE DOMAIN d2 AS int DEFAULT 5 NOT NULL CHECK (VALUE > 0)",
    );
    run(&mut client, "CREATE TABLE t2 (x d2)");

    run(&mut client, "INSERT INTO t2 DEFAULT VALUES");
    let results = run(&mut client, "SELECT x FROM t2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("5"));

    let error = client
        .simple_query("INSERT INTO t2 VALUES (-1)")
        .expect_err("-1 violates the check");
    assert_eq!(error.sqlstate(), Some("23514"));
    assert!(error.to_string().contains("d2_check"));

    let error = client
        .simple_query("INSERT INTO t2 VALUES (NULL)")
        .expect_err("NULL violates NOT NULL");
    assert_eq!(error.sqlstate(), Some("23502"));

    let results = run(&mut client, "SELECT count(*) FROM t2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn xmlexists_passing_syntax() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT xmlexists('//a' PASSING BY VALUE '<a/>'::xml)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT xmlexists('//missing' PASSING BY VALUE '<a/>'::xml)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    let results = run(&mut client, "SELECT xmlexists('//a' PASSING '<a/>'::xml)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT xmlexists('//a' PASSING BY REF '<a/>'::xml)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(&mut client, "SELECT xmlexists('//a', '<a/>'::xml)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT xmlexists('//a' PASSING BY VALUE '<a/>'::xml) FROM (VALUES (1)) AS v(x)",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    // The XML expression can be a column reference (cast from text).
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE tx (id int, doc text)");
    run(
        &mut client,
        "INSERT INTO tx VALUES (1, '<a><b/></a>'), (2, '<c/>')",
    );
    let results = run(
        &mut client,
        "SELECT id, xmlexists('//b' PASSING BY VALUE doc::xml) FROM tx ORDER BY id",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("f"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
