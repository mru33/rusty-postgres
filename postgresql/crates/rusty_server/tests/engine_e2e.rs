//! End-to-end tests of the engine-backed server over a real data directory.
//!
//! Each test creates a fresh cluster with `rusty_initdb`, starts the server on
//! an ephemeral port, and talks to it with `rusty_client`.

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
        let directory =
            std::env::temp_dir().join(format!("rusty_server_engine_{}_{}", std::process::id(), id));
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

fn text(result: &QueryResult, row: usize, column: usize) -> Option<String> {
    result.rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn run(client: &mut Client, sql: &str) -> Vec<QueryResult> {
    client.simple_query(sql).expect("query succeeds")
}

#[test]
fn tables_transactions_and_plans_work_end_to_end() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, name text)");
    run(
        &mut client,
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    );

    let results = run(
        &mut client,
        "SELECT id, name FROM t WHERE id >= 2 ORDER BY id DESC LIMIT 1",
    );
    let rows = &results[0];
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(text(rows, 0, 0).as_deref(), Some("3"));
    assert_eq!(text(rows, 0, 1).as_deref(), Some("c"));

    let results = run(&mut client, "SELECT count(*), sum(id) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("6"));

    run(&mut client, "CREATE TABLE u (id int, label text)");
    run(&mut client, "INSERT INTO u VALUES (1, 'one'), (3, 'three')");
    let results = run(
        &mut client,
        "SELECT t.id, u.label FROM t JOIN u ON t.id = u.id ORDER BY t.id",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("one"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("three"));

    run(&mut client, "UPDATE t SET name = 'changed' WHERE id = 2");
    let results = run(&mut client, "SELECT name FROM t WHERE id = 2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("changed"));

    run(&mut client, "DELETE FROM t WHERE id = 1");
    let results = run(&mut client, "SELECT count(*) FROM t");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    // A rolled-back transaction is never visible.
    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO t VALUES (99, 'gone')");
    run(&mut client, "ROLLBACK");
    let results = run(&mut client, "SELECT count(*) FROM t WHERE id = 99");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    // A committed transaction is.
    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO t VALUES (100, 'kept')");
    run(&mut client, "COMMIT");
    let results = run(&mut client, "SELECT name FROM t WHERE id = 100");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("kept"));

    run(&mut client, "CREATE TABLE g (k text, v int)");
    run(
        &mut client,
        "INSERT INTO g VALUES ('a', 1), ('a', 2), ('b', 5)",
    );
    let results = run(
        &mut client,
        "SELECT k, count(*), sum(v) FROM g GROUP BY k ORDER BY k",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("a"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("2"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("3"));
    assert_eq!(text(&results[0], 1, 0).as_deref(), Some("b"));
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("1"));

    let results = run(&mut client, "SELECT * FROM t ORDER BY id LIMIT 2");
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    let results = run(&mut client, "EXPLAIN SELECT * FROM t WHERE id = 2");
    let output: Vec<String> = results[0]
        .rows
        .iter()
        .filter_map(|row| row[0].clone())
        .map(|bytes| String::from_utf8(bytes).expect("utf-8 plan"))
        .collect();
    let joined = output.join("\n");
    assert!(joined.contains("Seq Scan on t"), "{joined}");
    assert!(joined.contains("Filter:"), "{joined}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn repeatable_read_keeps_one_snapshot() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut first = connect(&handle);
    let mut second = connect(&handle);

    run(&mut first, "CREATE TABLE rr (id int)");
    run(&mut first, "INSERT INTO rr VALUES (1)");
    run(&mut second, "INSERT INTO rr VALUES (2)");

    run(&mut first, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    let results = run(&mut first, "SELECT count(*) FROM rr");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("2"));

    run(&mut second, "INSERT INTO rr VALUES (3)");
    let results = run(&mut first, "SELECT count(*) FROM rr");
    assert_eq!(
        text(&results[0], 0, 0).as_deref(),
        Some("2"),
        "the repeatable-read snapshot must not see the new commit"
    );
    run(&mut first, "COMMIT");

    let results = run(&mut first, "SELECT count(*) FROM rr");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("3"));

    first.close().expect("first terminates");
    second.close().expect("second terminates");
    handle.shutdown();
    handle.wait();
}

#[test]
fn failed_transaction_requires_rollback() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE failed (id int)");
    run(&mut client, "BEGIN");
    run(&mut client, "INSERT INTO failed VALUES (1)");
    let error = client
        .simple_query("SELECT 1/0")
        .expect_err("division by zero fails");
    assert_eq!(error.sqlstate(), Some("22012"));

    let error = client
        .simple_query("SELECT count(*) FROM failed")
        .expect_err("a failed transaction rejects further statements");
    assert_eq!(error.sqlstate(), Some("25P02"));

    run(&mut client, "ROLLBACK");
    let results = run(&mut client, "SELECT count(*) FROM failed");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn data_directory_survives_a_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE persisted (id int, note text)");
    run(&mut client, "INSERT INTO persisted VALUES (1, 'kept')");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(&mut client, "SELECT note FROM persisted WHERE id = 1");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("kept"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn batch_size_one_matches_the_default() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE batches (id int, name text)");
    for id in 0..20 {
        run(
            &mut client,
            &format!("INSERT INTO batches VALUES ({id}, 'row-{id}')"),
        );
    }

    let sql = "SELECT id, name FROM batches WHERE id % 3 = 0 ORDER BY id DESC LIMIT 5";
    run(&mut client, "SET vectorized_batch_size = 1");
    let small = run(&mut client, sql);
    run(&mut client, "SET vectorized_batch_size = 1024");
    let large = run(&mut client, sql);
    assert_eq!(small[0].rows, large[0].rows);
    assert_eq!(small[0].rows.len(), 5);

    run(&mut client, "SET vectorized_batch_size = 1");
    let small = run(
        &mut client,
        "SELECT count(*), sum(id) FROM batches GROUP BY name IS NULL",
    );
    run(&mut client, "SET vectorized_batch_size = 1024");
    let large = run(
        &mut client,
        "SELECT count(*), sum(id) FROM batches GROUP BY name IS NULL",
    );
    assert_eq!(small[0].rows, large[0].rows);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn returning_reports_modified_rows() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE returned (id int, name text)");
    let results = run(
        &mut client,
        "INSERT INTO returned VALUES (1, 'a'), (2, 'b') RETURNING id, name",
    );
    assert_eq!(results[0].rows.len(), 2);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let results = run(
        &mut client,
        "UPDATE returned SET name = 'changed' WHERE id = 2 RETURNING id, name",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("changed"));

    let results = run(
        &mut client,
        "DELETE FROM returned WHERE id = 1 RETURNING id",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn copy_roundtrips_text_and_csv() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE copied (id int, name text)");
    client
        .copy_in("COPY copied FROM STDIN", b"1\tone\n2\t\\N\n")
        .expect("text copy in");
    let check = run(
        &mut client,
        "SELECT id, name IS NULL FROM copied ORDER BY id",
    );
    assert_eq!(text(&check[0], 1, 1).as_deref(), Some("t"));
    let out = client
        .copy_out("COPY copied TO STDOUT")
        .expect("text copy out");
    let text_out = String::from_utf8(out.data).expect("utf-8 copy");
    assert!(text_out.contains("1\tone\n"), "{text_out}");
    assert!(text_out.contains("2\t\\N\n"), "{text_out}");

    let out = client
        .copy_out("COPY copied TO STDOUT (FORMAT csv)")
        .expect("csv copy out");
    let csv_out = String::from_utf8(out.data).expect("utf-8 copy");
    assert!(csv_out.contains("1,one\n"), "{csv_out}");

    run(&mut client, "CREATE TABLE copied_csv (id int, name text)");
    client
        .copy_in(
            "COPY copied_csv FROM STDIN (FORMAT csv)",
            b"1,one\n2,\"two, three\"\n3,\n",
        )
        .expect("csv copy in");
    let results = run(&mut client, "SELECT id, name FROM copied_csv ORDER BY id");
    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(text(&results[0], 1, 1).as_deref(), Some("two, three"));
    assert_eq!(text(&results[0], 2, 1), None);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn access_method_guc_selects_storage() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    let results = run(&mut client, "SHOW default_table_access_method");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("rustycolumnar"));

    run(&mut client, "CREATE TABLE columnar_table (id int)");
    run(&mut client, "INSERT INTO columnar_table VALUES (1)");
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE heap_table (id int)");
    run(&mut client, "INSERT INTO heap_table VALUES (2)");
    let results = run(&mut client, "SELECT count(*) FROM columnar_table");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));
    let results = run(&mut client, "SELECT count(*) FROM heap_table");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

fn script_results(access_method: &str) -> Vec<String> {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(
        &mut client,
        &format!("SET default_table_access_method = '{access_method}'"),
    );
    let mut output = Vec::new();
    for sql in [
        "CREATE TABLE differential (id int, name text)",
        "INSERT INTO differential VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'a')",
        "SELECT id, name FROM differential WHERE id >= 2 ORDER BY id DESC LIMIT 2",
        "SELECT count(*), sum(id) FROM differential",
        "SELECT name, count(*) FROM differential GROUP BY name ORDER BY name",
        "UPDATE differential SET name = 'changed' WHERE id = 2 RETURNING id, name",
        "DELETE FROM differential WHERE id = 1 RETURNING id",
        "SELECT * FROM differential ORDER BY id",
        "BEGIN",
        "INSERT INTO differential VALUES (9, 'rolled back')",
        "ROLLBACK",
        "SELECT count(*) FROM differential",
    ] {
        let results = run(&mut client, sql);
        for result in results {
            output.push(format!(
                "{:?}|{:?}",
                result.command_tag,
                result
                    .rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|value| {
                                value
                                    .as_ref()
                                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            ));
        }
    }
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
    output
}

#[test]
fn heap_and_columnar_agree_on_every_supported_statement() {
    let columnar = script_results("rustycolumnar");
    let heap = script_results("heap");
    assert_eq!(columnar, heap);
    assert!(!columnar.is_empty());
}

#[test]
fn heap_access_method_supports_copy_and_restart() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(
        &mut client,
        "CREATE TABLE heap_persisted (id int, name text)",
    );
    run(
        &mut client,
        "INSERT INTO heap_persisted VALUES (1, 'one'), (2, 'two')",
    );
    run(
        &mut client,
        "UPDATE heap_persisted SET name = 'changed' WHERE id = 2",
    );
    run(&mut client, "DELETE FROM heap_persisted WHERE id = 1");
    let out = client
        .copy_out("COPY heap_persisted TO STDOUT")
        .expect("copy out");
    assert!(String::from_utf8(out.data).unwrap().contains("2\tchanged"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let results = run(&mut client, "SELECT name FROM heap_persisted WHERE id = 2");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("changed"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

fn explain_text(client: &mut Client, sql: &str) -> String {
    let results = run(client, &format!("EXPLAIN {sql}"));
    results[0]
        .rows
        .iter()
        .filter_map(|row| row[0].clone())
        .map(|bytes| String::from_utf8(bytes).expect("utf-8 plan"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn value_at(results: &[QueryResult], row: usize, column: usize) -> Option<String> {
    results[0].rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

#[test]
fn btree_index_is_used_and_maintained() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE indexed (id int, name text)");
    let values = (1..=50)
        .map(|id| format!("({id}, 'row-{id}')"))
        .collect::<Vec<_>>()
        .join(", ");
    run(&mut client, &format!("INSERT INTO indexed VALUES {values}"));
    run(&mut client, "CREATE INDEX indexed_id_idx ON indexed (id)");

    let plan = explain_text(&mut client, "SELECT name FROM indexed WHERE id = 25");
    assert!(plan.contains("indexed_id_idx"), "{plan}");
    assert!(plan.contains("Index"), "{plan}");

    run(&mut client, "INSERT INTO indexed VALUES (51, 'row-51')");
    run(
        &mut client,
        "UPDATE indexed SET name = 'changed' WHERE id = 25",
    );
    run(&mut client, "DELETE FROM indexed WHERE id = 26");
    let results = run(&mut client, "SELECT name FROM indexed WHERE id = 25");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("changed"));
    let results = run(&mut client, "SELECT count(*) FROM indexed WHERE id = 26");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("0"));
    let results = run(&mut client, "SELECT name FROM indexed WHERE id = 51");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("row-51"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn unique_index_reports_violations_and_survives_rollback() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE uniq (id int)");
    run(&mut client, "INSERT INTO uniq VALUES (1)");
    run(&mut client, "CREATE UNIQUE INDEX uniq_id ON uniq (id)");

    let error = client
        .simple_query("INSERT INTO uniq VALUES (1)")
        .expect_err("duplicate key");
    assert_eq!(error.sqlstate(), Some("23505"));
    assert!(error.to_string().contains("uniq_id"), "{error}");

    run(&mut client, "BEGIN");
    let error = client
        .simple_query("INSERT INTO uniq VALUES (1)")
        .expect_err("duplicate key in transaction");
    assert_eq!(error.sqlstate(), Some("23505"));
    run(&mut client, "ROLLBACK");

    let results = run(&mut client, "SELECT count(*) FROM uniq");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("1"));
    run(&mut client, "INSERT INTO uniq VALUES (2)");
    let results = run(&mut client, "SELECT count(*) FROM uniq");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn drop_and_duplicate_index_errors() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE dropped (id int)");
    run(&mut client, "CREATE INDEX dropped_id ON dropped (id)");
    let error = client
        .simple_query("CREATE INDEX dropped_id ON dropped (id)")
        .expect_err("duplicate index");
    assert_eq!(error.sqlstate(), Some("42P07"));

    run(&mut client, "DROP INDEX dropped_id");
    let error = client
        .simple_query("DROP INDEX dropped_id")
        .expect_err("missing index");
    assert_eq!(error.sqlstate(), Some("42704"));
    let plan = explain_text(&mut client, "SELECT * FROM dropped WHERE id = 1");
    assert!(!plan.contains("Index Scan"), "{plan}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn index_scan_matches_sequential_scan_on_both_ams() {
    for access_method in ["heap", "rustycolumnar"] {
        let cluster = Cluster::new();
        let handle = start_server(&cluster);
        let mut client = connect(&handle);
        run(
            &mut client,
            &format!("SET default_table_access_method = '{access_method}'"),
        );
        run(&mut client, "CREATE TABLE compare (id int, name text)");
        let values = (1..=30)
            .map(|id| format!("({id}, 'name-{}')", id % 4))
            .collect::<Vec<_>>()
            .join(", ");
        run(&mut client, &format!("INSERT INTO compare VALUES {values}"));

        let sql = "SELECT id, name FROM compare WHERE id >= 10 AND id <= 20 ORDER BY id";
        let sequential = run(&mut client, sql);
        run(&mut client, "CREATE INDEX compare_id ON compare (id)");
        let indexed = run(&mut client, sql);
        assert_eq!(
            sequential[0].rows, indexed[0].rows,
            "index and sequential scans differ on {access_method}"
        );

        let plan = explain_text(&mut client, "SELECT name FROM compare WHERE id = 12");
        assert!(plan.contains("Index"), "{access_method}: {plan}");

        client.close().expect("clean termination");
        handle.shutdown();
        handle.wait();
    }
}

#[test]
fn index_survives_restart_and_copy() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "CREATE TABLE copied_index (id int, name text)");
    run(
        &mut client,
        "CREATE UNIQUE INDEX copied_index_id ON copied_index (id)",
    );
    client
        .copy_in("COPY copied_index FROM STDIN", b"1\tone\n2\ttwo\n")
        .expect("copy in");
    let plan = explain_text(&mut client, "SELECT name FROM copied_index WHERE id = 2");
    assert!(plan.contains("copied_index_id"), "{plan}");
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let plan = explain_text(&mut client, "SELECT name FROM copied_index WHERE id = 2");
    assert!(plan.contains("copied_index_id"), "{plan}");
    let results = run(&mut client, "SELECT name FROM copied_index WHERE id = 2");
    assert_eq!(value_at(&results, 0, 0).as_deref(), Some("two"));
    let error = client
        .simple_query("INSERT INTO copied_index VALUES (2, 'duplicate')")
        .expect_err("duplicate key after restart");
    assert_eq!(error.sqlstate(), Some("23505"));
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn concurrent_sessions_see_committed_rows_only() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut writer = connect(&handle);
    let mut reader = connect(&handle);

    run(&mut writer, "CREATE TABLE items (id int)");
    run(&mut writer, "BEGIN");
    run(&mut writer, "INSERT INTO items VALUES (1)");

    // The inserting transaction is in progress: the other session must not
    // see the row.
    let results = run(&mut reader, "SELECT count(*) FROM items");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    run(&mut writer, "COMMIT");
    let results = run(&mut reader, "SELECT count(*) FROM items");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    // An aborted insert stays invisible.
    run(&mut writer, "BEGIN");
    run(&mut writer, "INSERT INTO items VALUES (2)");
    run(&mut writer, "ROLLBACK");
    let results = run(&mut reader, "SELECT count(*) FROM items");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    writer.close().expect("writer terminates");
    reader.close().expect("reader terminates");
    handle.shutdown();
    handle.wait();
}

#[test]
fn publications_and_subscriptions_are_catalogued() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE accounts (id int, account_owner text)",
    );
    run(
        &mut client,
        "CREATE PUBLICATION accounts_pub FOR TABLE accounts WITH (publish = 'insert, update')",
    );

    let results = run(
        &mut client,
        "SELECT pubname, puballtables, pubinsert, pubupdate, pubdelete \
         FROM pg_publication WHERE pubname = 'accounts_pub'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("accounts_pub"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("f"));

    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_publication_rel WHERE prpubid = \
         (SELECT oid FROM pg_publication WHERE pubname = 'accounts_pub')",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    let duplicate = client
        .simple_query("CREATE PUBLICATION accounts_pub")
        .expect_err("duplicate publication");
    assert_eq!(duplicate.sqlstate(), Some("42710"));

    run(
        &mut client,
        "ALTER PUBLICATION accounts_pub SET (publish = 'delete')",
    );
    let results = run(
        &mut client,
        "SELECT pubinsert, pubdelete FROM pg_publication WHERE pubname = 'accounts_pub'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));

    run(
        &mut client,
        "CREATE SUBSCRIPTION accounts_sub CONNECTION 'host=127.0.0.1 dbname=postgres' \
         PUBLICATION accounts_pub WITH (connect = false, slot_name = 'accounts_slot')",
    );
    let results = run(
        &mut client,
        "SELECT subname, subenabled, subslotname, subpublications FROM pg_subscription \
         WHERE subname = 'accounts_sub'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("accounts_sub"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("accounts_slot"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("{accounts_pub}"));

    run(&mut client, "ALTER SUBSCRIPTION accounts_sub DISABLE");
    let results = run(
        &mut client,
        "SELECT subenabled FROM pg_subscription WHERE subname = 'accounts_sub'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("f"));

    run(&mut client, "DROP SUBSCRIPTION accounts_sub");
    run(&mut client, "DROP PUBLICATION accounts_pub");
    let results = run(&mut client, "SELECT count(*) FROM pg_publication");
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn hot_update_of_non_indexed_columns_keeps_index_scans_correct() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");

    run(
        &mut client,
        "CREATE TABLE hot_items (id int primary key, grp int, v int)",
    );
    let values = (1..=12)
        .map(|id| format!("({id}, {}, 0)", id % 4))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &mut client,
        &format!("INSERT INTO hot_items VALUES {values}"),
    );
    run(&mut client, "CREATE INDEX hot_items_grp_idx ON hot_items (grp)");

    for round in 1..=6 {
        run(
            &mut client,
            "UPDATE hot_items SET v = v + 1 WHERE id <= 8",
        );

        let pk = run(&mut client, "SELECT v FROM hot_items WHERE id = 3");
        let expected_v = round.to_string();
        assert_eq!(
            text(&pk[0], 0, 0).as_deref(),
            Some(expected_v.as_str()),
            "pk lookup after round {round}"
        );

        let grp = run(
            &mut client,
            "SELECT id FROM hot_items WHERE grp = 1 ORDER BY id",
        );
        let grp_ids: Vec<String> = grp[0]
            .rows
            .iter()
            .map(|row| String::from_utf8(row[0].clone().unwrap_or_default()).unwrap())
            .collect();
        assert_eq!(grp_ids, vec!["1", "5", "9"], "grp scan round {round}");

        let indexed = run(
            &mut client,
            "SELECT id, grp, v FROM hot_items WHERE id >= 1 AND id <= 12 ORDER BY id",
        );
        let sequential = run(
            &mut client,
            "SELECT id, grp, v FROM hot_items ORDER BY id",
        );
        assert_eq!(
            indexed[0].rows, sequential[0].rows,
            "index range and sequential scans agree after round {round}"
        );

        let count = run(&mut client, "SELECT count(*) FROM hot_items WHERE id <= 8");
        assert_eq!(text(&count[0], 0, 0).as_deref(), Some("8"));
    }

    let plan = explain_text(&mut client, "SELECT v FROM hot_items WHERE id = 3");
    assert!(plan.contains("hot_items_pkey") || plan.contains("Index"), "{plan}");
    let grp_plan = explain_text(&mut client, "SELECT id FROM hot_items WHERE grp = 1");
    assert!(grp_plan.contains("hot_items_grp_idx"), "{grp_plan}");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn update_of_indexed_columns_moves_entries_and_enforces_uniqueness() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");

    run(&mut client, "CREATE TABLE idx_move (id int primary key, code int, v int)");
    run(
        &mut client,
        "INSERT INTO idx_move VALUES (1, 10, 0), (2, 20, 0), (3, 30, 0), \
         (4, 40, 0), (5, 50, 0), (6, 60, 0)",
    );
    run(&mut client, "CREATE UNIQUE INDEX idx_move_code ON idx_move (code)");

    // Build a HOT update chain on row 1 without touching indexed columns.
    for _ in 0..4 {
        run(&mut client, "UPDATE idx_move SET v = v + 1 WHERE id = 1");
    }

    // Move the primary key value: the old PK entry must disappear and the new
    // one must resolve to the same row.
    run(&mut client, "UPDATE idx_move SET id = 101 WHERE id = 1");
    let old_pk = run(&mut client, "SELECT v FROM idx_move WHERE id = 1");
    assert_eq!(old_pk[0].rows.len(), 0);
    let new_pk = run(&mut client, "SELECT v FROM idx_move WHERE id = 101");
    assert_eq!(text(&new_pk[0], 0, 0).as_deref(), Some("4"));

    // The freed primary key can be reused, proving the old unique entry went.
    run(&mut client, "INSERT INTO idx_move VALUES (1, 70, 0)");

    let duplicate_pk = client
        .simple_query("UPDATE idx_move SET id = 2 WHERE id = 101")
        .expect_err("duplicate primary key update");
    assert_eq!(duplicate_pk.sqlstate(), Some("23505"));

    let duplicate_code = client
        .simple_query("UPDATE idx_move SET code = 20 WHERE id = 101")
        .expect_err("duplicate code update");
    assert_eq!(duplicate_code.sqlstate(), Some("23505"));
    assert!(
        duplicate_code.to_string().contains("idx_move_code"),
        "{}",
        duplicate_code
    );

    // Move the secondary unique key after another non-indexed chain.
    for _ in 0..3 {
        run(&mut client, "UPDATE idx_move SET v = v + 1 WHERE id = 3");
    }
    run(&mut client, "UPDATE idx_move SET code = 300 WHERE id = 3");
    let old_code = run(&mut client, "SELECT id FROM idx_move WHERE code = 30");
    assert_eq!(old_code[0].rows.len(), 0);
    let new_code = run(&mut client, "SELECT id FROM idx_move WHERE code = 300");
    assert_eq!(text(&new_code[0], 0, 0).as_deref(), Some("3"));

    // The freed secondary key can be reused.
    run(&mut client, "INSERT INTO idx_move VALUES (7, 30, 0)");

    let count = run(&mut client, "SELECT count(*) FROM idx_move");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("8"));
    let ordered = run(&mut client, "SELECT id, code, v FROM idx_move ORDER BY id");
    assert_eq!(ordered[0].rows.len(), 8);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn delete_removes_index_entries_after_hot_update_chains() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");

    run(&mut client, "CREATE TABLE hot_delete (id int primary key, grp int, v int)");
    let values = (1..=20)
        .map(|id| format!("({id}, {}, 0)", id % 5))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &mut client,
        &format!("INSERT INTO hot_delete VALUES {values}"),
    );
    run(&mut client, "CREATE INDEX hot_delete_grp_idx ON hot_delete (grp)");

    for _ in 0..5 {
        run(&mut client, "UPDATE hot_delete SET v = v + 1 WHERE id <= 12");
    }

    for id in [3, 7, 11] {
        run(&mut client, &format!("DELETE FROM hot_delete WHERE id = {id}"));
        let gone = run(&mut client, &format!("SELECT id FROM hot_delete WHERE id = {id}"));
        assert_eq!(gone[0].rows.len(), 0, "id {id} deleted");
    }

    // Reusing the primary keys proves their unique index entries were removed.
    run(
        &mut client,
        "INSERT INTO hot_delete VALUES (3, 3, 0), (7, 2, 0), (11, 1, 0)",
    );
    let count = run(&mut client, "SELECT count(*) FROM hot_delete");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("20"));

    // Delete every row through the scan-driven path, then reinsert the same
    // keys: stale index entries would make the reinserts fail with 23505.
    run(&mut client, "DELETE FROM hot_delete");
    let empty = run(&mut client, "SELECT count(*) FROM hot_delete");
    assert_eq!(text(&empty[0], 0, 0).as_deref(), Some("0"));
    run(
        &mut client,
        &format!("INSERT INTO hot_delete VALUES {values}"),
    );
    let restored = run(&mut client, "SELECT count(*) FROM hot_delete");
    assert_eq!(text(&restored[0], 0, 0).as_deref(), Some("20"));
    let point = run(&mut client, "SELECT grp, v FROM hot_delete WHERE id = 10");
    assert_eq!(text(&point[0], 0, 0).as_deref(), Some("0"));
    assert_eq!(text(&point[0], 0, 1).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn index_lookups_survive_restart_after_hot_updates() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE restart_hot (id int primary key, v int)");
    let values = (1..=10)
        .map(|id| format!("({id}, 0)"))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &mut client,
        &format!("INSERT INTO restart_hot VALUES {values}"),
    );
    for _ in 0..2 {
        run(&mut client, "UPDATE restart_hot SET v = v + 1 WHERE id <= 5");
    }
    let before = run(&mut client, "SELECT v FROM restart_hot WHERE id = 4");
    assert_eq!(text(&before[0], 0, 0).as_deref(), Some("2"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();

    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    let after = run(&mut client, "SELECT v FROM restart_hot WHERE id = 4");
    assert_eq!(
        text(&after[0], 0, 0).as_deref(),
        Some("2"),
        "index point lookup after restart must see the HOT-updated row"
    );
    let count = run(&mut client, "SELECT count(*) FROM restart_hot WHERE id >= 1 AND id <= 10");
    assert_eq!(text(&count[0], 0, 0).as_deref(), Some("10"));

    run(&mut client, "UPDATE restart_hot SET v = v + 1 WHERE id = 4");
    let updated = run(&mut client, "SELECT v FROM restart_hot WHERE id = 4");
    assert_eq!(text(&updated[0], 0, 0).as_deref(), Some("3"));

    run(&mut client, "DELETE FROM restart_hot WHERE id = 4");
    let deleted = run(&mut client, "SELECT v FROM restart_hot WHERE id = 4");
    assert_eq!(deleted[0].rows.len(), 0);
    run(&mut client, "INSERT INTO restart_hot VALUES (4, 99)");
    let reinserted = run(&mut client, "SELECT v FROM restart_hot WHERE id = 4");
    assert_eq!(text(&reinserted[0], 0, 0).as_deref(), Some("99"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn relation_locks_are_deduped_within_a_transaction() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");
    run(&mut client, "CREATE TABLE lock_dedup (id int primary key, v int)");
    run(&mut client, "INSERT INTO lock_dedup VALUES (1, 0)");

    let oid = text(
        &run(&mut client, "SELECT oid FROM pg_class WHERE relname = 'lock_dedup'")[0],
        0,
        0,
    )
    .expect("table oid");
    let pid = text(
        &run(&mut client, "SELECT pg_backend_pid()")[0],
        0,
        0,
    )
    .expect("backend pid");

    run(&mut client, "BEGIN");
    let values = (2..=201)
        .map(|id| format!("({id}, 0)"))
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &mut client,
        &format!("INSERT INTO lock_dedup VALUES {values}"),
    );
    run(&mut client, "UPDATE lock_dedup SET v = v + 1 WHERE id <= 50");
    run(&mut client, "DELETE FROM lock_dedup WHERE id > 150");

    let row_exclusive = run(
        &mut client,
        &format!(
            "SELECT count(*) FROM pg_locks \
             WHERE pid = {pid} AND relation = {oid} AND mode = 'RowExclusiveLock'"
        ),
    );
    assert_eq!(
        text(&row_exclusive[0], 0, 0).as_deref(),
        Some("1"),
        "one RowExclusiveLock row for the relation despite many writes"
    );

    let duplicates = run(
        &mut client,
        &format!(
            "SELECT count(*) FROM (SELECT mode FROM pg_locks \
             WHERE pid = {pid} AND relation = {oid} \
             GROUP BY mode HAVING count(*) > 1) AS duplicated"
        ),
    );
    assert_eq!(text(&duplicates[0], 0, 0).as_deref(), Some("0"));

    run(&mut client, "COMMIT");
    let after_commit = run(
        &mut client,
        &format!("SELECT count(*) FROM pg_locks WHERE pid = {pid}"),
    );
    assert_eq!(text(&after_commit[0], 0, 0).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
