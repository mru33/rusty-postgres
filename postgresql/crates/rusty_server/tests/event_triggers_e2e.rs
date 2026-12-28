//! End-to-end tests for event triggers.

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
            "rusty_server_event_triggers_{}_{}",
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

fn scalar(client: &mut Client, sql: &str) -> String {
    let results = run(client, sql);
    text(&results[0], 0, 0).unwrap_or_default()
}

fn setup_log(client: &mut Client) {
    run(client, "CREATE TABLE et_log (msg text)");
    run(
        client,
        "CREATE FUNCTION log_ddl() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO et_log VALUES ('fired'); RETURN NULL; END $$",
    );
}

#[test]
fn ddl_command_end_fires_for_ddl_only() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    setup_log(&mut client);
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_end ON ddl_command_end EXECUTE FUNCTION log_ddl()",
    );
    // Creating the event trigger itself must not fire it.
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "0");

    run(&mut client, "CREATE TABLE x (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "1");
    run(&mut client, "CREATE TABLE y (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "2");

    run(&mut client, "SELECT 1");
    run(&mut client, "INSERT INTO et_log VALUES ('manual')");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "3");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn when_tag_filters_commands() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    setup_log(&mut client);
    run(
        &mut client,
        "CREATE FUNCTION log_tag() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO et_log VALUES ('create:' || TG_TAG); RETURN NULL; END $$",
    );
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_end ON ddl_command_end EXECUTE FUNCTION log_ddl()",
    );
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_create ON ddl_command_end \
         WHEN TAG IN ('CREATE TABLE') EXECUTE FUNCTION log_tag()",
    );
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "0");

    run(&mut client, "CREATE TABLE z (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "2");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT msg FROM et_log WHERE msg = 'create:CREATE TABLE'"
        ),
        "create:CREATE TABLE"
    );

    run(&mut client, "CREATE VIEW zv AS SELECT 1");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "3");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM et_log WHERE msg = 'create:CREATE TABLE'"
        ),
        "1"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn ddl_command_start_fires_before_ddl() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    setup_log(&mut client);
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_start ON ddl_command_start EXECUTE FUNCTION log_ddl()",
    );
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "0");

    run(&mut client, "CREATE TABLE started (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "1");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sql_drop_fires_on_drop() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    setup_log(&mut client);
    run(&mut client, "CREATE TABLE doomed (id int)");
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_drop ON sql_drop EXECUTE FUNCTION log_ddl()",
    );
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "0");

    run(&mut client, "DROP TABLE doomed");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "1");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_event_trigger_removes_firing() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    setup_log(&mut client);
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_end ON ddl_command_end EXECUTE FUNCTION log_ddl()",
    );
    run(&mut client, "CREATE TABLE first (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "1");

    run(&mut client, "DROP EVENT TRIGGER et_end");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "1");

    run(&mut client, "CREATE TABLE second (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "1");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_event_trigger_disable_enable_rename() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    setup_log(&mut client);
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_end ON ddl_command_end EXECUTE FUNCTION log_ddl()",
    );
    run(&mut client, "ALTER EVENT TRIGGER et_end DISABLE");
    run(&mut client, "CREATE TABLE disabled_table (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "0");

    run(&mut client, "ALTER EVENT TRIGGER et_end ENABLE");
    run(&mut client, "CREATE TABLE enabled_table (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "1");

    run(&mut client, "ALTER EVENT TRIGGER et_end RENAME TO et_renamed");
    run(&mut client, "CREATE TABLE renamed_table (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "2");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn invalid_event_trigger_definitions_are_rejected() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let err = client
        .simple_query(
            "CREATE EVENT TRIGGER missing_fn ON ddl_command_end EXECUTE FUNCTION no_such_fn()",
        )
        .expect_err("missing function");
    assert_eq!(err.sqlstate(), Some("42704"));
    assert!(
        err.to_string()
            .contains("function no_such_fn() does not exist")
    );

    setup_log(&mut client);
    let err = client
        .simple_query(
            "CREATE EVENT TRIGGER bad_event ON not_an_event EXECUTE FUNCTION log_ddl()",
        )
        .expect_err("invalid event name");
    assert_eq!(err.sqlstate(), Some("42601"));
    assert!(
        err.to_string()
            .contains("event \"not_an_event\" is not recognized")
    );

    run(
        &mut client,
        "CREATE EVENT TRIGGER et_end ON ddl_command_end EXECUTE FUNCTION log_ddl()",
    );
    let err = client
        .simple_query(
            "CREATE EVENT TRIGGER et_end ON sql_drop EXECUTE FUNCTION log_ddl()",
        )
        .expect_err("duplicate event trigger");
    assert_eq!(err.sqlstate(), Some("42710"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn event_trigger_persists_across_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    setup_log(&mut client);
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_end ON ddl_command_end EXECUTE FUNCTION log_ddl()",
    );
    run(&mut client, "CREATE TABLE before_restart (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "1");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE after_restart (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "2");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn event_trigger_error_aborts_ddl() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    setup_log(&mut client);
    run(
        &mut client,
        "CREATE FUNCTION fail_ddl() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'boom'; END $$",
    );
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_fail ON ddl_command_end \
         WHEN TAG IN ('CREATE TABLE') EXECUTE FUNCTION fail_ddl()",
    );

    let err = client
        .simple_query("CREATE TABLE should_fail (id int)")
        .expect_err("event trigger error aborts the statement");
    assert_eq!(err.sqlstate(), Some("P0001"));
    assert!(err.to_string().contains("boom"));

    let err = client
        .simple_query("SELECT * FROM should_fail")
        .expect_err("aborted DDL must not leave the table");
    assert_eq!(err.sqlstate(), Some("42P01"));
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "0");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn event_trigger_ddl_does_not_recurse() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    setup_log(&mut client);
    run(
        &mut client,
        "CREATE FUNCTION nested_ddl() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
         BEGIN INSERT INTO et_log VALUES ('outer'); \
         CREATE TABLE inner_created (id int); RETURN NULL; END $$",
    );
    run(
        &mut client,
        "CREATE EVENT TRIGGER et_nested ON ddl_command_end \
         WHEN TAG IN ('CREATE TABLE') EXECUTE FUNCTION nested_ddl()",
    );

    run(&mut client, "CREATE TABLE outer_table (id int)");
    assert_eq!(scalar(&mut client, "SELECT count(*) FROM et_log"), "1");
    let results = run(&mut client, "SELECT count(*) FROM inner_created");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
