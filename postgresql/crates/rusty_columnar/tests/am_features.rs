//! Compaction, clustering, Bloom pruning, statistics and bulk-writer tests.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusty_columnar::{
    BulkWriter, ClogSnapshot, ColumnarTable, CompactionOptions, CompactionWorker, Predicate, Row,
    ScanRequest, ScanStats, TableAm, TableOptions, ZoneMap, ZoneValue,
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
        sorted_by,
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
        sorted_by: vec![0],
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
    assert_eq!(table.options().sorted_by, vec![0]);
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
    assert_eq!(table.options().sorted_by, vec![0]);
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
