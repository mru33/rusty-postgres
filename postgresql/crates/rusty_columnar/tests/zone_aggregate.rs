//! Zone-map pruning and vectorized aggregate kernel tests.
//!
//! These tests prove that selective predicates skip whole chunks in both the
//! legacy [`TableAm::scan`] path and the MVCC scan/aggregate path, and that the
//! chunk aggregate kernel matches a row-by-row reference.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_columnar::aggregate::Aggregate;
use rusty_columnar::{
    ChunkAggregate, ColumnarTable, MvccScan, Predicate, ScanRequest, ScanStats, TableAm,
    TableOptions, ZoneValue,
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
            "rusty_columnar_zoneagg_{prefix}_{}_{sequence}_{nanos}",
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

fn int(value: i64) -> Datum {
    Datum::Int8(value)
}

fn ascending_table(rows: usize, target_rows: usize) -> (TempDir, ColumnarTable) {
    let dir = TempDir::new("prune");
    let mut table = ColumnarTable::create(
        dir.path(),
        1,
        TableOptions {
            target_rows,
            batch_size: 16,
            ..TableOptions::default()
        },
    )
    .expect("create");
    let data: Vec<Vec<Datum>> = (0..rows as i64).map(|value| vec![int(value)]).collect();
    table.insert(&data).expect("insert");
    table.flush().expect("flush");
    (dir, table)
}

fn scan_stats(table: &ColumnarTable, request: ScanRequest) -> (usize, ScanStats) {
    let mut scan = table.scan(&request).expect("scan");
    let mut rows = 0usize;
    while let Some(batch) = scan.next_batch().expect("batch") {
        rows += batch.rows.len();
    }
    (rows, scan.stats().clone())
}

#[test]
fn int_equality_predicate_prunes_every_other_chunk() {
    let (_dir, table) = ascending_table(128, 8);
    assert_eq!(table.parts()[0].footer().row_groups.len(), 16);

    let (rows, stats) = scan_stats(
        &table,
        ScanRequest::all(1).with_predicate(0, Predicate::Eq(int(64))),
    );
    assert_eq!(rows, 1);
    assert_eq!(stats.row_groups_scanned, 16);
    assert_eq!(stats.row_groups_pruned, 15);
    assert_eq!(stats.zone_map_pruned_chunks, 15);
    assert_eq!(stats.chunks_decoded, 1);
    assert_eq!(stats.estimated_chunks_read, 1);
    assert_eq!(stats.estimated_rows_read, 8);
}

#[test]
fn int_range_predicate_prunes_chunks() {
    let (_dir, table) = ascending_table(128, 8);

    let (rows, stats) = scan_stats(
        &table,
        ScanRequest::all(1).with_predicate(0, Predicate::Gt(int(120))),
    );
    assert_eq!(rows, 7);
    assert_eq!(stats.zone_map_pruned_chunks, 15);
    assert_eq!(stats.chunks_decoded, 1);

    let (rows, stats) = scan_stats(
        &table,
        ScanRequest::all(1).with_predicate(0, Predicate::Between(int(20), int(99))),
    );
    assert_eq!(rows, 80);
    assert_eq!(stats.zone_map_pruned_chunks, 5);
    assert_eq!(stats.chunks_decoded, 11);
    assert_eq!(stats.estimated_chunks_read, 11);
}

#[test]
fn non_selective_predicate_prunes_nothing() {
    let (_dir, table) = ascending_table(128, 8);

    let (rows, stats) = scan_stats(
        &table,
        ScanRequest::all(1).with_predicate(0, Predicate::Ge(int(0))),
    );
    assert_eq!(rows, 128);
    assert_eq!(stats.zone_map_pruned_chunks, 0);
    assert_eq!(stats.row_groups_pruned, 0);
    assert_eq!(stats.chunks_decoded, 16);
    assert_eq!(stats.estimated_chunks_read, 16);
}

#[test]
fn explicit_zone_filter_reports_pruned_chunks() {
    let (_dir, table) = ascending_table(12, 4);
    let request = ScanRequest::all(1).with_zone_filter(|column, zone| {
        if column != 0 {
            return true;
        }
        match (&zone.min, &zone.max) {
            (Some(ZoneValue::Int(min)), Some(ZoneValue::Int(max))) => *max >= 5 && *min <= 10,
            _ => true,
        }
    });
    let (rows, stats) = scan_stats(&table, request);
    assert_eq!(rows, 8);
    assert_eq!(stats.row_groups_pruned, 1);
    assert_eq!(stats.zone_map_pruned_chunks, 1);
    assert_eq!(stats.chunks_decoded, 2);
}

struct CommittedEnv {
    _dir: TempDir,
    table: ColumnarTable,
    clog: Clog,
}

fn committed_rows(rows: Vec<Datum>, target_rows: usize, flush: bool) -> CommittedEnv {
    let dir = TempDir::new("aggmvcc");
    let mut table = ColumnarTable::create(
        dir.path(),
        1,
        TableOptions {
            target_rows,
            batch_size: 32,
            ..TableOptions::default()
        },
    )
    .expect("create");
    let mut clog = Clog::in_memory();
    let xid = TransactionId::from_u32(10);
    clog.set_status(xid, TransactionStatus::InProgress)
        .expect("status");
    let data: Vec<Vec<Datum>> = rows.into_iter().map(|value| vec![value]).collect();
    table
        .insert_mvcc(xid, CommandId::FIRST, &data)
        .expect("insert");
    table.commit(xid, &mut clog).expect("commit");
    if flush {
        table.flush().expect("flush");
    }
    CommittedEnv {
        _dir: dir,
        table,
        clog,
    }
}

fn snapshot() -> Snapshot {
    Snapshot::new(
        TransactionId::FIRST_NORMAL,
        TransactionId::from_u32(1_000),
        vec![],
        CommandId::FIRST,
    )
}

fn aggregate(
    env: &CommittedEnv,
    op: Aggregate,
    filter: Option<&Predicate>,
) -> rusty_columnar::AggregateScanResult {
    let snapshot = snapshot();
    let context = MvccScan::new(&snapshot, &env.clog, TransactionId::INVALID);
    env.table
        .aggregate_column_mvcc(0, op, filter, &context)
        .expect("aggregate")
}

#[test]
fn mvcc_scan_predicate_prunes_chunks() {
    let values: Vec<Datum> = (0..128).map(int).collect();
    let env = committed_rows(values, 8, true);
    let snapshot = snapshot();
    let context = MvccScan::new(&snapshot, &env.clog, TransactionId::INVALID);
    let request = ScanRequest::all(1).with_predicate(0, Predicate::Eq(int(64)));
    let mut scan = env.table.scan_mvcc(&request, &context).expect("scan");
    let mut rows = 0;
    while let Some(batch) = scan.next_batch().expect("batch") {
        rows += batch.rows.len();
    }
    let stats = scan.stats();
    assert_eq!(rows, 1);
    assert_eq!(stats.zone_map_pruned_chunks, 15);
    assert_eq!(stats.chunks_decoded, 1);
}

#[test]
fn mvcc_aggregate_matches_reference_and_prunes() {
    let values: Vec<Datum> = (0..128).map(int).collect();
    let env = committed_rows(values.clone(), 8, true);

    let count = aggregate(&env, Aggregate::Count, None);
    assert_eq!(count.value, ChunkAggregate::Count(128));
    assert_eq!(count.stats.chunks_decoded, 16);
    assert_eq!(count.stats.zone_map_pruned_chunks, 0);

    let sum = aggregate(&env, Aggregate::Sum, None);
    assert_eq!(sum.value, ChunkAggregate::Integer(8_128));
    let min = aggregate(&env, Aggregate::Min, None);
    assert_eq!(min.value, ChunkAggregate::Integer(0));
    let max = aggregate(&env, Aggregate::Max, None);
    assert_eq!(max.value, ChunkAggregate::Integer(127));

    let eq = Predicate::Eq(int(64));
    let filtered = aggregate(&env, Aggregate::Sum, Some(&eq));
    assert_eq!(filtered.value, ChunkAggregate::Integer(64));
    assert_eq!(filtered.stats.zone_map_pruned_chunks, 15);
    assert_eq!(filtered.stats.chunks_decoded, 1);

    let count = aggregate(&env, Aggregate::Count, Some(&eq));
    assert_eq!(count.value, ChunkAggregate::Count(1));

    let range = Predicate::Gt(int(120));
    let filtered = aggregate(&env, Aggregate::Sum, Some(&range));
    assert_eq!(filtered.value, ChunkAggregate::Integer(868));
    assert_eq!(filtered.stats.zone_map_pruned_chunks, 15);
    assert_eq!(filtered.stats.chunks_decoded, 1);
}

#[test]
fn mvcc_aggregate_handles_nulls() {
    let values = vec![
        int(10),
        Datum::Null,
        int(20),
        Datum::Null,
        int(30),
        Datum::Null,
    ];
    let env = committed_rows(values, 2, true);

    assert_eq!(
        aggregate(&env, Aggregate::Count, None).value,
        ChunkAggregate::Count(3)
    );
    assert_eq!(
        aggregate(&env, Aggregate::Sum, None).value,
        ChunkAggregate::Integer(60)
    );
    assert_eq!(
        aggregate(&env, Aggregate::Min, None).value,
        ChunkAggregate::Integer(10)
    );
    assert_eq!(
        aggregate(&env, Aggregate::Max, None).value,
        ChunkAggregate::Integer(30)
    );
}

#[test]
fn mvcc_aggregate_handles_floats() {
    let values = vec![Datum::Float8(1.5), Datum::Float8(-2.25), Datum::Float8(4.0)];
    let env = committed_rows(values, 2, true);
    let sum = aggregate(&env, Aggregate::Sum, None).value;
    let ChunkAggregate::Float(total) = sum else {
        panic!("expected float sum");
    };
    assert!((total - 3.25).abs() < 1e-12);
    assert_eq!(
        aggregate(&env, Aggregate::Min, None).value,
        ChunkAggregate::Float(-2.25)
    );
    assert_eq!(
        aggregate(&env, Aggregate::Max, None).value,
        ChunkAggregate::Float(4.0)
    );
    assert_eq!(
        aggregate(&env, Aggregate::Count, None).value,
        ChunkAggregate::Count(3)
    );
}

#[test]
fn mvcc_aggregate_includes_unflushed_rows() {
    let values: Vec<Datum> = (0..5).map(int).collect();
    let env = committed_rows(values, 8, false);
    let result = aggregate(&env, Aggregate::Sum, None);
    assert_eq!(result.value, ChunkAggregate::Integer(10));
    assert_eq!(result.stats.row_groups_scanned, 0);
    assert_eq!(result.stats.chunks_decoded, 0);
}

#[test]
fn mvcc_aggregate_excludes_deleted_rows() {
    let values: Vec<Datum> = (0..64).map(int).collect();
    let mut env = committed_rows(values, 8, true);

    let ids = env
        .table
        .visible_tids(&snapshot(), &env.clog, TransactionId::INVALID)
        .expect("tids");
    assert_eq!(ids.len(), 64);

    let deleter = TransactionId::from_u32(11);
    env.clog
        .set_status(deleter, TransactionStatus::InProgress)
        .expect("status");
    env.table
        .delete_mvcc(deleter, CommandId::FIRST, &ids[..10])
        .expect("delete");
    env.table.commit(deleter, &mut env.clog).expect("commit");

    let result = aggregate(&env, Aggregate::Count, None);
    assert_eq!(result.value, ChunkAggregate::Count(54));
    assert!(result.stats.rows_filtered >= 10, "{:?}", result.stats);
    let sum = aggregate(&env, Aggregate::Sum, None);
    assert_eq!(sum.value, ChunkAggregate::Integer(1_971));

    let snapshot = snapshot();
    let context = MvccScan::new(&snapshot, &env.clog, TransactionId::INVALID);
    let mut scan = env
        .table
        .scan_mvcc(&ScanRequest::all(1), &context)
        .expect("scan");
    let mut remaining = 0;
    while let Some(batch) = scan.next_batch().expect("batch") {
        remaining += batch.rows.len();
    }
    assert_eq!(remaining, 54);
}
