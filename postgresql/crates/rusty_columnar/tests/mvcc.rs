//! MVCC visibility, versioning and vacuum tests for the columnar AM.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusty_columnar::{
    ColumnarTable, MvccScan, Row, RowId, ScanRequest, TableAm, TableOptions, part,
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
            "rusty_columnar_mvcc_{prefix}_{}_{sequence}_{nanos}",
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

struct Env {
    dir: TempDir,
    table: ColumnarTable,
    clog: Clog,
    next_xid: u32,
}

impl Env {
    fn new(target_rows: usize) -> Self {
        let dir = TempDir::new("env");
        let table = ColumnarTable::create(
            dir.path(),
            1,
            TableOptions {
                target_rows,
                batch_size: 16,
                ..TableOptions::default()
            },
        )
        .expect("create");
        Self {
            dir,
            table,
            clog: Clog::in_memory(),
            next_xid: 10,
        }
    }

    fn xid(&mut self) -> TransactionId {
        let xid = TransactionId::from_u32(self.next_xid);
        self.next_xid += 1;
        self.clog
            .set_status(xid, TransactionStatus::InProgress)
            .expect("status");
        xid
    }

    fn commit(&mut self, xid: TransactionId) {
        self.table.commit(xid, &mut self.clog).expect("commit");
    }

    fn abort(&mut self, xid: TransactionId) {
        self.table.abort(xid, &mut self.clog).expect("abort");
    }

    fn snapshot(&self, curcid: u32) -> Snapshot {
        Snapshot::new(
            TransactionId::FIRST_NORMAL,
            TransactionId::from_u32(self.next_xid),
            vec![],
            CommandId::from_u32(curcid),
        )
    }

    fn snapshot_at(&self, xmax: u32, xip: &[TransactionId], curcid: u32) -> Snapshot {
        Snapshot::new(
            TransactionId::FIRST_NORMAL,
            TransactionId::from_u32(xmax),
            xip.to_vec(),
            CommandId::from_u32(curcid),
        )
    }

    fn insert(&mut self, xid: TransactionId, cid: u32, value: i64) -> RowId {
        self.table
            .insert_mvcc(xid, CommandId::from_u32(cid), &[vec![Datum::Int8(value)]])
            .expect("insert")[0]
    }

    fn delete(&mut self, xid: TransactionId, cid: u32, id: RowId) -> usize {
        self.table
            .delete_mvcc(xid, CommandId::from_u32(cid), &[id])
            .expect("delete")
    }

    fn scan(&self, request: &ScanRequest, snapshot: &Snapshot, current: TransactionId) -> Vec<Row> {
        let context = MvccScan::new(snapshot, &self.clog, current);
        let mut scan = self.table.scan_mvcc(request, &context).expect("scan");
        let mut rows = Vec::new();
        while let Some(batch) = scan.next_batch().expect("batch") {
            rows.extend(batch.rows);
        }
        rows
    }

    fn all(&self, snapshot: &Snapshot, current: TransactionId) -> Vec<Row> {
        self.scan(&ScanRequest::all(1).with_batch_size(64), snapshot, current)
    }

    fn ids(&self, snapshot: &Snapshot, current: TransactionId) -> Vec<RowId> {
        let context = MvccScan::new(snapshot, &self.clog, current);
        let mut scan = self
            .table
            .scan_mvcc(&ScanRequest::project(&[]), &context)
            .expect("scan");
        let mut ids = Vec::new();
        while let Some(batch) = scan.next_batch().expect("batch") {
            ids.extend(batch.row_ids);
        }
        ids
    }

    fn values(&self, snapshot: &Snapshot, current: TransactionId) -> Vec<i64> {
        self.all(snapshot, current)
            .into_iter()
            .map(|row| match row[0] {
                Datum::Int8(value) => value,
                _ => panic!("unexpected datum"),
            })
            .collect()
    }
}

fn int(value: i64) -> Datum {
    Datum::Int8(value)
}

#[test]
fn inserted_by_self_is_visible_before_the_next_command() {
    let mut env = Env::new(64);
    let xid = env.xid();
    env.insert(xid, 0, 1);
    let snapshot = env.snapshot(1);
    assert_eq!(env.values(&snapshot, xid), vec![1]);
}

#[test]
fn inserted_by_self_is_not_visible_to_the_same_command() {
    let mut env = Env::new(64);
    let xid = env.xid();
    env.insert(xid, 2, 1);
    let snapshot = env.snapshot(2);
    assert!(env.values(&snapshot, xid).is_empty());
}

#[test]
fn deleted_by_self_obeys_the_command_boundary() {
    let mut env = Env::new(64);
    let inserter = env.xid();
    let id = env.insert(inserter, 0, 7);
    env.commit(inserter);
    let deleter = env.xid();
    env.delete(deleter, 2, id);
    assert_eq!(env.values(&env.snapshot(2), deleter), vec![7]);
    assert!(env.values(&env.snapshot(3), deleter).is_empty());
}

#[test]
fn committed_insert_and_delete_are_visible_and_invisible() {
    let mut env = Env::new(64);
    let inserter = env.xid();
    let id = env.insert(inserter, 0, 5);
    env.commit(inserter);
    let snapshot = env.snapshot(1);
    assert_eq!(env.values(&snapshot, TransactionId::INVALID), vec![5]);
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    env.commit(deleter);
    let snapshot = env.snapshot(1);
    assert!(env.values(&snapshot, TransactionId::INVALID).is_empty());
}

#[test]
fn aborted_insert_is_invisible() {
    let mut env = Env::new(64);
    let xid = env.xid();
    env.insert(xid, 0, 9);
    env.abort(xid);
    let snapshot = env.snapshot(1);
    assert!(env.values(&snapshot, TransactionId::INVALID).is_empty());
}

#[test]
fn aborted_delete_keeps_the_row_visible() {
    let mut env = Env::new(64);
    let inserter = env.xid();
    let id = env.insert(inserter, 0, 9);
    env.commit(inserter);
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    env.abort(deleter);
    let snapshot = env.snapshot(1);
    assert_eq!(env.values(&snapshot, TransactionId::INVALID), vec![9]);
}

#[test]
fn in_progress_insert_is_invisible() {
    let mut env = Env::new(64);
    let xid = env.xid();
    env.insert(xid, 0, 3);
    let snapshot = env.snapshot_at(env.next_xid, &[xid], 1);
    assert!(env.values(&snapshot, TransactionId::INVALID).is_empty());
}

#[test]
fn in_progress_delete_keeps_the_row_visible() {
    let mut env = Env::new(64);
    let inserter = env.xid();
    let id = env.insert(inserter, 0, 3);
    env.commit(inserter);
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    let snapshot = env.snapshot_at(env.next_xid, &[deleter], 1);
    assert_eq!(env.values(&snapshot, TransactionId::INVALID), vec![3]);
}

#[test]
fn frozen_row_is_visible_to_every_snapshot() {
    let (_dir, mut table) = {
        let dir = TempDir::new("frozen");
        let table = ColumnarTable::create(dir.path(), 1, TableOptions::default()).expect("create");
        (dir, table)
    };
    table.insert(&[vec![int(11)]]).expect("insert");
    let clog = Clog::in_memory();
    let snapshot = Snapshot::new(
        TransactionId::from_u32(100),
        TransactionId::from_u32(200),
        vec![],
        CommandId::FIRST,
    );
    let context = MvccScan::new(&snapshot, &clog, TransactionId::INVALID);
    let mut scan = table
        .scan_mvcc(&ScanRequest::all(1), &context)
        .expect("scan");
    let batch = scan.next_batch().expect("batch").expect("row");
    assert_eq!(batch.rows, vec![vec![int(11)]]);
}

#[test]
fn concurrent_snapshots_see_old_and_new_versions() {
    let mut env = Env::new(64);
    let inserter = env.xid();
    env.insert(inserter, 0, 100);
    env.commit(inserter);
    env.table.flush().expect("flush");

    let old_snapshot = env.snapshot_at(env.next_xid, &[], 1);
    let old_id = env.ids(&old_snapshot, TransactionId::INVALID)[0];

    let updater = env.xid();
    env.table
        .update_mvcc(updater, CommandId::from_u32(1), &[(old_id, vec![int(200)])])
        .expect("update");
    env.commit(updater);

    assert_eq!(env.values(&old_snapshot, TransactionId::INVALID), vec![100]);
    let new_snapshot = env.snapshot(1);
    assert_eq!(env.values(&new_snapshot, TransactionId::INVALID), vec![200]);
}

#[test]
fn rollback_of_insert_leaves_no_visible_change() {
    let mut env = Env::new(64);
    let xid = env.xid();
    env.insert(xid, 0, 77);
    env.abort(xid);
    assert!(
        env.values(&env.snapshot(1), TransactionId::INVALID)
            .is_empty()
    );
}

#[test]
fn rollback_of_delete_keeps_the_row() {
    let mut env = Env::new(64);
    let inserter = env.xid();
    let id = env.insert(inserter, 0, 77);
    env.commit(inserter);
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    env.abort(deleter);
    assert_eq!(
        env.values(&env.snapshot(1), TransactionId::INVALID),
        vec![77]
    );
}

#[test]
fn delete_and_reinsert_same_key_leaves_one_visible_row() {
    let mut env = Env::new(64);
    let first = env.xid();
    let id = env.insert(first, 0, 1);
    env.commit(first);
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    env.commit(deleter);
    let second = env.xid();
    env.insert(second, 0, 1);
    env.commit(second);
    let snapshot = env.snapshot(1);
    assert_eq!(env.values(&snapshot, TransactionId::INVALID), vec![1]);
    assert_eq!(env.ids(&snapshot, TransactionId::INVALID).len(), 1);
}

#[test]
fn update_marks_the_old_version_and_inserts_a_new_one() {
    let mut env = Env::new(64);
    let xid = env.xid();
    let id = env.insert(xid, 0, 10);
    env.commit(xid);
    let old_snapshot = env.snapshot(1);
    let updater = env.xid();
    env.table
        .update_mvcc(updater, CommandId::from_u32(0), &[(id, vec![int(20)])])
        .expect("update");
    env.commit(updater);
    assert_eq!(env.values(&old_snapshot, TransactionId::INVALID), vec![10]);
    assert_eq!(
        env.values(&env.snapshot(1), TransactionId::INVALID),
        vec![20]
    );
}

#[test]
fn uncommitted_insert_is_invisible_to_another_snapshot() {
    let mut env = Env::new(64);
    let writer = env.xid();
    env.insert(writer, 0, 1);
    let snapshot = env.snapshot(1);
    assert!(env.values(&snapshot, TransactionId::INVALID).is_empty());
    env.commit(writer);
    let snapshot = env.snapshot(1);
    assert_eq!(env.values(&snapshot, TransactionId::INVALID), vec![1]);
}

#[test]
fn uncommitted_delete_is_invisible_to_another_snapshot() {
    let mut env = Env::new(64);
    let inserter = env.xid();
    let id = env.insert(inserter, 0, 1);
    env.commit(inserter);
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    let snapshot = env.snapshot(1);
    assert_eq!(env.values(&snapshot, TransactionId::INVALID), vec![1]);
    env.commit(deleter);
    let snapshot = env.snapshot(1);
    assert!(env.values(&snapshot, TransactionId::INVALID).is_empty());
}

#[test]
fn delete_vector_records_xmax() {
    let mut env = Env::new(64);
    let inserter = env.xid();
    env.insert(inserter, 0, 1);
    env.commit(inserter);
    env.table.flush().expect("flush");
    let snapshot = env.snapshot(1);
    let id = env.ids(&snapshot, TransactionId::INVALID)[0];
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    let footer = env.table.parts()[0].footer();
    assert_eq!(
        footer.delete_vector.xmax(id.row as usize),
        Some(deleter.as_u32())
    );
    assert_eq!(footer.delete_vector.count_ones(), 1);
}

#[test]
fn vacuum_reclaims_committed_deleted_rows() {
    let mut env = Env::new(4);
    let inserter = env.xid();
    for value in 0..4 {
        env.insert(inserter, 0, value);
    }
    env.commit(inserter);
    env.table.flush().expect("flush");
    let snapshot = env.snapshot(1);
    let ids = env.ids(&snapshot, TransactionId::INVALID);
    let deleter = env.xid();
    env.delete(deleter, 0, ids[0]);
    env.commit(deleter);
    let horizon = TransactionId::from_u32(env.next_xid);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert!(stats.rows_removed >= 1);
    assert!(stats.delete_entries_removed >= 1);
    assert_eq!(
        env.values(&env.snapshot(1), TransactionId::INVALID).len(),
        3
    );
}

#[test]
fn vacuum_removes_fully_dead_row_groups() {
    let mut env = Env::new(2);
    let inserter = env.xid();
    for value in 0..4 {
        env.insert(inserter, 0, value);
    }
    env.commit(inserter);
    env.table.flush().expect("flush");
    assert_eq!(env.table.parts()[0].footer().row_groups.len(), 2);
    let snapshot = env.snapshot(1);
    let ids = env.ids(&snapshot, TransactionId::INVALID);
    let deleter = env.xid();
    for id in &ids {
        env.delete(deleter, 0, *id);
    }
    env.commit(deleter);
    let horizon = TransactionId::from_u32(env.next_xid);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert_eq!(stats.row_groups_before, 2);
    assert_eq!(stats.row_groups_after, 0);
    assert_eq!(stats.rows_removed, 4);
    assert_eq!(stats.delete_entries_removed, 4);
    assert_eq!(env.table.part_count(), 0);
    assert!(
        env.values(&env.snapshot(1), TransactionId::INVALID)
            .is_empty()
    );
}

#[test]
fn vacuum_keeps_in_progress_deletes() {
    let mut env = Env::new(4);
    let inserter = env.xid();
    for value in 0..4 {
        env.insert(inserter, 0, value);
    }
    env.commit(inserter);
    env.table.flush().expect("flush");
    let snapshot = env.snapshot(1);
    let ids = env.ids(&snapshot, TransactionId::INVALID);
    let deleter = env.xid();
    env.delete(deleter, 0, ids[0]);
    let horizon = TransactionId::from_u32(env.next_xid);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert_eq!(stats.rows_removed, 0);
    assert_eq!(
        env.values(&env.snapshot(1), TransactionId::INVALID).len(),
        4
    );
}

#[test]
fn vacuum_reclaims_aborted_inserts() {
    let mut env = Env::new(4);
    let aborted = env.xid();
    env.insert(aborted, 0, 42);
    env.abort(aborted);
    let horizon = TransactionId::from_u32(env.next_xid);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert!(stats.rows_removed >= 1);
    assert!(
        env.values(&env.snapshot(1), TransactionId::INVALID)
            .is_empty()
    );
}

#[test]
fn vacuum_clears_aborted_xmax() {
    let mut env = Env::new(4);
    let inserter = env.xid();
    env.insert(inserter, 0, 1);
    env.commit(inserter);
    env.table.flush().expect("flush");
    let snapshot = env.snapshot(1);
    let id = env.ids(&snapshot, TransactionId::INVALID)[0];
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    env.abort(deleter);
    let horizon = TransactionId::from_u32(env.next_xid);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert!(stats.xmax_cleared >= 1);
    assert_eq!(
        env.values(&env.snapshot(1), TransactionId::INVALID),
        vec![1]
    );
}

#[test]
fn vacuum_freezes_old_committed_rows() {
    let mut env = Env::new(4);
    let inserter = env.xid();
    env.insert(inserter, 0, 1);
    env.commit(inserter);
    env.table.flush().expect("flush");
    let horizon = TransactionId::from_u32(env.next_xid);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert!(stats.rows_frozen >= 1);
    assert_eq!(
        env.table.parts()[0].footer().vacuum_horizon,
        horizon.as_u32()
    );
    assert_eq!(
        env.values(&env.snapshot(1), TransactionId::INVALID),
        vec![1]
    );
}

#[test]
fn vacuum_at_the_horizon_keeps_a_committed_delete() {
    let mut env = Env::new(4);
    let inserter = env.xid();
    env.insert(inserter, 0, 1);
    env.commit(inserter);
    env.table.flush().expect("flush");
    let id = env.ids(&env.snapshot(1), TransactionId::INVALID)[0];
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    env.commit(deleter);
    // A snapshot taken while the deleter was running still sees the row and
    // sits exactly at the horizon.
    let old_snapshot = env.snapshot_at(env.next_xid, &[deleter], 1);
    assert_eq!(env.values(&old_snapshot, TransactionId::INVALID), vec![1]);
    let stats = env
        .table
        .vacuum_mvcc(deleter, &env.clog)
        .expect("vacuum at horizon");
    assert_eq!(
        stats.rows_removed, 0,
        "deleter={deleter} horizon={deleter} stats={stats:?}"
    );
    assert_eq!(env.values(&old_snapshot, TransactionId::INVALID), vec![1]);
    // One past the deleter proves no snapshot can need the version.
    let horizon = TransactionId::from_u32(deleter.as_u32() + 1);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert!(stats.rows_removed >= 1);
}

#[test]
fn vacuum_at_the_horizon_does_not_freeze() {
    let mut env = Env::new(4);
    let inserter = env.xid();
    env.insert(inserter, 0, 1);
    env.commit(inserter);
    env.table.flush().expect("flush");
    // A snapshot taken while the inserter was running keeps it at the horizon,
    // so its rows must stay unfrozen.
    let stats = env
        .table
        .vacuum_mvcc(inserter, &env.clog)
        .expect("vacuum at horizon");
    assert_eq!(stats.rows_frozen, 0);
    let horizon = TransactionId::from_u32(inserter.as_u32() + 1);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert!(stats.rows_frozen >= 1);
}

#[test]
fn vacuum_reclaims_deleted_row_store_versions() {
    let mut env = Env::new(4);
    let inserter = env.xid();
    let id = env.insert(inserter, 0, 1);
    env.commit(inserter);
    let deleter = env.xid();
    env.delete(deleter, 0, id);
    env.commit(deleter);
    let horizon = TransactionId::from_u32(deleter.as_u32() + 1);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert!(stats.rows_removed >= 1);
    assert_eq!(env.table.row_store_rows(), 0);
    assert_eq!(env.table.row_id_map().len(), 0);
}

#[test]
fn vacuum_freezes_old_row_store_versions() {
    let mut env = Env::new(4);
    let inserter = env.xid();
    env.insert(inserter, 0, 1);
    env.commit(inserter);
    let horizon = TransactionId::from_u32(inserter.as_u32() + 1);
    let stats = env.table.vacuum_mvcc(horizon, &env.clog).expect("vacuum");
    assert!(stats.rows_frozen >= 1);
    assert_eq!(env.table.row_store_rows(), 1);
    assert_eq!(
        env.values(&env.snapshot(1), TransactionId::INVALID),
        vec![1]
    );
}

#[test]
fn metadata_overhead_is_measured() {
    let mut env = Env::new(1000);
    let inserter = env.xid();
    for value in 0..200 {
        env.insert(inserter, 0, value);
    }
    env.commit(inserter);
    env.table.flush().expect("flush");
    let stats = &env.table.part_stats()[0];
    assert_eq!(stats.mvcc_raw_bytes, 24 * 200);
    assert!(stats.mvcc_encoded_bytes > 0);
    assert!(stats.mvcc_stored_bytes > 0);
    assert!(stats.metadata_overhead() > 0.0);
    eprintln!(
        "mvcc metadata: raw={} encoded={} stored={} overhead={:.3} bytes_per_row={:.2}",
        stats.mvcc_raw_bytes,
        stats.mvcc_encoded_bytes,
        stats.mvcc_stored_bytes,
        stats.metadata_overhead(),
        stats.metadata_bytes_per_row()
    );
}

#[test]
fn corrupt_mvcc_metadata_is_detected() {
    let dir = TempDir::new("corrupt_mvcc");
    let mut table = ColumnarTable::create(dir.path(), 1, TableOptions::default()).expect("create");
    table.insert(&[vec![int(1)], vec![int(2)]]).expect("insert");
    table.flush().expect("flush");
    let part = &table.parts()[0];
    let path = part.path().to_path_buf();
    let offset = part.footer().row_groups[0]
        .mvcc
        .as_ref()
        .expect("mvcc")
        .xmin
        .data_offset as usize;
    let mut blob = part.read_blob().expect("read");
    blob[offset] ^= 0xff;
    part::write_part_bytes(&path, &blob).expect("write");
    drop(table);
    assert!(ColumnarTable::open(dir.path()).is_err());
}

#[test]
fn visible_tids_matches_a_full_scan() {
    let mut env = Env::new(64);
    let xid = env.xid();
    for value in 0..5 {
        env.insert(xid, 0, value);
    }
    env.commit(xid);
    let snapshot = env.snapshot(1);
    let tids = env
        .table
        .visible_tids(&snapshot, &env.clog, TransactionId::INVALID)
        .expect("tids");
    assert_eq!(tids.len(), 5);
    assert_eq!(tids, env.ids(&snapshot, TransactionId::INVALID));
}

#[test]
fn metadata_survives_flush_and_reopen() {
    let mut env = Env::new(4);
    let inserter = env.xid();
    env.insert(inserter, 0, 1);
    env.commit(inserter);
    env.table.flush().expect("flush");
    let snapshot = env.snapshot(1);
    let table = ColumnarTable::open(env.dir.path()).expect("open");
    let context = MvccScan::new(&snapshot, &env.clog, TransactionId::INVALID);
    let mut scan = table
        .scan_mvcc(&ScanRequest::all(1), &context)
        .expect("scan");
    let mut rows = Vec::new();
    while let Some(batch) = scan.next_batch().expect("batch") {
        rows.extend(batch.rows);
    }
    assert_eq!(rows, vec![vec![int(1)]]);
}
