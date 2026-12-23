//! Index maintenance, index-only projection and reopen-consistency tests.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_columnar::{
    ColumnarTable, IndexOperation, MockIndex, MvccScan, ScanRequest, StableRowId, TableOptions,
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
            "rusty_columnar_idx_{prefix}_{}_{sequence}_{nanos}",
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

fn table(columns: usize, target_rows: usize) -> (TempDir, ColumnarTable) {
    let dir = TempDir::new("table");
    let options = TableOptions {
        target_rows,
        batch_size: 16,
        ..TableOptions::default()
    };
    let table = ColumnarTable::create(dir.path(), columns, options).expect("create table");
    (dir, table)
}

fn int(value: i64) -> Datum {
    Datum::Int8(value)
}

fn snapshot() -> Snapshot {
    Snapshot::new(
        TransactionId::FIRST_NORMAL,
        TransactionId::from_u32(1000),
        vec![],
        CommandId::from_u32(10),
    )
}

fn register(table: &mut ColumnarTable) -> rusty_columnar::MockIndexObserver {
    let mock = MockIndex::new(&[0]);
    let observer = mock.observer();
    table.register_index(Box::new(mock));
    observer
}

fn key_value(key: &[Datum]) -> i64 {
    match key[0] {
        Datum::Int8(value) => value,
        _ => panic!("unexpected key"),
    }
}

#[test]
fn insert_is_pending_until_commit() {
    let (_dir, mut table) = table(1, 100);
    let observer = register(&mut table);
    let mut clog = Clog::in_memory();
    let xid = TransactionId::from_u32(10);
    clog.set_status(xid, TransactionStatus::InProgress)
        .expect("status");
    table
        .insert_mvcc(xid, CommandId::FIRST, &[vec![int(5)], vec![int(7)]])
        .expect("insert");
    assert!(observer.entries().is_empty());
    assert_eq!(observer.pending_len(), 2);
    table.commit(xid, &mut clog).expect("commit");
    assert_eq!(observer.entries().len(), 2);
    assert_eq!(observer.pending_len(), 0);
    assert!(observer.dangling(table.row_id_map()).is_empty());
}

#[test]
fn aborted_insert_rolls_back_the_index() {
    let (_dir, mut table) = table(1, 100);
    let observer = register(&mut table);
    let mut clog = Clog::in_memory();
    let xid = TransactionId::from_u32(10);
    clog.set_status(xid, TransactionStatus::InProgress)
        .expect("status");
    table
        .insert_mvcc(xid, CommandId::FIRST, &[vec![int(5)]])
        .expect("insert");
    table.abort(xid, &mut clog).expect("abort");
    assert!(observer.entries().is_empty());
    assert_eq!(observer.pending_len(), 0);
}

#[test]
fn update_commit_replaces_the_index_entry() {
    let (_dir, mut table) = table(1, 100);
    let observer = register(&mut table);
    let mut clog = Clog::in_memory();
    let inserter = TransactionId::from_u32(10);
    clog.set_status(inserter, TransactionStatus::InProgress)
        .expect("status");
    let ids = table
        .insert_mvcc(inserter, CommandId::FIRST, &[vec![int(5)]])
        .expect("insert");
    table.commit(inserter, &mut clog).expect("commit");
    let old_stable = *observer.entries().keys().next().expect("entry");
    let updater = TransactionId::from_u32(20);
    clog.set_status(updater, TransactionStatus::InProgress)
        .expect("status");
    table
        .update_mvcc(updater, CommandId::FIRST, &[(ids[0], vec![int(20)])])
        .expect("update");
    table.commit(updater, &mut clog).expect("commit");
    let entries = observer.entries();
    assert_eq!(entries.len(), 1);
    assert!(!entries.contains_key(&old_stable));
    assert_eq!(key_value(entries.values().next().expect("entry")), 20);
}

#[test]
fn delete_commit_keeps_the_entry_for_vacuum() {
    let (_dir, mut table) = table(1, 100);
    let observer = register(&mut table);
    let mut clog = Clog::in_memory();
    let inserter = TransactionId::from_u32(10);
    clog.set_status(inserter, TransactionStatus::InProgress)
        .expect("status");
    let ids = table
        .insert_mvcc(inserter, CommandId::FIRST, &[vec![int(5)]])
        .expect("insert");
    table.commit(inserter, &mut clog).expect("commit");
    let deleter = TransactionId::from_u32(20);
    clog.set_status(deleter, TransactionStatus::InProgress)
        .expect("status");
    table
        .delete_mvcc(deleter, CommandId::FIRST, &ids)
        .expect("delete");
    table.commit(deleter, &mut clog).expect("commit");
    assert_eq!(observer.entries().len(), 1);
    assert_eq!(observer.pending_len(), 0);
}

#[test]
fn aborted_delete_keeps_the_index_entry() {
    let (_dir, mut table) = table(1, 100);
    let observer = register(&mut table);
    let mut clog = Clog::in_memory();
    let inserter = TransactionId::from_u32(10);
    clog.set_status(inserter, TransactionStatus::InProgress)
        .expect("status");
    let ids = table
        .insert_mvcc(inserter, CommandId::FIRST, &[vec![int(5)]])
        .expect("insert");
    table.commit(inserter, &mut clog).expect("commit");
    let deleter = TransactionId::from_u32(20);
    clog.set_status(deleter, TransactionStatus::InProgress)
        .expect("status");
    table
        .delete_mvcc(deleter, CommandId::FIRST, &ids)
        .expect("delete");
    table.abort(deleter, &mut clog).expect("abort");
    assert_eq!(observer.entries().len(), 1);
    assert_eq!(
        key_value(observer.entries().values().next().expect("entry")),
        5
    );
}

#[test]
fn part_row_delete_is_indexed() {
    let (_dir, mut table) = table(1, 4);
    let observer = register(&mut table);
    let mut clog = Clog::in_memory();
    let inserter = TransactionId::from_u32(10);
    clog.set_status(inserter, TransactionStatus::InProgress)
        .expect("status");
    table
        .insert_mvcc(inserter, CommandId::FIRST, &[vec![int(1)], vec![int(2)]])
        .expect("insert");
    table.commit(inserter, &mut clog).expect("commit");
    table.flush().expect("flush");
    let ids = table
        .visible_tids(&snapshot(), &clog, TransactionId::INVALID)
        .expect("tids");
    let deleter = TransactionId::from_u32(20);
    clog.set_status(deleter, TransactionStatus::InProgress)
        .expect("status");
    table
        .delete_mvcc(deleter, CommandId::FIRST, &ids[..1])
        .expect("delete");
    table.commit(deleter, &mut clog).expect("commit");
    assert_eq!(observer.entries().len(), 2);
}

#[test]
fn vacuum_removes_dead_index_entries() {
    let (_dir, mut table) = table(1, 4);
    let observer = register(&mut table);
    let mut clog = Clog::in_memory();
    let inserter = TransactionId::from_u32(10);
    clog.set_status(inserter, TransactionStatus::InProgress)
        .expect("status");
    table
        .insert_mvcc(inserter, CommandId::FIRST, &[vec![int(1)], vec![int(2)]])
        .expect("insert");
    table.commit(inserter, &mut clog).expect("commit");
    table.flush().expect("flush");
    let ids = table
        .visible_tids(&snapshot(), &clog, TransactionId::INVALID)
        .expect("tids");
    let deleter = TransactionId::from_u32(20);
    clog.set_status(deleter, TransactionStatus::InProgress)
        .expect("status");
    table
        .delete_mvcc(deleter, CommandId::FIRST, &ids[..1])
        .expect("delete");
    table.commit(deleter, &mut clog).expect("commit");
    assert_eq!(observer.entries().len(), 2);
    table
        .vacuum_mvcc(TransactionId::from_u32(30), &clog)
        .expect("vacuum");
    assert_eq!(observer.entries().len(), 1);
    assert!(observer.dangling(table.row_id_map()).is_empty());
}

#[test]
fn compaction_preserves_stable_ids() {
    let (_dir, mut table) = table(1, 4);
    let observer = register(&mut table);
    let mut clog = Clog::in_memory();
    let first = TransactionId::from_u32(10);
    clog.set_status(first, TransactionStatus::InProgress)
        .expect("status");
    table
        .insert_mvcc(first, CommandId::FIRST, &[vec![int(1)], vec![int(2)]])
        .expect("insert");
    table.commit(first, &mut clog).expect("commit");
    table.flush().expect("flush");
    let second = TransactionId::from_u32(11);
    clog.set_status(second, TransactionStatus::InProgress)
        .expect("status");
    table
        .insert_mvcc(second, CommandId::FIRST, &[vec![int(3)], vec![int(4)]])
        .expect("insert");
    table.commit(second, &mut clog).expect("commit");
    table.flush().expect("flush");
    let before: Vec<StableRowId> = observer.entries().keys().copied().collect();
    table.compact().expect("compact");
    let after: Vec<StableRowId> = observer.entries().keys().copied().collect();
    assert_eq!(before, after);
    assert!(observer.dangling(table.row_id_map()).is_empty());
}

#[test]
fn index_only_projection_reads_only_requested_columns() {
    let (_dir, mut table) = table(2, 100);
    let mut clog = Clog::in_memory();
    let xid = TransactionId::from_u32(10);
    clog.set_status(xid, TransactionStatus::InProgress)
        .expect("status");
    table
        .insert_mvcc(
            xid,
            CommandId::FIRST,
            &[vec![int(1), int(100)], vec![int(2), int(200)]],
        )
        .expect("insert");
    table.commit(xid, &mut clog).expect("commit");
    table.flush().expect("flush");
    let stable = table
        .row_id_map()
        .entries()
        .find(|(_, row)| row.row == 0)
        .map(|(stable, _)| stable)
        .expect("stable");
    let snapshot = snapshot();
    let candidates = [stable];
    let context =
        MvccScan::new(&snapshot, &clog, TransactionId::INVALID).with_candidates(&candidates);
    let mut scan = table
        .scan_mvcc(&ScanRequest::project(&[1]), &context)
        .expect("scan");
    let mut rows = Vec::new();
    while let Some(batch) = scan.next_batch().expect("batch") {
        rows.extend(batch.rows);
    }
    let stats = scan.stats();
    assert_eq!(rows, vec![vec![int(100)]]);
    assert!(!stats.columns_decoded.is_empty());
    assert!(stats.columns_decoded.iter().all(|&column| column == 1));
}

#[test]
fn reopen_rebuilds_a_consistent_index() {
    let dir = TempDir::new("reopen");
    let (stable_before, _observer) = {
        let mut table =
            ColumnarTable::create(dir.path(), 1, TableOptions::default()).expect("create");
        let observer = register(&mut table);
        let mut clog = Clog::in_memory();
        let xid = TransactionId::from_u32(10);
        clog.set_status(xid, TransactionStatus::InProgress)
            .expect("status");
        table
            .insert_mvcc(xid, CommandId::FIRST, &[vec![int(1)], vec![int(2)]])
            .expect("insert");
        table.commit(xid, &mut clog).expect("commit");
        table.flush().expect("flush");
        let stable: Vec<StableRowId> = observer.entries().keys().copied().collect();
        (stable, observer)
    };
    let mut table = ColumnarTable::open(dir.path()).expect("open");
    let observer = register(&mut table);
    table.rebuild_indexes().expect("rebuild");
    let rebuilt: Vec<StableRowId> = observer.entries().keys().copied().collect();
    assert_eq!(rebuilt, stable_before);
    assert!(observer.dangling(table.row_id_map()).is_empty());
}

#[test]
fn event_log_records_the_operation_sequence() {
    let (_dir, mut table) = table(1, 100);
    let observer = register(&mut table);
    let mut clog = Clog::in_memory();
    let xid = TransactionId::from_u32(10);
    clog.set_status(xid, TransactionStatus::InProgress)
        .expect("status");
    let ids = table
        .insert_mvcc(xid, CommandId::FIRST, &[vec![int(5)]])
        .expect("insert");
    table.commit(xid, &mut clog).expect("commit");
    let deleter = TransactionId::from_u32(20);
    clog.set_status(deleter, TransactionStatus::InProgress)
        .expect("status");
    table
        .delete_mvcc(deleter, CommandId::FIRST, &ids)
        .expect("delete");
    table.abort(deleter, &mut clog).expect("abort");
    let operations: Vec<IndexOperation> =
        observer.log().iter().map(|event| event.operation).collect();
    assert_eq!(
        operations,
        vec![
            IndexOperation::Insert,
            IndexOperation::Commit,
            IndexOperation::Delete,
            IndexOperation::Abort,
        ]
    );
}
