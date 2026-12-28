//! End-to-end tests for schema and column privilege enforcement.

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
            "rusty_server_schema_privilege_{}_{}",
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

fn assert_permission_denied(client: &mut Client, sql: &str, message: &str) {
    let error = client
        .simple_query(sql)
        .expect_err("statement must be denied");
    assert_eq!(error.sqlstate(), Some("42501"), "{sql}: {error}");
    assert!(
        error.to_string().contains(message),
        "{sql}: unexpected error: {error}"
    );
}

#[test]
fn schema_usage_is_enforced_and_granted() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SCHEMA s1; \
         CREATE TABLE s1.t (id int, secret text); \
         INSERT INTO s1.t VALUES (1, 'x'); \
         CREATE ROLE app LOGIN; \
         GRANT SELECT ON s1.t TO app;",
    );

    run(&mut client, "SET ROLE app");
    assert_permission_denied(
        &mut client,
        "SELECT * FROM s1.t",
        "permission denied for schema s1",
    );

    run(&mut client, "RESET ROLE");
    let granted = run(&mut client, "GRANT USAGE ON SCHEMA s1 TO app");
    assert_eq!(granted[0].command_tag.as_deref(), Some("GRANT"));

    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id, secret FROM s1.t");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&rows[0], 0, 1).as_deref(), Some("x"));

    run(&mut client, "RESET ROLE");
    let revoked = run(&mut client, "REVOKE USAGE ON SCHEMA s1 FROM app");
    assert_eq!(revoked[0].command_tag.as_deref(), Some("REVOKE"));

    run(&mut client, "SET ROLE app");
    assert_permission_denied(
        &mut client,
        "SELECT id, secret FROM s1.t",
        "permission denied for schema s1",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn public_schema_has_usage_for_public_by_default() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE public_t (id int); \
         INSERT INTO public_t VALUES (7); \
         CREATE ROLE app3 LOGIN; \
         GRANT SELECT ON public_t TO app3;",
    );

    run(&mut client, "SET ROLE app3");
    let rows = run(&mut client, "SELECT id FROM public_t");
    assert_eq!(column_values(&rows[0], 0), ["7"]);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn schema_create_privilege_is_enforced() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SCHEMA s1; CREATE ROLE app LOGIN;",
    );

    run(&mut client, "SET ROLE app");
    assert_permission_denied(
        &mut client,
        "CREATE TABLE s1.x (id int)",
        "permission denied for schema s1",
    );

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT CREATE ON SCHEMA s1 TO app");
    run(&mut client, "SET ROLE app");
    let created = run(&mut client, "CREATE TABLE s1.x (id int)");
    assert_eq!(created[0].command_tag.as_deref(), Some("CREATE TABLE"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn column_select_privileges_restrict_visible_columns() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, secret text); \
         INSERT INTO t VALUES (1, 'x'); \
         CREATE ROLE app2 LOGIN; \
         GRANT SELECT (id) ON t TO app2;",
    );

    run(&mut client, "SET ROLE app2");
    let rows = run(&mut client, "SELECT id FROM t");
    assert_eq!(column_values(&rows[0], 0), ["1"]);

    assert_permission_denied(
        &mut client,
        "SELECT secret FROM t",
        "permission denied for table t",
    );
    assert_permission_denied(
        &mut client,
        "SELECT * FROM t",
        "permission denied for table t",
    );

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT SELECT (secret) ON t TO app2");
    run(&mut client, "SET ROLE app2");
    let rows = run(&mut client, "SELECT id, secret FROM t");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&rows[0], 0, 1).as_deref(), Some("x"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn column_insert_and_update_privileges_are_enforced() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, secret text); \
         INSERT INTO t VALUES (1, 'x'); \
         CREATE ROLE app2 LOGIN; \
         GRANT SELECT (id) ON t TO app2; \
         GRANT INSERT (id) ON t TO app2;",
    );

    run(&mut client, "SET ROLE app2");
    let inserted = run(&mut client, "INSERT INTO t (id) VALUES (2)");
    assert_eq!(inserted[0].command_tag.as_deref(), Some("INSERT 0 1"));
    assert_permission_denied(
        &mut client,
        "INSERT INTO t (secret) VALUES ('y')",
        "permission denied for table t",
    );

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT UPDATE (id) ON t TO app2");
    run(&mut client, "SET ROLE app2");
    let updated = run(&mut client, "UPDATE t SET id = 3 WHERE id = 2");
    assert_eq!(updated[0].command_tag.as_deref(), Some("UPDATE 1"));
    assert_permission_denied(
        &mut client,
        "UPDATE t SET secret = 'z'",
        "permission denied for table t",
    );

    // The denied update left the secret column untouched.
    run(&mut client, "RESET ROLE");
    let rows = run(&mut client, "SELECT id, secret FROM t ORDER BY id");
    assert_eq!(rows[0].rows.len(), 2);
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&rows[0], 0, 1).as_deref(), Some("x"));
    assert_eq!(text(&rows[0], 1, 0).as_deref(), Some("3"));
    assert_eq!(text(&rows[0], 1, 1), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn schema_and_column_privileges_persist_across_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SCHEMA s2; \
         CREATE TABLE s2.t (id int, secret text); \
         INSERT INTO s2.t VALUES (1, 'x'); \
         CREATE ROLE app LOGIN; \
         GRANT SELECT ON s2.t TO app; \
         GRANT USAGE ON SCHEMA s2 TO app;",
    );

    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM s2.t");
    assert_eq!(column_values(&rows[0], 0), ["1"]);
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id, secret FROM s2.t");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&rows[0], 0, 1).as_deref(), Some("x"));

    run(&mut client, "RESET ROLE");
    run(&mut client, "REVOKE USAGE ON SCHEMA s2 FROM app");
    run(&mut client, "SET ROLE app");
    assert_permission_denied(
        &mut client,
        "SELECT id, secret FROM s2.t",
        "permission denied for schema s2",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
