//! End-to-end tests for replication origin and logical decoding slot functions.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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
            "rusty_server_logical_repl_funcs_{}_{}",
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

fn scalar(client: &mut Client, sql: &str) -> Option<String> {
    let results = run(client, sql);
    if results.is_empty() || results[0].rows.is_empty() {
        return None;
    }
    text(&results[0], 0, 0)
}

fn row_texts(client: &mut Client, sql: &str) -> Vec<Vec<String>> {
    let results = run(client, sql);
    (0..results[0].rows.len())
        .map(|row| {
            (0..results[0].rows[row].len())
                .map(|column| text(&results[0], row, column).unwrap_or_default())
                .collect()
        })
        .collect()
}

fn parse_lsn(value: &str) -> u64 {
    let (high, low) = value.split_once('/').expect("lsn has two halves");
    (u64::from_str_radix(high, 16).expect("hex high") << 32)
        | u64::from_str_radix(low, 16).expect("hex low")
}

fn slot_confirmed_flush(client: &mut Client, slot: &str) -> String {
    scalar(
        client,
        &format!("SELECT confirmed_flush_lsn FROM pg_replication_slots WHERE slot_name = '{slot}'"),
    )
    .expect("slot has a confirmed flush lsn")
}

#[test]
fn replication_origin_lifecycle_and_persistence() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let first_oid =
        scalar(&mut client, "SELECT pg_replication_origin_create('node_a')").expect("origin oid");
    let second_oid =
        scalar(&mut client, "SELECT pg_replication_origin_create('node_b')").expect("origin oid");
    assert_eq!(first_oid, "1");
    assert_eq!(second_oid, "2");

    // Duplicate creation fails with 42710.
    let error = client
        .simple_query("SELECT pg_replication_origin_create('node_a')")
        .expect_err("duplicate origin");
    assert_eq!(error.sqlstate(), Some("42710"));
    assert!(
        error
            .to_string()
            .contains("replication origin with name \"node_a\" already exists"),
        "{error}"
    );

    // Reserved names are rejected.
    let error = client
        .simple_query("SELECT pg_replication_origin_create('pg_internal')")
        .expect_err("reserved origin");
    assert_eq!(error.sqlstate(), Some("42939"));

    // OID lookup finds known origins and returns NULL for unknown ones.
    assert_eq!(
        scalar(&mut client, "SELECT pg_replication_origin_oid('node_a')").as_deref(),
        Some("1")
    );
    assert_eq!(
        scalar(&mut client, "SELECT pg_replication_origin_oid('missing')"),
        None
    );

    // The view lists every origin.
    let rows = row_texts(
        &mut client,
        "SELECT roident, roname FROM pg_replication_origin ORDER BY roident",
    );
    assert_eq!(
        rows,
        vec![
            vec!["1".to_owned(), "node_a".to_owned()],
            vec!["2".to_owned(), "node_b".to_owned()],
        ]
    );

    // Status rows start at 0/0 and can be advanced.
    let status = row_texts(
        &mut client,
        "SELECT local_id, external_id, remote_lsn, local_lsn FROM pg_replication_origin_status ORDER BY local_id",
    );
    assert_eq!(
        status,
        vec![
            vec![
                "1".to_owned(),
                "node_a".to_owned(),
                "0/0".to_owned(),
                "0/0".to_owned(),
            ],
            vec![
                "2".to_owned(),
                "node_b".to_owned(),
                "0/0".to_owned(),
                "0/0".to_owned(),
            ],
        ]
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_replication_origin_progress('node_a', false)"
        ),
        None
    );

    run(
        &mut client,
        "SELECT pg_replication_origin_advance('node_a', '0/100'::pg_lsn)",
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_replication_origin_progress('node_a', false)"
        )
        .as_deref(),
        Some("0/100")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_replication_origin_progress('node_a', true)"
        )
        .as_deref(),
        Some("0/100")
    );

    // Advancing backwards is allowed by PostgreSQL's origin advance.
    run(
        &mut client,
        "SELECT pg_replication_origin_advance('node_a', '0/50'::pg_lsn)",
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_replication_origin_progress('node_a', false)"
        )
        .as_deref(),
        Some("0/50")
    );

    // Missing origins fail with 42704.
    for sql in [
        "SELECT pg_replication_origin_advance('missing', '0/10'::pg_lsn)",
        "SELECT pg_replication_origin_progress('missing', false)",
        "SELECT pg_replication_origin_drop('missing')",
        "SELECT pg_replication_origin_session_setup('missing')",
    ] {
        let error = client.simple_query(sql).expect_err("missing origin");
        assert_eq!(error.sqlstate(), Some("42704"), "{sql}: {error}");
        assert!(error.to_string().contains("does not exist"), "{error}");
    }

    // pg_show_replication_origin_status returns composite rows.
    let status_rows = row_texts(
        &mut client,
        "SELECT * FROM pg_show_replication_origin_status()",
    );
    assert_eq!(status_rows.len(), 2);
    assert!(
        status_rows
            .iter()
            .any(|row| row[0].contains("node_a") && row[0].contains("0/50")),
        "status rows: {status_rows:?}"
    );

    // Drop removes the origin.
    run(&mut client, "SELECT pg_replication_origin_drop('node_b')");
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM pg_replication_origin WHERE roname = 'node_b'"
        )
        .as_deref(),
        Some("0")
    );
    // A recreated origin reuses the lowest free identifier.
    assert_eq!(
        scalar(&mut client, "SELECT pg_replication_origin_create('node_c')").as_deref(),
        Some("2")
    );
    run(
        &mut client,
        "SELECT pg_replication_origin_advance('node_c', '0/200'::pg_lsn)",
    );

    // Origins survive a server restart.
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let rows = row_texts(
        &mut client,
        "SELECT roident, roname FROM pg_replication_origin ORDER BY roident",
    );
    assert_eq!(
        rows,
        vec![
            vec!["1".to_owned(), "node_a".to_owned()],
            vec!["2".to_owned(), "node_c".to_owned()],
        ]
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_replication_origin_progress('node_a', false)"
        )
        .as_deref(),
        Some("0/50")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_replication_origin_progress('node_c', false)"
        )
        .as_deref(),
        Some("0/200")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn replication_origin_session_state_is_per_connection() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client_a = connect(&handle);
    let mut client_b = connect(&handle);

    run(
        &mut client_a,
        "SELECT pg_replication_origin_create('node_a')",
    );
    run(
        &mut client_a,
        "SELECT pg_replication_origin_create('node_b')",
    );
    run(
        &mut client_a,
        "SELECT pg_replication_origin_advance('node_a', '0/100'::pg_lsn)",
    );

    for mut client in [connect(&handle), connect(&handle)] {
        assert_eq!(
            scalar(
                &mut client,
                "SELECT pg_replication_origin_session_is_setup()"
            )
            .as_deref(),
            Some("f")
        );
        let error = client
            .simple_query("SELECT pg_replication_origin_session_reset()")
            .expect_err("no origin configured");
        assert_eq!(error.sqlstate(), Some("55000"));
        assert!(
            error
                .to_string()
                .contains("no replication origin is configured"),
            "{error}"
        );
        let error = client
            .simple_query("SELECT pg_replication_origin_session_progress(false)")
            .expect_err("no origin configured");
        assert_eq!(error.sqlstate(), Some("55000"));
    }

    run(
        &mut client_a,
        "SELECT pg_replication_origin_session_setup('node_a')",
    );
    assert_eq!(
        scalar(
            &mut client_a,
            "SELECT pg_replication_origin_session_is_setup()"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client_b,
            "SELECT pg_replication_origin_session_is_setup()"
        )
        .as_deref(),
        Some("f")
    );
    // Another connection cannot set up an origin that is already active.
    let error = client_b
        .simple_query("SELECT pg_replication_origin_session_setup('node_a')")
        .expect_err("origin in use");
    assert_eq!(error.sqlstate(), Some("55006"));
    assert!(error.to_string().contains("already active"), "{error}");

    // A second origin can be set up independently in the other connection.
    run(
        &mut client_b,
        "SELECT pg_replication_origin_session_setup('node_b')",
    );
    assert_eq!(
        scalar(
            &mut client_b,
            "SELECT pg_replication_origin_session_is_setup()"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client_a,
            "SELECT pg_replication_origin_session_progress(false)"
        )
        .as_deref(),
        Some("0/100")
    );
    assert_eq!(
        scalar(
            &mut client_b,
            "SELECT pg_replication_origin_session_progress(false)"
        ),
        None
    );

    // Setting up a second origin in the same session fails.
    let error = client_a
        .simple_query("SELECT pg_replication_origin_session_setup('node_b')")
        .expect_err("already setup");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(
        error.to_string().contains("when one is already setup"),
        "{error}"
    );

    // Transaction origin setup updates progress at commit.
    run(
        &mut client_a,
        "SELECT pg_replication_origin_xact_setup('0/200'::pg_lsn, now())",
    );
    assert_eq!(
        scalar(
            &mut client_a,
            "SELECT pg_replication_origin_session_progress(false)"
        )
        .as_deref(),
        Some("0/200")
    );
    assert_eq!(
        scalar(
            &mut client_a,
            "SELECT pg_replication_origin_progress('node_a', false)"
        )
        .as_deref(),
        Some("0/200")
    );
    run(&mut client_a, "SELECT pg_replication_origin_xact_reset()");

    // Reset clears only the session that called it.
    run(
        &mut client_a,
        "SELECT pg_replication_origin_session_reset()",
    );
    assert_eq!(
        scalar(
            &mut client_a,
            "SELECT pg_replication_origin_session_is_setup()"
        )
        .as_deref(),
        Some("f")
    );
    assert_eq!(
        scalar(
            &mut client_b,
            "SELECT pg_replication_origin_session_is_setup()"
        )
        .as_deref(),
        Some("t")
    );

    // Disconnect releases the active origin.
    client_b.close().expect("clean termination");
    let mut released = None;
    for _ in 0..100 {
        match client_a.simple_query("SELECT pg_replication_origin_session_setup('node_b')") {
            Ok(_) => {
                released = Some(true);
                break;
            }
            Err(error) => {
                if error.sqlstate() != Some("55006") {
                    panic!("unexpected error: {error}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    assert_eq!(released, Some(true));
    run(
        &mut client_a,
        "SELECT pg_replication_origin_session_reset()",
    );

    client_a.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn replication_origin_views_are_read_only() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for view in ["pg_replication_origin", "pg_replication_origin_status"] {
        let error = client
            .simple_query(&format!("DROP TABLE {view}"))
            .expect_err("view cannot be dropped");
        assert_eq!(error.sqlstate(), Some("42501"), "{view} drop");
        let error = client
            .simple_query(&format!("DELETE FROM {view}"))
            .expect_err("view is not writable");
        assert_eq!(error.sqlstate(), Some("42501"), "{view} delete");
        let error = client
            .simple_query(&format!("INSERT INTO {view} VALUES (1, 'x')"))
            .expect_err("view is not insertable");
        assert_eq!(error.sqlstate(), Some("42501"), "{view} insert");
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn logical_slot_peek_get_and_messages() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // Missing slot fails with 42704.
    for function in [
        "pg_logical_slot_get_changes",
        "pg_logical_slot_peek_changes",
        "pg_logical_slot_get_binary_changes",
        "pg_logical_slot_peek_binary_changes",
    ] {
        let error = client
            .simple_query(&format!("SELECT * FROM {function}('missing')"))
            .expect_err("missing slot");
        assert_eq!(error.sqlstate(), Some("42704"), "{function}: {error}");
        assert!(error.to_string().contains("does not exist"), "{error}");
    }

    run(
        &mut client,
        "SELECT * FROM pg_create_physical_replication_slot('physical_slot', true)",
    );
    let error = client
        .simple_query("SELECT * FROM pg_logical_slot_get_changes('physical_slot')")
        .expect_err("physical slot");
    assert_eq!(error.sqlstate(), Some("55000"));
    assert!(
        error
            .to_string()
            .contains("replication slot \"physical_slot\" is not a logical slot"),
        "{error}"
    );

    run(
        &mut client,
        "SELECT * FROM pg_create_logical_replication_slot('logical_slot', 'test_decoding')",
    );

    // A fresh slot has no changes.
    assert!(
        row_texts(
            &mut client,
            "SELECT * FROM pg_logical_slot_get_changes('logical_slot')"
        )
        .is_empty()
    );

    let before = slot_confirmed_flush(&mut client, "logical_slot");
    let _lsn = scalar(
        &mut client,
        "SELECT pg_logical_emit_message(false, 'prefix', 'hello')",
    )
    .expect("message lsn");

    // Peek returns the message without moving confirmed_flush_lsn.
    let peeked = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_peek_changes('logical_slot')",
    );
    assert_eq!(peeked.len(), 1, "peeked: {peeked:?}");
    assert!(peeked[0][0].contains("message:"), "{peeked:?}");
    assert!(peeked[0][0].contains("hello"), "{peeked:?}");
    assert_eq!(slot_confirmed_flush(&mut client, "logical_slot"), before);
    let peeked_again = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_peek_changes('logical_slot')",
    );
    assert_eq!(peeked_again, peeked);

    // Get returns the same row and advances confirmed_flush_lsn.
    let fetched = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_get_changes('logical_slot')",
    );
    assert_eq!(fetched, peeked);
    let after = slot_confirmed_flush(&mut client, "logical_slot");
    assert!(
        parse_lsn(&after) > parse_lsn(&before),
        "confirmed flush advanced from {before} to {after}"
    );
    assert!(
        row_texts(
            &mut client,
            "SELECT * FROM pg_logical_slot_get_changes('logical_slot')"
        )
        .is_empty()
    );

    // Binary peek/get return bytea data and share the same advancement rules.
    let _first = scalar(
        &mut client,
        "SELECT pg_logical_emit_message(false, 'bin', 'one')",
    );
    let binary_before = slot_confirmed_flush(&mut client, "logical_slot");
    let binary_peek = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_peek_binary_changes('logical_slot')",
    );
    assert_eq!(binary_peek.len(), 1, "binary peek: {binary_peek:?}");
    assert!(binary_peek[0][0].contains("\\x"), "{binary_peek:?}");
    assert_eq!(
        slot_confirmed_flush(&mut client, "logical_slot"),
        binary_before
    );
    let binary_get = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_get_binary_changes('logical_slot')",
    );
    assert_eq!(binary_get, binary_peek);
    assert!(
        parse_lsn(&slot_confirmed_flush(&mut client, "logical_slot")) > parse_lsn(&binary_before)
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn logical_slot_decodes_insert_update_delete() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE events (id int, name text)");
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE heap_events (id int, name text)");
    run(
        &mut client,
        "SET default_table_access_method = 'rustycolumnar'",
    );
    run(
        &mut client,
        "SELECT * FROM pg_create_logical_replication_slot('dml_slot', 'test_decoding')",
    );

    run(&mut client, "INSERT INTO events VALUES (1, 'alpha')");
    run(&mut client, "UPDATE events SET name = 'beta' WHERE id = 1");
    run(&mut client, "DELETE FROM events WHERE id = 1");
    run(&mut client, "INSERT INTO heap_events VALUES (3, 'delta')");

    let rows = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_peek_changes('dml_slot')",
    );
    let data: Vec<&str> = rows.iter().map(|row| row[0].as_str()).collect();
    assert!(
        data.iter().any(
            |row| row.contains("table public.events: INSERT: id[integer]:1 name[text]:'alpha'")
        ),
        "rows: {data:?}"
    );
    assert!(
        data.iter()
            .any(|row| row.contains("table public.events: UPDATE:")
                && row.contains("name[text]:'beta'")),
        "rows: {data:?}"
    );
    assert!(
        data.iter()
            .any(|row| row.contains("table public.events: DELETE:")),
        "rows: {data:?}"
    );
    assert!(
        data.iter().any(|row| row
            .contains("table public.heap_events: INSERT: id[integer]:3 name[text]:'delta'")),
        "rows: {data:?}"
    );
    // Peek did not consume the changes.
    let fetched = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_get_changes('dml_slot')",
    );
    assert_eq!(fetched, rows);
    assert!(
        row_texts(
            &mut client,
            "SELECT * FROM pg_logical_slot_get_changes('dml_slot')"
        )
        .is_empty()
    );

    // Options are accepted, and include-xids/skip-empty-xacts affect output.
    run(&mut client, "INSERT INTO events VALUES (2, 'gamma')");
    let rows = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_get_changes('dml_slot', NULL, NULL, 'include-xids', 'false', 'skip-empty-xacts', 'true')",
    );
    assert!(
        rows.iter().any(|row| row[0].ends_with(",BEGIN)")),
        "rows: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row[0].contains("id[integer]:2 name[text]:'gamma'")),
        "rows: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row[0].contains("BEGIN ")),
        "xids are suppressed: {rows:?}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn logical_slot_follows_transaction_commit_and_abort() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE tx_events (id int)");
    run(
        &mut client,
        "SELECT * FROM pg_create_logical_replication_slot('tx_slot', 'test_decoding')",
    );

    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO tx_events VALUES (1)");
    run(&mut client, "ROLLBACK");
    assert!(
        row_texts(
            &mut client,
            "SELECT * FROM pg_logical_slot_get_changes('tx_slot')"
        )
        .is_empty(),
        "aborted changes are not decoded"
    );

    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO tx_events VALUES (2)");
    run(&mut client, "INSERT INTO tx_events VALUES (3)");
    run(&mut client, "COMMIT");
    let rows = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_get_changes('tx_slot')",
    );
    let data: Vec<&str> = rows.iter().map(|row| row[0].as_str()).collect();
    assert!(
        data.iter().any(|row| row.contains("id[integer]:2")),
        "rows: {data:?}"
    );
    assert!(
        data.iter().any(|row| row.contains("id[integer]:3")),
        "rows: {data:?}"
    );
    assert_eq!(
        data.iter().filter(|row| row.contains("BEGIN")).count(),
        1,
        "both inserts share one transaction: {data:?}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn logical_slot_limits_options_and_binary_dml() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "SELECT * FROM pg_create_logical_replication_slot('limits_slot', 'test_decoding')",
    );
    let l1 = scalar(
        &mut client,
        "SELECT pg_logical_emit_message(false, 'p', 'one')",
    )
    .expect("first lsn");
    let l2 = scalar(
        &mut client,
        "SELECT pg_logical_emit_message(false, 'p', 'two')",
    )
    .expect("second lsn");
    let _l3 = scalar(
        &mut client,
        "SELECT pg_logical_emit_message(false, 'p', 'three')",
    )
    .expect("third lsn");

    // upto_nchanges limits how many rows are returned.
    let peek_one = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_peek_changes('limits_slot', NULL, 1)",
    );
    assert_eq!(peek_one.len(), 1, "peek one: {peek_one:?}");
    assert!(peek_one[0][0].contains("one"), "{peek_one:?}");
    let peek_two = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_peek_changes('limits_slot', NULL, 2)",
    );
    assert_eq!(peek_two.len(), 2, "peek two: {peek_two:?}");
    assert!(peek_two[0][0].contains("one"), "{peek_two:?}");
    assert!(peek_two[1][0].contains("two"), "{peek_two:?}");
    assert_eq!(
        slot_confirmed_flush(&mut client, "limits_slot"),
        scalar(
            &mut client,
            "SELECT restart_lsn FROM pg_replication_slots WHERE slot_name = 'limits_slot'"
        )
        .expect("restart lsn")
    );

    // get with upto_nchanges advances confirmed_flush only through the consumed record.
    let got_one = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_get_changes('limits_slot', NULL, 1)",
    );
    assert_eq!(got_one, peek_one);
    assert_eq!(slot_confirmed_flush(&mut client, "limits_slot"), l1);

    // upto_lsn stops at the given position.
    let got_two = row_texts(
        &mut client,
        &format!("SELECT * FROM pg_logical_slot_get_changes('limits_slot', '{l2}'::pg_lsn, NULL)"),
    );
    assert_eq!(got_two.len(), 1, "got two: {got_two:?}");
    assert!(got_two[0][0].contains("two"), "{got_two:?}");
    assert_eq!(slot_confirmed_flush(&mut client, "limits_slot"), l2);

    let got_three = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_get_changes('limits_slot')",
    );
    assert_eq!(got_three.len(), 1, "got three: {got_three:?}");
    assert!(got_three[0][0].contains("three"), "{got_three:?}");

    // Option validation follows the text output plugin.
    let error = client
        .simple_query(
            "SELECT * FROM pg_logical_slot_get_changes('limits_slot', NULL, NULL, 'include-xids')",
        )
        .expect_err("odd option count");
    assert_eq!(error.sqlstate(), Some("0A000"));
    let error = client
        .simple_query("SELECT * FROM pg_logical_slot_get_changes('limits_slot', NULL, NULL, 'include-xids', 'maybe')")
        .expect_err("invalid bool option");
    assert_eq!(error.sqlstate(), Some("22023"));
    let error = client
        .simple_query("SELECT * FROM pg_logical_slot_get_changes('limits_slot', NULL, NULL, NULL)")
        .expect_err("null options");
    assert_eq!(error.sqlstate(), Some("22004"));

    // Binary changes over DML return bytea data and advance the slot.
    run(&mut client, "CREATE TABLE binary_events (id int)");
    run(
        &mut client,
        "SELECT * FROM pg_create_logical_replication_slot('binary_dml_slot', 'test_decoding')",
    );
    run(&mut client, "INSERT INTO binary_events VALUES (7)");
    let before = slot_confirmed_flush(&mut client, "binary_dml_slot");
    let peek = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_peek_binary_changes('binary_dml_slot')",
    );
    assert!(!peek.is_empty(), "binary DML rows");
    assert!(peek.iter().any(|row| row[0].contains("\\x")), "{peek:?}");
    assert_eq!(slot_confirmed_flush(&mut client, "binary_dml_slot"), before);
    let fetched = row_texts(
        &mut client,
        "SELECT * FROM pg_logical_slot_get_binary_changes('binary_dml_slot')",
    );
    assert_eq!(fetched, peek);
    assert!(parse_lsn(&slot_confirmed_flush(&mut client, "binary_dml_slot")) > parse_lsn(&before));
    assert!(
        row_texts(
            &mut client,
            "SELECT * FROM pg_logical_slot_get_binary_changes('binary_dml_slot')"
        )
        .is_empty()
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
