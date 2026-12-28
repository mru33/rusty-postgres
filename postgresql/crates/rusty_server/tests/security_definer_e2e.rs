//! End-to-end tests for SECURITY DEFINER and SECURITY INVOKER functions.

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
            "rusty_server_security_definer_{}_{}",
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
fn sql_security_definer_runs_as_owner_and_invoker_runs_as_caller() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE secret (id int); \
         INSERT INTO secret VALUES (1), (2); \
         CREATE FUNCTION peek() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT count(*) FROM secret'; \
         CREATE FUNCTION peek_inv() RETURNS int LANGUAGE sql SECURITY INVOKER AS 'SELECT count(*) FROM secret';",
    );

    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "SELECT * FROM secret",
        "42501",
        "permission denied for table secret",
    );
    let rows = run(&mut client, "SELECT peek()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));
    assert_query_error(
        &mut client,
        "SELECT peek_inv()",
        "42501",
        "permission denied for table secret",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sql_security_definer_uses_non_superuser_owner() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE ROLE owner2 LOGIN; \
         CREATE TABLE secret (id int); \
         INSERT INTO secret VALUES (1), (2); \
         GRANT SELECT ON secret TO owner2; \
         GRANT CREATE ON SCHEMA public TO owner2;",
    );
    run(
        &mut client,
        "SET ROLE owner2; \
         CREATE FUNCTION peek_owner() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT count(*) FROM secret'; \
         RESET ROLE;",
    );

    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT peek_owner()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn plpgsql_security_definer_and_invoker_table_privileges() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE secret (id int); \
         INSERT INTO secret VALUES (1), (2); \
         CREATE FUNCTION peek_pl() RETURNS int LANGUAGE plpgsql SECURITY DEFINER AS $$ \
           DECLARE n int; BEGIN SELECT count(*) INTO n FROM secret; RETURN n; END $$; \
         CREATE FUNCTION peek_pl_inv() RETURNS int LANGUAGE plpgsql SECURITY INVOKER AS $$ \
           DECLARE n int; BEGIN SELECT count(*) INTO n FROM secret; RETURN n; END $$;",
    );

    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT peek_pl()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));
    assert_query_error(
        &mut client,
        "SELECT peek_pl_inv()",
        "42501",
        "permission denied for table secret",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn current_user_reflects_effective_function_role() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE FUNCTION who() RETURNS text LANGUAGE sql SECURITY DEFINER AS 'SELECT current_user::text'; \
         CREATE FUNCTION who_inv() RETURNS text LANGUAGE sql SECURITY INVOKER AS 'SELECT current_user::text'; \
         CREATE FUNCTION who_pl() RETURNS text LANGUAGE plpgsql SECURITY DEFINER AS $$ \
           DECLARE who text; BEGIN SELECT current_user::text INTO who; RETURN who; END $$; \
         CREATE FUNCTION who_pl_inv() RETURNS text LANGUAGE plpgsql SECURITY INVOKER AS $$ \
           DECLARE who text; BEGIN SELECT current_user::text INTO who; RETURN who; END $$;",
    );

    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT who()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("postgres"));
    let rows = run(&mut client, "SELECT who_inv()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("app"));
    let rows = run(&mut client, "SELECT who_pl()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("postgres"));
    let rows = run(&mut client, "SELECT who_pl_inv()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("app"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn nested_security_definer_propagates_effective_user() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE secret (id int); \
         INSERT INTO secret VALUES (1), (2); \
         CREATE FUNCTION secret_count() RETURNS int LANGUAGE sql SECURITY INVOKER AS 'SELECT count(*) FROM secret'; \
         CREATE FUNCTION nested_definer() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT secret_count()'; \
         CREATE FUNCTION pl_inner() RETURNS int LANGUAGE plpgsql SECURITY INVOKER AS $$ \
           DECLARE n int; BEGIN SELECT count(*) INTO n FROM secret; RETURN n; END $$; \
         CREATE FUNCTION nested_pl_definer() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT pl_inner()';",
    );

    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT nested_definer()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));
    let rows = run(&mut client, "SELECT nested_pl_definer()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));
    assert_query_error(
        &mut client,
        "SELECT secret_count()",
        "42501",
        "permission denied for table secret",
    );
    assert_query_error(
        &mut client,
        "SELECT pl_inner()",
        "42501",
        "permission denied for table secret",
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn execute_privilege_is_checked_for_caller_of_security_definer() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE secret (id int); \
         INSERT INTO secret VALUES (1), (2); \
         CREATE FUNCTION peek() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT count(*) FROM secret'; \
         REVOKE EXECUTE ON FUNCTION peek() FROM PUBLIC;",
    );

    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "SELECT peek()",
        "42501",
        "permission denied for function peek",
    );

    run(&mut client, "RESET ROLE");
    run(&mut client, "GRANT EXECUTE ON FUNCTION peek() TO app");
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT peek()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn procedure_security_definer_uses_owner_privileges() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE secret (id int); \
         INSERT INTO secret VALUES (1), (2); \
         CREATE TABLE probe (n int); \
         GRANT INSERT ON probe TO app; \
         CREATE PROCEDURE fill_pl() LANGUAGE plpgsql SECURITY DEFINER AS $$ \
           BEGIN INSERT INTO probe SELECT count(*)::int FROM secret; END $$; \
         CREATE PROCEDURE fill_pl_inv() LANGUAGE plpgsql SECURITY INVOKER AS $$ \
           BEGIN INSERT INTO probe SELECT count(*)::int FROM secret; END $$; \
         CREATE PROCEDURE fill_sql() LANGUAGE sql SECURITY DEFINER AS 'INSERT INTO probe SELECT count(*)::int FROM secret';",
    );

    run(&mut client, "SET ROLE app");
    run(&mut client, "CALL fill_pl()");
    assert_query_error(
        &mut client,
        "CALL fill_pl_inv()",
        "42501",
        "permission denied for table secret",
    );
    run(&mut client, "CALL fill_sql()");

    run(&mut client, "RESET ROLE");
    let rows = run(&mut client, "SELECT n FROM probe ORDER BY n");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&rows[0], 1, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn security_definer_survives_restart() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(
            &mut client,
            "CREATE ROLE app LOGIN; \
             CREATE TABLE secret (id int); \
             INSERT INTO secret VALUES (1), (2); \
             CREATE FUNCTION peek() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT count(*) FROM secret';",
        );
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET ROLE app");
    let rows = run(&mut client, "SELECT peek()");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("2"));
    assert_query_error(
        &mut client,
        "SELECT * FROM secret",
        "42501",
        "permission denied for table secret",
    );
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
