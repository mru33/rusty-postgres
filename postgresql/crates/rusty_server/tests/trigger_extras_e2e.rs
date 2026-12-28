//! End-to-end tests for SECURITY DEFINER triggers, replica/always trigger
//! firing modes and the `pg_event_trigger` virtual view.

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
            "rusty_server_trigger_extras_{}_{}",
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
fn security_definer_trigger_runs_as_owner() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE src (id int); \
         CREATE TABLE secret (id int); \
         GRANT INSERT ON src TO app; \
         CREATE FUNCTION trg_def() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$ \
           BEGIN INSERT INTO secret VALUES (NEW.id); RETURN NEW; END $$; \
         CREATE TRIGGER trg AFTER INSERT ON src FOR EACH ROW EXECUTE FUNCTION trg_def();",
    );

    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "SELECT * FROM secret",
        "42501",
        "permission denied for table secret",
    );
    run(&mut client, "INSERT INTO src VALUES (7)");
    run(&mut client, "RESET ROLE");

    let results = run(&mut client, "SELECT id FROM secret ORDER BY id");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn security_invoker_trigger_runs_as_caller() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE ROLE app LOGIN; \
         CREATE TABLE src (id int); \
         CREATE TABLE secret (id int); \
         GRANT INSERT ON src TO app; \
         CREATE FUNCTION trg_inv() RETURNS trigger LANGUAGE plpgsql SECURITY INVOKER AS $$ \
           BEGIN INSERT INTO secret VALUES (NEW.id); RETURN NEW; END $$; \
         CREATE FUNCTION trg_default() RETURNS trigger LANGUAGE plpgsql AS $$ \
           BEGIN INSERT INTO secret VALUES (NEW.id); RETURN NEW; END $$; \
         CREATE TRIGGER trg_inv AFTER INSERT ON src FOR EACH ROW EXECUTE FUNCTION trg_inv();",
    );

    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "INSERT INTO src VALUES (1)",
        "42501",
        "permission denied for table secret",
    );
    run(&mut client, "RESET ROLE");
    let results = run(&mut client, "SELECT count(*) FROM src");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    // A trigger function without SECURITY DEFINER defaults to SECURITY INVOKER.
    run(
        &mut client,
        "DROP TRIGGER trg_inv ON src; \
         CREATE TRIGGER trg_inv AFTER INSERT ON src FOR EACH ROW EXECUTE FUNCTION trg_default();",
    );
    run(&mut client, "SET ROLE app");
    assert_query_error(
        &mut client,
        "INSERT INTO src VALUES (2)",
        "42501",
        "permission denied for table secret",
    );
    run(&mut client, "RESET ROLE");
    let results = run(&mut client, "SELECT count(*) FROM secret");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn replica_and_always_trigger_modes_follow_session_replication_role() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int); \
         CREATE TABLE log (id int); \
         CREATE FUNCTION trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ \
           BEGIN INSERT INTO log VALUES (NEW.id); RETURN NEW; END $$; \
         CREATE TRIGGER trg AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_fn();",
    );

    let enabled = |client: &mut Client| -> String {
        let results = run(
            client,
            "SELECT tgenabled FROM pg_trigger WHERE tgname = 'trg'",
        );
        text(&results[0], 0, 0).unwrap_or_default()
    };
    let logged = |client: &mut Client| -> String {
        let results = run(client, "SELECT count(*) FROM log");
        text(&results[0], 0, 0).unwrap_or_default()
    };

    assert_eq!(enabled(&mut client), "O");
    run(&mut client, "INSERT INTO t VALUES (1)");
    assert_eq!(logged(&mut client), "1");

    // Origin triggers do not fire in a replica session.
    run(&mut client, "SET session_replication_role = replica");
    run(&mut client, "INSERT INTO t VALUES (2)");
    assert_eq!(logged(&mut client), "1");

    run(&mut client, "ALTER TABLE t ENABLE REPLICA TRIGGER trg");
    assert_eq!(enabled(&mut client), "R");
    run(&mut client, "INSERT INTO t VALUES (3)");
    assert_eq!(logged(&mut client), "2");
    run(&mut client, "SET session_replication_role = origin");
    run(&mut client, "INSERT INTO t VALUES (4)");
    assert_eq!(logged(&mut client), "2");

    run(&mut client, "ALTER TABLE t ENABLE ALWAYS TRIGGER trg");
    assert_eq!(enabled(&mut client), "A");
    run(&mut client, "INSERT INTO t VALUES (5)");
    assert_eq!(logged(&mut client), "3");
    run(&mut client, "SET session_replication_role = replica");
    run(&mut client, "INSERT INTO t VALUES (6)");
    assert_eq!(logged(&mut client), "4");
    run(&mut client, "SET session_replication_role = local");
    run(&mut client, "INSERT INTO t VALUES (7)");
    assert_eq!(logged(&mut client), "5");
    run(&mut client, "SET session_replication_role = origin");

    run(&mut client, "ALTER TABLE t ENABLE TRIGGER trg");
    assert_eq!(enabled(&mut client), "O");
    run(&mut client, "SET session_replication_role = local");
    run(&mut client, "INSERT INTO t VALUES (8)");
    assert_eq!(logged(&mut client), "6");
    run(&mut client, "SET session_replication_role = replica");
    run(&mut client, "INSERT INTO t VALUES (9)");
    assert_eq!(logged(&mut client), "6");
    run(&mut client, "SET session_replication_role = origin");

    // ALL/USER target every trigger regardless of its current mode.
    run(&mut client, "ALTER TABLE t ENABLE REPLICA TRIGGER trg");
    run(&mut client, "ALTER TABLE t DISABLE TRIGGER ALL");
    assert_eq!(enabled(&mut client), "D");
    run(&mut client, "INSERT INTO t VALUES (10)");
    assert_eq!(logged(&mut client), "6");
    run(&mut client, "ALTER TABLE t ENABLE REPLICA TRIGGER ALL");
    assert_eq!(enabled(&mut client), "R");
    run(&mut client, "ALTER TABLE t ENABLE TRIGGER USER");
    assert_eq!(enabled(&mut client), "O");
    run(&mut client, "INSERT INTO t VALUES (11)");
    assert_eq!(logged(&mut client), "7");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_event_trigger_view_reflects_event_triggers() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE FUNCTION et_fn() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
           BEGIN RETURN NULL; END $$; \
         CREATE EVENT TRIGGER et1 ON ddl_command_end EXECUTE FUNCTION et_fn();",
    );

    let results = run(
        &mut client,
        "SELECT evtname, evtevent, evtenabled FROM pg_event_trigger ORDER BY evtname",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("et1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("ddl_command_end"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("O"));

    let results = run(
        &mut client,
        "SELECT evtowner = (SELECT oid FROM pg_roles WHERE rolname = 'postgres'), \
                evtfoid = (SELECT oid FROM pg_proc WHERE proname = 'et_fn'), \
                evttags IS NULL \
         FROM pg_event_trigger WHERE evtname = 'et1'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t"));

    run(&mut client, "ALTER EVENT TRIGGER et1 DISABLE");
    let results = run(
        &mut client,
        "SELECT evtenabled FROM pg_event_trigger WHERE evtname = 'et1'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("D"));

    run(&mut client, "ALTER EVENT TRIGGER et1 ENABLE");
    let results = run(
        &mut client,
        "SELECT evtenabled FROM pg_event_trigger WHERE evtname = 'et1'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("O"));

    run(&mut client, "DROP EVENT TRIGGER et1");
    let results = run(&mut client, "SELECT count(*) FROM pg_event_trigger");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn replica_mode_and_event_trigger_view_persist_across_restart() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(
            &mut client,
            "CREATE TABLE t (id int); \
             CREATE TABLE log (id int); \
             CREATE FUNCTION trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ \
               BEGIN INSERT INTO log VALUES (NEW.id); RETURN NEW; END $$; \
             CREATE TRIGGER trg AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_fn(); \
             ALTER TABLE t ENABLE REPLICA TRIGGER trg; \
             CREATE FUNCTION et_fn() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
               BEGIN RETURN NULL; END $$; \
             CREATE EVENT TRIGGER et_persist ON ddl_command_end EXECUTE FUNCTION et_fn();",
        );
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(
        &mut client,
        "SELECT tgenabled FROM pg_trigger WHERE tgname = 'trg'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("R"));
    let results = run(
        &mut client,
        "SELECT evtname, evtevent, evtenabled, \
                evtowner = (SELECT oid FROM pg_roles WHERE rolname = 'postgres') \
         FROM pg_event_trigger ORDER BY evtname",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("et_persist"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("ddl_command_end"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("O"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("t"));

    run(&mut client, "SET session_replication_role = replica");
    run(&mut client, "INSERT INTO t VALUES (1)");
    let results = run(&mut client, "SELECT count(*) FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    run(&mut client, "SET session_replication_role = origin");
    run(&mut client, "INSERT INTO t VALUES (2)");
    let results = run(&mut client, "SELECT count(*) FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
