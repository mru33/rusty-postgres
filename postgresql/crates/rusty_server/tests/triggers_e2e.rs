//! End-to-end tests for row-level triggers.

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
            "rusty_server_triggers_{}_{}",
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
fn before_insert_trigger_modifies_new() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    let results = run(
        &mut client,
        "CREATE FUNCTION trg_up() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := upper(NEW.v); RETURN NEW; END $$",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE FUNCTION")
    );
    run(
        &mut client,
        "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_up()",
    );
    let results = run(&mut client, "INSERT INTO t VALUES (1, 'abc')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let results = run(&mut client, "SELECT v FROM t");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("ABC"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn after_insert_trigger_logs_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "CREATE TABLE log (msg text)");
    run(
        &mut client,
        "CREATE FUNCTION trg_log() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES ('ins ' || NEW.id::text); RETURN NULL; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg2 AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_log()",
    );
    let results = run(&mut client, "INSERT INTO t VALUES (2, 'x')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let results = run(&mut client, "SELECT msg FROM log");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("ins 2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn before_insert_trigger_returning_null_skips_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(
        &mut client,
        "CREATE FUNCTION trg_skip() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.id = 99 THEN RETURN NULL; END IF; RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg3 BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_skip()",
    );
    run(&mut client, "INSERT INTO t VALUES (1, 'keep')");
    run(&mut client, "INSERT INTO t VALUES (99, 'skip')");

    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = 99");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn before_update_trigger_uses_old_and_new() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'ABC')");
    run(
        &mut client,
        "CREATE FUNCTION trg_upd() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := OLD.v || '-' || NEW.v; RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION trg_upd()",
    );
    let results = run(&mut client, "UPDATE t SET v = 'y' WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));

    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("ABC-y"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn after_update_and_before_delete_triggers() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "CREATE TABLE log (msg text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    run(
        &mut client,
        "CREATE FUNCTION trg_after_upd() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES ('upd ' || NEW.id::text || ':' || OLD.v || '->' || NEW.v); RETURN NULL; END $$",
    );
    run(
        &mut client,
        "CREATE FUNCTION trg_before_del() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF OLD.id = 1 THEN RETURN NULL; END IF; RETURN OLD; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER t_upd AFTER UPDATE ON t FOR EACH ROW EXECUTE FUNCTION trg_after_upd()",
    );
    run(
        &mut client,
        "CREATE TRIGGER t_del BEFORE DELETE ON t FOR EACH ROW EXECUTE FUNCTION trg_before_del()",
    );

    run(&mut client, "UPDATE t SET v = 'z' WHERE id = 2");
    let results = run(&mut client, "SELECT msg FROM log");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("upd 2:b->z")
    );

    let results = run(&mut client, "DELETE FROM t WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 0"));
    let results = run(&mut client, "DELETE FROM t WHERE id = 2");
    assert_eq!(results[0].command_tag.as_deref(), Some("DELETE 1"));

    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("a"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn dropping_trigger_stops_firing() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "CREATE TABLE log (msg text)");
    run(
        &mut client,
        "CREATE FUNCTION trg_log() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES ('hit'); RETURN NULL; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_log()",
    );
    run(&mut client, "INSERT INTO t VALUES (1)");
    let results = run(&mut client, "SELECT count(*) FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(&mut client, "DROP TRIGGER trg ON t");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP TRIGGER"));
    run(&mut client, "INSERT INTO t VALUES (2)");
    let results = run(&mut client, "SELECT count(*) FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_trigger_catalog_lists_created_triggers() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(
        &mut client,
        "CREATE FUNCTION trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_fn()",
    );
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_trigger WHERE tgname = 'trg'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
