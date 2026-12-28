//! End-to-end tests for CHECK constraints.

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
            "rusty_server_check_constraints_{}_{}",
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
fn column_level_check_allows_null_and_rejects_violation() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE c1 (id int CHECK (id > 0))");

    let results = run(&mut client, "INSERT INTO c1 VALUES (1)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let error = client
        .simple_query("INSERT INTO c1 VALUES (0)")
        .expect_err("zero violates the check constraint");
    assert_eq!(error.sqlstate(), Some("23514"));
    assert!(error.to_string().contains("violates check constraint"));
    assert!(
        error
            .to_string()
            .contains("new row for relation \"c1\" violates check constraint \"c1_id_check\"")
    );

    // NULL makes the predicate NULL, which satisfies CHECK.
    let results = run(&mut client, "INSERT INTO c1 VALUES (NULL)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let results = run(&mut client, "SELECT count(*) FROM c1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn table_level_named_check_is_enforced() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE c2 (a int, b int, CONSTRAINT positive_sum CHECK (a + b > 0))",
    );

    let results = run(&mut client, "INSERT INTO c2 VALUES (1, 2)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let error = client
        .simple_query("INSERT INTO c2 VALUES (-1, 0)")
        .expect_err("negative sum violates the check constraint");
    assert_eq!(error.sqlstate(), Some("23514"));
    assert!(
        error
            .to_string()
            .contains("new row for relation \"c2\" violates check constraint \"positive_sum\"")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn update_enforces_check_constraint_and_keeps_old_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE c1 (id int CHECK (id > 0))");
    run(&mut client, "INSERT INTO c1 VALUES (1)");

    let error = client
        .simple_query("UPDATE c1 SET id = -1 WHERE id = 1")
        .expect_err("update violates the check constraint");
    assert_eq!(error.sqlstate(), Some("23514"));
    assert!(error.to_string().contains("violates check constraint"));

    let results = run(&mut client, "SELECT id FROM c1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(&mut client, "UPDATE c1 SET id = 2 WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "SELECT id FROM c1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_add_and_drop_check_constraint() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE c3 (id int)");
    run(&mut client, "INSERT INTO c3 VALUES (5)");

    let results = run(
        &mut client,
        "ALTER TABLE c3 ADD CONSTRAINT c3_pos CHECK (id > 0)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));

    let error = client
        .simple_query("INSERT INTO c3 VALUES (-1)")
        .expect_err("insert violates the added check constraint");
    assert_eq!(error.sqlstate(), Some("23514"));
    assert!(
        error
            .to_string()
            .contains("new row for relation \"c3\" violates check constraint \"c3_pos\"")
    );

    // Adding a constraint that existing rows violate fails and leaves the
    // table without that constraint.
    let error = client
        .simple_query("ALTER TABLE c3 ADD CONSTRAINT c3_large CHECK (id > 10)")
        .expect_err("existing row violates the new check constraint");
    assert_eq!(error.sqlstate(), Some("23514"));
    assert!(error.to_string().contains("is violated by some row"));

    let results = run(&mut client, "ALTER TABLE c3 DROP CONSTRAINT c3_pos");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));

    let results = run(&mut client, "INSERT INTO c3 VALUES (-1)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn dropping_missing_constraint_reports_undefined_object() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE c3 (id int)");
    let error = client
        .simple_query("ALTER TABLE c3 DROP CONSTRAINT nope")
        .expect_err("constraint does not exist");
    assert_eq!(error.sqlstate(), Some("42704"));
    assert!(
        error
            .to_string()
            .contains("constraint \"nope\" of relation \"c3\" does not exist")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn check_constraint_visible_in_catalog_and_survives_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE c2 (a int, b int, CONSTRAINT positive_sum CHECK (a + b > 0))",
    );

    let results = run(
        &mut client,
        "SELECT oid, conname FROM pg_constraint WHERE conrelid = (SELECT oid FROM pg_class WHERE relname = 'c2')",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("positive_sum"));
    let constraint_oid = text(&results[0], 0, 0).expect("constraint oid");
    let results = run(
        &mut client,
        &format!("SELECT pg_get_constraintdef({constraint_oid}::oid)"),
    );
    let definition = text(&results[0], 0, 0).expect("constraint definition");
    assert!(definition.contains("CHECK"), "definition was {definition:?}");
    assert!(
        definition.contains("a + b > 0"),
        "definition was {definition:?}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_constraint WHERE conrelid = (SELECT oid FROM pg_class WHERE relname = 'c2')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    let error = client
        .simple_query("INSERT INTO c2 VALUES (-1, 0)")
        .expect_err("constraint is still enforced after restart");
    assert_eq!(error.sqlstate(), Some("23514"));
    assert!(error.to_string().contains("violates check constraint"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
