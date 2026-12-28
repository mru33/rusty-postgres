//! End-to-end tests for trigger WHEN conditions, statement triggers and
//! ENABLE/DISABLE TRIGGER.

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
            "rusty_server_triggers_advanced_{}_{}",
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
fn when_condition_on_before_insert_skips_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "CREATE TABLE log (v text)");
    run(
        &mut client,
        "CREATE FUNCTION trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES ('r' || NEW.id::text); RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW WHEN (NEW.id > 1) EXECUTE FUNCTION trg_fn()",
    );
    let results = run(&mut client, "INSERT INTO t VALUES (3,'c'),(0,'z')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 2"));

    let results = run(&mut client, "SELECT v FROM log ORDER BY v");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("r3"));

    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
}

#[test]
fn when_condition_on_update_uses_old_and_new() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "CREATE TABLE log (v text)");
    run(
        &mut client,
        "CREATE FUNCTION trg_upd_log() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (OLD.v || '->' || NEW.v); RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg_upd BEFORE UPDATE ON t FOR EACH ROW WHEN (OLD.v <> NEW.v) EXECUTE FUNCTION trg_upd_log()",
    );
    run(&mut client, "INSERT INTO t VALUES (1, 'a')");

    run(&mut client, "UPDATE t SET v = 'a' WHERE id = 1");
    let results = run(&mut client, "SELECT count(*) FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "UPDATE t SET v = 'b' WHERE id = 1");
    let results = run(&mut client, "SELECT v FROM log ORDER BY v");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("a->b"));
}

#[test]
fn when_condition_referencing_unavailable_row_errors() {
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
        "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW WHEN (OLD.id > 1) EXECUTE FUNCTION trg_fn()",
    );
    let error = client
        .simple_query("INSERT INTO t VALUES (1)")
        .expect_err("OLD is not available in INSERT triggers");
    assert_eq!(error.sqlstate(), Some("55000"));
}

#[test]
fn statement_level_after_trigger_fires_once_per_statement() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "CREATE TABLE log2 (v text)");
    run(
        &mut client,
        "CREATE FUNCTION trg_stmt() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log2 VALUES (TG_LEVEL || ':' || TG_OP); RETURN NULL; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER st1 AFTER INSERT ON t FOR EACH STATEMENT EXECUTE FUNCTION trg_stmt()",
    );
    run(&mut client, "INSERT INTO t VALUES (10,'a'),(11,'b')");

    let results = run(&mut client, "SELECT v FROM log2 ORDER BY v");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("STATEMENT:INSERT")
    );

    run(&mut client, "INSERT INTO t VALUES (12,'c')");
    let results = run(&mut client, "SELECT count(*) FROM log2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
}

#[test]
fn statement_level_before_trigger_fires_once() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "CREATE TABLE log (v text)");
    run(
        &mut client,
        "CREATE FUNCTION trg_stmt_before() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (TG_LEVEL || ':' || TG_WHEN || ':' || TG_OP); RETURN NULL; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER st_b BEFORE INSERT ON t FOR EACH STATEMENT EXECUTE FUNCTION trg_stmt_before()",
    );
    run(&mut client, "INSERT INTO t VALUES (1),(2)");

    let results = run(&mut client, "SELECT v FROM log ORDER BY v");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("STATEMENT:BEFORE:INSERT")
    );
}

#[test]
fn enable_and_disable_trigger() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "CREATE TABLE log (v text)");
    run(
        &mut client,
        "CREATE FUNCTION trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES ('r' || NEW.id::text); RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_fn()",
    );
    run(&mut client, "INSERT INTO t VALUES (1,'a')");

    let results = run(&mut client, "ALTER TABLE t DISABLE TRIGGER trg");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));
    let results = run(
        &mut client,
        "SELECT tgenabled FROM pg_trigger WHERE tgname = 'trg'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("D"));

    run(&mut client, "INSERT INTO t VALUES (2,'b')");
    let results = run(&mut client, "SELECT count(*) FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(&mut client, "ALTER TABLE t ENABLE TRIGGER trg");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLE"));
    let results = run(
        &mut client,
        "SELECT tgenabled FROM pg_trigger WHERE tgname = 'trg'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("O"));
    run(&mut client, "INSERT INTO t VALUES (3,'c')");
    let results = run(&mut client, "SELECT count(*) FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "ALTER TABLE t DISABLE TRIGGER ALL");
    let results = run(
        &mut client,
        "SELECT tgenabled FROM pg_trigger WHERE tgname = 'trg'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("D"));
    run(&mut client, "INSERT INTO t VALUES (4,'d')");
    let results = run(&mut client, "SELECT count(*) FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "ALTER TABLE t ENABLE TRIGGER ALL");
    let results = run(
        &mut client,
        "SELECT tgenabled FROM pg_trigger WHERE tgname = 'trg'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("O"));
    run(&mut client, "INSERT INTO t VALUES (5,'e')");
    let results = run(&mut client, "SELECT count(*) FROM log");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    run(&mut client, "ALTER TABLE t DISABLE TRIGGER USER");
    let results = run(
        &mut client,
        "SELECT tgenabled FROM pg_trigger WHERE tgname = 'trg'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("D"));
    run(&mut client, "ALTER TABLE t ENABLE TRIGGER USER");
    let results = run(
        &mut client,
        "SELECT tgenabled FROM pg_trigger WHERE tgname = 'trg'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("O"));

    let error = client
        .simple_query("ALTER TABLE t ENABLE TRIGGER nope")
        .expect_err("missing trigger");
    assert_eq!(error.sqlstate(), Some("42704"));
}

#[test]
fn existing_row_trigger_behaviors_still_work() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "CREATE TABLE log (v text)");
    run(
        &mut client,
        "CREATE FUNCTION trg_up() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := upper(NEW.v); RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE FUNCTION trg_skip() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.id = 99 THEN RETURN NULL; END IF; RETURN NEW; END $$",
    );
    run(
        &mut client,
        "CREATE FUNCTION trg_del() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES ('del ' || OLD.id::text); RETURN OLD; END $$",
    );
    run(
        &mut client,
        "CREATE TRIGGER up BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_up()",
    );
    run(
        &mut client,
        "CREATE TRIGGER trg_skip BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg_skip()",
    );
    run(
        &mut client,
        "CREATE TRIGGER del BEFORE DELETE ON t FOR EACH ROW EXECUTE FUNCTION trg_del()",
    );

    run(&mut client, "INSERT INTO t VALUES (1, 'abc')");
    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("ABC"));

    let results = run(&mut client, "INSERT INTO t VALUES (99, 'skip')");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 0"));
    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = 99");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "DELETE FROM t WHERE id = 1");
    let results = run(&mut client, "SELECT v FROM log ORDER BY v");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("del 1"));
}
