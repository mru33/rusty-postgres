//! End-to-end tests for COPY FROM integrity enforcement.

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
            "rusty_server_copy_enforcement_{}_{}",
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
fn copy_enforces_foreign_keys() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE parent (id int PRIMARY KEY); \
         INSERT INTO parent VALUES (1); \
         CREATE TABLE child (id int, pid int REFERENCES parent(id));",
    );

    client
        .copy_in("COPY child FROM STDIN", b"0\t1\n")
        .expect("valid child row copies");
    let check = run(&mut client, "SELECT count(*) FROM child");
    assert_eq!(text(&check[0], 0, 0).as_deref(), Some("1"));

    let error = client
        .copy_in("COPY child FROM STDIN", b"1\t999\n")
        .expect_err("missing parent violates foreign key");
    assert_eq!(error.sqlstate(), Some("23503"));
    assert!(
        error.to_string().contains("violates foreign key constraint"),
        "unexpected error: {error}"
    );

    let check = run(&mut client, "SELECT count(*) FROM child");
    assert_eq!(text(&check[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_runs_before_insert_row_trigger() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int, v text); \
         CREATE FUNCTION trg_up() RETURNS trigger LANGUAGE plpgsql AS $$ \
           BEGIN NEW.v := upper(NEW.v); RETURN NEW; END $$; \
         CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_up();",
    );

    client
        .copy_in("COPY t FROM STDIN", b"1\tabc\n2\tdef\n")
        .expect("copy through before trigger");

    let rows = run(&mut client, "SELECT id, v FROM t ORDER BY id");
    assert_eq!(rows[0].rows.len(), 2);
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&rows[0], 0, 1).as_deref(), Some("ABC"));
    assert_eq!(text(&rows[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&rows[0], 1, 1).as_deref(), Some("DEF"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_runs_after_row_and_statement_triggers() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int); \
         CREATE TABLE log (msg text); \
         CREATE FUNCTION trg_row() RETURNS trigger LANGUAGE plpgsql AS $$ \
           BEGIN INSERT INTO log VALUES ('row:' || NEW.id::text); RETURN NEW; END $$; \
         CREATE FUNCTION trg_stmt() RETURNS trigger LANGUAGE plpgsql AS $$ \
           BEGIN INSERT INTO log VALUES ('stmt:' || TG_LEVEL::text); RETURN NULL; END $$; \
         CREATE TRIGGER tr AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_row(); \
         CREATE TRIGGER ts BEFORE INSERT ON t FOR EACH STATEMENT EXECUTE FUNCTION trg_stmt();",
    );

    client
        .copy_in("COPY t FROM STDIN", b"1\n2\n")
        .expect("copy fires row and statement triggers");

    let rows = run(&mut client, "SELECT msg FROM log ORDER BY msg");
    assert_eq!(rows[0].rows.len(), 3);
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("row:1"));
    assert_eq!(text(&rows[0], 1, 0).as_deref(), Some("row:2"));
    assert_eq!(text(&rows[0], 2, 0).as_deref(), Some("stmt:STATEMENT"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_before_trigger_returning_null_skips_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE t (id int); \
         CREATE FUNCTION trg_skip() RETURNS trigger LANGUAGE plpgsql AS $$ \
           BEGIN IF NEW.id = 2 THEN RETURN NULL; END IF; RETURN NEW; END $$; \
         CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_skip();",
    );

    client
        .copy_in("COPY t FROM STDIN", b"1\n2\n")
        .expect("copy skips one row");

    let rows = run(&mut client, "SELECT id FROM t ORDER BY id");
    assert_eq!(rows[0].rows.len(), 1);
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_enforces_rls_with_check() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE sec (id int); \
         CREATE ROLE app LOGIN; \
         GRANT INSERT ON sec TO app; \
         ALTER TABLE sec ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY ins ON sec FOR INSERT TO app WITH CHECK (id > 0);",
    );
    run(&mut client, "SET ROLE app");

    let error = client
        .copy_in("COPY sec FROM STDIN", b"0\n")
        .expect_err("row violating WITH CHECK fails");
    assert_eq!(error.sqlstate(), Some("42501"));
    assert!(
        error
            .to_string()
            .contains("new row violates row-level security policy for table \"sec\""),
        "unexpected error: {error}"
    );

    client
        .copy_in("COPY sec FROM STDIN", b"1\n")
        .expect("row satisfying WITH CHECK copies");

    run(&mut client, "RESET ROLE");
    let check = run(&mut client, "SELECT count(*) FROM sec");
    assert_eq!(text(&check[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_to_still_works() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    client
        .copy_in("COPY t FROM STDIN", b"1\tone\n2\ttwo\n")
        .expect("copy in");
    let out = client
        .copy_out("COPY t TO STDOUT")
        .expect("copy out");
    let text_out = String::from_utf8(out.data).expect("utf-8 copy");
    assert_eq!(text_out, "1\tone\n2\ttwo\n");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
