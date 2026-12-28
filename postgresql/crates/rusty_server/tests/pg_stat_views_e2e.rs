//! End-to-end tests for the built-in `pg_stat_*` and `pg_statio_*` relations.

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
            "rusty_server_pg_stat_views_{}_{}",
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

fn count(client: &mut Client, sql: &str) -> i64 {
    let results = run(client, sql);
    text(&results[0], 0, 0)
        .and_then(|value| value.parse::<i64>().ok())
        .expect("count is an integer")
}

#[test]
fn fresh_server_exposes_stat_views() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    for view in [
        "pg_stat_archiver",
        "pg_stat_bgwriter",
        "pg_stat_checkpointer",
        "pg_stat_wal",
    ] {
        assert_eq!(count(&mut client, &format!("SELECT count(*) FROM {view}")), 1, "{view} has one row");
    }

    assert!(
        count(&mut client, "SELECT count(*) FROM pg_stat_database_conflicts") >= 1,
        "pg_stat_database_conflicts has a row per database"
    );
    let _ = count(&mut client, "SELECT count(*) FROM pg_stat_io");

    for view in [
        "pg_stat_progress_analyze",
        "pg_stat_progress_create_index",
        "pg_stat_progress_basebackup",
        "pg_stat_progress_copy",
        "pg_stat_wal_receiver",
        "pg_stat_replication_slots",
        "pg_stat_subscription",
        "pg_stat_subscription_stats",
    ] {
        assert_eq!(count(&mut client, &format!("SELECT count(*) FROM {view}")), 0, "{view} is empty");
    }

    let results = run(
        &mut client,
        "SELECT pid, phase FROM pg_stat_progress_vacuum",
    );
    assert!(results[0].rows.is_empty());

    // Named columns exist on each fresh-server statistics relation.
    run(&mut client, "SELECT checkpoints_timed, buffers_clean FROM pg_stat_bgwriter");
    run(
        &mut client,
        "SELECT num_timed, restartpoints_done, write_time FROM pg_stat_checkpointer",
    );
    run(
        &mut client,
        "SELECT wal_records, wal_bytes, wal_write_time FROM pg_stat_wal",
    );
    run(
        &mut client,
        "SELECT datid, datname, confl_active_logicalslot FROM pg_stat_database_conflicts",
    );
    run(&mut client, "SELECT backend_type, object, context, reads FROM pg_stat_io");
    run(&mut client, "SELECT pid, phase, sample_blks_total FROM pg_stat_progress_analyze");
    run(
        &mut client,
        "SELECT relid, index_relid, command, phase, blocks_total FROM pg_stat_progress_create_index",
    );
    run(&mut client, "SELECT pid, phase, backup_total FROM pg_stat_progress_basebackup");
    run(
        &mut client,
        "SELECT pid, datid, relid, command, type FROM pg_stat_progress_copy",
    );
    run(&mut client, "SELECT pid, status, receive_start_lsn FROM pg_stat_wal_receiver");
    run(&mut client, "SELECT slot_name, spill_bytes, stats_reset FROM pg_stat_replication_slots");
    run(&mut client, "SELECT subid, subname, pid FROM pg_stat_subscription");
    run(
        &mut client,
        "SELECT subid, apply_error_count, confl_transaction_id FROM pg_stat_subscription_stats",
    );

    // Built-in statistics relations reject DDL and DML.
    let error = client
        .simple_query("DROP TABLE pg_stat_archiver")
        .expect_err("statistics relation cannot be dropped");
    assert_eq!(error.sqlstate(), Some("42501"));
    let error = client
        .simple_query("DELETE FROM pg_stat_wal")
        .expect_err("statistics relation is not writable");
    assert_eq!(error.sqlstate(), Some("42501"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn table_and_index_stat_views_reflect_user_objects() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);

    run(&mut client, "CREATE TABLE t (id int, note text)");
    run(&mut client, "CREATE INDEX t_idx ON t (id)");
    run(&mut client, "INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    run(&mut client, "SELECT * FROM t WHERE id = 1");

    assert!(count(&mut client, "SELECT count(*) FROM pg_stat_sys_tables") > 0);
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_stat_sys_tables WHERE relname = 't'"
        ),
        0
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_stat_user_tables WHERE relname = 't'"
        ),
        1
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_stat_all_tables WHERE relname = 't'"
        ),
        1
    );

    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_statio_all_tables WHERE relname = 't'"
        ),
        1
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_statio_user_tables WHERE relname = 't'"
        ),
        1
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_statio_sys_tables WHERE relname = 't'"
        ),
        0
    );
    assert!(count(&mut client, "SELECT count(*) FROM pg_statio_sys_tables") > 0);

    let results = run(
        &mut client,
        "SELECT schemaname, relname, heap_blks_read, heap_blks_hit FROM pg_statio_user_tables WHERE relname = 't'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("public"));
    assert_eq!(text(&results[0], 0, 1).as_deref(), Some("t"));
    assert!(text(&results[0], 0, 2).is_some());
    assert!(text(&results[0], 0, 3).is_some());

    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_stat_all_indexes WHERE indexrelname = 't_idx'"
        ),
        1
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_stat_user_indexes WHERE indexrelname = 't_idx'"
        ),
        1
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_stat_sys_indexes WHERE indexrelname = 't_idx'"
        ),
        0
    );
    assert!(count(&mut client, "SELECT count(*) FROM pg_stat_sys_indexes") > 0);

    let results = run(
        &mut client,
        "SELECT relid, indexrelid, schemaname, relname, indexrelname, idx_scan, idx_tup_read, idx_tup_fetch FROM pg_stat_user_indexes WHERE indexrelname = 't_idx'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 4).as_deref(), Some("t_idx"));
    // The index knows its owning table.
    let results = run(
        &mut client,
        "SELECT count(*) FROM pg_stat_user_indexes i JOIN pg_stat_user_tables t ON i.relid = t.relid WHERE i.indexrelname = 't_idx'",
    );
    assert_eq!(text(&results[0], 0, 0).as_deref(), Some("1"));

    // Transaction-scoped table statistics have a row per relation.
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_stat_xact_all_tables WHERE relname = 't'"
        ),
        1
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_stat_xact_user_tables WHERE relname = 't'"
        ),
        1
    );
    assert_eq!(
        count(
            &mut client,
            "SELECT count(*) FROM pg_stat_xact_sys_tables WHERE relname = 't'"
        ),
        0
    );
    assert!(count(&mut client, "SELECT count(*) FROM pg_stat_xact_sys_tables") > 0);
    let results = run(
        &mut client,
        "SELECT relid, schemaname, relname, seq_scan, seq_tup_read, idx_scan, idx_tup_fetch, n_tup_ins, n_tup_upd, n_tup_del, n_tup_hot_upd, n_tup_newpage_upd FROM pg_stat_xact_user_tables WHERE relname = 't'",
    );
    assert_eq!(results[0].rows.len(), 1);
    assert_eq!(text(&results[0], 0, 2).as_deref(), Some("t"));
    assert_eq!(text(&results[0], 0, 3).as_deref(), Some("0"));

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
