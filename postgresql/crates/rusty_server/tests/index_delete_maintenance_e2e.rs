//! End-to-end coverage for bulk DELETE index maintenance.
//!
//! The in-memory index images (`rows`, the tid position map, `eq_lookup` and
//! `tid_xmin`) must stay consistent when many rows are removed in different
//! orders. These tests delete hundreds of rows through the normal SQL path,
//! exercise primary-key, non-unique and composite indexes, and then reinsert
//! the freed keys to prove no stale unique entry survives.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusty_client::{Client, ClientOptions, QueryResult, SslMode};
use rusty_initdb::{AuthMethod, Options, initialize};
use rusty_server::{Config, Server, ServerHandle};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

const ROW_COUNT: i64 = 500;
const GROUP_COUNT: i64 = 10;

struct Cluster {
    directory: PathBuf,
}

impl Cluster {
    fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "rusty_index_delete_e2e_{}_{}",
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
    match client.simple_query(sql) {
        Ok(results) => results,
        Err(error) => panic!("query failed: {sql}: {error}"),
    }
}

fn cell(results: &[QueryResult], row: usize, column: usize) -> Option<String> {
    results[0].rows[row][column]
        .as_ref()
        .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8 value"))
}

fn scalar_i64(client: &mut Client, sql: &str) -> i64 {
    let results = run(client, sql);
    cell(&results, 0, 0)
        .expect("scalar value")
        .parse()
        .expect("integer scalar")
}

fn id_column(client: &mut Client, sql: &str) -> Vec<i64> {
    let results = run(client, sql);
    results[0]
        .rows
        .iter()
        .map(|row| {
            let bytes = row[0].as_ref().expect("non-null id");
            String::from_utf8(bytes.clone())
                .expect("utf-8 id")
                .parse()
                .expect("integer id")
        })
        .collect()
}

/// Returns the query ids sorted on the client, so index content is compared as
/// a set regardless of the engine's index-order assumptions.
fn sorted_ids(client: &mut Client, sql: &str) -> Vec<i64> {
    let mut ids = id_column(client, sql);
    ids.sort_unstable();
    ids
}

/// Asserts the server returns `ORDER BY id` rows in exactly `expected` order.
///
/// After a pure delete phase the in-memory index image preserves the original
/// ascending insertion order; swap-based deletion would violate this.
fn assert_pk_order(client: &mut Client, table: &str, expected: &BTreeSet<i64>, phase: &str) {
    let got = id_column(client, &format!("SELECT id FROM {table} ORDER BY id"));
    let want: Vec<i64> = expected.iter().copied().collect();
    assert_eq!(got, want, "{phase}: PK scan order");
}

fn group_of(id: i64) -> i64 {
    id % GROUP_COUNT
}

fn all_ids() -> BTreeSet<i64> {
    (1..=ROW_COUNT).collect()
}

fn values_clause(ids: &[i64]) -> String {
    ids.iter()
        .map(|id| format!("({id}, {}, 'row-{id}')", group_of(*id)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn insert_rows(client: &mut Client, table: &str, ids: &BTreeSet<i64>) {
    let ordered: Vec<i64> = ids.iter().copied().collect();
    for chunk in ordered.chunks(100) {
        run(
            client,
            &format!("INSERT INTO {table} VALUES {}", values_clause(chunk)),
        );
    }
}

fn create_fixture(client: &mut Client, table: &str) {
    run(
        client,
        &format!("CREATE TABLE {table} (id int primary key, grp int, label text)"),
    );
    insert_rows(client, table, &all_ids());
    run(
        client,
        &format!("CREATE INDEX {table}_grp_idx ON {table} (grp)"),
    );
    run(
        client,
        &format!("CREATE INDEX {table}_grp_id_idx ON {table} (grp, id)"),
    );
}

/// Point ids checked individually after every phase. They cover boundaries,
/// both parities and several index/heap block transitions.
fn point_sample() -> [i64; 19] {
    [
        1, 2, 3, 7, 49, 50, 51, 99, 100, 101, 150, 200, 250, 251, 300, 333, 400, 499, 500,
    ]
}

fn verify_state(client: &mut Client, table: &str, alive: &BTreeSet<i64>, phase: &str) {
    assert_eq!(
        scalar_i64(client, &format!("SELECT count(*) FROM {table}")),
        alive.len() as i64,
        "{phase}: count(*)"
    );

    let ordered = sorted_ids(client, &format!("SELECT id FROM {table} ORDER BY id"));
    let expected: Vec<i64> = alive.iter().copied().collect();
    assert_eq!(ordered, expected, "{phase}: full ordered scan");

    for group in 0..GROUP_COUNT {
        let got = sorted_ids(
            client,
            &format!("SELECT id FROM {table} WHERE grp = {group} ORDER BY id"),
        );
        let want: Vec<i64> = alive
            .iter()
            .copied()
            .filter(|id| group_of(*id) == group)
            .collect();
        assert_eq!(got, want, "{phase}: grp index scan for group {group}");

        let count = scalar_i64(
            client,
            &format!("SELECT count(*) FROM {table} WHERE grp = {group}"),
        );
        assert_eq!(count, want.len() as i64, "{phase}: grp count {group}");
    }

    for id in point_sample() {
        let results = run(
            client,
            &format!("SELECT grp, label FROM {table} WHERE id = {id}"),
        );
        if alive.contains(&id) {
            assert_eq!(
                results[0].rows.len(),
                1,
                "{phase}: alive id {id} must be found by PK"
            );
            assert_eq!(
                cell(&results, 0, 0).as_deref(),
                Some(group_of(id).to_string().as_str()),
                "{phase}: grp for id {id}"
            );
            assert_eq!(
                cell(&results, 0, 1).as_deref(),
                Some(format!("row-{id}").as_str()),
                "{phase}: label for id {id}"
            );
        } else {
            assert_eq!(
                results[0].rows.len(),
                0,
                "{phase}: deleted id {id} must not resurrect through the PK index"
            );
        }
    }

    for (lo, hi) in [(1_i64, 50_i64), (120, 260), (400, ROW_COUNT)] {
        let got = sorted_ids(
            client,
            &format!("SELECT id FROM {table} WHERE id BETWEEN {lo} AND {hi} ORDER BY id"),
        );
        let want: Vec<i64> = alive.range(lo..=hi).copied().collect();
        assert_eq!(got, want, "{phase}: PK range {lo}..{hi}");
    }

    for group in [0_i64, 3, 7] {
        let got = sorted_ids(
            client,
            &format!(
                "SELECT id FROM {table} WHERE grp = {group} AND id BETWEEN 101 AND 400 ORDER BY id"
            ),
        );
        let want: Vec<i64> = alive
            .iter()
            .copied()
            .filter(|id| group_of(*id) == group && (101..=400).contains(id))
            .collect();
        assert_eq!(got, want, "{phase}: composite index range group {group}");
    }
}

fn assert_pk_index_used(client: &mut Client, table: &str) {
    let plan = run(
        client,
        &format!("EXPLAIN SELECT id FROM {table} WHERE id = 25"),
    );
    let text = plan[0]
        .rows
        .iter()
        .filter_map(|row| row[0].clone())
        .map(|bytes| String::from_utf8(bytes).expect("utf-8 plan"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.to_lowercase().contains("index"),
        "expected an index plan for PK lookup, got:\n{text}"
    );
}

#[test]
fn bulk_delete_orders_keep_indexes_consistent() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");

    // ---- Scenario 1: one statement deletes every row ----------------------
    create_fixture(&mut client, "bulk_all");
    assert_pk_index_used(&mut client, "bulk_all");
    run(&mut client, "DELETE FROM bulk_all");
    verify_state(&mut client, "bulk_all", &BTreeSet::new(), "all-deleted");
    assert_pk_order(&mut client, "bulk_all", &BTreeSet::new(), "all-deleted");
    insert_rows(&mut client, "bulk_all", &all_ids());
    verify_state(&mut client, "bulk_all", &all_ids(), "all-reinserted");

    // A duplicate PK is still rejected after the delete/reinsert cycle.
    let duplicate = client
        .simple_query("INSERT INTO bulk_all VALUES (1, 1, 'dup')")
        .expect_err("duplicate primary key after cycle");
    assert_eq!(duplicate.sqlstate(), Some("23505"));

    // ---- Scenario 2: every other row via one IN list -----------------------
    create_fixture(&mut client, "bulk_even");
    let evens: BTreeSet<i64> = (2..=ROW_COUNT).step_by(2).collect();
    let even_list = evens
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    run(
        &mut client,
        &format!("DELETE FROM bulk_even WHERE id IN ({even_list})"),
    );
    let odds: BTreeSet<i64> = (1..=ROW_COUNT).step_by(2).collect();
    verify_state(&mut client, "bulk_even", &odds, "evens-deleted");
    assert_pk_order(&mut client, "bulk_even", &odds, "evens-deleted");
    insert_rows(&mut client, "bulk_even", &evens);
    verify_state(&mut client, "bulk_even", &all_ids(), "evens-reinserted");

    // ---- Scenario 3: reverse order, one row per statement ------------------
    create_fixture(&mut client, "bulk_rev");
    for id in (251..=ROW_COUNT).rev() {
        run(
            &mut client,
            &format!("DELETE FROM bulk_rev WHERE id = {id}"),
        );
    }
    let lower_half: BTreeSet<i64> = (1..=250).collect();
    verify_state(&mut client, "bulk_rev", &lower_half, "reverse-half-deleted");
    assert_pk_order(&mut client, "bulk_rev", &lower_half, "reverse-half-deleted");
    for id in (1..=250).rev() {
        run(
            &mut client,
            &format!("DELETE FROM bulk_rev WHERE id = {id}"),
        );
    }
    verify_state(
        &mut client,
        "bulk_rev",
        &BTreeSet::new(),
        "reverse-all-deleted",
    );
    assert_pk_order(
        &mut client,
        "bulk_rev",
        &BTreeSet::new(),
        "reverse-all-deleted",
    );
    insert_rows(&mut client, "bulk_rev", &all_ids());
    verify_state(&mut client, "bulk_rev", &all_ids(), "reverse-reinserted");

    // ---- Scenario 4: PK ranges deleted in a permuted order ----------------
    create_fixture(&mut client, "bulk_range");
    // Range indices in a fixed non-monotonic order.
    let range_order = [6_usize, 1, 9, 3, 0, 7, 2, 8, 4, 5];
    let mut alive = all_ids();
    let mut deleted_ranges = 0;
    for range_index in range_order {
        let lo = range_index as i64 * 50 + 1;
        let hi = lo + 49;
        run(
            &mut client,
            &format!("DELETE FROM bulk_range WHERE id BETWEEN {lo} AND {hi}"),
        );
        for id in lo..=hi {
            alive.remove(&id);
        }
        deleted_ranges += 1;
        if deleted_ranges == 5 {
            verify_state(&mut client, "bulk_range", &alive, "ranges-half-deleted");
            assert_pk_order(&mut client, "bulk_range", &alive, "ranges-half-deleted");
        }
    }
    assert!(alive.is_empty());
    verify_state(
        &mut client,
        "bulk_range",
        &BTreeSet::new(),
        "ranges-all-deleted",
    );
    assert_pk_order(
        &mut client,
        "bulk_range",
        &BTreeSet::new(),
        "ranges-all-deleted",
    );
    insert_rows(&mut client, "bulk_range", &all_ids());
    verify_state(&mut client, "bulk_range", &all_ids(), "ranges-reinserted");

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}

#[test]
fn repeated_full_delete_reinsert_cycles_on_one_duplicate_key() {
    let cluster = Cluster::new();
    let handle = start_server(&cluster);
    let mut client = connect(&handle);
    run(&mut client, "SET default_table_access_method = 'heap'");

    // Every row shares grp = 1, so the non-unique index keeps one large
    // eq_lookup vector that is fully emptied and rebuilt each cycle.
    run(
        &mut client,
        "CREATE TABLE dup_cycle (id int primary key, grp int, label text)",
    );
    let ids: Vec<i64> = (1..=ROW_COUNT).collect();
    for chunk in ids.chunks(100) {
        let values = chunk
            .iter()
            .map(|id| format!("({id}, 1, 'row-{id}')"))
            .collect::<Vec<_>>()
            .join(", ");
        run(
            &mut client,
            &format!("INSERT INTO dup_cycle VALUES {values}"),
        );
    }
    run(
        &mut client,
        "CREATE INDEX dup_cycle_grp_idx ON dup_cycle (grp)",
    );

    for cycle in 0..3 {
        run(&mut client, "DELETE FROM dup_cycle");
        assert_eq!(
            scalar_i64(&mut client, "SELECT count(*) FROM dup_cycle"),
            0,
            "cycle {cycle} empty"
        );
        assert_eq!(
            scalar_i64(&mut client, "SELECT count(*) FROM dup_cycle WHERE grp = 1"),
            0,
            "cycle {cycle} index group empty"
        );
        assert!(
            id_column(
                &mut client,
                "SELECT id FROM dup_cycle WHERE grp = 1 ORDER BY id"
            )
            .is_empty()
        );

        for chunk in ids.chunks(100) {
            let values = chunk
                .iter()
                .map(|id| format!("({id}, 1, 'row-{id}')"))
                .collect::<Vec<_>>()
                .join(", ");
            run(
                &mut client,
                &format!("INSERT INTO dup_cycle VALUES {values}"),
            );
        }
        assert_eq!(
            scalar_i64(&mut client, "SELECT count(*) FROM dup_cycle"),
            ROW_COUNT,
            "cycle {cycle} restored"
        );
        let group_ids = id_column(
            &mut client,
            "SELECT id FROM dup_cycle WHERE grp = 1 ORDER BY id",
        );
        assert_eq!(group_ids, ids, "cycle {cycle} group ids");
        for id in [1_i64, 250, 500] {
            let rows = run(
                &mut client,
                &format!("SELECT label FROM dup_cycle WHERE id = {id}"),
            );
            assert_eq!(rows[0].rows.len(), 1);
            assert_eq!(
                cell(&rows, 0, 0).as_deref(),
                Some(format!("row-{id}").as_str())
            );
        }
    }

    client.close().expect("clean termination");
    handle.shutdown();
    handle.wait();
}
