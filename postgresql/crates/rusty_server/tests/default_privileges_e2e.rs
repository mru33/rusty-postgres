//! End-to-end tests for `ALTER DEFAULT PRIVILEGES`.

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
            "rusty_server_default_privileges_{}_{}",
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
fn table_default_privileges_apply_to_new_tables() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE before_default (id int); \
         INSERT INTO before_default VALUES (1);",
    );

    // Without a default privilege, a newly created table is owner-only.
    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "SELECT * FROM before_default",
        "42501",
        "permission denied for table before_default",
    );
    run(&mut client, "RESET ROLE");

    let results = run(
        &mut client,
        "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO app",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER DEFAULT PRIVILEGES")
    );

    run(
        &mut client,
        "CREATE TABLE t (id int); INSERT INTO t VALUES (1);",
    );
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM t");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    // Only SELECT was granted.
    assert_query_error(
        &mut client,
        "INSERT INTO t VALUES (2)",
        "42501",
        "permission denied for table t",
    );
    run(&mut client, "RESET ROLE");

    // Previously created tables are unaffected.
    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "SELECT * FROM before_default",
        "42501",
        "permission denied for table before_default",
    );
    run(&mut client, "RESET ROLE");

    let rows = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 't'",
    );
    let acl = text(&rows[0], 0, 0).expect("relacl");
    assert!(acl.contains("=r/"), "relacl was {acl}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn default_privileges_are_scoped_to_creating_role() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE ROLE owner2 LOGIN; \
         GRANT CREATE ON SCHEMA public TO owner2; \
         ALTER DEFAULT PRIVILEGES FOR ROLE owner2 IN SCHEMA public \
             GRANT SELECT ON TABLES TO app;",
    );

    // A table created by postgres does not get owner2's defaults.
    run(
        &mut client,
        "CREATE TABLE t2 (id int); INSERT INTO t2 VALUES (1);",
    );
    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "SELECT * FROM t2",
        "42501",
        "permission denied for table t2",
    );
    run(&mut client, "RESET ROLE");

    // A table created by owner2 gets the default.
    run(
        &mut client,
        "SET ROLE owner2; \
         CREATE TABLE t3 (id int); \
         INSERT INTO t3 VALUES (7); \
         RESET ROLE;",
    );
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM t3");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("7"));
    run(&mut client, "RESET ROLE");

    // Defaults without FOR ROLE use the current role at creation time.
    run(
        &mut client,
        "CREATE ROLE owner3 LOGIN; \
         GRANT CREATE ON SCHEMA public TO owner3; \
         SET ROLE owner3; \
         ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO app; \
         RESET ROLE; \
         SET ROLE owner3; \
         CREATE TABLE t4 (id int); \
         INSERT INTO t4 VALUES (9); \
         RESET ROLE;",
    );
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM t4");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("9"));
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn default_privileges_are_scoped_to_schema() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE SCHEMA s1; \
         GRANT USAGE ON SCHEMA s1 TO app; \
         ALTER DEFAULT PRIVILEGES IN SCHEMA s1 GRANT SELECT ON TABLES TO app; \
         CREATE TABLE s1.t4 (id int); \
         INSERT INTO s1.t4 VALUES (4); \
         CREATE TABLE public.t5 (id int); \
         INSERT INTO public.t5 VALUES (5);",
    );

    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM s1.t4");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("4"));
    assert_query_error(
        &mut client,
        "SELECT * FROM public.t5",
        "42501",
        "permission denied for table t5",
    );
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn function_default_privileges_grant_and_revoke_public_execute() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE ROLE app3 LOGIN;");
    let results = run(
        &mut client,
        "ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public \
         REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER DEFAULT PRIVILEGES")
    );
    run(
        &mut client,
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1';",
    );

    // PUBLIC EXECUTE was removed from the default for new functions.
    run(&mut client, "SET ROLE app3");
    assert_query_error(
        &mut client,
        "SELECT f()",
        "42501",
        "permission denied for function f",
    );
    run(&mut client, "RESET ROLE");

    let results = run(
        &mut client,
        "ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public \
         GRANT EXECUTE ON FUNCTIONS TO app3",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER DEFAULT PRIVILEGES")
    );
    run(
        &mut client,
        "CREATE FUNCTION g() RETURNS int LANGUAGE sql AS 'SELECT 2';",
    );
    run(&mut client, "SET ROLE app3");
    let rows = run(&mut client, "SELECT g()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));
    // PUBLIC still lacks EXECUTE on the newly created function.
    assert_query_error(
        &mut client,
        "SELECT f()",
        "42501",
        "permission denied for function f",
    );
    run(&mut client, "RESET ROLE");

    // Restoring PUBLIC EXECUTE default applies to later functions only.
    run(
        &mut client,
        "ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public \
         GRANT EXECUTE ON FUNCTIONS TO PUBLIC; \
         CREATE FUNCTION h() RETURNS int LANGUAGE sql AS 'SELECT 3'; \
         CREATE ROLE app4 LOGIN;",
    );
    run(&mut client, "SET ROLE app4");
    let rows = run(&mut client, "SELECT h()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("3"));
    assert_query_error(
        &mut client,
        "SELECT f()",
        "42501",
        "permission denied for function f",
    );
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sequence_default_privileges_apply_to_new_sequences() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE ROLE app LOGIN;");
    let results = run(
        &mut client,
        "ALTER DEFAULT PRIVILEGES IN SCHEMA public \
         GRANT USAGE, SELECT ON SEQUENCES TO app",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER DEFAULT PRIVILEGES")
    );
    let results = run(&mut client, "CREATE SEQUENCE seq");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE SEQUENCE"));

    let rows = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'seq'",
    );
    let acl = text(&rows[0], 0, 0).expect("relacl");
    assert!(acl.contains("rU/"), "relacl was {acl}");

    // TABLES defaults do not apply to sequences.
    run(
        &mut client,
        "ALTER DEFAULT PRIVILEGES IN SCHEMA public \
         GRANT INSERT ON TABLES TO app; \
         CREATE SEQUENCE seq2;",
    );
    let rows = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'seq2'",
    );
    let acl = text(&rows[0], 0, 0).expect("relacl");
    assert!(acl.contains("rU/"), "relacl was {acl}");
    assert!(!acl.contains("=a/"), "relacl was {acl}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn revoking_default_privilege_removes_future_grant() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO app; \
         CREATE TABLE granted (id int); \
         INSERT INTO granted VALUES (1);",
    );
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM granted");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    run(&mut client, "RESET ROLE");

    let results = run(
        &mut client,
        "ALTER DEFAULT PRIVILEGES IN SCHEMA public REVOKE SELECT ON TABLES FROM app",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER DEFAULT PRIVILEGES")
    );
    run(
        &mut client,
        "CREATE TABLE t6 (id int); INSERT INTO t6 VALUES (1);",
    );

    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "SELECT * FROM t6",
        "42501",
        "permission denied for table t6",
    );
    // The earlier table kept its explicit ACL.
    let rows = run(&mut client, "SELECT id FROM granted");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn default_privileges_survive_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public \
             GRANT SELECT ON TABLES TO app;",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        "CREATE TABLE persisted (id int); \
         INSERT INTO persisted VALUES (42);",
    );
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM persisted");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("42"));
    run(&mut client, "RESET ROLE");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn defaults_apply_to_views_ctas_matviews_and_grant_option_forms() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE ROLE app LOGIN;");
    let results = run(
        &mut client,
        "ALTER DEFAULT PRIVILEGES FOR USER postgres IN SCHEMA public \
         GRANT ALL PRIVILEGES ON TABLES TO app WITH GRANT OPTION",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER DEFAULT PRIVILEGES")
    );
    run(
        &mut client,
        "CREATE TABLE base (id int); \
         INSERT INTO base VALUES (1); \
         CREATE VIEW v AS SELECT id FROM base; \
         CREATE MATERIALIZED VIEW mv AS SELECT id FROM base; \
         CREATE TABLE ctas AS SELECT id FROM base;",
    );

    run(&mut client, "SET ROLE app");
    for name in ["v", "mv", "ctas"] {
        let rows = run(&mut client, &format!("SELECT id FROM {name}"));
        assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    }
    run(&mut client, "INSERT INTO base VALUES (2)");
    run(&mut client, "RESET ROLE");

    // Removing the grant option keeps the privilege itself.
    let results = run(
        &mut client,
        "ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public \
         REVOKE GRANT OPTION FOR SELECT ON TABLES FROM app",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER DEFAULT PRIVILEGES")
    );
    run(
        &mut client,
        "CREATE TABLE after_revoke (id int); \
         INSERT INTO after_revoke VALUES (3);",
    );
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT id FROM after_revoke");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("3"));
    run(&mut client, "RESET ROLE");

    // TYPES and SCHEMAS parse but are not ACL-backed here.
    assert_query_error(
        &mut client,
        "ALTER DEFAULT PRIVILEGES GRANT USAGE ON TYPES TO app",
        "0A000",
        "ALTER DEFAULT PRIVILEGES ON TYPES",
    );
    assert_query_error(
        &mut client,
        "ALTER DEFAULT PRIVILEGES GRANT USAGE ON SCHEMAS TO app",
        "0A000",
        "ALTER DEFAULT PRIVILEGES ON SCHEMAS",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn default_privileges_reject_unknown_roles_and_schemas() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE ROLE app LOGIN;");
    assert_query_error(
        &mut client,
        "ALTER DEFAULT PRIVILEGES FOR ROLE missing GRANT SELECT ON TABLES TO app",
        "42704",
        "role \"missing\" does not exist",
    );
    assert_query_error(
        &mut client,
        "ALTER DEFAULT PRIVILEGES IN SCHEMA missing GRANT SELECT ON TABLES TO app",
        "3F000",
        "schema \"missing\" does not exist",
    );
    assert_query_error(
        &mut client,
        "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO missing",
        "42704",
        "role \"missing\" does not exist",
    );
    let error = client
        .simple_query("ALTER DEFAULT PRIVILEGES GRANT EXECUTE ON TABLES TO app")
        .expect_err("invalid privilege for tables");
    assert_eq!(error.sqlstate(), Some("42601"), "{error}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
