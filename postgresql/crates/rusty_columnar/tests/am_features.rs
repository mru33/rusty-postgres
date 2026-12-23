//! Compaction, clustering, Bloom pruning, statistics and bulk-writer tests.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusty_columnar::{
    BulkWriter, ClogSnapshot, ColumnarTable, CompactionOptions, CompactionWorker, NullsOrder, Part,
    Predicate, Row, ScanRequest, ScanStats, SortKey, TableAm, TableOptions, TokenQuery, ZoneMap,
    ZoneValue, part,
};
use rusty_mvcc::{Clog, CommandId, Snapshot, TransactionId, TransactionStatus};
use rusty_types::Datum;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rusty_columnar_features_{prefix}_{}_{sequence}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temporary directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn table(columns: usize, target_rows: usize, sorted_by: Vec<usize>) -> (TempDir, ColumnarTable) {
    let dir = TempDir::new("table");
    let options = TableOptions {
        target_rows,
        batch_size: 4,
        sorted_by: sorted_by.into_iter().map(SortKey::asc).collect(),
        ..TableOptions::default()
    };
    let table = ColumnarTable::create(dir.path(), columns, options).expect("create table");
    (dir, table)
}

fn int(value: i64) -> Datum {
    Datum::Int8(value)
}

fn scan_with_stats(table: &ColumnarTable, request: ScanRequest) -> (Vec<Row>, ScanStats) {
    let mut scan = table.scan(&request).expect("scan");
    let mut rows = Vec::new();
    while let Some(batch) = scan.next_batch().expect("batch") {
        rows.extend(batch.rows);
    }
    let stats = scan.stats().clone();
    (rows, stats)
}

fn scan_rows(table: &ColumnarTable, request: ScanRequest) -> Vec<Row> {
    scan_with_stats(table, request).0
}

fn ints(rows: &[Row]) -> Vec<i64> {
    rows.iter()
        .map(|row| match row[0] {
            Datum::Int8(value) => value,
            _ => panic!("unexpected datum"),
        })
        .collect()
}

fn narrow_zone(column: usize, zone: &ZoneMap) -> bool {
    if column != 0 {
        return true;
    }
    match (&zone.min, &zone.max) {
        (Some(ZoneValue::Int(min)), Some(ZoneValue::Int(max))) => *max >= 20 && *min <= 23,
        _ => true,
    }
}

#[test]
fn sorted_by_orders_parts_and_persists() {
    let dir = TempDir::new("sorted");
    let options = TableOptions {
        target_rows: 8,
        batch_size: 4,
        sorted_by: vec![SortKey::asc(0)],
        ..TableOptions::default()
    };
    {
        let mut table = ColumnarTable::create(dir.path(), 1, options).expect("create");
        table
            .insert(
                &[9, 1, 7, 3, 5, 2, 8, 0, 6, 4]
                    .into_iter()
                    .map(|value| vec![int(value)])
                    .collect::<Vec<_>>(),
            )
            .expect("insert");
        table.flush().expect("flush");
        assert_eq!(
            ints(&scan_rows(&table, ScanRequest::all(1))),
            (0..10).collect::<Vec<_>>()
        );
    }
    let table = ColumnarTable::open(dir.path()).expect("open");
    assert_eq!(table.options().sorted_by, vec![SortKey::asc(0)]);
    assert_eq!(
        ints(&scan_rows(&table, ScanRequest::all(1))),
        (0..10).collect::<Vec<_>>()
    );
}

#[test]
fn cluster_tightens_zone_maps_and_prunes_more() {
    let (_dir, mut table) = table(1, 8, Vec::new());
    table
        .insert(
            &(0..64)
                .map(|index| vec![int((index * 37) % 64)])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.flush().expect("flush");
    let before = scan_with_stats(&table, ScanRequest::all(1).with_zone_filter(narrow_zone));
    let mut before_values = ints(&scan_rows(&table, ScanRequest::all(1)));
    table.cluster(&[0]).expect("cluster");
    let after = scan_with_stats(&table, ScanRequest::all(1).with_zone_filter(narrow_zone));
    let mut after_values = ints(&scan_rows(&table, ScanRequest::all(1)));
    assert!(after.1.row_groups_pruned > before.1.row_groups_pruned);
    eprintln!(
        "zone-map pruned row groups: before={} after={}",
        before.1.row_groups_pruned, after.1.row_groups_pruned
    );
    before_values.sort_unstable();
    after_values.sort_unstable();
    assert_eq!(before_values, after_values);
    assert_eq!(table.options().sorted_by, vec![SortKey::asc(0)]);
}

#[test]
fn multi_column_sort_is_lexicographic() {
    let (_dir, mut table) = table(2, 4, vec![0, 1]);
    table
        .insert(&[
            vec![int(2), int(1)],
            vec![int(1), int(9)],
            vec![int(2), int(0)],
            vec![int(1), int(3)],
        ])
        .expect("insert");
    table.flush().expect("flush");
    let rows = scan_rows(&table, ScanRequest::all(2));
    let pairs: Vec<(i64, i64)> = rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (Datum::Int8(left), Datum::Int8(right)) => (*left, *right),
            _ => panic!("unexpected"),
        })
        .collect();
    assert_eq!(pairs, vec![(1, 3), (1, 9), (2, 0), (2, 1)]);
}

#[test]
fn bloom_filter_prunes_absent_equality() {
    let (_dir, mut table) = table(1, 16, Vec::new());
    table
        .insert(&(0..64).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let (rows, stats) = scan_with_stats(
        &table,
        ScanRequest::all(1).with_predicate(0, Predicate::Eq(int(10_000))),
    );
    assert!(rows.is_empty());
    assert!(stats.row_groups_pruned >= 1, "{stats:?}");
    eprintln!("bloom pruned row groups: {}", stats.row_groups_pruned);
    let (rows, _) = scan_with_stats(
        &table,
        ScanRequest::all(1).with_predicate(0, Predicate::Eq(int(42))),
    );
    assert_eq!(ints(&rows), vec![42]);
}

#[test]
fn bloom_filter_has_no_false_negatives_for_stored_values() {
    let (_dir, mut table) = table(1, 16, Vec::new());
    table
        .insert(&(0..64).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let footer = table.parts()[0].footer();
    let group = &footer.row_groups[0];
    let chunk = &group.chunks[0];
    let bloom = chunk.bloom.as_ref().expect("bloom");
    for value in 0..group.row_count {
        assert!(bloom.might_contain_u64(chunk.kind.tag(), value));
    }
}

#[test]
fn analyze_matches_bruteforce() {
    let (_dir, mut table) = table(2, 10, Vec::new());
    let rows: Vec<Row> = (0..50)
        .map(|index| {
            vec![
                if index % 11 == 0 {
                    Datum::Null
                } else {
                    int(index % 7)
                },
                Datum::Text(format!("k{}", index % 5)),
            ]
        })
        .collect();
    table.insert(&rows).expect("insert");
    table.flush().expect("flush");
    let stats = table.analyze().expect("analyze");
    assert_eq!(stats.row_count, 50);
    assert_eq!(stats.statistics.row_count, 50);
    assert_eq!(stats.statistics.columns.len(), 2);
    let column = &stats.statistics.columns[0];
    let nulls = rows.iter().filter(|row| row[0].is_null()).count();
    assert!((column.null_fraction - nulls as f64 / 50.0).abs() < 1e-12);
    let distinct: std::collections::BTreeSet<String> = rows
        .iter()
        .filter(|row| !row[0].is_null())
        .map(|row| row[0].to_string())
        .collect();
    assert_eq!(column.distinct_count, distinct.len() as u64);
    assert!(column.distinct_is_exact);
    assert_eq!(
        column
            .histogram
            .iter()
            .map(|bucket| bucket.count)
            .sum::<u64>(),
        50 - nulls as u64
    );
    assert_eq!(column.min.as_deref(), Some("0"));
    assert_eq!(column.max.as_deref(), Some("6"));
    assert_eq!(table.statistics(), Some(&stats.statistics));
}

#[test]
fn analyze_statistics_survive_reopen() {
    let dir = TempDir::new("stats");
    {
        let mut table =
            ColumnarTable::create(dir.path(), 1, TableOptions::default()).expect("create");
        table
            .insert(&[vec![int(1)], vec![int(2)], vec![int(2)]])
            .expect("insert");
        table.flush().expect("flush");
        table.analyze().expect("analyze");
    }
    let table = ColumnarTable::open(dir.path()).expect("open");
    let stats = table.statistics().expect("statistics");
    assert_eq!(stats.row_count, 3);
    assert_eq!(stats.columns[0].distinct_count, 2);
}

#[test]
fn bulk_writer_matches_row_inserts() {
    let (_bulk_dir, mut bulk_table) = table(2, 16, Vec::new());
    let (_row_dir, mut row_table) = table(2, 16, Vec::new());
    let rows: Vec<Row> = (0..100)
        .map(|index| vec![int(index), Datum::Text(format!("v{index}"))])
        .collect();
    {
        let mut writer = BulkWriter::new(
            &mut bulk_table,
            TransactionId::from_u32(10),
            CommandId::FIRST,
        );
        writer.append_many(&rows).expect("append");
        let stats = writer.finish().expect("finish");
        assert_eq!(stats.rows_written, 100);
        assert!(stats.parts_written < 100);
    }
    row_table.insert(&rows).expect("insert");
    row_table.flush().expect("flush");
    assert_eq!(
        scan_rows(&bulk_table, ScanRequest::all(2)),
        scan_rows(&row_table, ScanRequest::all(2))
    );
}

#[test]
fn bulk_writer_creates_no_per_row_parts() {
    let (_dir, mut table) = table(1, 10, Vec::new());
    let mut writer = BulkWriter::new(&mut table, TransactionId::from_u32(10), CommandId::FIRST);
    writer
        .append_many(&(0..100).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("append");
    let stats = writer.finish().expect("finish");
    assert_eq!(stats.parts_written, 10);
    assert_eq!(table.part_count(), 10);
}

#[test]
fn background_compaction_merges_parts_and_preserves_rows() {
    let (_dir, mut table) = table(1, 4, Vec::new());
    table
        .insert(&(0..3).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    table
        .insert(&(3..6).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    assert_eq!(table.part_count(), 2);
    let stats = table
        .compact_background(
            TransactionId::FIRST_NORMAL,
            &ClogSnapshot::new(),
            &CompactionOptions {
                min_parts: 2,
                dead_fraction: 1.0,
            },
        )
        .expect("compaction");
    assert_eq!(stats.parts_after, 1);
    assert!(stats.parts_merged >= 1);
    assert_eq!(
        ints(&scan_rows(&table, ScanRequest::all(1))),
        (0..6).collect::<Vec<_>>()
    );
}

#[test]
fn background_compaction_folds_the_row_store() {
    let (_dir, mut table) = table(1, 4, Vec::new());
    table
        .insert(&(0..5).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    assert_eq!(table.row_store_rows(), 5);
    let stats = table
        .compact_background(
            TransactionId::FIRST_NORMAL,
            &ClogSnapshot::new(),
            &CompactionOptions {
                min_parts: 99,
                dead_fraction: 1.0,
            },
        )
        .expect("compaction");
    assert_eq!(table.row_store_rows(), 0);
    assert_eq!(table.part_count(), 1);
    assert_eq!(stats.rows_before, 5);
    assert_eq!(
        ints(&scan_rows(&table, ScanRequest::all(1))),
        (0..5).collect::<Vec<_>>()
    );
}

#[test]
fn background_compaction_reclaims_a_dead_part() {
    let (_dir, mut table) = table(1, 4, Vec::new());
    table
        .insert(&(0..4).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let batches = {
        let mut scan = table.scan(&ScanRequest::all(1)).expect("scan");
        let mut ids = Vec::new();
        while let Some(batch) = scan.next_batch().expect("batch") {
            ids.extend(batch.row_ids);
        }
        ids
    };
    table.delete(&batches).expect("delete");
    let stats = table
        .compact_background(
            TransactionId::FIRST_NORMAL,
            &ClogSnapshot::new(),
            &CompactionOptions {
                min_parts: 2,
                dead_fraction: 0.1,
            },
        )
        .expect("compaction");
    assert_eq!(table.part_count(), 0);
    assert_eq!(stats.parts_removed, 1);
    assert!(stats.rows_removed >= 4);
}

#[test]
fn compaction_threshold_controls_delete_vector_rewrites() {
    let (_dir, mut table) = table(1, 100, Vec::new());
    table
        .insert(&(0..100).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let mut scan = table.scan(&ScanRequest::all(1)).expect("scan");
    let mut ids = Vec::new();
    while let Some(batch) = scan.next_batch().expect("batch") {
        ids.extend(batch.row_ids);
    }
    drop(scan);
    table.delete(&ids[..1]).expect("delete");
    table
        .compact_background(
            TransactionId::FIRST_NORMAL,
            &ClogSnapshot::new(),
            &CompactionOptions {
                min_parts: 99,
                dead_fraction: 0.5,
            },
        )
        .expect("compaction");
    assert_eq!(table.part_stats()[0].deleted_rows, 1);
    table
        .compact_background(
            TransactionId::FIRST_NORMAL,
            &ClogSnapshot::new(),
            &CompactionOptions {
                min_parts: 99,
                dead_fraction: 0.001,
            },
        )
        .expect("compaction");
    assert_eq!(table.part_stats()[0].deleted_rows, 0);
}

#[test]
fn worker_triggers_compaction_and_stops() {
    let (_dir, mut table_impl) = table(1, 4, Vec::new());
    table_impl
        .insert(&[vec![int(1)], vec![int(2)]])
        .expect("insert");
    let table = Arc::new(Mutex::new(table_impl));
    let mut worker = CompactionWorker::start().expect("worker");
    let reply = worker.trigger(Arc::clone(&table)).expect("trigger");
    let result = reply.recv_timeout(Duration::from_secs(10)).expect("reply");
    assert!(result.is_ok());
    assert_eq!(worker.stats().runs, 1);
    worker.stop().expect("stop");
    let table = table.lock().expect("table");
    assert_eq!(ints(&scan_rows(&table, ScanRequest::all(1))), vec![1, 2]);
}

#[test]
fn vacuum_horizon_uses_live_snapshots() {
    let snapshot_a = Snapshot::new(
        TransactionId::from_u32(30),
        TransactionId::from_u32(100),
        vec![TransactionId::from_u32(25)],
        CommandId::FIRST,
    );
    let snapshot_b = Snapshot::new(
        TransactionId::from_u32(40),
        TransactionId::from_u32(100),
        vec![],
        CommandId::FIRST,
    );
    let horizon = ColumnarTable::vacuum_horizon(&[snapshot_a, snapshot_b]);
    assert_eq!(horizon.oldest_xmin(), TransactionId::from_u32(25));
    let fallback = ColumnarTable::vacuum_horizon(&[]);
    assert_eq!(fallback.oldest_xmin(), TransactionId::FIRST_NORMAL);
}

#[test]
fn vacuum_with_computed_horizon_reclaims_only_old_deletes() {
    let (_dir, mut table) = table(1, 64, Vec::new());
    let mut clog = Clog::in_memory();
    let inserter = TransactionId::from_u32(10);
    clog.set_status(inserter, TransactionStatus::InProgress)
        .expect("status");
    table
        .insert_mvcc(inserter, CommandId::FIRST, &[vec![int(1)], vec![int(2)]])
        .expect("insert");
    table.commit(inserter, &mut clog).expect("commit");
    table.flush().expect("flush");
    let snapshot = Snapshot::new(
        TransactionId::FIRST_NORMAL,
        TransactionId::from_u32(100),
        vec![],
        CommandId::from_u32(1),
    );
    let ids = table
        .visible_tids(&snapshot, &clog, TransactionId::INVALID)
        .expect("tids");
    let deleter_old = TransactionId::from_u32(20);
    clog.set_status(deleter_old, TransactionStatus::InProgress)
        .expect("status");
    table
        .delete_mvcc(deleter_old, CommandId::FIRST, &ids[..1])
        .expect("delete");
    table.commit(deleter_old, &mut clog).expect("commit");
    let deleter_new = TransactionId::from_u32(40);
    clog.set_status(deleter_new, TransactionStatus::InProgress)
        .expect("status");
    table
        .delete_mvcc(deleter_new, CommandId::FIRST, &ids[1..])
        .expect("delete");
    table.commit(deleter_new, &mut clog).expect("commit");
    let horizon_snapshot = Snapshot::new(
        TransactionId::from_u32(30),
        TransactionId::from_u32(100),
        vec![],
        CommandId::FIRST,
    );
    let stats = table
        .vacuum_mvcc_from_snapshots(&[horizon_snapshot], &clog)
        .expect("vacuum");
    assert_eq!(stats.rows_removed, 1);
    assert_eq!(table.parts()[0].row_count(), 1);
}

fn text_table(count: usize, target: usize) -> (TempDir, ColumnarTable) {
    let (dir, mut table) = table(1, target, Vec::new());
    table
        .insert(
            &(0..count)
                .map(|index| vec![Datum::Text(format!("v{index:03}"))])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.flush().expect("flush");
    (dir, table)
}

fn prune_count(table: &ColumnarTable, predicate: Predicate) -> (usize, u64) {
    let (rows, stats) = scan_with_stats(table, ScanRequest::all(1).with_predicate(0, predicate));
    (rows.len(), stats.zone_map_pruned_chunks)
}

#[test]
fn text_zone_map_equality_prunes() {
    let (_dir, table) = text_table(64, 8);
    let (rows, pruned) = prune_count(&table, Predicate::Eq(Datum::Text("v000".into())));
    assert_eq!(rows, 1);
    assert!(pruned >= 6, "{pruned}");
}

#[test]
fn text_zone_map_range_prunes() {
    let (_dir, table) = text_table(64, 8);
    let (rows, pruned) = prune_count(&table, Predicate::Lt(Datum::Text("v008".into())));
    assert_eq!(rows, 8);
    assert!(pruned >= 6, "{pruned}");
}

#[test]
fn text_zone_map_upper_range_prunes() {
    let (_dir, table) = text_table(64, 8);
    let (rows, pruned) = prune_count(&table, Predicate::Gt(Datum::Text("v055".into())));
    assert_eq!(rows, 8);
    assert!(pruned >= 6, "{pruned}");
}

#[test]
fn text_zone_map_like_prefix_prunes() {
    let (_dir, table) = text_table(64, 8);
    let (rows, pruned) = prune_count(&table, Predicate::LikePrefix("v03".into()));
    assert_eq!(rows, 10);
    assert!(pruned >= 5, "{pruned}");
}

#[test]
fn text_zone_map_in_prunes() {
    let (_dir, table) = text_table(64, 8);
    let (rows, pruned) = prune_count(
        &table,
        Predicate::In(vec![Datum::Text("v000".into()), Datum::Text("v050".into())]),
    );
    assert_eq!(rows, 2);
    assert!(pruned >= 5, "{pruned}");
}

#[test]
fn text_predicates_match_a_decode_then_filter_reference() {
    let (_dir, table) = text_table(64, 8);
    let all = scan_rows(&table, ScanRequest::all(1));
    let predicates = vec![
        Predicate::Eq(Datum::Text("v010".into())),
        Predicate::Lt(Datum::Text("v020".into())),
        Predicate::Le(Datum::Text("v020".into())),
        Predicate::Gt(Datum::Text("v040".into())),
        Predicate::Ge(Datum::Text("v040".into())),
        Predicate::Between(Datum::Text("v010".into()), Datum::Text("v015".into())),
        Predicate::LikePrefix("v01".into()),
        Predicate::In(vec![Datum::Text("v005".into()), Datum::Text("v063".into())]),
    ];
    for predicate in predicates {
        let pushed = scan_rows(
            &table,
            ScanRequest::all(1).with_predicate(0, predicate.clone()),
        );
        let reference: Vec<Row> = all
            .iter()
            .filter(|row| predicate.matches(&row[0]))
            .cloned()
            .collect();
        assert_eq!(pushed, reference, "{predicate:?}");
    }
}

fn optional_ints(rows: &[Row]) -> Vec<Option<i64>> {
    rows.iter()
        .map(|row| match &row[0] {
            Datum::Null => None,
            Datum::Int8(value) => Some(*value),
            other => panic!("unexpected {other:?}"),
        })
        .collect()
}

fn sort_table() -> (TempDir, ColumnarTable) {
    let (dir, mut table) = table(1, 100, Vec::new());
    table
        .insert(
            &[3, 1, 0, 5, 2]
                .into_iter()
                .map(|value| vec![int(value)])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.insert(&[vec![Datum::Null]]).expect("insert null");
    (dir, table)
}

#[test]
fn sort_desc_places_nulls_last() {
    let (_dir, mut table) = sort_table();
    table.cluster_by(&[SortKey::desc(0)]).expect("cluster");
    assert_eq!(
        optional_ints(&scan_rows(&table, ScanRequest::all(1))),
        vec![Some(5), Some(3), Some(2), Some(1), Some(0), None]
    );
}

#[test]
fn sort_nulls_first() {
    let (_dir, mut table) = sort_table();
    table
        .cluster_by(&[SortKey::asc(0).with_nulls(NullsOrder::First)])
        .expect("cluster");
    assert_eq!(
        optional_ints(&scan_rows(&table, ScanRequest::all(1))),
        vec![None, Some(0), Some(1), Some(2), Some(3), Some(5)]
    );
}

#[test]
fn sort_multi_key_directions() {
    let (_dir, mut table) = table(2, 100, Vec::new());
    table
        .insert(&[
            vec![int(1), int(2)],
            vec![int(1), int(1)],
            vec![int(2), int(0)],
            vec![int(1), int(3)],
        ])
        .expect("insert");
    table
        .cluster_by(&[SortKey::asc(0), SortKey::desc(1)])
        .expect("cluster");
    let rows = scan_rows(&table, ScanRequest::all(2));
    let pairs: Vec<(i64, i64)> = rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (Datum::Int8(left), Datum::Int8(right)) => (*left, *right),
            _ => panic!("unexpected"),
        })
        .collect();
    assert_eq!(pairs, vec![(1, 3), (1, 2), (1, 1), (2, 0)]);
}

fn token_table() -> (TempDir, ColumnarTable) {
    let (dir, mut table) = table(1, 4, Vec::new());
    let texts = [
        "the quick brown fox",
        "the lazy dog",
        "quick brown dog",
        "cat",
        "quick cat",
        "lazy fox",
    ];
    table
        .insert(
            &texts
                .iter()
                .map(|text| vec![Datum::Text((*text).into())])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.flush().expect("flush");
    (dir, table)
}

fn check_token_query(table: &ColumnarTable, query: &TokenQuery) -> Vec<Row> {
    let pushed = scan_rows(
        table,
        ScanRequest::all(1).with_token_query(0, query.clone()),
    );
    let all = scan_rows(table, ScanRequest::all(1));
    let reference: Vec<Row> = all
        .into_iter()
        .filter(|row| match &row[0] {
            Datum::Text(text) => query.matches(text),
            _ => true,
        })
        .collect();
    assert_eq!(pushed, reference, "{query:?}");
    pushed
}

#[test]
fn token_and_query_matches_bruteforce() {
    let (_dir, table) = token_table();
    let rows = check_token_query(
        &table,
        &TokenQuery::and([TokenQuery::token("quick"), TokenQuery::token("brown")]),
    );
    assert_eq!(rows.len(), 2);
}

#[test]
fn token_or_query_matches_bruteforce() {
    let (_dir, table) = token_table();
    let rows = check_token_query(
        &table,
        &TokenQuery::or([TokenQuery::token("cat"), TokenQuery::token("fox")]),
    );
    assert_eq!(rows.len(), 4);
}

#[test]
fn token_not_query_matches_bruteforce() {
    let (_dir, table) = token_table();
    check_token_query(&table, &TokenQuery::negate(TokenQuery::token("dog")));
    check_token_query(
        &table,
        &TokenQuery::and([
            TokenQuery::token("quick"),
            TokenQuery::negate(TokenQuery::token("dog")),
        ]),
    );
}

#[test]
fn token_index_prunes_absent_tokens() {
    let (_dir, table) = token_table();
    let (rows, stats) = scan_with_stats(
        &table,
        ScanRequest::all(1).with_token_query(0, TokenQuery::token("zebra")),
    );
    assert!(rows.is_empty());
    assert!(stats.token_index_pruned_chunks >= 1, "{stats:?}");
}

#[test]
fn token_not_query_prunes_when_every_row_has_the_token() {
    let (_dir, mut table) = table(1, 16, Vec::new());
    table
        .insert(
            &["common a", "common b", "common c", "common d"]
                .iter()
                .map(|text| vec![Datum::Text((*text).into())])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.flush().expect("flush");
    let (rows, stats) = scan_with_stats(
        &table,
        ScanRequest::all(1).with_token_query(0, TokenQuery::negate(TokenQuery::token("common"))),
    );
    assert!(rows.is_empty());
    assert!(stats.token_index_pruned_chunks >= 1, "{stats:?}");
}

#[test]
fn cost_estimates_are_monotonic() {
    let (_dir, mut table) = table(1, 8, Vec::new());
    table
        .insert(
            &(0..64)
                .map(|index| vec![int((index * 37) % 64)])
                .collect::<Vec<_>>(),
        )
        .expect("insert");
    table.flush().expect("flush");
    let (_, before) = scan_with_stats(&table, ScanRequest::all(1).with_zone_filter(narrow_zone));
    table.cluster(&[0]).expect("cluster");
    let (_, after) = scan_with_stats(&table, ScanRequest::all(1).with_zone_filter(narrow_zone));
    assert!(after.estimated_chunks_read < before.estimated_chunks_read);
    assert!(after.estimated_rows_read <= before.estimated_rows_read);
}

#[test]
fn bloom_cost_estimate_drops_for_absent_values() {
    let (_dir, mut table) = table(1, 16, Vec::new());
    table
        .insert(&(0..64).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let (_, baseline) = scan_with_stats(&table, ScanRequest::all(1));
    let (_, bloomed) = scan_with_stats(
        &table,
        ScanRequest::all(1).with_predicate(0, Predicate::Eq(int(10_000))),
    );
    assert!(bloomed.estimated_chunks_read < baseline.estimated_chunks_read);
}

#[test]
fn verify_rejects_inconsistent_zone_map_metadata() {
    let (_dir, mut table) = table(1, 16, Vec::new());
    table
        .insert(&(0..10).map(|value| vec![int(value)]).collect::<Vec<_>>())
        .expect("insert");
    table.flush().expect("flush");
    let part = &table.parts()[0];
    let path = part.path().to_path_buf();
    let blob = part.read_blob().expect("read");
    let mut parsed = part::parse_part_blob(&blob).expect("parse");
    let data = blob[..parsed.data_len].to_vec();
    parsed.footer.row_groups[0].chunks[0].zone_map = ZoneMap {
        min: Some(ZoneValue::Int(99)),
        max: Some(ZoneValue::Int(0)),
    };
    let updated = part::assemble_part(&data, &parsed.footer);
    part::write_part_bytes(&path, &updated).expect("write");
    let reopened = Part::open(part.id(), &path).expect("open");
    assert!(reopened.verify().is_err());
}

#[test]
fn verify_rejects_corrupted_token_metadata() {
    let (_dir, table) = text_table(32, 8);
    let part = &table.parts()[0];
    let path = part.path().to_path_buf();
    let blob = part.read_blob().expect("read");
    let parsed = part::parse_part_blob(&blob).expect("parse");
    let mut data = blob[..parsed.data_len].to_vec();
    let offset = parsed.footer.row_groups[0].chunks[0].data_offset as usize;
    data[offset] ^= 0xff;
    let updated = part::assemble_part(&data, &parsed.footer);
    part::write_part_bytes(&path, &updated).expect("write");
    let reopened = Part::open(part.id(), &path).expect("open");
    assert!(reopened.verify().is_err());
}

#[test]
fn corrupt_sort_metadata_is_detected() {
    let dir = TempDir::new("sortmeta");
    let options = TableOptions {
        sorted_by: vec![SortKey::asc(0)],
        ..TableOptions::default()
    };
    let table = ColumnarTable::create(dir.path(), 1, options).expect("create");
    drop(table);
    let path = dir.path().join("table.meta");
    let mut bytes = std::fs::read(&path).expect("read meta");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&path, bytes).expect("write meta");
    assert!(ColumnarTable::open(dir.path()).is_err());
}
