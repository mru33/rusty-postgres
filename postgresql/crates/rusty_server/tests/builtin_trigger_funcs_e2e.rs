//! End-to-end tests for the built-in trigger functions.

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
            "rusty_server_builtin_trigger_funcs_{}_{}",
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
fn tsvector_update_trigger_maintains_column_on_insert_and_update() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE docs (id int, title text, body text, tsv tsvector)",
    );
    run(
        &mut client,
        "CREATE TRIGGER docs_tsv BEFORE INSERT OR UPDATE ON docs FOR EACH ROW \
         EXECUTE FUNCTION tsvector_update_trigger(tsv, 'pg_catalog.english', title, body)",
    );
    let results = run(
        &mut client,
        "INSERT INTO docs VALUES (1, 'Hello', 'World', NULL)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let results = run(&mut client, "SELECT tsv IS NOT NULL FROM docs");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT tsv @@ to_tsquery('english', 'hello') FROM docs",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(&mut client, "SELECT tsv::text FROM docs");
    let rendered = text(&results[0], 0, 0).expect("tsv text");
    assert!(
        rendered.contains("hello") && rendered.contains("world"),
        "unexpected tsvector: {rendered}"
    );

    let results = run(
        &mut client,
        "UPDATE docs SET title = 'Goodbye' WHERE id = 1",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));

    let results = run(
        &mut client,
        "SELECT tsv @@ to_tsquery('english', 'goodbye') FROM docs",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT tsv @@ to_tsquery('english', 'hello') FROM docs",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn tsvector_update_trigger_treats_null_columns_as_empty() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE docs (id int, title text, body text, tsv tsvector)",
    );
    run(
        &mut client,
        "CREATE TRIGGER docs_tsv BEFORE INSERT OR UPDATE ON docs FOR EACH ROW \
         EXECUTE FUNCTION tsvector_update_trigger(tsv, 'english', title, body)",
    );
    let results = run(
        &mut client,
        "INSERT INTO docs VALUES (2, NULL, 'Body', NULL)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let results = run(
        &mut client,
        "SELECT tsv @@ to_tsquery('english', 'body') FROM docs WHERE id = 2",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(&mut client, "SELECT tsv::text FROM docs WHERE id = 2");
    let rendered = text(&results[0], 0, 0).expect("tsv text");
    assert!(rendered.contains("bodi"), "unexpected tsvector: {rendered}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn tsvector_update_trigger_column_reads_config_from_new_row() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE docs2 (id int, lang text, title text, body text, tsv tsvector)",
    );
    run(
        &mut client,
        "CREATE TRIGGER docs2_tsv BEFORE INSERT OR UPDATE ON docs2 FOR EACH ROW \
         EXECUTE FUNCTION tsvector_update_trigger_column(tsv, lang, title, body)",
    );
    let results = run(
        &mut client,
        "INSERT INTO docs2 VALUES (1, 'english', 'Rust', 'Database', NULL)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));

    let results = run(
        &mut client,
        "SELECT tsv @@ to_tsquery('english', 'rust') FROM docs2",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "UPDATE docs2 SET lang = 'simple', title = 'System' WHERE id = 1",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));

    let results = run(
        &mut client,
        "SELECT tsv @@ to_tsquery('simple', 'system') FROM docs2",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(
        &mut client,
        "SELECT tsv @@ to_tsquery('simple', 'rust') FROM docs2",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn suppress_redundant_updates_trigger_skips_unchanged_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, v text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a')");
    run(
        &mut client,
        "CREATE TRIGGER no_change BEFORE UPDATE ON t FOR EACH ROW \
         EXECUTE FUNCTION suppress_redundant_updates_trigger()",
    );

    let results = run(&mut client, "UPDATE t SET v = 'a' WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 0"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("a"));

    let results = run(&mut client, "UPDATE t SET v = 'b' WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));
    let results = run(&mut client, "SELECT v FROM t WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("b"));

    // Unchanged NULL columns also compare equal.
    run(&mut client, "CREATE TABLE tn (id int, v text)");
    run(&mut client, "INSERT INTO tn VALUES (1, NULL)");
    run(
        &mut client,
        "CREATE TRIGGER tn_no_change BEFORE UPDATE ON tn FOR EACH ROW \
         EXECUTE FUNCTION suppress_redundant_updates_trigger()",
    );
    let results = run(&mut client, "UPDATE tn SET v = NULL WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 0"));
    let results = run(&mut client, "UPDATE tn SET v = 'x' WHERE id = 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("UPDATE 1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn builtin_trigger_functions_are_visible_in_pg_proc() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE proname IN \
         ('tsvector_update_trigger', 'tsvector_update_trigger_column', \
          'suppress_redundant_updates_trigger')",
    );
    let count: i64 = text(&results[0], 0, 0)
        .expect("count value")
        .parse()
        .expect("count is an integer");
    assert!(
        count >= 3,
        "expected 3 built-in trigger functions, got {count}"
    );

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_proc WHERE proname = 'tsvector_update_trigger' \
         AND prorettype = 2279::oid",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn tsvector_update_trigger_works_with_heap_storage() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET default_table_access_method = 'heap'");
    run(
        &mut client,
        "CREATE TABLE docs_heap (id int, title text, body text, tsv tsvector)",
    );
    run(
        &mut client,
        "CREATE TRIGGER docs_heap_tsv BEFORE INSERT OR UPDATE ON docs_heap FOR EACH ROW \
         EXECUTE FUNCTION tsvector_update_trigger(tsv, 'english', title, body)",
    );
    run(
        &mut client,
        "INSERT INTO docs_heap VALUES (1, 'Heap', 'Storage', NULL)",
    );
    let results = run(
        &mut client,
        "SELECT tsv @@ to_tsquery('english', 'storage') FROM docs_heap",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn builtin_trigger_functions_cannot_be_called_as_scalar() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let error = client
        .simple_query("SELECT tsvector_update_trigger()")
        .expect_err("trigger functions cannot run as scalar functions");
    assert_eq!(error.sqlstate(), Some("0A000"));
    assert!(
        error.to_string().contains("built-in trigger function"),
        "unexpected error: {error}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn builtin_trigger_missing_column_reports_undefined_column() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE bad (id int, tsv tsvector)");
    run(
        &mut client,
        "CREATE TRIGGER bad_tsv BEFORE INSERT ON bad FOR EACH ROW \
         EXECUTE FUNCTION tsvector_update_trigger(tsv, 'english', missing_col)",
    );
    let error = client
        .simple_query("INSERT INTO bad VALUES (1, NULL)")
        .expect_err("missing trigger column is an error");
    assert_eq!(error.sqlstate(), Some("42703"));
    let message = error.to_string();
    assert!(
        message.contains("column \"missing_col\" of relation \"bad\" does not exist"),
        "unexpected error: {message}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
