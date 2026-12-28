//! End-to-end tests for table privilege enforcement.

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
            "rusty_server_privilege_{}_{}",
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

fn column_values(result: &QueryResult, column: usize) -> Vec<String> {
    (0..result.rows.len())
        .map(|row| text(result, row, column).expect("non-null value"))
        .collect()
}

fn assert_permission_denied(client: &mut Client, sql: &str, table: &str) {
    let error = client
        .simple_query(sql)
        .expect_err("statement must be denied");
    assert_eq!(error.sqlstate(), Some("42501"), "{sql}: {error}");
    assert!(
        error.to_string().contains(&format!("permission denied for table {table}")),
        "{sql}: unexpected error: {error}"
    );
}

#[test]
fn table_privileges_are_enforced_and_granted() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE sec (id int); \
         INSERT INTO sec VALUES (1), (2);",
    );

    run(&mut client, "SET ROLE app");
    assert_permission_denied(&mut client, "SELECT * FROM sec", "sec");

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT SELECT ON sec TO app");
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM sec ORDER BY id");
    assert_eq!(column_values(&rows[0], 0), ["1", "2"]);

    assert_permission_denied(&mut client, "INSERT INTO sec VALUES (3)", "sec");

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT INSERT ON sec TO app");
    run(&mut client, "SET ROLE app");
    let inserted = run(&mut client, "INSERT INTO sec VALUES (3)");
    assert_eq!(inserted[0].command_tag.as_deref(), Some("INSERT 0 1"));

    assert_permission_denied(&mut client, "UPDATE sec SET id = 3 WHERE id = 3", "sec");
    assert_permission_denied(&mut client, "DELETE FROM sec WHERE id = 3", "sec");

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT UPDATE ON sec TO app");
    run(&mut client, "SET ROLE app");
    let updated = run(&mut client, "UPDATE sec SET id = 3 WHERE id = 2");
    assert_eq!(updated[0].command_tag.as_deref(), Some("UPDATE 1"));

    run(&mut client, "RESET ROLE");
    run(&mut client, "REVOKE SELECT ON sec FROM app");
    run(&mut client, "SET ROLE app");
    assert_permission_denied(&mut client, "SELECT * FROM sec", "sec");

    // The owner and superusers bypass the checks.
    run(&mut client, "RESET ROLE");
    let rows = run(&mut client, "SELECT id FROM sec ORDER BY id");
    assert_eq!(column_values(&rows[0], 0), ["1", "3", "3"]);
    run(&mut client, "INSERT INTO sec VALUES (4)");
    let updated = run(&mut client, "UPDATE sec SET id = 5 WHERE id = 4");
    assert_eq!(updated[0].command_tag.as_deref(), Some("UPDATE 1"));
    let deleted = run(&mut client, "DELETE FROM sec WHERE id = 5");
    assert_eq!(deleted[0].command_tag.as_deref(), Some("DELETE 1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn role_membership_inherits_table_privileges() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE ROLE grp NOLOGIN; \
         CREATE TABLE sec (id int); \
         INSERT INTO sec VALUES (1), (2); \
         GRANT grp TO app; \
         GRANT SELECT ON sec TO grp;",
    );

    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM sec ORDER BY id");
    assert_eq!(column_values(&rows[0], 0), ["1", "2"]);
    assert_permission_denied(&mut client, "DELETE FROM sec WHERE id = 1", "sec");

    // Membership survives a restart.
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM sec ORDER BY id");
    assert_eq!(column_values(&rows[0], 0), ["1", "2"]);

    run(&mut client, "RESET ROLE");
    run(&mut client, "REVOKE grp FROM app");
    run(&mut client, "SET ROLE app");
    assert_permission_denied(&mut client, "SELECT * FROM sec", "sec");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn views_require_privilege_on_the_view_not_the_base_table() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE sec (id int); \
         INSERT INTO sec VALUES (1), (2); \
         CREATE VIEW sec_view AS SELECT id FROM sec;",
    );

    run(&mut client, "SET ROLE app");
    assert_permission_denied(&mut client, "SELECT * FROM sec_view", "sec_view");

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT SELECT ON sec_view TO app");
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM sec_view ORDER BY id");
    assert_eq!(column_values(&rows[0], 0), ["1", "2"]);

    // Access through the view still works when the base table is not granted.
    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT SELECT ON sec TO app");
    run(&mut client, "REVOKE SELECT ON sec_view FROM app");
    run(&mut client, "SET ROLE app");
    assert_permission_denied(&mut client, "SELECT * FROM sec_view", "sec_view");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn truncate_requires_truncate_privilege() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE sec (id int); \
         INSERT INTO sec VALUES (1); \
         GRANT SELECT, INSERT, UPDATE, DELETE ON sec TO app;",
    );

    run(&mut client, "SET ROLE app");
    assert_permission_denied(&mut client, "TRUNCATE sec", "sec");

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT TRUNCATE ON sec TO app");
    run(&mut client, "SET ROLE app");
    let truncated = run(&mut client, "TRUNCATE sec");
    assert_eq!(truncated[0].command_tag.as_deref(), Some("TRUNCATE TABLE"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
