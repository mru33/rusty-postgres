//! End-to-end tests for GRANT/REVOKE on schema-wide tables and sequences,
//! function EXECUTE privileges and database CONNECT privileges.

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
            "rusty_server_privilege_followups_{}_{}",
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

fn connect_as(handle: &ServerHandle, user: &str) -> Result<Client, rusty_client::ClientError> {
    let port = handle.local_addr().expect("TCP listener").port();
    let options = ClientOptions::new(user)
        .with_host("127.0.0.1")
        .with_port(port)
        .with_database("postgres")
        .with_sslmode(SslMode::Disable);
    Client::connect(options)
}

fn connect(handle: &ServerHandle) -> Client {
    connect_as(handle, "postgres").expect("client connects")
}

fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn assert_query_error(client: &mut Client, sql: &str, code: &str, message: &str) {
    let error = client
        .simple_query(sql)
        .expect_err("statement must be rejected");
    assert_eq!(error.sqlstate(), Some(code), "{sql}: {error}");
    assert!(
        error.to_string().contains(message),
        "{sql}: unexpected error: {error}"
    );
}

#[test]
fn all_tables_and_sequences_in_schema_are_granted_and_revoked() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SCHEMA app_s; \
         CREATE TABLE app_s.a (id int); \
         CREATE TABLE app_s.b (id int); \
         INSERT INTO app_s.a VALUES (1); \
         CREATE SEQUENCE app_s.s1; \
         CREATE SEQUENCE app_s.s2; \
         CREATE ROLE app1 LOGIN; \
         GRANT USAGE ON SCHEMA app_s TO app1;",
    );

    let results = run(
        &mut client,
        "GRANT SELECT ON ALL TABLES IN SCHEMA app_s TO app1",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));

    run(&mut client, "SET ROLE app1");
    let rows = run(&mut client, "SELECT id FROM app_s.a");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    assert_query_error(
        &mut client,
        "INSERT INTO app_s.a VALUES (2)",
        "42501",
        "permission denied for table a",
    );

    run(&mut client, "RESET ROLE");
    let results = run(
        &mut client,
        "GRANT INSERT ON ALL TABLES IN SCHEMA app_s TO app1",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));
    run(&mut client, "SET ROLE app1");
    let inserted = run(&mut client, "INSERT INTO app_s.a VALUES (2)");
    assert_eq!(inserted[0].command_tag.as_deref(), Some("INSERT 0 1"));

    run(&mut client, "RESET ROLE");
    let results = run(
        &mut client,
        "REVOKE SELECT ON ALL TABLES IN SCHEMA app_s FROM app1",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("REVOKE"));
    run(&mut client, "SET ROLE app1");
    assert_query_error(
        &mut client,
        "SELECT id FROM app_s.a",
        "42501",
        "permission denied for table a",
    );

    run(&mut client, "RESET ROLE");
    let results = run(
        &mut client,
        "GRANT USAGE ON ALL SEQUENCES IN SCHEMA app_s TO app1",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));
    let rows = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 's1'",
    );
    let acl = text(&rows[0], 0, 0).expect("sequence acl");
    assert!(acl.contains("=U/"), "sequence acl was {acl}");
    let results = run(
        &mut client,
        "REVOKE USAGE ON ALL SEQUENCES IN SCHEMA app_s FROM app1",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("REVOKE"));
    let rows = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 's1'",
    );
    assert!(
        text(&rows[0], 0, 0).is_none_or(|acl| !acl.contains("=U/")),
        "sequence acl after revoke: {:?}",
        rows[0].rows
    );

    assert_query_error(
        &mut client,
        "GRANT SELECT ON ALL TABLES IN SCHEMA missing_s TO app1",
        "3F000",
        "schema \"missing_s\" does not exist",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn function_execute_privileges_default_to_public_and_are_enforced() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app2 LOGIN; \
         CREATE ROLE app3 LOGIN; \
         CREATE FUNCTION pub_fn(x int) RETURNS int LANGUAGE sql AS 'SELECT x + 1';",
    );

    run(&mut client, "SET ROLE app2");
    let rows = run(&mut client, "SELECT pub_fn(1)");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "RESET ROLE");
    let results = run(
        &mut client,
        "REVOKE EXECUTE ON FUNCTION pub_fn(int) FROM PUBLIC",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("REVOKE"));

    run(&mut client, "SET ROLE app2");
    assert_query_error(
        &mut client,
        "SELECT pub_fn(1)",
        "42501",
        "permission denied for function pub_fn",
    );

    run(&mut client, "RESET ROLE");
    let results = run(
        &mut client,
        "GRANT EXECUTE ON FUNCTION pub_fn(int) TO app2",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));
    run(&mut client, "SET ROLE app2");
    let rows = run(&mut client, "SELECT pub_fn(1)");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "RESET ROLE");
    let results = run(
        &mut client,
        "GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA public TO app3",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));
    run(&mut client, "SET ROLE app3");
    let rows = run(&mut client, "SELECT pub_fn(1)");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "RESET ROLE");
    assert_query_error(
        &mut client,
        "GRANT EXECUTE ON FUNCTION missing_fn(int) TO app2",
        "42704",
        "function missing_fn does not exist",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn plpgsql_and_setof_function_execute_privileges_are_enforced() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE fn_app LOGIN; \
         CREATE FUNCTION p_checked(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN x + 1; END $$; \
         CREATE FUNCTION s_checked(x int) RETURNS SETOF int LANGUAGE sql AS 'SELECT x';",
    );

    run(&mut client, "SET ROLE fn_app");
    let rows = run(&mut client, "SELECT p_checked(1)");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));
    let rows = run(&mut client, "SELECT * FROM s_checked(3)");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("3"));

    run(&mut client, "RESET ROLE");
    run(
        &mut client,
        "REVOKE EXECUTE ON FUNCTION p_checked(int) FROM PUBLIC; \
         REVOKE EXECUTE ON FUNCTION s_checked(int) FROM PUBLIC;",
    );
    run(&mut client, "SET ROLE fn_app");
    assert_query_error(
        &mut client,
        "SELECT p_checked(1)",
        "42501",
        "permission denied for function p_checked",
    );
    assert_query_error(
        &mut client,
        "SELECT * FROM s_checked(3)",
        "42501",
        "permission denied for function s_checked",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn procedure_execute_privileges_are_enforced() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE proc_app LOGIN; \
         CREATE PROCEDURE p_noop(a int) LANGUAGE plpgsql AS $$ BEGIN PERFORM 1; END $$;",
    );

    run(&mut client, "SET ROLE proc_app");
    let results = run(&mut client, "CALL p_noop(1)");
    assert_eq!(results[0].command_tag.as_deref(), Some("CALL"));

    run(&mut client, "RESET ROLE");
    run(
        &mut client,
        "REVOKE EXECUTE ON FUNCTION p_noop(int) FROM PUBLIC",
    );
    run(&mut client, "SET ROLE proc_app");
    assert_query_error(
        &mut client,
        "CALL p_noop(1)",
        "42501",
        "permission denied for function p_noop",
    );

    run(&mut client, "RESET ROLE");
    run(
        &mut client,
        "GRANT EXECUTE ON FUNCTION p_noop(int) TO proc_app",
    );
    run(&mut client, "SET ROLE proc_app");
    let results = run(&mut client, "CALL p_noop(1)");
    assert_eq!(results[0].command_tag.as_deref(), Some("CALL"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn database_connect_privileges_are_enforced_and_survive_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut admin = connect(&handle);

    run(
        &mut admin,
        "CREATE ROLE app4 LOGIN; CREATE ROLE app5 LOGIN;",
    );

    // The default (empty) database ACL lets PUBLIC connect.
    let mut first = connect_as(&handle, "app5").expect("default PUBLIC CONNECT allows app5");
    let rows = run(&mut first, "SELECT 1");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    first.close().expect("clean termination");

    let results = run(
        &mut admin,
        "REVOKE CONNECT ON DATABASE postgres FROM PUBLIC",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("REVOKE"));

    // The owner still connects.
    let owner = connect_as(&handle, "postgres").expect("owner can connect");
    owner.close().expect("clean termination");

    // Roles without an explicit grant are denied.
    let error = connect_as(&handle, "app5").expect_err("app5 lacks CONNECT");
    assert_eq!(error.sqlstate(), Some("42501"), "{error}");
    assert!(
        error.to_string().contains("permission denied for database postgres"),
        "{error}"
    );

    let results = run(
        &mut admin,
        "GRANT CONNECT ON DATABASE postgres TO app4",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));
    let mut granted = connect_as(&handle, "app4").expect("app4 has CONNECT");
    let rows = run(&mut granted, "SELECT 1");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    granted.close().expect("clean termination");
    admin.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut admin = connect(&handle);
    let granted = connect_as(&handle, "app4").expect("app4 CONNECT persists");
    granted.close().expect("clean termination");
    let error = connect_as(&handle, "app5").expect_err("app5 CONNECT revoke persists");
    assert_eq!(error.sqlstate(), Some("42501"), "{error}");
    let rows = run(&mut admin, "SELECT 1");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    admin.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn function_privileges_survive_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE restart_app LOGIN; \
         CREATE FUNCTION restart_fn(x int) RETURNS int LANGUAGE sql AS 'SELECT x + 1'; \
         REVOKE EXECUTE ON FUNCTION restart_fn(int) FROM PUBLIC; \
         GRANT EXECUTE ON FUNCTION restart_fn(int) TO restart_app;",
    );
    let rows = run(&mut client, "SELECT proacl FROM pg_proc WHERE proname::text = 'restart_fn'");
    let acl = text(&rows[0], 0, 0).expect("proacl");
    assert!(acl.contains("=X/"), "proacl was {acl}");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET ROLE restart_app");
    let rows = run(&mut client, "SELECT restart_fn(1)");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
