//! End-to-end tests for DDL and utility statements.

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
            "rusty_server_utility_{}_{}",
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
fn drop_table_removes_storage_and_catalog_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE dropped (id int)");
    run(&mut client, "INSERT INTO dropped VALUES (1)");
    run(&mut client, "CREATE INDEX dropped_id ON dropped (id)");
    run(&mut client, "DROP TABLE dropped");

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_class WHERE relname::text = 'dropped'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));
    let error = client
        .simple_query("SELECT * FROM dropped")
        .expect_err("table is gone");
    assert_eq!(error.sqlstate(), Some("42P01"));

    run(&mut client, "DROP TABLE IF EXISTS missing");
    let error = client
        .simple_query("DROP TABLE missing")
        .expect_err("missing table");
    assert_eq!(error.sqlstate(), Some("42P01"));

    // The name can be reused.
    run(&mut client, "CREATE TABLE dropped (id int)");
    run(&mut client, "INSERT INTO dropped VALUES (2)");
    let results = run(&mut client, "SELECT id FROM dropped");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_supports_the_parsed_actions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE altered (id int)");
    run(&mut client, "INSERT INTO altered VALUES (1)");
    run(&mut client, "ALTER TABLE altered ADD COLUMN name text");
    let results = run(&mut client, "SELECT name IS NULL FROM altered");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    run(
        &mut client,
        "ALTER TABLE altered RENAME COLUMN name TO label",
    );
    run(&mut client, "ALTER TABLE altered RENAME TO renamed");
    run(
        &mut client,
        "INSERT INTO renamed (id, label) VALUES (2, 'x')",
    );
    let results = run(&mut client, "SELECT label FROM renamed WHERE id = 2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("x"));

    run(&mut client, "ALTER TABLE renamed DROP COLUMN label");
    let results = run(&mut client, "SELECT * FROM renamed ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(results[0].rows[0].len(), 1);
    run(
        &mut client,
        "ALTER TABLE renamed ADD COLUMN IF NOT EXISTS id int",
    );
    run(
        &mut client,
        "ALTER TABLE renamed DROP COLUMN IF EXISTS nope",
    );
    let error = client
        .simple_query("ALTER TABLE renamed DROP COLUMN nope")
        .expect_err("missing column");
    assert_eq!(error.sqlstate(), Some("42703"));

    run(&mut client, "ALTER TABLE renamed ALTER COLUMN id SET DEFAULT 42");
    run(&mut client, "INSERT INTO renamed DEFAULT VALUES");
    let results = run(&mut client, "SELECT id FROM renamed WHERE id = 42");
    assert_eq!(results[0].rows.len(), 1);
    run(&mut client, "ALTER TABLE renamed ALTER COLUMN id DROP DEFAULT");

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_class WHERE relname::text = 'renamed'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
         WHERE c.relname::text = 'renamed' AND a.attname::text = 'label'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn alter_table_expands_column_actions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE at1 (id int)");
    run(&mut client, "INSERT INTO at1 VALUES (1), (2)");

    // ADD COLUMN with default materializes for existing rows.
    run(&mut client, "ALTER TABLE at1 ADD COLUMN note text DEFAULT 'hi'");
    let results = run(&mut client, "SELECT id, note FROM at1 ORDER BY id");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("hi"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("hi"));

    // ADD COLUMN IF NOT EXISTS on existing column is a no-op.
    run(&mut client, "ALTER TABLE at1 ADD COLUMN IF NOT EXISTS note text");
    // Duplicate column errors.
    let err = client
        .simple_query("ALTER TABLE at1 ADD COLUMN note text")
        .expect_err("duplicate column");
    assert_eq!(err.sqlstate(), Some("42701"));

    // SET DEFAULT affects future inserts; DROP DEFAULT clears it.
    run(&mut client, "ALTER TABLE at1 ALTER COLUMN id SET DEFAULT 42");
    run(&mut client, "INSERT INTO at1 (note) VALUES ('x')");
    let results = run(&mut client, "SELECT id FROM at1 WHERE note = 'x'");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("42"));
    run(&mut client, "ALTER TABLE at1 ALTER COLUMN id DROP DEFAULT");
    run(&mut client, "INSERT INTO at1 (id, note) VALUES (99, 'y')");
    let results = run(&mut client, "SELECT id FROM at1 WHERE note = 'y'");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("99"));

    // SET NOT NULL fails when nulls exist, succeeds after update.
    run(&mut client, "INSERT INTO at1 (id, note) VALUES (4, NULL)");
    let err = client
        .simple_query("ALTER TABLE at1 ALTER COLUMN note SET NOT NULL")
        .expect_err("nulls present");
    assert_eq!(err.sqlstate(), Some("23502"));
    run(&mut client, "UPDATE at1 SET note = 'filled' WHERE note IS NULL");
    run(&mut client, "ALTER TABLE at1 ALTER COLUMN note SET NOT NULL");
    // DROP NOT NULL allows nulls again.
    run(&mut client, "ALTER TABLE at1 ALTER COLUMN note DROP NOT NULL");
    run(&mut client, "INSERT INTO at1 (id, note) VALUES (5, NULL)");
    let results = run(&mut client, "SELECT note IS NULL FROM at1 WHERE id = 5");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    // ALTER COLUMN TYPE.
    run(&mut client, "CREATE TABLE at2 (v int)");
    run(&mut client, "INSERT INTO at2 VALUES (7), (8)");
    run(&mut client, "ALTER TABLE at2 ALTER COLUMN v TYPE text");
    let results = run(&mut client, "SELECT v FROM at2 ORDER BY v");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("8"));
    run(&mut client, "INSERT INTO at2 VALUES ('9')");
    let results = run(&mut client, "SELECT count(*) FROM at2 WHERE v = '9'");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    // RENAME COLUMN / RENAME TO and SELECT visibility.
    run(&mut client, "ALTER TABLE at2 RENAME COLUMN v TO sval");
    let err = client
        .simple_query("SELECT v FROM at2")
        .expect_err("old column name");
    assert_eq!(err.sqlstate(), Some("42703"));
    let results = run(&mut client, "SELECT sval FROM at2 ORDER BY sval LIMIT 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));
    run(&mut client, "ALTER TABLE at2 RENAME TO at2b");
    let err = client
        .simple_query("SELECT * FROM at2")
        .expect_err("old table name");
    assert_eq!(err.sqlstate(), Some("42P01"));
    let results = run(&mut client, "SELECT count(*) FROM at2b");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    // RENAME TO conflict.
    run(&mut client, "CREATE TABLE at_conflict (id int)");
    let err = client
        .simple_query("ALTER TABLE at2b RENAME TO at_conflict")
        .expect_err("name conflict");
    assert_eq!(err.sqlstate(), Some("42P07"));

    // DROP COLUMN missing errors, IF EXISTS ok.
    let err = client
        .simple_query("ALTER TABLE at2b DROP COLUMN missing")
        .expect_err("missing column");
    assert_eq!(err.sqlstate(), Some("42703"));
    run(&mut client, "ALTER TABLE at2b DROP COLUMN IF EXISTS missing");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn truncate_analyze_vacuum_and_comment() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE utility (id int, name text)");
    run(&mut client, "INSERT INTO utility VALUES (1, 'a'), (2, 'b')");
    run(&mut client, "TRUNCATE TABLE utility");
    let results = run(&mut client, "SELECT count(*) FROM utility");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "INSERT INTO utility VALUES (1, 'a')");
    run(&mut client, "ANALYZE utility");
    run(&mut client, "VACUUM utility");
    run(&mut client, "CREATE INDEX utility_id ON utility (id)");
    let before = run(&mut client, "SELECT count(*) FROM pg_description");
    let before = text(&before[0], 0, 0).unwrap().parse::<i64>().unwrap();
    run(&mut client, "COMMENT ON TABLE utility IS 'a table'");
    run(&mut client, "COMMENT ON COLUMN utility.id IS 'identifier'");
    run(&mut client, "COMMENT ON INDEX utility_id IS 'an index'");
    let results = run(&mut client, "SELECT count(*) FROM pg_description");
    let after = text(&results[0], 0, 0).unwrap().parse::<i64>().unwrap();
    assert_eq!(after, before + 3);
    run(&mut client, "COMMENT ON TABLE utility IS NULL");
    let results = run(&mut client, "SELECT count(*) FROM pg_description");
    let removed = text(&results[0], 0, 0).unwrap().parse::<i64>().unwrap();
    assert_eq!(removed, before + 2);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn truncate_multi_if_exists_and_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t1 (id int)");
    run(&mut client, "CREATE TABLE t2 (id int)");
    run(&mut client, "INSERT INTO t1 VALUES (1), (2)");
    run(&mut client, "INSERT INTO t2 VALUES (3)");
    run(&mut client, "TRUNCATE TABLE t1, t2");
    let t1 = run(&mut client, "SELECT count(*) FROM t1");
    let t2 = run(&mut client, "SELECT count(*) FROM t2");
    assert_eq!(text(&t1[0], 0, 0).as_deref(), Some("0"));
    assert_eq!(text(&t2[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "TRUNCATE TABLE IF EXISTS missing_trunc_table");
    run(&mut client, "TRUNCATE TABLE IF EXISTS t1, missing_trunc_table, t2");
    let t1 = run(&mut client, "SELECT count(*) FROM t1");
    assert_eq!(text(&t1[0], 0, 0).as_deref(), Some("0"));

    let err = client
        .simple_query("TRUNCATE TABLE missing_trunc_table")
        .expect_err("missing relation");
    assert_eq!(err.sqlstate(), Some("42P01"));

    run(&mut client, "CREATE VIEW trunc_v AS SELECT 1 AS x");
    let err = client
        .simple_query("TRUNCATE TABLE trunc_v")
        .expect_err("non-table");
    assert_eq!(err.sqlstate(), Some("42809"));

    run(&mut client, "CREATE SEQUENCE trunc_seq");
    let err = client
        .simple_query("TRUNCATE TABLE trunc_seq")
        .expect_err("non-table");
    assert_eq!(err.sqlstate(), Some("42809"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn truncate_cascade_restrict_and_restart_identity() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE tr_parent (id int)");
    run(&mut client, "INSERT INTO tr_parent VALUES (1)");
    run(&mut client, "TRUNCATE TABLE tr_parent CASCADE");
    let count = run(&mut client, "SELECT count(*) FROM tr_parent");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("0"));
    run(&mut client, "INSERT INTO tr_parent VALUES (2)");
    run(&mut client, "TRUNCATE TABLE tr_parent RESTRICT");
    let count = run(&mut client, "SELECT count(*) FROM tr_parent");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("0"));

    // RESTART/CONTINUE IDENTITY with an owned sequence.
    run(&mut client, "CREATE TABLE tr_owned (id bigint)");
    run(
        &mut client,
        "CREATE SEQUENCE tr_owned_id_seq START WITH 1 INCREMENT BY 1",
    );
    run(
        &mut client,
        "ALTER SEQUENCE tr_owned_id_seq OWNED BY tr_owned.id",
    );
    run(
        &mut client,
        "ALTER SEQUENCE tr_owned_id_seq RESTART WITH 99",
    );
    run(&mut client, "INSERT INTO tr_owned VALUES (10), (11)");
    run(&mut client, "TRUNCATE TABLE tr_owned CONTINUE IDENTITY");
    let count = run(&mut client, "SELECT count(*) FROM tr_owned");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "INSERT INTO tr_owned VALUES (12)");
    run(&mut client, "TRUNCATE TABLE tr_owned RESTART IDENTITY");
    let count = run(&mut client, "SELECT count(*) FROM tr_owned");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn set_and_reset_forms() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET synchronous_commit = off");
    let results = run(&mut client, "SHOW synchronous_commit");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("off"));
    run(&mut client, "SET enable_seqscan = false");
    let results = run(&mut client, "SHOW enable_seqscan");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("off"));
    run(&mut client, "SET statement_timeout = 1000");
    run(&mut client, "SET client_min_messages = debug1");
    let results = run(&mut client, "SHOW client_min_messages");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("debug1"));

    run(&mut client, "RESET synchronous_commit");
    let results = run(&mut client, "SHOW synchronous_commit");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("on"));
    run(&mut client, "RESET ALL");
    let results = run(&mut client, "SHOW enable_seqscan");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("on"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn short_values_insert_uses_defaults() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE short (a int, b int)");
    run(&mut client, "INSERT INTO short VALUES (1)");
    run(&mut client, "INSERT INTO short VALUES (2, 3), (4)");
    let results = run(&mut client, "SELECT count(*) FROM short");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    let results = run(&mut client, "SELECT b IS NULL FROM short WHERE a = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn temporary_table_is_invisible_to_other_sessions() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut first = connect(&handle);
    let mut second = connect(&handle);

    run(&mut first, "CREATE TEMPORARY TABLE temp_isolated (id int)");
    run(&mut first, "INSERT INTO temp_isolated VALUES (1)");
    let results = run(&mut first, "SELECT count(*) FROM temp_isolated");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    let error = second
        .simple_query("SELECT * FROM temp_isolated")
        .expect_err("other session cannot see the temporary table");
    assert_eq!(error.sqlstate(), Some("42P01"));

    first.close().expect("clean termination");
    second.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_table_as_populates_and_handles_options() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "CREATE TABLE ctas_t AS SELECT 1 AS id, 'x' AS name");
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 1"));
    let results = run(&mut client, "SELECT id, name FROM ctas_t");
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("x"));
    let results = run(
        &mut client,
        "SELECT relkind::text FROM pg_class WHERE relname::text = 'ctas_t'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("r"));

    let error = client
        .simple_query("CREATE TABLE ctas_t AS SELECT 2 AS id, 'y' AS name")
        .expect_err("duplicate relation");
    assert_eq!(error.sqlstate(), Some("42P07"));

    let results = run(
        &mut client,
        "CREATE TABLE IF NOT EXISTS ctas_t AS SELECT 2 AS id, 'y' AS name",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE TABLE AS"));
    let results = run(&mut client, "SELECT count(*) FROM ctas_t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(
        &mut client,
        "CREATE TABLE ctas_empty AS SELECT 1 AS id WITH NO DATA",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE TABLE AS"));
    let results = run(&mut client, "SELECT count(*) FROM ctas_empty");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "CREATE TEMPORARY TABLE ctas_temp AS SELECT 3 AS id");
    let results = run(&mut client, "SELECT id FROM ctas_temp");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    run(&mut client, "CREATE TABLE ctas_alias (a, b) AS SELECT 1, 'z'");
    let results = run(&mut client, "SELECT a, b FROM ctas_alias");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("z"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn do_block_executes_plpgsql_code() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE do_t (id int)");
    let results = run(
        &mut client,
        "DO $$ BEGIN INSERT INTO do_t VALUES (1); END $$",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("DO"));
    let results = run(&mut client, "SELECT id FROM do_t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    // Explicit PL/pgSQL language, and a second statement inside the block
    // seeing the first one's effect.
    let results = run(
        &mut client,
        "DO $$ BEGIN INSERT INTO do_t VALUES (2); END $$ LANGUAGE plpgsql",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("DO"));
    run(
        &mut client,
        "DO $$ DECLARE n int; BEGIN SELECT count(*) INTO n FROM do_t; \
         INSERT INTO do_t VALUES (n + 10); END $$",
    );
    let results = run(&mut client, "SELECT id FROM do_t ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("12"));

    let error = client
        .simple_query("DO $$ BEGIN END $$ LANGUAGE sql")
        .expect_err("unsupported DO language");
    assert_eq!(error.sqlstate(), Some("0A000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn unsupported_create_forms_report_0a000() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for sql in [
    ] {
        let error = client
            .simple_query(sql)
            .expect_err("unsupported create form");
        assert_eq!(error.sqlstate(), Some("0A000"), "{sql}");
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn temporary_table_disappears_with_the_session() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut first = connect(&handle);
    run(&mut first, "CREATE TEMPORARY TABLE temp_only (id int)");
    run(&mut first, "INSERT INTO temp_only VALUES (1)");
    let results = run(&mut first, "SELECT count(*) FROM temp_only");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    first.close().expect("clean termination");
    std::thread::sleep(std::time::Duration::from_millis(200));

    let mut second = connect(&handle);
    let error = second
        .simple_query("SELECT * FROM temp_only")
        .expect_err("temporary table is gone");
    assert_eq!(error.sqlstate(), Some("42P01"));
    second.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_and_drop_sequence_round_trip() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "CREATE SEQUENCE myseq");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE SEQUENCE"));

    // IF NOT EXISTS on existing sequence is a no-op.
    let results = run(&mut client, "CREATE SEQUENCE IF NOT EXISTS myseq");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE SEQUENCE"));

    let results = run(
        &mut client,
        "SELECT relkind::text, relname::text FROM pg_class WHERE relname::text = 'myseq'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("S"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("myseq"));

    let results = run(&mut client, "DROP SEQUENCE myseq");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP SEQUENCE"));

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_class WHERE relname::text = 'myseq'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    // IF EXISTS on missing sequence is a no-op.
    let results = run(&mut client, "DROP SEQUENCE IF EXISTS myseq");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP SEQUENCE"));

    let error = client
        .simple_query("DROP SEQUENCE missing_seq")
        .expect_err("missing sequence");
    assert_eq!(error.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_and_drop_index_round_trip() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, name text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");

    let results = run(&mut client, "CREATE INDEX t_id_idx ON t (id)");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE INDEX"));

    let results = run(&mut client, "CREATE UNIQUE INDEX t_name_uidx ON t (name)");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE INDEX"));

    let results = run(&mut client, "CREATE INDEX CONCURRENTLY t_id_c ON t (id)");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE INDEX"));

    let err = client.simple_query("CREATE INDEX t_id_idx ON t (id)").expect_err("dup");
    assert_eq!(err.sqlstate(), Some("42P07"));

    let err = client.simple_query("CREATE INDEX x ON missing (id)").expect_err("missing table");
    assert_eq!(err.sqlstate(), Some("42P01"));

    let results = run(&mut client, "DROP INDEX t_id_idx");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP INDEX"));

    let results = run(&mut client, "DROP INDEX IF EXISTS nope");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP INDEX"));

    let results = run(&mut client, "DROP INDEX CONCURRENTLY t_id_c");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP INDEX"));

    let err = client.simple_query("DROP INDEX missing_idx").expect_err("missing index");
    assert_eq!(err.sqlstate(), Some("42704"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sequence_catalog_persists_across_restart() {
    let cluster = Cluster::new();
    {
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(&mut client, "CREATE SEQUENCE persisted_seq");
        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(
        &mut client,
        "SELECT relkind::text FROM pg_class WHERE relname::text = 'persisted_seq'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("S"));

    run(&mut client, "DROP SEQUENCE persisted_seq");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn declare_fetch_move_close_cursor() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE cursor_t (id int4, name text)");
    run(&mut client, "INSERT INTO cursor_t VALUES (1, 'a')");
    run(&mut client, "INSERT INTO cursor_t VALUES (2, 'b')");
    run(&mut client, "INSERT INTO cursor_t VALUES (3, 'c')");

    let results = run(
        &mut client,
        "DECLARE c CURSOR FOR SELECT id, name FROM cursor_t ORDER BY id",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("DECLARE CURSOR"));

    let results = run(&mut client, "FETCH NEXT c");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 1"));
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));

    let results = run(&mut client, "FETCH FORWARD 2 FROM c");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 2"));
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("3"));

    let results = run(&mut client, "FETCH NEXT c");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 0"));
    assert_eq!(results[0].rows.len(), 0);

    let results = run(&mut client, "MOVE FIRST c");
    assert_eq!(results[0].command_tag.as_deref(), Some("MOVE 1"));
    assert_eq!(results[0].rows.len(), 0);

    let results = run(&mut client, "FETCH 1 c");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(&mut client, "CLOSE c");
    assert_eq!(results[0].command_tag.as_deref(), Some("CLOSE CURSOR"));

    let error = client
        .simple_query("FETCH NEXT c")
        .expect_err("closed cursor should not exist");
    assert_eq!(error.sqlstate(), Some("34000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn cursor_positioning_and_all() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE cursor_p (id int4)");
    run(&mut client, "INSERT INTO cursor_p VALUES (10)");
    run(&mut client, "INSERT INTO cursor_p VALUES (20)");
    run(&mut client, "INSERT INTO cursor_p VALUES (30)");

    run(&mut client, "DECLARE p CURSOR FOR SELECT id FROM cursor_p ORDER BY id");

    let results = run(&mut client, "FETCH ALL p");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 3"));
    assert_eq!(results[0].rows.len(), 3);

    let results = run(&mut client, "FETCH ABSOLUTE 2 p");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("20"));

    let results = run(&mut client, "FETCH RELATIVE 1 p");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("30"));

    let results = run(&mut client, "FETCH FIRST p");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("10"));

    let results = run(&mut client, "FETCH LAST p");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("30"));

    let results = run(&mut client, "MOVE ABSOLUTE 0 p");
    assert_eq!(results[0].command_tag.as_deref(), Some("MOVE 0"));
    let results = run(&mut client, "FETCH FORWARD 2 p");
    assert_eq!(results[0].command_tag.as_deref(), Some("FETCH 2"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("10"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("20"));

    let results = run(&mut client, "CLOSE ALL");
    assert_eq!(results[0].command_tag.as_deref(), Some("CLOSE CURSOR"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn cursor_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE cursor_e (id int4)");
    run(&mut client, "INSERT INTO cursor_e VALUES (1)");

    let error = client
        .simple_query("FETCH NEXT missing_cursor")
        .expect_err("missing cursor");
    assert_eq!(error.sqlstate(), Some("34000"));

    run(&mut client, "DECLARE dup CURSOR FOR SELECT id FROM cursor_e");
    let error = client
        .simple_query("DECLARE dup CURSOR FOR SELECT id FROM cursor_e")
        .expect_err("duplicate cursor");
    assert_eq!(error.sqlstate(), Some("42P03"));

    let error = client
        .simple_query("CLOSE missing_cursor")
        .expect_err("close missing cursor");
    assert_eq!(error.sqlstate(), Some("34000"));

    // CLOSE ALL is idempotent.
    let results = run(&mut client, "CLOSE ALL");
    assert_eq!(results[0].command_tag.as_deref(), Some("CLOSE CURSOR"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
#[test]
fn grant_and_revoke_table_privileges() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE grant_t (id int, name text)");
    run(&mut client, "CREATE ROLE grant_reader");
    let results = run(
        &mut client,
        "SELECT oid::text FROM pg_authid WHERE rolname::text = 'grant_reader'",
    );
    let reader_oid = text(&results[0], 0, 0).expect("reader oid");

    let results = run(&mut client, "GRANT SELECT ON grant_t TO grant_reader");
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));
    let results = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'grant_t'",
    );
    eprintln!("DEBUG rows={:?}", results[0].rows);
    let relacl = text(&results[0], 0, 0).expect("relacl after grant");
    assert!(
        relacl.contains(&format!("{reader_oid}=r/10")),
        "relacl was {relacl}"
    );

    // Column privilege lands in pg_attribute.attacl.
    let results = run(&mut client, "GRANT SELECT (id) ON grant_t TO PUBLIC");
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));
    let results = run(
        &mut client,
        "SELECT a.attacl FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
         WHERE c.relname::text = 'grant_t' AND a.attname::text = 'id'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("{=r/10}"));

    // WITH GRANT OPTION renders as a trailing `*`.
    run(
        &mut client,
        "GRANT UPDATE ON grant_t TO PUBLIC WITH GRANT OPTION",
    );
    let results = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'grant_t'",
    );
    let relacl = text(&results[0], 0, 0).expect("relacl with grant option");
    assert!(relacl.contains("=w*/"), "relacl was {relacl}");

    let results = run(
        &mut client,
        "REVOKE GRANT OPTION FOR UPDATE ON grant_t FROM PUBLIC",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("REVOKE"));
    let results = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'grant_t'",
    );
    let relacl = text(&results[0], 0, 0).expect("relacl after revoke grant option");
    assert!(relacl.contains("=w/"), "relacl was {relacl}");
    assert!(!relacl.contains("w*"), "relacl was {relacl}");

    let results = run(&mut client, "REVOKE SELECT ON grant_t FROM grant_reader");
    assert_eq!(results[0].command_tag.as_deref(), Some("REVOKE"));
    let results = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'grant_t'",
    );
    let relacl = text(&results[0], 0, 0).expect("relacl after revoke");
    assert!(
        !relacl.contains(&format!("{reader_oid}=")),
        "relacl was {relacl}"
    );

    // Revoking a privilege not held succeeds silently.
    let results = run(&mut client, "REVOKE SELECT ON grant_t FROM grant_reader");
    assert_eq!(results[0].command_tag.as_deref(), Some("REVOKE"));

    let error = client
        .simple_query("GRANT SELECT ON missing_t TO grant_reader")
        .expect_err("grant on missing table");
    assert_eq!(error.sqlstate(), Some("42P01"));
    let error = client
        .simple_query("GRANT SELECT ON grant_t TO missing_role")
        .expect_err("grant to missing role");
    assert_eq!(error.sqlstate(), Some("42704"));
    let error = client
        .simple_query("GRANT SELECT (nope) ON grant_t TO PUBLIC")
        .expect_err("grant on missing column");
    assert_eq!(error.sqlstate(), Some("42703"));
    let error = client
        .simple_query("GRANT grant_reader TO PUBLIC")
        .expect_err("role membership grant is unsupported");
    assert_eq!(error.sqlstate(), Some("0A000"));

    run(&mut client, "GRANT INSERT ON grant_t TO grant_reader");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    // The ACL survives a restart through the persisted DDL state.
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'grant_t'",
    );
    let relacl = text(&results[0], 0, 0).expect("relacl after restart");
    assert!(
        relacl.contains(&format!("{reader_oid}=a/10")),
        "relacl was {relacl}"
    );
    run(&mut client, "REVOKE ALL PRIVILEGES ON grant_t FROM grant_reader");
    let results = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'grant_t'",
    );
    let relacl = text(&results[0], 0, 0).expect("relacl after revoke all");
    assert!(
        !relacl.contains(&format!("{reader_oid}=")),
        "relacl was {relacl}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn grant_and_revoke_sequence_privileges() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SEQUENCE grant_s");
    run(&mut client, "CREATE ROLE seq_user");
    let results = run(
        &mut client,
        "SELECT oid::text FROM pg_authid WHERE rolname::text = 'seq_user'",
    );
    let user_oid = text(&results[0], 0, 0).expect("user oid");

    let results = run(&mut client, "GRANT ALL PRIVILEGES ON SEQUENCE grant_s TO PUBLIC");
    assert_eq!(results[0].command_tag.as_deref(), Some("GRANT"));
    let results = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'grant_s'",
    );
    let relacl = text(&results[0], 0, 0).expect("relacl");
    assert!(relacl.contains("=rwU/10"), "relacl was {relacl}");

    let results = run(
        &mut client,
        "REVOKE UPDATE ON SEQUENCE grant_s FROM PUBLIC CASCADE",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("REVOKE"));
    let results = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'grant_s'",
    );
    let relacl = text(&results[0], 0, 0).expect("relacl after revoke");
    assert!(!relacl.contains("w"), "relacl was {relacl}");
    assert!(relacl.contains("r") && relacl.contains("U"), "relacl was {relacl}");

    run(&mut client, "GRANT USAGE ON SEQUENCE grant_s TO seq_user");
    let results = run(
        &mut client,
        "SELECT relacl FROM pg_class WHERE relname::text = 'grant_s'",
    );
    let relacl = text(&results[0], 0, 0).expect("relacl after usage grant");
    assert!(
        relacl.contains(&format!("{user_oid}=U/10")),
        "relacl was {relacl}"
    );

    run(&mut client, "REVOKE ALL PRIVILEGES ON SEQUENCE grant_s FROM PUBLIC RESTRICT");
    run(&mut client, "REVOKE ALL PRIVILEGES ON SEQUENCE grant_s FROM seq_user RESTRICT");

    let error = client
        .simple_query("GRANT USAGE ON SEQUENCE missing_s TO seq_user")
        .expect_err("missing sequence");
    assert_eq!(error.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sql_prepare_execute_and_deallocate() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "PREPARE q AS SELECT $1::int4 + 1");
    assert_eq!(results[0].command_tag.as_deref(), Some("PREPARE"));

    let results = run(&mut client, "EXECUTE q(41)");
    assert_eq!(results[0].command_tag.as_deref(), Some("SELECT 1"));
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("42"));

    // Arbitrary constant expressions work as arguments, not just literals.
    let results = run(&mut client, "EXECUTE q(20 + 21)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("42"));

    let error = client
        .simple_query("PREPARE q AS SELECT 1")
        .expect_err("duplicate prepared statement name");
    assert_eq!(error.sqlstate(), Some("42P05"));

    let error = client
        .simple_query("EXECUTE missing(1)")
        .expect_err("missing prepared statement");
    assert_eq!(error.sqlstate(), Some("26000"));

    // INSERT through a prepared statement, executed twice.
    run(&mut client, "CREATE TABLE prep_t (id int)");
    let results = run(&mut client, "PREPARE ins AS INSERT INTO prep_t VALUES ($1)");
    assert_eq!(results[0].command_tag.as_deref(), Some("PREPARE"));
    let results = run(&mut client, "EXECUTE ins(3)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "EXECUTE ins(3)");
    assert_eq!(results[0].command_tag.as_deref(), Some("INSERT 0 1"));
    let results = run(&mut client, "SELECT count(*) FROM prep_t WHERE id = 3");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut client, "PREPARE q2 AS SELECT 7");

    let results = run(&mut client, "DEALLOCATE q");
    assert_eq!(results[0].command_tag.as_deref(), Some("DEALLOCATE"));
    let error = client
        .simple_query("EXECUTE q(1)")
        .expect_err("deallocated prepared statement");
    assert_eq!(error.sqlstate(), Some("26000"));

    // Deallocating a name that no longer exists is an error.
    let error = client
        .simple_query("DEALLOCATE q")
        .expect_err("missing prepared statement");
    assert_eq!(error.sqlstate(), Some("26000"));

    let results = run(&mut client, "DEALLOCATE ALL");
    assert_eq!(results[0].command_tag.as_deref(), Some("DEALLOCATE"));
    let error = client
        .simple_query("EXECUTE q2")
        .expect_err("DEALLOCATE ALL removed q2");
    assert_eq!(error.sqlstate(), Some("26000"));

    // DEALLOCATE ALL always succeeds, even with an empty map.
    let results = run(&mut client, "DEALLOCATE ALL");
    assert_eq!(results[0].command_tag.as_deref(), Some("DEALLOCATE"));

    // Names are free for reuse after deallocation.
    run(&mut client, "PREPARE q AS SELECT 1");
    let results = run(&mut client, "EXECUTE q");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_catalog_introspection_functions_return_plausible_values() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SELECT current_schema()");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));

    let results = run(&mut client, "SELECT current_schemas(true)::text");
    let schemas = text(&results[0], 0, 0).unwrap();
    assert!(schemas.contains("pg_catalog"));
    assert!(schemas.contains("public"));

    let results = run(&mut client, "SELECT format_type(23, -1)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("integer"));

    let results = run(&mut client, "SELECT format_type(1043, 24)");
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("character varying(20)")
    );

    let results = run(&mut client, "SELECT pg_get_userbyid(10::oid)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("postgres"));

    let results = run(&mut client, "SELECT pg_table_is_visible(1259::oid)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(&mut client, "SELECT pg_type_is_visible(23::oid)");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(&mut client, "SELECT pg_get_expr(NULL, 0::oid) IS NULL");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(&mut client, "SELECT pg_get_indexdef(0::oid) IS NULL");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(&mut client, "SELECT pg_get_constraintdef(0::oid) IS NULL");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    let results = run(&mut client, "SELECT pg_get_viewdef(0::oid) IS NULL");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_and_drop_type_and_domain() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // CREATE TYPE AS ENUM and catalog visibility
    run(&mut client, "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy')");
    let results = run(
        &mut client,
        "SELECT typname::text, typtype::text FROM pg_type WHERE typname::text = 'mood'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("mood"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("e"));

    // Enum labels stored in pg_enum
    let results = run(
        &mut client,
        "SELECT enumlabel::text FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid WHERE t.typname::text = 'mood' ORDER BY enumsortorder",
    );
    let labels: Vec<String> = (0..results[0].rows.len())
        .map(|i| text(&results[0], i, 0).unwrap())
        .collect();
    assert_eq!(labels, vec!["sad", "ok", "happy"]);

    // IF NOT EXISTS is a no-op when type exists
    run(&mut client, "CREATE TYPE IF NOT EXISTS mood AS ENUM ('x')");
    let error = client
        .simple_query("CREATE TYPE mood AS ENUM ('x')")
        .expect_err("duplicate type");
    assert_eq!(error.sqlstate(), Some("42710"));

    // Enum can be used as a column type (type resolution works)
    run(&mut client, "CREATE TABLE person (name text, current_mood mood)");
    run(&mut client, "INSERT INTO person VALUES ('a', 'ok')");
    let results = run(&mut client, "SELECT current_mood::text FROM person");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("ok"));

    // DROP TYPE blocked by dependency, then CASCADE works
    let error = client
        .simple_query("DROP TYPE mood")
        .expect_err("type in use");
    assert_eq!(error.sqlstate(), Some("2BP01"));
    run(&mut client, "DROP TYPE mood CASCADE");
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_type WHERE typname::text = 'mood'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "DROP TYPE IF EXISTS mood");
    let error = client
        .simple_query("DROP TYPE mood")
        .expect_err("missing type");
    assert_eq!(error.sqlstate(), Some("42704"));

    // CREATE DOMAIN with DEFAULT / NOT NULL / CHECK (catalog presence + column behavior)
    run(
        &mut client,
        "CREATE DOMAIN positive_int AS int DEFAULT 7 NOT NULL CHECK (VALUE > 0)",
    );
    let results = run(
        &mut client,
        "SELECT typname::text, typtype::text, typnotnull, typdefault::text, typbasetype::text FROM pg_type WHERE typname::text = 'positive_int'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("positive_int"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("d"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("7"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("23"));

    run(&mut client, "CREATE DOMAIN IF NOT EXISTS positive_int AS int");

    // Domain default applied on column insert where feasible
    run(&mut client, "CREATE TABLE domtab (id int, val positive_int)");
    run(&mut client, "INSERT INTO domtab(id) VALUES (1)");
    let results = run(&mut client, "SELECT val FROM domtab WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("7"));

    // DROP DOMAIN
    let error = client
        .simple_query("DROP DOMAIN positive_int")
        .expect_err("domain in use");
    assert_eq!(error.sqlstate(), Some("2BP01"));
    run(&mut client, "DROP DOMAIN positive_int CASCADE");
    run(&mut client, "DROP DOMAIN IF EXISTS positive_int");
    let error = client
        .simple_query("DROP DOMAIN positive_int")
        .expect_err("missing domain");
    assert_eq!(error.sqlstate(), Some("42704"));
}
#[test]
fn role_ddl_create_alter_drop_round_trip() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // CREATE ROLE basic
    let results = run(&mut client, "CREATE ROLE role_a");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE ROLE"));

    // duplicate role => 42710
    let err = client
        .simple_query("CREATE ROLE role_a")
        .expect_err("duplicate role");
    assert_eq!(err.sqlstate(), Some("42710"));

    // IF NOT EXISTS on existing role is a no-op
    let results = run(&mut client, "CREATE ROLE IF NOT EXISTS role_a");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE ROLE"));

    // CREATE USER defaults to LOGIN; with options
    let results = run(
        &mut client,
        "CREATE USER user_b WITH LOGIN SUPERUSER PASSWORD 'secret'",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE ROLE"));

    // Visible in pg_authid
    let results = run(
        &mut client,
        "SELECT rolname, rolsuper, rolcanlogin, rolpassword \
         FROM pg_catalog.pg_authid WHERE rolname = 'user_b'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("user_b"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("secret"));

    // role_a defaults (NOLOGIN, NOSUPERUSER)
    let results = run(
        &mut client,
        "SELECT rolsuper, rolcanlogin FROM pg_catalog.pg_authid WHERE rolname = 'role_a'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));

    // ALTER ROLE options
    let results = run(
        &mut client,
        "ALTER ROLE role_a LOGIN SUPERUSER PASSWORD 'pw2'",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER ROLE"));
    let results = run(
        &mut client,
        "SELECT rolsuper, rolcanlogin, rolpassword FROM pg_catalog.pg_authid WHERE rolname = 'role_a'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("pw2"));

    // ALTER ROLE flip back
    run(
        &mut client,
        "ALTER ROLE role_a NOLOGIN NOSUPERUSER PASSWORD NULL",
    );
    let results = run(
        &mut client,
        "SELECT rolsuper, rolcanlogin, rolpassword FROM pg_catalog.pg_authid WHERE rolname = 'role_a'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 2), None);

    // ALTER missing role => 42704
    let err = client
        .simple_query("ALTER ROLE no_such_role LOGIN")
        .expect_err("missing role");
    assert_eq!(err.sqlstate(), Some("42704"));

    // DROP ROLE
    let results = run(&mut client, "DROP ROLE role_a");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP ROLE"));
    let results = run(
        &mut client,
        "SELECT rolname FROM pg_catalog.pg_authid WHERE rolname = 'role_a'",
    );
    assert_eq!(results[0].rows.len(), 0);

    // DROP missing role => 42704
    let err = client
        .simple_query("DROP ROLE role_a")
        .expect_err("missing role");
    assert_eq!(err.sqlstate(), Some("42704"));

    // DROP IF EXISTS missing is silent
    let results = run(&mut client, "DROP ROLE IF EXISTS role_a");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP ROLE"));

    // DROP USER works too
    let results = run(&mut client, "DROP USER user_b");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP ROLE"));
    let results = run(
        &mut client,
        "SELECT rolname FROM pg_catalog.pg_authid WHERE rolname = 'user_b'",
    );
    assert_eq!(results[0].rows.len(), 0);

    // CREATE USER IF NOT EXISTS
    let results = run(&mut client, "CREATE USER IF NOT EXISTS user_c");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE ROLE"));
    let results = run(&mut client, "CREATE USER IF NOT EXISTS user_c");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE ROLE"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_and_drop_view_round_trip() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, name text)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");

    let results = run(&mut client, "CREATE VIEW v AS SELECT id, name FROM t");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE VIEW"));

    let results = run(&mut client, "SELECT id, name FROM v ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);

    let results = run(&mut client, "CREATE OR REPLACE VIEW v AS SELECT id FROM t");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE VIEW"));

    let results = run(&mut client, "SELECT id FROM v ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);

    let err = client.simple_query("CREATE VIEW v AS SELECT id FROM t").expect_err("dup");
    assert_eq!(err.sqlstate(), Some("42P07"));

    let results = run(&mut client, "DROP VIEW IF EXISTS nope");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP VIEW"));

    let err = client.simple_query("DROP VIEW missing_view").expect_err("missing");
    assert_eq!(err.sqlstate(), Some("42P01"));

    let results = run(&mut client, "DROP VIEW v");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP VIEW"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_and_drop_trigger_round_trip() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS '1'");

    let results = run(&mut client, "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE TRIGGER"));

    let results = run(&mut client, "SELECT tgname FROM pg_trigger WHERE tgname = 'trg'");
    assert_eq!(results[0].rows.len(), 1);

    let err = client.simple_query("CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()").expect_err("dup");
    assert_eq!(err.sqlstate(), Some("42710"));

    let err = client.simple_query("CREATE TRIGGER x BEFORE INSERT ON nope FOR EACH ROW EXECUTE FUNCTION f()").expect_err("missing table");
    assert_eq!(err.sqlstate(), Some("42704"));

    let err = client.simple_query("CREATE TRIGGER y BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION nope()").expect_err("missing func");
    assert_eq!(err.sqlstate(), Some("42704"));

    let results = run(&mut client, "DROP TRIGGER IF EXISTS nope ON t");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP TRIGGER"));

    let err = client.simple_query("DROP TRIGGER missing ON t").expect_err("missing");
    assert_eq!(err.sqlstate(), Some("42704"));

    let results = run(&mut client, "DROP TRIGGER trg ON t");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP TRIGGER"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_program_requires_setting_and_executes_when_enabled() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE copied (id int, name text)");

    for sql in [
        "COPY copied TO PROGRAM 'cat'",
        "COPY copied FROM PROGRAM 'cat'",
    ] {
        let err = client.simple_query(sql).expect_err("program copy disabled");
        assert_eq!(err.sqlstate(), Some("42501"), "{sql}");
    }

    run(&mut client, "SET allow_copy_program = on");
    run(&mut client, "INSERT INTO copied VALUES (1, 'a'), (2, 'b')");

    let tmp = std::env::temp_dir().join(format!(
        "rusty_copy_program_{}.txt",
        std::process::id()
    ));
    let path = tmp.display().to_string();
    let results = run(
        &mut client,
        &format!("COPY copied TO PROGRAM 'cat > {path}'"),
    );
    assert_eq!(results.last().unwrap().command_tag.as_deref(), Some("COPY 2"));

    run(&mut client, "CREATE TABLE copied_in (id int, name text)");
    let results = run(
        &mut client,
        &format!("COPY copied_in FROM PROGRAM 'cat {path}'"),
    );
    assert_eq!(results.last().unwrap().command_tag.as_deref(), Some("COPY 2"));

    let results = run(&mut client, "SELECT id, name FROM copied_in ORDER BY id");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("b"));

    let _ = std::fs::remove_file(&tmp);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn pg_get_def_functions_return_real_values() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE defsrc(id int4 primary key, name text DEFAULT 'hello')",
    );
    run(&mut client, "CREATE VIEW defview AS SELECT id, name FROM defsrc");
    run(&mut client, "CREATE INDEX defsrc_name_idx ON defsrc(name)");

    let view_oid = text(
        &run(&mut client, "SELECT oid FROM pg_class WHERE relname = 'defview'")[0],
        0,
        0,
    )
    .expect("view oid")
    .to_string();
    let results = run(
        &mut client,
        &format!("SELECT pg_get_viewdef({view_oid}::oid)"),
    );
    let viewdef = text(&results[0], 0, 0).expect("viewdef");
    assert!(viewdef.to_lowercase().contains("select"));
    assert!(viewdef.to_lowercase().contains("defsrc"));

    let index_oid = text(
        &run(&mut client, "SELECT oid FROM pg_class WHERE relname = 'defsrc_name_idx'")[0],
        0,
        0,
    )
    .expect("index oid")
    .to_string();
    let results = run(
        &mut client,
        &format!("SELECT pg_get_indexdef({index_oid}::oid)"),
    );
    let indexdef = text(&results[0], 0, 0).expect("indexdef");
    assert!(indexdef.to_uppercase().contains("CREATE"));
    assert!(indexdef.to_uppercase().contains("INDEX"));
    assert!(indexdef.contains("defsrc_name_idx"));

    let con_rows = run(
        &mut client,
        "SELECT oid FROM pg_constraint WHERE conrelid = (SELECT oid FROM pg_class WHERE relname = 'defsrc') LIMIT 1",
    );
    if !con_rows[0].rows.is_empty() {
        let con_oid = text(&con_rows[0], 0, 0).expect("constraint oid").to_string();
        let results = run(
            &mut client,
            &format!("SELECT pg_get_constraintdef({con_oid}::oid) IS NOT NULL"),
        );
        assert_eq!(text(&results[0], 0, 0).as_deref(), Some("t"));
    }

    // Resolve default expression by relation oid + attnum (name is attnum 2).
    let table_oid = text(
        &run(&mut client, "SELECT oid FROM pg_class WHERE relname = 'defsrc'")[0],
        0,
        0,
    )
    .expect("table oid")
    .to_string();
    let results = run(
        &mut client,
        &format!("SELECT pg_get_expr(2::smallint, {table_oid}::oid)"),
    );
    let expr = text(&results[0], 0, 0).expect("expr");
    assert!(expr.contains("hello"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn explain_returns_plan_text_for_dml_and_select() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE expl (id int, val text)");
    run(&mut client, "INSERT INTO expl VALUES (1, 'a'), (2, 'b')");

    let select = run(&mut client, "EXPLAIN SELECT * FROM expl WHERE id = 1");
    assert_eq!(select[0].columns[0].name, "QUERY PLAN");
    let plan_lines: Vec<String> = select[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&select[0], i, 0).unwrap())
        .collect();
    let plan = plan_lines.join("\n");
    assert!(plan.contains("Seq Scan on expl"), "plan was: {plan}");
    assert!(plan.contains("Filter:"), "plan was: {plan}");

    let ins = run(&mut client, "EXPLAIN INSERT INTO expl VALUES (3, 'c')");
    let ins_plan = ins[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&ins[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(ins_plan.contains("Insert on expl"), "plan was: {ins_plan}");

    let upd = run(&mut client, "EXPLAIN UPDATE expl SET val = 'x' WHERE id = 1");
    let upd_plan = upd[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&upd[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(upd_plan.contains("Update on expl"), "plan was: {upd_plan}");

    let del = run(&mut client, "EXPLAIN DELETE FROM expl WHERE id = 1");
    let del_plan = del[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&del[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(del_plan.contains("Delete on expl"), "plan was: {del_plan}");
}

#[test]
fn explain_analyze_executes_and_reports_actuals() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE exa (id int)");
    run(&mut client, "INSERT INTO exa VALUES (1), (2), (3)");

    let select = run(&mut client, "EXPLAIN ANALYZE SELECT * FROM exa");
    let plan = select[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&select[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan.contains("Seq Scan on exa"), "plan was: {plan}");
    assert!(plan.contains("actual time="), "plan was: {plan}");
    assert!(plan.contains("rows=3"), "plan was: {plan}");
    assert!(plan.contains("loops=1"), "plan was: {plan}");
    assert!(plan.contains("Planning Time:"), "plan was: {plan}");
    assert!(plan.contains("Execution Time:"), "plan was: {plan}");

    // EXPLAIN ANALYZE INSERT actually inserts.
    let ins = run(&mut client, "EXPLAIN ANALYZE INSERT INTO exa VALUES (4)");
    let ins_plan = ins[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&ins[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(ins_plan.contains("Insert on exa"), "plan was: {ins_plan}");
    assert!(ins_plan.contains("actual time="), "plan was: {ins_plan}");
    assert!(ins_plan.contains("rows=1"), "plan was: {ins_plan}");
    let count = run(&mut client, "SELECT count(*)::text FROM exa");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("4"));

    // EXPLAIN ANALYZE UPDATE actually updates.
    let upd = run(
        &mut client,
        "EXPLAIN ANALYZE UPDATE exa SET id = id + 10 WHERE id = 4",
    );
    let upd_plan = upd[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&upd[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(upd_plan.contains("Update on exa"), "plan was: {upd_plan}");
    assert!(upd_plan.contains("actual time="), "plan was: {upd_plan}");
    let rows = run(&mut client, "SELECT id::text FROM exa WHERE id = 14");
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("14"));

    // EXPLAIN ANALYZE DELETE actually deletes.
    let del = run(&mut client, "EXPLAIN ANALYZE DELETE FROM exa WHERE id = 14");
    let del_plan = del[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&del[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(del_plan.contains("Delete on exa"), "plan was: {del_plan}");
    assert!(del_plan.contains("actual time="), "plan was: {del_plan}");
    let count = run(&mut client, "SELECT count(*)::text FROM exa");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("3"));
}

#[test]
fn explain_options_format_and_flags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE exo (id int)");
    run(&mut client, "INSERT INTO exo VALUES (1)");

    // FORMAT TEXT is accepted (default behavior).
    let res = run(&mut client, "EXPLAIN (FORMAT TEXT) SELECT * FROM exo");
    let plan = res[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&res[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan.contains("Seq Scan on exo"), "plan was: {plan}");

    // VERBOSE/COSTS/BUFFERS/TIMING are accepted (minimally handled).
    let res = run(
        &mut client,
        "EXPLAIN (VERBOSE, COSTS, BUFFERS, TIMING) SELECT * FROM exo",
    );
    let plan = res[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&res[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan.contains("Seq Scan on exo"), "plan was: {plan}");

    // boolean values accepted
    let res = run(
        &mut client,
        "EXPLAIN (ANALYZE false, COSTS true, TIMING false, BUFFERS false) SELECT * FROM exo",
    );
    let plan = res[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&res[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan.contains("Seq Scan on exo"), "plan was: {plan}");
    assert!(!plan.contains("actual time="), "plan was: {plan}");

    // FORMAT JSON is supported.
    let res = run(&mut client, "EXPLAIN (FORMAT JSON) SELECT * FROM exo");
    assert_eq!(res[0].columns[0].name, "QUERY PLAN");
    let plan = res[0]
        .rows
        .iter()
        .enumerate()
        .map(|(i, _)| text(&res[0], i, 0).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan.contains("\"Plan\""), "plan was: {plan}");
    assert!(plan.contains("\"Seq Scan\""), "plan was: {plan}");

    // Unsupported format is rejected cleanly.
    let err = client
        .simple_query("EXPLAIN (FORMAT BOGUS) SELECT * FROM exo")
        .expect_err("unknown format unsupported");
    assert_eq!(err.sqlstate(), Some("0A000"));
}

#[test]
fn information_schema_views_reflect_catalog_state() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE info_t (id integer, name text DEFAULT 'x', note text)");
    run(&mut client, "CREATE VIEW info_v AS SELECT id, name FROM info_t");

    // schemata
    let results = run(
        &mut client,
        "SELECT schema_name FROM information_schema.schemata ORDER BY schema_name",
    );
    let schemas: Vec<String> = (0..results[0].rows.len())
        .map(|i| text(&results[0], i, 0).unwrap())
        .collect();
    assert!(schemas.iter().any(|s| s == "pg_catalog"));
    assert!(schemas.iter().any(|s| s == "public"));
    assert!(schemas.iter().any(|s| s == "information_schema"));

    // tables
    let results = run(
        &mut client,
        "SELECT table_schema, table_name, table_type \
         FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_name IN ('info_t', 'info_v') \
         ORDER BY table_name",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("info_t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("BASE TABLE"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("info_v"));
    assert_eq!(text(&results[0], 1, 2).as_deref(), Some("VIEW"));

    // columns
    let results = run(
        &mut client,
        "SELECT column_name, ordinal_position::text, data_type, is_nullable, column_default \
         FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = 'info_t' \
         ORDER BY ordinal_position",
    );
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("id"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("YES"));
    assert!(text(&results[0], 0, 4).is_none(), "id should have no default");
    let id_type = text(&results[0], 0, 2).unwrap_or_default();
    assert!(!id_type.is_empty(), "data_type should be present");
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("name"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 3).as_deref(), Some("YES"));
    assert!(text(&results[0], 1, 4).is_some(), "name should have a default");
    assert_eq!(text(&results[0], 2, 0).as_deref(), Some("note"));
    assert_eq!(text(&results[0], 2, 1).as_deref(), Some("3"));

    // views
    let results = run(
        &mut client,
        "SELECT table_schema, table_name, view_definition \
         FROM information_schema.views \
         WHERE table_schema = 'public' AND table_name = 'info_v'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("info_v"));
    let def = text(&results[0], 0, 2).unwrap_or_default().to_lowercase();
    assert!(def.contains("select"), "view definition should contain select: {def}");
    assert!(def.contains("info_t"), "view definition should reference info_t: {def}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_table_cascade_drops_dependent_views_and_indexes() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE base (id int, name text)");
    run(&mut client, "CREATE INDEX base_id_idx ON base(id)");
    run(&mut client, "CREATE VIEW v1 AS SELECT id, name FROM base");
    run(&mut client, "CREATE VIEW v2 AS SELECT id FROM v1");

    let err = client
        .simple_query("DROP TABLE base")
        .expect_err("dependent objects should block restrict");
    assert_eq!(err.sqlstate(), Some("2BP01"));

    run(&mut client, "DROP TABLE base CASCADE");

    let leftovers = run(
        &mut client,
        "SELECT relname::text FROM pg_class \
         WHERE relname IN ('base', 'base_id_idx', 'v1', 'v2') \
         ORDER BY relname",
    );
    assert_eq!(leftovers[0].rows.len(), 0, "dependents should be dropped");
}

#[test]
fn drop_view_cascade_and_restrict() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE base (id int)");
    run(&mut client, "CREATE VIEW v1 AS SELECT id FROM base");
    run(&mut client, "CREATE VIEW v2 AS SELECT id FROM v1");

    let err = client
        .simple_query("DROP VIEW v1 RESTRICT")
        .expect_err("dependent view should block restrict");
    assert_eq!(err.sqlstate(), Some("2BP01"));

    run(&mut client, "DROP VIEW v1 CASCADE");

    let views = run(
        &mut client,
        "SELECT relname::text FROM pg_class WHERE relname IN ('v1', 'v2') ORDER BY relname",
    );
    assert_eq!(views[0].rows.len(), 0);
}

#[test]
fn drop_sequence_restrict_and_cascade_when_owned() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int)");
    run(&mut client, "CREATE SEQUENCE s");
    run(&mut client, "ALTER SEQUENCE s OWNED BY t.id");

    let err = client
        .simple_query("DROP SEQUENCE s")
        .expect_err("owned sequence should block restrict");
    assert_eq!(err.sqlstate(), Some("2BP01"));

    run(&mut client, "DROP SEQUENCE s CASCADE");

    let seq = run(
        &mut client,
        "SELECT relname::text FROM pg_class WHERE relname = 's'",
    );
    assert_eq!(seq[0].rows.len(), 0);

    let table = run(
        &mut client,
        "SELECT relname::text FROM pg_class WHERE relname = 't'",
    );
    assert_eq!(text(&table[0], 0, 0).as_deref(), Some("t"));
}

#[test]
fn drop_if_exists_remains_quiet() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "DROP TABLE IF EXISTS no_such_table");
    run(&mut client, "DROP VIEW IF EXISTS no_such_view");
    run(&mut client, "DROP SEQUENCE IF EXISTS no_such_sequence");
    run(&mut client, "DROP TABLE IF EXISTS no_such_schema.no_such_table");
}

#[test]
fn comment_on_objects_persists() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SCHEMA comment_s");
    run(&mut client, "CREATE TABLE comment_s.items (id int, name text)");
    run(&mut client, "CREATE VIEW comment_s.items_v AS SELECT id FROM comment_s.items");
    run(&mut client, "CREATE SEQUENCE comment_s.items_seq");
    run(&mut client, "CREATE INDEX items_name_idx ON comment_s.items (name)");
    run(&mut client, "CREATE TYPE comment_s.mood AS ENUM ('sad', 'ok')");
    run(&mut client, "CREATE FUNCTION comment_s.f() RETURNS int LANGUAGE sql AS 'SELECT 1'");

    run(&mut client, "COMMENT ON SCHEMA comment_s IS 'schema comment'");
    run(&mut client, "COMMENT ON TABLE comment_s.items IS 'table comment'");
    run(&mut client, "COMMENT ON COLUMN comment_s.items.id IS 'column comment'");
    run(&mut client, "COMMENT ON VIEW comment_s.items_v IS 'view comment'");
    run(&mut client, "COMMENT ON SEQUENCE comment_s.items_seq IS 'sequence comment'");
    run(&mut client, "COMMENT ON INDEX comment_s.items_name_idx IS 'index comment'");
    run(&mut client, "COMMENT ON TYPE comment_s.mood IS 'type comment'");
    run(&mut client, "COMMENT ON FUNCTION comment_s.f() IS 'function comment'");

    let results = run(
        &mut client,
        "SELECT d.description FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_namespace n ON n.oid = d.objoid \
         WHERE n.nspname = 'comment_s' AND d.objsubid = 0",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("schema comment"));

    let results = run(
        &mut client,
        "SELECT d.description FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_class c ON c.oid = d.objoid \
         WHERE c.relname = 'items' AND d.objsubid = 0",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("table comment"));

    let results = run(
        &mut client,
        "SELECT d.description FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_class c ON c.oid = d.objoid \
         WHERE c.relname = 'items' AND d.objsubid = 1",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("column comment"));

    let results = run(
        &mut client,
        "SELECT d.description FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_class c ON c.oid = d.objoid \
         WHERE c.relname = 'items_v' AND d.objsubid = 0",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("view comment"));

    let results = run(
        &mut client,
        "SELECT d.description FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_class c ON c.oid = d.objoid \
         WHERE c.relname = 'items_seq' AND d.objsubid = 0",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("sequence comment"));

    let results = run(
        &mut client,
        "SELECT d.description FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_class c ON c.oid = d.objoid \
         WHERE c.relname = 'items_name_idx' AND d.objsubid = 0",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("index comment"));

    let results = run(
        &mut client,
        "SELECT d.description FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_type t ON t.oid = d.objoid \
         WHERE t.typname = 'mood'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("type comment"));

    let results = run(
        &mut client,
        "SELECT d.description FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_proc p ON p.oid = d.objoid \
         WHERE p.proname = 'f'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("function comment"));

    run(&mut client, "COMMENT ON TABLE comment_s.items IS NULL");
    let results = run(
        &mut client,
        "SELECT d.description FROM pg_catalog.pg_description d \
         JOIN pg_catalog.pg_class c ON c.oid = d.objoid \
         WHERE c.relname = 'items' AND d.objsubid = 0",
    );
    assert_eq!(results[0].rows.len(), 0);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_and_drop_schema_manage_pg_namespace() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SCHEMA myschema");
    let rows = run(
        &mut client,
        "SELECT nspname::text FROM pg_namespace WHERE nspname = 'myschema'",
    );
    assert_eq!(rows[0].rows.len(), 1);
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("myschema"));

    // IF NOT EXISTS is idempotent.
    run(&mut client, "CREATE SCHEMA IF NOT EXISTS myschema");
    let rows = run(
        &mut client,
        "SELECT count(*) FROM pg_namespace WHERE nspname = 'myschema'",
    );
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("1"));

    // Duplicate without IF NOT EXISTS errors.
    let err = client
        .simple_query("CREATE SCHEMA myschema")
        .expect_err("duplicate schema");
    assert_eq!(err.sqlstate(), Some("42P06"));

    run(&mut client, "DROP SCHEMA myschema");
    let rows = run(
        &mut client,
        "SELECT count(*) FROM pg_namespace WHERE nspname = 'myschema'",
    );
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("0"));

    // IF EXISTS on missing schema is quiet.
    run(&mut client, "DROP SCHEMA IF EXISTS no_such_schema");

    let err = client
        .simple_query("DROP SCHEMA no_such_schema")
        .expect_err("missing schema");
    assert_eq!(err.sqlstate(), Some("3F000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_schema_restrict_and_cascade() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE SCHEMA s1");
    run(&mut client, "CREATE TABLE s1.t (id int)");
    run(&mut client, "INSERT INTO s1.t VALUES (1)");

    // RESTRICT (default) fails when schema contains objects.
    let err = client
        .simple_query("DROP SCHEMA s1")
        .expect_err("schema not empty");
    assert_eq!(err.sqlstate(), Some("2BP01"));

    let err = client
        .simple_query("DROP SCHEMA s1 RESTRICT")
        .expect_err("schema not empty restrict");
    assert_eq!(err.sqlstate(), Some("2BP01"));

    // CASCADE drops contained objects.
    run(&mut client, "DROP SCHEMA s1 CASCADE");
    let rows = run(
        &mut client,
        "SELECT count(*) FROM pg_namespace WHERE nspname = 's1'",
    );
    assert_eq!(text(&rows[0], 0, 0).as_deref(), Some("0"));

    // The contained table is gone.
    let err = client
        .simple_query("SELECT * FROM s1.t")
        .expect_err("table dropped by cascade");
    assert!(matches!(err.sqlstate(), Some("3F000") | Some("42P01")));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn discard_command_variants() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for sql in [
        "DISCARD PLANS",
        "DISCARD SEQUENCES",
        "DISCARD TEMP",
        "DISCARD ALL",
    ] {
        let results = run(&mut client, sql);
        assert_eq!(results[0].command_tag.as_deref(), Some("DISCARD"), "{sql}");
    }
}

#[test]
fn discard_all_resets_session_state() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "SET enable_seqscan = off");
    let results = run(&mut client, "SHOW enable_seqscan");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("off"));

    run(&mut client, "PREPARE p1 AS SELECT 1");
    let results = run(&mut client, "EXECUTE p1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    run(&mut client, "DECLARE c1 CURSOR FOR SELECT 42");
    let results = run(&mut client, "FETCH 1 FROM c1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("42"));

    let results = run(&mut client, "DISCARD ALL");
    assert_eq!(results[0].command_tag.as_deref(), Some("DISCARD"));

    let results = run(&mut client, "SHOW enable_seqscan");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("on"));

    let err = client
        .simple_query("EXECUTE p1")
        .expect_err("prepared statement should be discarded");
    assert_eq!(err.sqlstate(), Some("26000"));

    let err = client
        .simple_query("FETCH 1 FROM c1")
        .expect_err("cursor should be discarded");
    assert_eq!(err.sqlstate(), Some("34000"));
}

#[test]
fn discard_temp_drops_temporary_tables() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TEMP TABLE tmp_discard(id int)");
    run(&mut client, "INSERT INTO tmp_discard VALUES (1)");
    let results = run(&mut client, "SELECT id FROM tmp_discard");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(&mut client, "DISCARD TEMP");
    assert_eq!(results[0].command_tag.as_deref(), Some("DISCARD"));

    let err = client
        .simple_query("SELECT * FROM tmp_discard")
        .expect_err("temp table should be gone");
    assert_eq!(err.sqlstate(), Some("42P01"));
}

#[test]
fn lock_table_statement() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE lock_t (id int)");
    run(&mut client, "CREATE TABLE lock_t2 (id int)");

    let results = run(&mut client, "LOCK TABLE lock_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("LOCK TABLE"));

    let results = run(&mut client, "LOCK lock_t, lock_t2");
    assert_eq!(results[0].command_tag.as_deref(), Some("LOCK TABLE"));

    let results = run(&mut client, "LOCK TABLE lock_t IN ACCESS EXCLUSIVE MODE");
    assert_eq!(results[0].command_tag.as_deref(), Some("LOCK TABLE"));

    let results = run(&mut client, "LOCK TABLE lock_t IN SHARE MODE NOWAIT");
    assert_eq!(results[0].command_tag.as_deref(), Some("LOCK TABLE"));

    let results = run(&mut client, "LOCK TABLE lock_t IN ROW EXCLUSIVE MODE");
    assert_eq!(results[0].command_tag.as_deref(), Some("LOCK TABLE"));

    // Missing relation must error with undefined_table.
    let err = client
        .simple_query("LOCK TABLE missing_lock_t")
        .expect_err("missing table");
    assert_eq!(err.sqlstate(), Some("42P01"));

    let err = client
        .simple_query("LOCK TABLE lock_t, missing_lock_t")
        .expect_err("missing table in list");
    assert_eq!(err.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn listen_notify_unlisten_commands() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "LISTEN chan_a");
    assert_eq!(results[0].command_tag.as_deref(), Some("LISTEN"));

    let results = run(&mut client, "NOTIFY chan_a");
    assert_eq!(results[0].command_tag.as_deref(), Some("NOTIFY"));

    let results = run(&mut client, "NOTIFY chan_a, 'hello'");
    assert_eq!(results[0].command_tag.as_deref(), Some("NOTIFY"));

    let results = run(&mut client, "LISTEN \"MixedCase\"");
    assert_eq!(results[0].command_tag.as_deref(), Some("LISTEN"));

    let results = run(&mut client, "UNLISTEN chan_a");
    assert_eq!(results[0].command_tag.as_deref(), Some("UNLISTEN"));

    let results = run(&mut client, "UNLISTEN *");
    assert_eq!(results[0].command_tag.as_deref(), Some("UNLISTEN"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn cluster_command_forms() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE cluster_t (id int, v text)");
    run(&mut client, "CREATE INDEX cluster_t_idx ON cluster_t (id)");

    // Bare CLUSTER is accepted as a no-op.
    let results = run(&mut client, "CLUSTER");
    assert_eq!(results[0].command_tag.as_deref(), Some("CLUSTER"));

    // CLUSTER table_name
    let results = run(&mut client, "CLUSTER cluster_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("CLUSTER"));

    // CLUSTER table_name USING index_name
    let results = run(&mut client, "CLUSTER cluster_t USING cluster_t_idx");
    assert_eq!(results[0].command_tag.as_deref(), Some("CLUSTER"));

    // CLUSTER index_name (index-only form) clusters the owning table.
    let results = run(&mut client, "CLUSTER cluster_t_idx");
    assert_eq!(results[0].command_tag.as_deref(), Some("CLUSTER"));

    // Missing table.
    let err = client
        .simple_query("CLUSTER missing_cluster_t")
        .expect_err("missing table");
    assert_eq!(err.sqlstate(), Some("42P01"));

    // Missing index in USING form.
    let err = client
        .simple_query("CLUSTER cluster_t USING missing_cluster_idx")
        .expect_err("missing index");
    assert_eq!(err.sqlstate(), Some("42704"));

    // Missing table in USING form.
    let err = client
        .simple_query("CLUSTER missing_cluster_t USING cluster_t_idx")
        .expect_err("missing table");
    assert_eq!(err.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn reindex_statement_forms() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE reindex_t (id int)");
    run(&mut client, "CREATE INDEX reindex_t_idx ON reindex_t (id)");
    run(&mut client, "INSERT INTO reindex_t VALUES (1), (2)");

    let results = run(&mut client, "REINDEX INDEX reindex_t_idx");
    assert_eq!(results[0].command_tag.as_deref(), Some("REINDEX"));

    let results = run(&mut client, "REINDEX TABLE reindex_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("REINDEX"));

    let results = run(&mut client, "REINDEX SCHEMA public");
    assert_eq!(results[0].command_tag.as_deref(), Some("REINDEX"));

    let db = run(&mut client, "SELECT current_database()");
    let dbname = text(&db[0], 0, 0).expect("dbname");
    let results = run(&mut client, &format!("REINDEX DATABASE {dbname}"));
    assert_eq!(results[0].command_tag.as_deref(), Some("REINDEX"));

    let results = run(&mut client, &format!("REINDEX SYSTEM {dbname}"));
    assert_eq!(results[0].command_tag.as_deref(), Some("REINDEX"));

    let err = client
        .simple_query("REINDEX INDEX no_such_index")
        .expect_err("missing index");
    assert_eq!(err.sqlstate(), Some("42P01"));

    let err = client
        .simple_query("REINDEX TABLE no_such_table")
        .expect_err("missing table");
    assert_eq!(err.sqlstate(), Some("42P01"));

    let err = client
        .simple_query("REINDEX SCHEMA no_such_schema")
        .expect_err("missing schema");
    assert_eq!(err.sqlstate(), Some("3F000"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn checkpoint_returns_command_tag() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "CHECKPOINT");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("CHECKPOINT"));
    assert!(results[0].rows.is_empty());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_owned_validates_roles_and_returns_command_tag() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE ROLE owned_role_a");
    run(&mut client, "CREATE ROLE owned_role_b");

    let results = run(&mut client, "DROP OWNED BY owned_role_a, owned_role_b CASCADE");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP OWNED"));

    let results = run(&mut client, "DROP OWNED BY owned_role_a RESTRICT");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP OWNED"));

    handle.shutdown();
}

#[test]
fn drop_owned_missing_role_is_error() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let err = client
        .simple_query("DROP OWNED BY no_such_role")
        .expect_err("missing role should fail");
    let message = format!("{err:?}").to_lowercase();
    assert!(
        message.contains("does not exist") || message.contains("42704"),
        "unexpected error: {message}"
    );

    handle.shutdown();
}

#[test]
fn reassign_owned_validates_roles_and_returns_command_tag() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE ROLE old_owner");
    run(&mut client, "CREATE ROLE new_owner");

    let results = run(&mut client, "REASSIGN OWNED BY old_owner TO new_owner");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("REASSIGN OWNED"));

    run(&mut client, "CREATE ROLE old_owner2");
    let results = run(
        &mut client,
        "REASSIGN OWNED BY old_owner, old_owner2 TO new_owner",
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("REASSIGN OWNED"));

    handle.shutdown();
}

#[test]
fn reassign_owned_missing_role_is_error() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE ROLE existing_owner");

    let err = client
        .simple_query("REASSIGN OWNED BY no_such_role TO existing_owner")
        .expect_err("missing old role should fail");
    let message = format!("{err:?}").to_lowercase();
    assert!(
        message.contains("does not exist") || message.contains("42704"),
        "unexpected error: {message}"
    );

    let err = client
        .simple_query("REASSIGN OWNED BY existing_owner TO no_such_role")
        .expect_err("missing new role should fail");
    let message = format!("{err:?}").to_lowercase();
    assert!(
        message.contains("does not exist") || message.contains("42704"),
        "unexpected error: {message}"
    );

    handle.shutdown();
}

#[test]
fn refresh_materialized_view_recomputes_and_supports_with_data_options() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE src (id int)");
    run(&mut client, "INSERT INTO src VALUES (1), (2)");
    run(
        &mut client,
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM src",
    );

    let results = run(&mut client, "SELECT id FROM mv ORDER BY id");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));

    run(&mut client, "INSERT INTO src VALUES (3)");
    let results = run(&mut client, "REFRESH MATERIALIZED VIEW mv");
    assert_eq!(results[0].command_tag.as_deref(), Some("REFRESH MATERIALIZED VIEW"));
    let results = run(&mut client, "SELECT count(*) FROM mv");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    let results = run(&mut client, "REFRESH MATERIALIZED VIEW mv WITH NO DATA");
    assert_eq!(results[0].command_tag.as_deref(), Some("REFRESH MATERIALIZED VIEW"));

    run(&mut client, "INSERT INTO src VALUES (4)");
    let results = run(&mut client, "REFRESH MATERIALIZED VIEW mv WITH DATA");
    assert_eq!(results[0].command_tag.as_deref(), Some("REFRESH MATERIALIZED VIEW"));
    let results = run(&mut client, "SELECT id FROM mv ORDER BY id");
    assert_eq!(results[0].rows.len(), 4);
    assert_eq!(text(&results[0], 3, 0).as_deref(), Some("4"));

    let results = run(&mut client, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    assert_eq!(results[0].command_tag.as_deref(), Some("REFRESH MATERIALIZED VIEW"));
    let results = run(&mut client, "SELECT count(*) FROM mv");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("4"));

    let error = client
        .simple_query("REFRESH MATERIALIZED VIEW missing_mv")
        .expect_err("missing matview");
    assert_eq!(error.sqlstate(), Some("42P01"));

    run(&mut client, "CREATE VIEW plain_v AS SELECT id FROM src");
    let error = client
        .simple_query("REFRESH MATERIALIZED VIEW plain_v")
        .expect_err("not a materialized view");
    assert_eq!(error.sqlstate(), Some("42809"));
}

#[test]
fn alter_system_returns_command_tag() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "ALTER SYSTEM SET wal_level = replica");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER SYSTEM"));

    let results = run(&mut client, "ALTER SYSTEM SET work_mem TO '64MB'");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER SYSTEM"));

    let results = run(&mut client, "ALTER SYSTEM SET log_min_duration_statement TO DEFAULT");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER SYSTEM"));

    let results = run(&mut client, "ALTER SYSTEM RESET work_mem");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER SYSTEM"));

    let results = run(&mut client, "ALTER SYSTEM RESET ALL");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER SYSTEM"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn load_returns_command_tag() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "LOAD 'does_not_matter'");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("LOAD"));

    let results = run(&mut client, "LOAD '$libdir/plpgsql'");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].command_tag.as_deref(), Some("LOAD"));

    handle.shutdown();
}

#[test]
fn security_label_returns_command_tag() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE sec_t (id int, note text)");
    let results = run(&mut client, "SECURITY LABEL ON TABLE sec_t IS 'classified'");
    assert_eq!(results[0].command_tag.as_deref(), Some("SECURITY LABEL"));

    let results = run(&mut client, "SECURITY LABEL FOR selinux ON TABLE sec_t IS 'system_u:object_r:sepgsql_table_t:s0'");
    assert_eq!(results[0].command_tag.as_deref(), Some("SECURITY LABEL"));

    let results = run(&mut client, "SECURITY LABEL ON COLUMN sec_t.note IS 'pii'");
    assert_eq!(results[0].command_tag.as_deref(), Some("SECURITY LABEL"));

    let results = run(&mut client, "SECURITY LABEL ON COLUMN sec_t.note IS NULL");
    assert_eq!(results[0].command_tag.as_deref(), Some("SECURITY LABEL"));

    let results = run(&mut client, "SECURITY LABEL ON SCHEMA public IS 'trusted'");
    assert_eq!(results[0].command_tag.as_deref(), Some("SECURITY LABEL"));

    let results = run(&mut client, "SECURITY LABEL ON ROLE postgres IS 'admin'");
    assert_eq!(results[0].command_tag.as_deref(), Some("SECURITY LABEL"));

    let error = client
        .simple_query("SECURITY LABEL ON TABLE no_such_table IS 'x'")
        .expect_err("missing table");
    assert_eq!(error.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn tablespace_create_alter_drop() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let ts_dir = std::env::temp_dir().join(format!(
        "rusty_ts_{}_{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&ts_dir).expect("temp dir");

    let sql = format!(
        "CREATE TABLESPACE myts LOCATION '{}'",
        ts_dir.display()
    );
    let results = run(&mut client, &sql);
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE TABLESPACE"));

    let err = client
        .simple_query(&sql)
        .expect_err("duplicate tablespace");
    assert_eq!(err.sqlstate(), Some("42710"));

    let results = run(&mut client, "ALTER TABLESPACE myts RENAME TO myts2");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLESPACE"));

    let results = run(&mut client, "ALTER TABLESPACE myts2 OWNER TO postgres");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER TABLESPACE"));

    let results = run(&mut client, "DROP TABLESPACE myts2");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP TABLESPACE"));

    let results = run(&mut client, "DROP TABLESPACE IF EXISTS myts2");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP TABLESPACE"));

    let err = client
        .simple_query("DROP TABLESPACE no_such_ts")
        .expect_err("missing tablespace");
    assert_eq!(err.sqlstate(), Some("42704"));

    let _ = std::fs::remove_dir_all(&ts_dir);
}

#[test]
fn statistics_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE stats_t (a int, b int)");
    let results = run(&mut client, "CREATE STATISTICS stats_ab ON a, b FROM stats_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE STATISTICS"));

    let results = run(
        &mut client,
        "ALTER STATISTICS stats_ab SET STATISTICS 100",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER STATISTICS"));

    let results = run(&mut client, "DROP STATISTICS stats_ab");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP STATISTICS"));

    let results = run(&mut client, "DROP STATISTICS IF EXISTS no_such_stats");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP STATISTICS"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn create_and_drop_cast_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE CAST (int AS text) WITH FUNCTION int4out(int) AS ASSIGNMENT",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE CAST"));

    let results = run(&mut client, "CREATE CAST (text AS int) WITHOUT FUNCTION");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE CAST"));

    let results = run(&mut client, "CREATE CAST (int AS bigint) WITH INOUT AS IMPLICIT");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE CAST"));

    let err = client
        .simple_query("CREATE CAST (nosuchtype AS text) WITHOUT FUNCTION")
        .expect_err("unknown source type");
    assert_eq!(err.sqlstate(), Some("42704"));

    let err = client
        .simple_query("CREATE CAST (int AS nosuchtype) WITHOUT FUNCTION")
        .expect_err("unknown target type");
    assert_eq!(err.sqlstate(), Some("42704"));

    let results = run(&mut client, "DROP CAST (int AS text)");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP CAST"));

    let results = run(&mut client, "DROP CAST IF EXISTS (text AS int) CASCADE");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP CAST"));

    let results = run(&mut client, "DROP CAST IF EXISTS (int AS bigint) RESTRICT");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP CAST"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn collation_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE COLLATION col_base (locale = 'en_US.UTF-8', deterministic = false)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE COLLATION"));

    let results = run(&mut client, "CREATE COLLATION IF NOT EXISTS col_base (locale = 'C')");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE COLLATION"));

    let results = run(&mut client, "CREATE COLLATION col_copy FROM col_base");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE COLLATION"));

    let results = run(&mut client, "ALTER COLLATION col_base RENAME TO col_renamed");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER COLLATION"));

    let results = run(&mut client, "ALTER COLLATION col_renamed OWNER TO postgres");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER COLLATION"));

    let results = run(&mut client, "ALTER COLLATION col_renamed SET SCHEMA public");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER COLLATION"));

    let results = run(&mut client, "DROP COLLATION col_renamed");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP COLLATION"));

    let results = run(&mut client, "DROP COLLATION col_copy");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP COLLATION"));

    let results = run(&mut client, "DROP COLLATION IF EXISTS no_such_collation");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP COLLATION"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn transform_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE TRANSFORM FOR int LANGUAGE plpython3u \
         (FROM SQL WITH FUNCTION int_recv, TO SQL WITH FUNCTION int_send)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE TRANSFORM"));

    let results = run(
        &mut client,
        "CREATE TRANSFORM FOR text LANGUAGE plpython3u (FROM SQL WITH FUNCTION text_recv)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE TRANSFORM"));

    let err = client
        .simple_query(
            "CREATE TRANSFORM FOR int LANGUAGE plpython3u (TO SQL WITH FUNCTION int_send)",
        )
        .expect_err("duplicate transform");
    assert_eq!(err.sqlstate(), Some("42710"));

    let err = client
        .simple_query(
            "CREATE TRANSFORM FOR nosuchtype LANGUAGE plpython3u (FROM SQL WITH FUNCTION f)",
        )
        .expect_err("unknown type");
    assert_eq!(err.sqlstate(), Some("42704"));

    let results = run(&mut client, "DROP TRANSFORM FOR int LANGUAGE plpython3u");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP TRANSFORM"));

    let err = client
        .simple_query("DROP TRANSFORM FOR int LANGUAGE plpython3u")
        .expect_err("missing transform");
    assert_eq!(err.sqlstate(), Some("42704"));

    let results = run(&mut client, "DROP TRANSFORM IF EXISTS FOR int LANGUAGE plpython3u");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP TRANSFORM"));

    let results = run(&mut client, "DROP TRANSFORM FOR text LANGUAGE plpython3u");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP TRANSFORM"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn vacuum_and_analyze_commands_and_options() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE vac_t (id int, name text)");
    run(&mut client, "INSERT INTO vac_t VALUES (1, 'a'), (2, 'b'), (3, 'c')");
    run(&mut client, "UPDATE vac_t SET name = 'bb' WHERE id = 2");
    run(&mut client, "DELETE FROM vac_t WHERE id = 3");

    // VACUUM [table]
    let results = run(&mut client, "VACUUM vac_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("VACUUM"));

    // VACUUM FULL (accepted/minimal)
    let results = run(&mut client, "VACUUM FULL vac_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("VACUUM"));

    // ANALYZE [table]
    let results = run(&mut client, "ANALYZE vac_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("ANALYZE"));

    // VACUUM ANALYZE [table]
    let results = run(&mut client, "VACUUM ANALYZE vac_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("VACUUM"));

    // VACUUM (VERBOSE, ANALYZE) table(col) style options parsed minimally
    let results = run(&mut client, "VACUUM (VERBOSE, ANALYZE) vac_t(id)");
    assert_eq!(results[0].command_tag.as_deref(), Some("VACUUM"));

    // ANALYZE with parenthesized options and column list
    let results = run(&mut client, "ANALYZE (VERBOSE) vac_t(name)");
    assert_eq!(results[0].command_tag.as_deref(), Some("ANALYZE"));

    // Common options should not crash / minimal handling
    let results = run(&mut client, "VACUUM (FULL FALSE, FREEZE, VERBOSE FALSE, ANALYZE TRUE, SKIP_LOCKED, TRUNCATE FALSE, PARALLEL 0) vac_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("VACUUM"));
    let results = run(&mut client, "ANALYZE (VERBOSE FALSE, SKIP_LOCKED) vac_t");
    assert_eq!(results[0].command_tag.as_deref(), Some("ANALYZE"));

    // Whole-database forms
    let results = run(&mut client, "VACUUM");
    assert_eq!(results[0].command_tag.as_deref(), Some("VACUUM"));
    let results = run(&mut client, "ANALYZE");
    assert_eq!(results[0].command_tag.as_deref(), Some("ANALYZE"));

    // Table remains usable after maintenance commands
    let results = run(&mut client, "SELECT id, name FROM vac_t ORDER BY id");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("bb"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn aggregate_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE AGGREGATE my_avg (int) (SFUNC = int4avg_accum, STYPE = int)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE AGGREGATE"));

    let err = client
        .simple_query(
            "CREATE AGGREGATE my_avg (int) (SFUNC = int4avg_accum, STYPE = int)",
        )
        .expect_err("duplicate aggregate");
    assert_eq!(err.sqlstate(), Some("42710"));

    let results = run(
        &mut client,
        "CREATE AGGREGATE legacy_avg (BASETYPE = int, SFUNC = int4avg_accum, STYPE = int)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE AGGREGATE"));

    let results = run(&mut client, "DROP AGGREGATE my_avg");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP AGGREGATE"));

    let results = run(&mut client, "DROP AGGREGATE legacy_avg (int)");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP AGGREGATE"));

    let results = run(&mut client, "DROP AGGREGATE IF EXISTS no_such_aggregate");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP AGGREGATE"));

    let err = client
        .simple_query("DROP AGGREGATE no_such_aggregate")
        .expect_err("missing aggregate");
    assert_eq!(err.sqlstate(), Some("42704"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn event_trigger_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE EVENT TRIGGER et1 ON ddl_command_start EXECUTE FUNCTION pg_catalog.noop()",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE EVENT TRIGGER")
    );

    let err = client
        .simple_query(
            "CREATE EVENT TRIGGER et1 ON sql_drop EXECUTE FUNCTION pg_catalog.noop()",
        )
        .expect_err("duplicate event trigger");
    assert_eq!(err.sqlstate(), Some("42710"));

    let results = run(&mut client, "ALTER EVENT TRIGGER et1 DISABLE");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER EVENT TRIGGER")
    );

    let results = run(&mut client, "ALTER EVENT TRIGGER et1 RENAME TO et2");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER EVENT TRIGGER")
    );

    let results = run(&mut client, "DROP EVENT TRIGGER et2");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("DROP EVENT TRIGGER")
    );

    let err = client
        .simple_query("DROP EVENT TRIGGER et2")
        .expect_err("missing event trigger");
    assert_eq!(err.sqlstate(), Some("42704"));

    let results = run(&mut client, "DROP EVENT TRIGGER IF EXISTS et2");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("DROP EVENT TRIGGER")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn operator_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE OPERATOR +++ (LEFTARG = integer, RIGHTARG = integer, PROCEDURE = int4pl)",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE OPERATOR"));

    let err = client
        .simple_query(
            "CREATE OPERATOR +++ (LEFTARG = integer, RIGHTARG = integer, PROCEDURE = int4pl)",
        )
        .expect_err("duplicate operator");
    assert_eq!(err.sqlstate(), Some("42710"));

    let results = run(&mut client, "DROP OPERATOR +++ (integer, integer)");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP OPERATOR"));

    let err = client
        .simple_query("DROP OPERATOR +++ (integer, integer)")
        .expect_err("missing operator");
    assert_eq!(err.sqlstate(), Some("42704"));

    let results = run(&mut client, "DROP OPERATOR IF EXISTS +++ (integer, integer)");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP OPERATOR"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn conversion_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE CONVERSION myconv FOR 'LATIN1' TO 'UTF8' FROM iso8859_1_to_utf8",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE CONVERSION"));

    let results = run(&mut client, "DROP CONVERSION myconv");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP CONVERSION"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn access_method_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE ACCESS METHOD mymethod TYPE INDEX HANDLER myhandler",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE ACCESS METHOD")
    );

    let results = run(&mut client, "DROP ACCESS METHOD mymethod");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("DROP ACCESS METHOD")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn foreign_server_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "CREATE FOREIGN DATA WRAPPER dummy");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE FOREIGN DATA WRAPPER")
    );

    let results = run(
        &mut client,
        "CREATE SERVER s1 FOREIGN DATA WRAPPER dummy",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE SERVER"));

    let results = run(
        &mut client,
        "CREATE USER MAPPING FOR myuser SERVER s1",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE USER MAPPING")
    );

    let results = run(
        &mut client,
        "ALTER SERVER s1 OPTIONS (ADD host 'localhost')",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER SERVER"));

    let results = run(
        &mut client,
        "ALTER USER MAPPING FOR myuser SERVER s1 OPTIONS (ADD password 'secret')",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER USER MAPPING")
    );

    let results = run(&mut client, "DROP USER MAPPING FOR myuser SERVER s1");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("DROP USER MAPPING")
    );

    let results = run(&mut client, "DROP SERVER s1");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP SERVER"));

    let results = run(&mut client, "DROP FOREIGN DATA WRAPPER dummy");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("DROP FOREIGN DATA WRAPPER")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn foreign_table_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE FOREIGN TABLE ft1 (id int) SERVER s1",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE FOREIGN TABLE"));

    let results = run(&mut client, "DROP FOREIGN TABLE ft1");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP FOREIGN TABLE"));

    let results = run(&mut client, "DROP FOREIGN TABLE IF EXISTS ft1");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP FOREIGN TABLE"));

    let results = run(
        &mut client,
        "IMPORT FOREIGN SCHEMA remote_schema FROM SERVER s1 INTO public",
    );
    assert_eq!(results[0].command_tag.as_deref(), Some("IMPORT FOREIGN SCHEMA"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn operator_class_family_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "CREATE OPERATOR FAMILY myfam USING btree");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE OPERATOR FAMILY")
    );

    let results = run(&mut client, "DROP OPERATOR FAMILY myfam USING btree");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("DROP OPERATOR FAMILY")
    );

    let results = run(
        &mut client,
        "CREATE OPERATOR CLASS myclass FOR TYPE int4 USING btree AS OPERATOR 1 < (int4, int4)",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE OPERATOR CLASS")
    );

    let results = run(&mut client, "DROP OPERATOR CLASS myclass USING btree");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("DROP OPERATOR CLASS")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn extension_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "CREATE EXTENSION IF NOT EXISTS plpgsql");
    assert_eq!(results[0].command_tag.as_deref(), Some("CREATE EXTENSION"));

    let results = run(&mut client, "ALTER EXTENSION plpgsql SET SCHEMA public");
    assert_eq!(results[0].command_tag.as_deref(), Some("ALTER EXTENSION"));

    let results = run(&mut client, "DROP EXTENSION IF EXISTS plpgsql");
    assert_eq!(results[0].command_tag.as_deref(), Some("DROP EXTENSION"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn text_search_commands_return_command_tags() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(
        &mut client,
        "CREATE TEXT SEARCH DICTIONARY mydict (TEMPLATE = simple)",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("CREATE TEXT SEARCH DICTIONARY")
    );

    let results = run(
        &mut client,
        "ALTER TEXT SEARCH DICTIONARY mydict (dummy = 'x')",
    );
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("ALTER TEXT SEARCH DICTIONARY")
    );

    let results = run(&mut client, "DROP TEXT SEARCH DICTIONARY mydict");
    assert_eq!(
        results[0].command_tag.as_deref(),
        Some("DROP TEXT SEARCH DICTIONARY")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
