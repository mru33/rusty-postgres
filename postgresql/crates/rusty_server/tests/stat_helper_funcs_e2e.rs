//! End-to-end tests for statistics reset, row-returning statistics and
//! catalog helper functions.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
use rusty_initdb::{initialize, AuthMethod, Options};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);
static SERIAL: Mutex<()> = Mutex::new(());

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
    client
        .simple_query(sql)
        .unwrap_or_else(|error| panic!("query failed ({error}): {sql}"))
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

fn rows(client: &mut Client, sql: &str) -> Vec<String> {
    let results = run(client, sql);
    (0..results[0].rows.len())
        .filter_map(|row| text(&results[0], row, 0))
        .collect()
}

fn fields(row: &str) -> Vec<Option<String>> {
    rusty_types::composite::parse(row).expect("valid composite row text")
}

fn composite_rows(client: &mut Client, sql: &str) -> Vec<Vec<Option<String>>> {
    rows(client, sql).iter().map(|row| fields(row)).collect()
}

fn field<'a>(row: &'a [Option<String>], index: usize) -> Option<&'a str> {
    row.get(index).and_then(|value| value.as_deref())
}

fn parse_i64(value: Option<&str>) -> i64 {
    value
        .expect("non-null integer field")
        .parse()
        .expect("integer field")
}

#[test]
fn reset_functions_clear_and_recount() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE reset_t (id int)");
    run(&mut client, "INSERT INTO reset_t VALUES (1),(2),(3)");
    run(&mut client, "SELECT count(*) FROM reset_t");

    let before = parse_i64(
        scalar(
            &mut client,
            "SELECT pg_stat_get_tuples_inserted(oid)::text FROM pg_class WHERE relname::text = 'reset_t'",
        )
        .as_deref(),
    );
    assert!(before >= 3, "before reset inserted = {before}");

    let reset = run(&mut client, "SELECT pg_stat_reset()");
    assert_eq!(reset[0].rows.len(), 1);

    let after = scalar(
        &mut client,
        "SELECT pg_stat_get_tuples_inserted(oid)::text FROM pg_class WHERE relname::text = 'reset_t'",
    );
    assert_eq!(after.as_deref(), Some("0"));

    // Activity after the reset starts counting again.
    run(&mut client, "INSERT INTO reset_t VALUES (4)");
    let recounted = parse_i64(
        scalar(
            &mut client,
            "SELECT pg_stat_get_tuples_inserted(oid)::text FROM pg_class WHERE relname::text = 'reset_t'",
        )
        .as_deref(),
    );
    assert!(recounted >= 1, "recounted inserted = {recounted}");

    // Per-table reset only clears the selected relation.
    run(&mut client, "CREATE TABLE reset_a (id int)");
    run(&mut client, "CREATE TABLE reset_b (id int)");
    run(&mut client, "INSERT INTO reset_a VALUES (1),(2)");
    run(&mut client, "INSERT INTO reset_b VALUES (1),(2)");

    let oid_a = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname::text = 'reset_a'",
    )
    .expect("reset_a oid");
    run(
        &mut client,
        &format!("SELECT pg_stat_reset_single_table_counters({oid_a})"),
    );
    let a_after = scalar(
        &mut client,
        "SELECT pg_stat_get_tuples_inserted(oid)::text FROM pg_class WHERE relname::text = 'reset_a'",
    );
    let b_after = parse_i64(
        scalar(
            &mut client,
            "SELECT pg_stat_get_tuples_inserted(oid)::text FROM pg_class WHERE relname::text = 'reset_b'",
        )
        .as_deref(),
    );
    assert_eq!(a_after.as_deref(), Some("0"));
    assert!(b_after >= 2, "reset_b inserted = {b_after}");

    // Per-function reset matches the function name recorded by the
    // expression evaluator.
    run(&mut client, "SELECT abs(-5)");
    let func_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_proc WHERE proname = 'abs' LIMIT 1",
    )
    .expect("abs oid");
    let calls_before = parse_i64(
        scalar(
            &mut client,
            &format!("SELECT pg_stat_get_function_calls({func_oid})::text"),
        )
        .as_deref(),
    );
    assert!(calls_before >= 1, "abs calls = {calls_before}");
    run(
        &mut client,
        &format!("SELECT pg_stat_reset_single_function_counters({func_oid})"),
    );
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_stat_get_function_calls({func_oid})::text"),
        ),
        None
    );
    run(&mut client, "SELECT abs(-6)");
    let calls_after = parse_i64(
        scalar(
            &mut client,
            &format!("SELECT pg_stat_get_function_calls({func_oid})::text"),
        )
        .as_deref(),
    );
    assert_eq!(calls_after, 1);

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn shared_reset_functions_validate_and_update_reset_times() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // Resetting a group records its reset time in the matching view/function.
    let before_wal = composite_rows(&mut client, "SELECT * FROM pg_stat_get_wal()");
    assert_eq!(before_wal.len(), 1);
    assert_eq!(before_wal[0].len(), 9);
    assert_eq!(field(&before_wal[0], 8), None);
    run(&mut client, "SELECT pg_stat_reset_shared('wal')");
    let after_wal = composite_rows(&mut client, "SELECT * FROM pg_stat_get_wal()");
    assert!(field(&after_wal[0], 8).is_some());

    let before_archiver = composite_rows(&mut client, "SELECT * FROM pg_stat_get_archiver()");
    assert_eq!(before_archiver.len(), 1);
    assert_eq!(before_archiver[0].len(), 7);
    assert_eq!(field(&before_archiver[0], 6), None);
    run(&mut client, "SELECT pg_stat_reset_shared('archiver')");
    let after_archiver = composite_rows(&mut client, "SELECT * FROM pg_stat_get_archiver()");
    assert!(field(&after_archiver[0], 6).is_some());

    // NULL and empty target reset every shared group.
    run(&mut client, "SELECT pg_stat_reset_shared('bgwriter')");
    run(&mut client, "SELECT pg_stat_reset_shared('archiver')");
    let after_named = composite_rows(&mut client, "SELECT * FROM pg_stat_get_archiver()");
    assert!(field(&after_named[0], 6).is_some());
    run(&mut client, "SELECT pg_stat_reset_shared('')");
    run(&mut client, "SELECT pg_stat_reset_shared(NULL)");
    run(&mut client, "SELECT pg_stat_reset_shared()");
    for target in [
        "bgwriter",
        "checkpointer",
        "io",
        "replication_slots",
        "recovery_prefetch",
        "slru",
        "wal",
    ] {
        run(
            &mut client,
            &format!("SELECT pg_stat_reset_shared('{target}')"),
        );
    }

    let error = client
        .simple_query("SELECT pg_stat_reset_shared('bogus')")
        .expect_err("unknown shared reset target");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error.to_string().contains("unrecognized reset target"),
        "{error}"
    );

    // SLRU reset accepts NULL or a group name.
    run(&mut client, "SELECT pg_stat_reset_slru(NULL)");
    run(&mut client, "SELECT pg_stat_reset_slru('CommitTs')");
    run(&mut client, "SELECT pg_stat_reset_slru()");

    // Replication slot reset has no slots to reset.
    run(&mut client, "SELECT pg_stat_reset_replication_slot(NULL)");
    let error = client
        .simple_query("SELECT pg_stat_reset_replication_slot('missing_slot')")
        .expect_err("unknown replication slot");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(error.to_string().contains("replication slot"), "{error}");

    // Subscription stats reset validates the OID and is otherwise a no-op
    // because no subscriptions are tracked.
    run(&mut client, "SELECT pg_stat_reset_subscription_stats(NULL)");
    run(&mut client, "SELECT pg_stat_reset_subscription_stats(123)");
    let error = client
        .simple_query("SELECT pg_stat_reset_subscription_stats(0)")
        .expect_err("invalid subscription OID");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error.to_string().contains("invalid subscription OID"),
        "{error}"
    );

    let pid = scalar(&mut client, "SELECT pg_backend_pid()::text").expect("pid");
    run(
        &mut client,
        &format!("SELECT pg_stat_reset_backend_stats({pid})"),
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn stat_getters_reflect_live_activity_and_view_shapes() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE activity_t (id int)");
    run(&mut client, "INSERT INTO activity_t VALUES (1)");
    let pid = scalar(&mut client, "SELECT pg_backend_pid()::text").expect("pid");

    let own_rows = composite_rows(
        &mut client,
        &format!("SELECT * FROM pg_stat_get_activity({pid})"),
    );
    assert_eq!(own_rows.len(), 1);
    assert_eq!(own_rows[0].len(), 22);
    assert!(field(&own_rows[0], 0).is_some());
    assert_eq!(field(&own_rows[0], 1), Some("postgres"));
    assert_eq!(field(&own_rows[0], 2), Some(pid.as_str()));
    assert_eq!(field(&own_rows[0], 5), Some("postgres"));
    assert_eq!(field(&own_rows[0], 16), Some("active"));
    assert!(
        field(&own_rows[0], 20)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("pg_stat_get_activity"),
        "activity = {:?}",
        own_rows[0]
    );

    let all_rows = composite_rows(&mut client, "SELECT * FROM pg_stat_get_activity(NULL)");
    assert!(
        all_rows
            .iter()
            .any(|row| field(row, 2) == Some(pid.as_str())),
        "all rows include own pid: {all_rows:?}"
    );
    assert!(composite_rows(&mut client, "SELECT * FROM pg_stat_get_activity(-1)").is_empty());

    // A second live connection appears with its own pid and last query.
    let mut observer = connect(&handle);
    let observer_pid = scalar(&mut observer, "SELECT pg_backend_pid()::text").expect("obs pid");
    run(&mut observer, "SELECT count(*) FROM activity_t");
    let observer_rows = composite_rows(
        &mut client,
        &format!("SELECT * FROM pg_stat_get_activity({observer_pid})"),
    );
    assert_eq!(observer_rows.len(), 1);
    assert_eq!(field(&observer_rows[0], 2), Some(observer_pid.as_str()));
    assert!(
        field(&observer_rows[0], 20)
            .unwrap_or_default()
            .contains("activity_t"),
        "observer activity = {:?}",
        observer_rows[0]
    );
    assert_eq!(field(&observer_rows[0], 16), Some("idle"));
    observer.close().expect("clean termination");

    // Single-row statistics functions agree with their built-in views.
    assert_eq!(
        composite_rows(&mut client, "SELECT * FROM pg_stat_get_archiver()").len(),
        1
    );
    assert_eq!(
        composite_rows(&mut client, "SELECT * FROM pg_stat_get_wal()").len(),
        1
    );
    let view_wal = run(
        &mut client,
        "SELECT wal_records::text, wal_fpi::text, wal_bytes::text, wal_buffers_full::text FROM pg_stat_wal",
    );
    let fn_wal = composite_rows(&mut client, "SELECT * FROM pg_stat_get_wal()");
    assert_eq!(view_wal[0].rows.len(), 1);
    assert_eq!(fn_wal.len(), 1);
    assert_eq!(text(&view_wal[0], 0, 0).as_deref(), field(&fn_wal[0], 0));
    assert_eq!(text(&view_wal[0], 0, 1).as_deref(), field(&fn_wal[0], 1));
    assert_eq!(text(&view_wal[0], 0, 2).as_deref(), field(&fn_wal[0], 2));
    assert_eq!(text(&view_wal[0], 0, 3).as_deref(), field(&fn_wal[0], 3));

    // Empty statistics groups produce no rows.
    for sql in [
        "SELECT * FROM pg_stat_get_io()",
        "SELECT * FROM pg_stat_get_wal_receiver()",
        "SELECT * FROM pg_stat_get_wal_senders()",
        "SELECT * FROM pg_stat_get_slru()",
        "SELECT * FROM pg_stat_get_progress_info('ANALYZE')",
        "SELECT * FROM pg_stat_get_recovery_prefetch()",
        "SELECT * FROM pg_stat_get_subscription(NULL)",
        "SELECT * FROM pg_stat_get_subscription(0)",
        "SELECT * FROM pg_stat_get_subscription_stats(NULL)",
        "SELECT * FROM pg_stat_get_subscription_stats(0)",
        "SELECT * FROM pg_stat_get_replication_slot('missing')",
        "SELECT * FROM pg_stat_get_backend_io(pg_backend_pid())",
    ] {
        assert!(composite_rows(&mut client, sql).is_empty(), "{sql}");
    }

    let error = client
        .simple_query("SELECT * FROM pg_stat_get_progress_info('not a command')")
        .expect_err("invalid progress command");
    assert_eq!(error.sqlstate(), Some("22023"));
    assert!(
        error.to_string().contains("invalid command name"),
        "{error}"
    );

    // Per-backend subtransaction and WAL rows follow live sessions.
    let subxact = composite_rows(
        &mut client,
        &format!("SELECT * FROM pg_stat_get_backend_subxact({pid})"),
    );
    assert_eq!(subxact.len(), 1);
    assert_eq!(subxact[0], vec![Some("0".to_owned()), Some("f".to_owned())]);
    assert!(
        composite_rows(&mut client, "SELECT * FROM pg_stat_get_backend_subxact(-1)").is_empty()
    );
    let backend_wal = composite_rows(
        &mut client,
        &format!("SELECT * FROM pg_stat_get_backend_wal({pid})"),
    );
    assert_eq!(backend_wal.len(), 1);
    assert_eq!(backend_wal[0].len(), 5);
    assert_eq!(field(&backend_wal[0], 0), Some("0"));
    assert!(composite_rows(&mut client, "SELECT * FROM pg_stat_get_backend_wal(-1)").is_empty());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn lock_status_and_prepared_xact_rows() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE lock_t (id int)");
    run(&mut client, "INSERT INTO lock_t VALUES (1)");
    let oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname::text = 'lock_t'",
    )
    .expect("lock_t oid");
    let pid = scalar(&mut client, "SELECT pg_backend_pid()::text").expect("pid");

    run(&mut client, "BEGIN");
    run(&mut client, "SELECT count(*) FROM lock_t");
    let locks = composite_rows(&mut client, "SELECT * FROM pg_lock_status()");
    assert!(!locks.is_empty(), "locks during transaction");
    let relation_lock = locks
        .iter()
        .find(|row| field(row, 2) == Some(oid.as_str()))
        .expect("relation lock row");
    assert_eq!(relation_lock.len(), 16);
    assert_eq!(field(relation_lock, 0), Some("relation"));
    assert_eq!(field(relation_lock, 11), Some(pid.as_str()));
    assert!(field(relation_lock, 12).is_some());
    assert_eq!(field(relation_lock, 13), Some("t"));

    // The built-in pg_locks view reports the same lock.
    let view_locks = run(
        &mut client,
        &format!("SELECT count(*) FROM pg_locks WHERE relation = {oid}"),
    );
    assert_eq!(text(&view_locks[0], 0, 0).as_deref(), Some("1"));
    let view_lock_row = run(
        &mut client,
        &format!("SELECT locktype, relation::text, pid::text, mode, granted::text FROM pg_locks WHERE relation = {oid} LIMIT 1"),
    );
    assert_eq!(text(&view_lock_row[0], 0, 0).as_deref(), Some("relation"));
    assert_eq!(text(&view_lock_row[0], 0, 1).as_deref(), Some(oid.as_str()));
    assert_eq!(text(&view_lock_row[0], 0, 2).as_deref(), Some(pid.as_str()));
    assert!(text(&view_lock_row[0], 0, 3).is_some());
    assert_eq!(text(&view_lock_row[0], 0, 4).as_deref(), Some("t"));

    run(&mut client, "COMMIT");
    let locks_after = composite_rows(&mut client, "SELECT * FROM pg_lock_status()");
    assert!(
        locks_after.is_empty(),
        "locks released after commit: {locks_after:?}"
    );

    // Prepared transactions are visible through pg_prepared_xact() and the
    // view until they are committed or rolled back.
    run(&mut client, "CREATE TABLE ptx (id int)");
    run(
        &mut client,
        "BEGIN; INSERT INTO ptx VALUES (1); PREPARE TRANSACTION 'g_px'",
    );
    let prepared = composite_rows(&mut client, "SELECT * FROM pg_prepared_xact()");
    assert_eq!(prepared.len(), 1);
    assert_eq!(prepared[0].len(), 5);
    assert!(parse_i64(field(&prepared[0], 0)) > 0);
    assert_eq!(field(&prepared[0], 1), Some("g_px"));
    assert!(field(&prepared[0], 2).is_some());
    assert_eq!(field(&prepared[0], 3), Some("postgres"));
    assert_eq!(field(&prepared[0], 4), Some("postgres"));

    let view_prepared = run(
        &mut client,
        "SELECT gid, \"owner\", \"database\" FROM pg_prepared_xacts",
    );
    assert_eq!(view_prepared[0].rows.len(), 1);
    assert_eq!(text(&view_prepared[0], 0, 0).as_deref(), Some("g_px"));
    assert_eq!(text(&view_prepared[0], 0, 1).as_deref(), Some("postgres"));
    assert_eq!(text(&view_prepared[0], 0, 2).as_deref(), Some("postgres"));

    run(&mut client, "COMMIT PREPARED 'g_px'");
    assert!(composite_rows(&mut client, "SELECT * FROM pg_prepared_xact()").is_empty());

    run(
        &mut client,
        "BEGIN; INSERT INTO ptx VALUES (2); PREPARE TRANSACTION 'g_px2'",
    );
    run(&mut client, "ROLLBACK PREPARED 'g_px2'");
    assert!(composite_rows(&mut client, "SELECT * FROM pg_prepared_xact()").is_empty());

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn partition_tree_walks_hierarchy() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE ptree (id int) PARTITION BY RANGE (id)",
    );
    run(
        &mut client,
        "CREATE TABLE ptree_low PARTITION OF ptree FOR VALUES FROM (0) TO (100)",
    );
    run(
        &mut client,
        "CREATE TABLE ptree_high PARTITION OF ptree FOR VALUES FROM (100) TO (200)",
    );
    let root_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname::text = 'ptree'",
    )
    .expect("root oid");
    let low_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname::text = 'ptree_low'",
    )
    .expect("low oid");
    let high_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname::text = 'ptree_high'",
    )
    .expect("high oid");

    let tree = composite_rows(&mut client, "SELECT * FROM pg_partition_tree('ptree')");
    assert_eq!(tree.len(), 3);
    assert_eq!(tree[0].len(), 4);
    assert_eq!(field(&tree[0], 0), Some(root_oid.as_str()));
    assert_eq!(field(&tree[0], 1), None);
    assert_eq!(field(&tree[0], 2), Some("f"));
    assert_eq!(field(&tree[0], 3), Some("0"));
    assert_eq!(field(&tree[1], 0), Some(low_oid.as_str()));
    assert_eq!(field(&tree[1], 1), Some(root_oid.as_str()));
    assert_eq!(field(&tree[1], 2), Some("t"));
    assert_eq!(field(&tree[1], 3), Some("1"));
    assert_eq!(field(&tree[2], 0), Some(high_oid.as_str()));
    assert_eq!(field(&tree[2], 1), Some(root_oid.as_str()));
    assert_eq!(field(&tree[2], 2), Some("t"));
    assert_eq!(field(&tree[2], 3), Some("1"));

    // The regclass form returns the same tree.
    let tree_regclass = composite_rows(
        &mut client,
        "SELECT * FROM pg_partition_tree('ptree'::regclass)",
    );
    assert_eq!(tree_regclass, tree);

    // Starting at a leaf reports the leaf and its parent at level 0.
    let leaf = composite_rows(&mut client, "SELECT * FROM pg_partition_tree('ptree_low')");
    assert_eq!(leaf.len(), 1);
    assert_eq!(field(&leaf[0], 0), Some(low_oid.as_str()));
    assert_eq!(field(&leaf[0], 1), Some(root_oid.as_str()));
    assert_eq!(field(&leaf[0], 2), Some("t"));
    assert_eq!(field(&leaf[0], 3), Some("0"));

    // Non-partitioned tables produce no rows.
    run(&mut client, "CREATE TABLE ptree_plain (id int)");
    assert!(composite_rows(
        &mut client,
        "SELECT * FROM pg_partition_tree('ptree_plain')"
    )
    .is_empty());
    assert!(composite_rows(&mut client, "SELECT * FROM pg_partition_tree(0::oid)").is_empty());

    let error = client
        .simple_query("SELECT * FROM pg_partition_tree('ptree_missing')")
        .expect_err("missing partition relation");
    assert_eq!(error.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn sequence_parameters_and_data_follow_sequence_state() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE SEQUENCE seq_params AS integer START 5 MINVALUE 2 MAXVALUE 100 INCREMENT 3 CACHE 4 CYCLE",
    );
    let params = composite_rows(
        &mut client,
        "SELECT * FROM pg_sequence_parameters('seq_params')",
    );
    assert_eq!(params.len(), 1);
    assert_eq!(params[0].len(), 7);
    assert_eq!(field(&params[0], 0), Some("5"));
    assert_eq!(field(&params[0], 1), Some("2"));
    assert_eq!(field(&params[0], 2), Some("100"));
    assert_eq!(field(&params[0], 3), Some("3"));
    assert_eq!(field(&params[0], 4), Some("t"));
    assert_eq!(field(&params[0], 5), Some("4"));
    assert_eq!(field(&params[0], 6), Some("integer"));

    // The OID and regclass forms agree.
    let oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname::text = 'seq_params'",
    )
    .expect("sequence oid");
    assert_eq!(
        composite_rows(
            &mut client,
            &format!("SELECT * FROM pg_sequence_parameters({oid})")
        ),
        params
    );
    assert_eq!(
        composite_rows(
            &mut client,
            "SELECT * FROM pg_sequence_parameters('seq_params'::regclass)"
        ),
        params
    );

    // The sequence's pg_sequences view reports the same parameters.
    let view_params = run(
        &mut client,
        "SELECT start_value::text, min_value::text, max_value::text, increment_by::text, cycle::text, cache_size::text FROM pg_sequences WHERE sequencename = 'seq_params'",
    );
    assert_eq!(view_params[0].rows.len(), 1);
    for (column, expected) in ["5", "2", "100", "3", "t", "4"].iter().enumerate() {
        assert_eq!(text(&view_params[0], 0, column).as_deref(), Some(*expected));
    }

    // Sequence data follows nextval in (last_value, log_cnt, is_called).
    let data = composite_rows(
        &mut client,
        "SELECT * FROM pg_get_sequence_data('seq_params')",
    );
    assert_eq!(data.len(), 1);
    assert_eq!(
        data[0],
        vec![
            Some("5".to_owned()),
            Some("0".to_owned()),
            Some("f".to_owned())
        ]
    );
    assert_eq!(
        scalar(&mut client, "SELECT nextval('seq_params')::text").as_deref(),
        Some("5")
    );
    let data = composite_rows(
        &mut client,
        "SELECT * FROM pg_get_sequence_data('seq_params'::regclass)",
    );
    assert_eq!(
        data[0],
        vec![
            Some("5".to_owned()),
            Some("0".to_owned()),
            Some("t".to_owned())
        ]
    );
    assert_eq!(
        scalar(&mut client, "SELECT nextval('seq_params')::text").as_deref(),
        Some("8")
    );
    let data = composite_rows(
        &mut client,
        &format!("SELECT * FROM pg_get_sequence_data({oid})"),
    );
    assert_eq!(
        data[0],
        vec![
            Some("8".to_owned()),
            Some("0".to_owned()),
            Some("t".to_owned())
        ]
    );

    // A missing sequence name is rejected like a regclass cast.
    let error = client
        .simple_query("SELECT * FROM pg_sequence_parameters('missing_seq')")
        .expect_err("missing sequence");
    assert_eq!(error.sqlstate(), Some("42P01"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn index_property_inquiries_reflect_real_indexes() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(
        &mut client,
        "CREATE TABLE prop_t (f1 int, f2 int, f3 int, f4 int)",
    );
    run(
        &mut client,
        "CREATE INDEX prop_btree ON prop_t (f1 DESC, f2 ASC, f3 NULLS FIRST, f4 NULLS LAST)",
    );
    run(
        &mut client,
        "CREATE INDEX prop_hash ON prop_t USING hash (f1)",
    );
    run(
        &mut client,
        "CREATE INDEX prop_brin ON prop_t USING brin (f1)",
    );
    run(
        &mut client,
        "CREATE INDEX prop_cover ON prop_t (f1) INCLUDE (f2, f3)",
    );

    // Index-level properties.
    for (index, property, expected) in [
        ("prop_btree", "clusterable", Some("t")),
        ("prop_btree", "index_scan", Some("t")),
        ("prop_btree", "bitmap_scan", Some("t")),
        ("prop_btree", "backward_scan", Some("t")),
        ("prop_btree", "bogus", None),
        ("prop_hash", "clusterable", Some("f")),
        ("prop_hash", "index_scan", Some("t")),
        ("prop_hash", "bitmap_scan", Some("t")),
        ("prop_hash", "backward_scan", Some("t")),
        ("prop_brin", "clusterable", Some("f")),
        ("prop_brin", "index_scan", Some("f")),
        ("prop_brin", "bitmap_scan", Some("t")),
        ("prop_brin", "backward_scan", Some("f")),
    ] {
        let value = scalar(
            &mut client,
            &format!("SELECT pg_index_has_property('{index}', '{property}')::text"),
        );
        assert_eq!(value.as_deref(), expected, "{index}.{property}");
    }

    // Column properties: DESC, ASC, NULLS FIRST and NULLS LAST.
    for (column, property, expected) in [
        (1, "asc", Some("f")),
        (1, "desc", Some("t")),
        (1, "nulls_first", Some("t")),
        (1, "nulls_last", Some("f")),
        (1, "orderable", Some("t")),
        (1, "returnable", Some("t")),
        (1, "search_array", Some("t")),
        (1, "search_nulls", Some("t")),
        (1, "distance_orderable", Some("f")),
        (1, "bogus", None),
        (2, "asc", Some("t")),
        (2, "desc", Some("f")),
        (2, "nulls_first", Some("f")),
        (2, "nulls_last", Some("t")),
        (3, "asc", Some("t")),
        (3, "desc", Some("f")),
        (3, "nulls_first", Some("t")),
        (3, "nulls_last", Some("f")),
        (4, "asc", Some("t")),
        (4, "nulls_first", Some("f")),
        (4, "nulls_last", Some("t")),
        (5, "asc", None),
        (0, "asc", None),
    ] {
        let value = scalar(
            &mut client,
            &format!(
                "SELECT pg_index_column_has_property('prop_btree', {column}, '{property}')::text"
            ),
        );
        assert_eq!(
            value.as_deref(),
            expected,
            "prop_btree[{column}].{property}"
        );
    }
    for (index, column, property, expected) in [
        ("prop_hash", 1, "asc", Some("f")),
        ("prop_hash", 1, "desc", Some("f")),
        ("prop_hash", 1, "nulls_first", Some("f")),
        ("prop_hash", 1, "nulls_last", Some("f")),
        ("prop_hash", 1, "orderable", Some("f")),
        ("prop_hash", 1, "returnable", Some("f")),
        ("prop_hash", 1, "search_nulls", Some("f")),
        ("prop_brin", 1, "orderable", Some("f")),
        ("prop_brin", 1, "search_nulls", Some("t")),
        ("prop_brin", 1, "returnable", Some("f")),
        ("prop_cover", 1, "returnable", Some("t")),
        ("prop_cover", 2, "orderable", Some("f")),
        ("prop_cover", 2, "returnable", Some("t")),
        ("prop_cover", 2, "asc", None),
    ] {
        let value = scalar(
            &mut client,
            &format!(
                "SELECT pg_index_column_has_property('{index}', {column}, '{property}')::text"
            ),
        );
        assert_eq!(value.as_deref(), expected, "{index}[{column}].{property}");
    }

    // AM-level properties and progress phase names.
    let btree_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_am WHERE amname = 'btree'",
    )
    .expect("btree oid");
    let hash_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_am WHERE amname = 'hash'",
    )
    .expect("hash oid");
    let brin_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_am WHERE amname = 'brin'",
    )
    .expect("brin oid");
    for (am, property, expected) in [
        (&btree_oid, "can_order", Some("t")),
        (&btree_oid, "can_unique", Some("t")),
        (&btree_oid, "can_multi_col", Some("t")),
        (&btree_oid, "can_exclude", Some("t")),
        (&btree_oid, "can_include", Some("t")),
        (&btree_oid, "bogus", None),
        (&hash_oid, "can_order", Some("f")),
        (&hash_oid, "can_unique", Some("f")),
        (&hash_oid, "can_multi_col", Some("f")),
        (&hash_oid, "can_exclude", Some("t")),
        (&hash_oid, "can_include", Some("f")),
        (&brin_oid, "can_order", Some("f")),
        (&brin_oid, "can_unique", Some("f")),
        (&brin_oid, "can_multi_col", Some("t")),
        (&brin_oid, "can_exclude", Some("f")),
        (&brin_oid, "can_include", Some("f")),
    ] {
        let value = scalar(
            &mut client,
            &format!("SELECT pg_indexam_has_property({am}, '{property}')::text"),
        );
        assert_eq!(value.as_deref(), expected, "am {am}.{property}");
    }
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_indexam_has_property({btree_oid}, 'can_order')::text")
        )
        .as_deref(),
        Some("t")
    );
    // Not an index AM: every property is NULL.
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_indexam_has_property(2, 'can_order')::text"
        ),
        None
    );
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_indexam_progress_phasename({btree_oid}, 2)")
        )
        .as_deref(),
        Some("scanning table")
    );
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_indexam_progress_phasename({btree_oid}, 99)")
        ),
        None
    );
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_indexam_progress_phasename({hash_oid}, 2)")
        ),
        None
    );

    let btree_index_oid = scalar(
        &mut client,
        "SELECT oid::text FROM pg_class WHERE relname::text = 'prop_btree'",
    )
    .expect("btree index oid");
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_index_has_property({btree_index_oid}, 'clusterable')::text")
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_index_has_property('prop_btree'::regclass, 'index_scan')::text"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_index_column_has_property({btree_index_oid}, 1, 'desc')::text")
        )
        .as_deref(),
        Some("t")
    );

    // A missing index name is rejected like a regclass cast.
    let error = client
        .simple_query("SELECT pg_index_has_property('missing_index', 'clusterable')")
        .expect_err("missing index");
    assert_eq!(error.sqlstate(), Some("42P01"));

    // Column options survive a server restart.
    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_index_column_has_property('prop_btree', 1, 'nulls_first')::text"
        )
        .as_deref(),
        Some("t")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_index_column_has_property('prop_cover', 2, 'returnable')::text"
        )
        .as_deref(),
        Some("t")
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn xact_status_last_committed_and_wait_events() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    // Invalid and future transaction ids report NULL.
    assert_eq!(scalar(&mut client, "SELECT pg_xact_status(0)"), None);
    assert_eq!(
        scalar(&mut client, "SELECT pg_xact_status(999999::xid8)"),
        None
    );
    let error = client
        .simple_query("SELECT pg_xact_status('not-an-xid')")
        .expect_err("malformed xid8");
    assert_eq!(error.sqlstate(), Some("22P02"));

    // A prepared transaction's xid stays in progress until its resolution.
    run(&mut client, "CREATE TABLE xact_t (id int)");
    run(
        &mut client,
        "BEGIN; INSERT INTO xact_t VALUES (1); PREPARE TRANSACTION 'g_xact_c'",
    );
    let committed_xid = scalar(
        &mut client,
        "SELECT \"transaction\"::text FROM pg_prepared_xacts WHERE gid = 'g_xact_c'",
    )
    .expect("prepared xid");
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_xact_status('{committed_xid}')")
        )
        .as_deref(),
        Some("in progress")
    );
    run(&mut client, "COMMIT PREPARED 'g_xact_c'");
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_xact_status('{committed_xid}'::xid8)")
        )
        .as_deref(),
        Some("committed")
    );

    run(
        &mut client,
        "BEGIN; INSERT INTO xact_t VALUES (2); PREPARE TRANSACTION 'g_xact_a'",
    );
    let aborted_xid = scalar(
        &mut client,
        "SELECT \"transaction\"::text FROM pg_prepared_xacts WHERE gid = 'g_xact_a'",
    )
    .expect("prepared xid");
    run(&mut client, "ROLLBACK PREPARED 'g_xact_a'");
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_xact_status('{aborted_xid}')")
        )
        .as_deref(),
        Some("aborted")
    );

    // pg_last_committed_xact reports the latest committed real xid with a
    // timestamp and replication origin 0.
    run(&mut client, "INSERT INTO xact_t VALUES (3)");
    let last = composite_rows(&mut client, "SELECT * FROM pg_last_committed_xact()");
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].len(), 3);
    let first_xid = parse_i64(field(&last[0], 0));
    assert!(first_xid >= 3, "last committed xid = {first_xid}");
    assert!(field(&last[0], 1).is_some());
    assert_eq!(field(&last[0], 2), Some("0"));

    run(&mut client, "INSERT INTO xact_t VALUES (4)");
    let last_again = composite_rows(&mut client, "SELECT * FROM pg_last_committed_xact()");
    let second_xid = parse_i64(field(&last_again[0], 0));
    assert!(second_xid > first_xid, "{second_xid} > {first_xid}");

    // Safe snapshot blockers are reported from the lock manager (none here).
    let pid = scalar(&mut client, "SELECT pg_backend_pid()::text").expect("pid");
    assert_eq!(
        scalar(
            &mut client,
            &format!("SELECT pg_safe_snapshot_blocking_pids({pid})::text")
        )
        .as_deref(),
        Some("{}")
    );
    assert_eq!(
        scalar(
            &mut client,
            "SELECT pg_safe_snapshot_blocking_pids(-1)::text"
        )
        .as_deref(),
        Some("{}")
    );

    // Wait events list the events modeled by the server.
    let events = composite_rows(&mut client, "SELECT * FROM pg_get_wait_events()");
    assert!(
        events
            .iter()
            .any(|row| field(row, 0) == Some("Client") && field(row, 1) == Some("ClientRead")),
        "wait events = {events:?}"
    );

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
