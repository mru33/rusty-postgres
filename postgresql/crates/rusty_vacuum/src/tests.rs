//! End-to-end tests of the vacuum driver, freezing, index vacuum, analyze,
//! autovacuum and bloat estimation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rusty_heap::{
    FreeSpaceMap, HeapTable, PageStore, Tid, fork_path, heap::FSM_FORK_SUFFIX, page::redirect_item,
};
use rusty_index::{BTreeIndex, GinIndex, HashIndex, IndexError, IndexKind};
use rusty_mvcc::{Clog, CommandId, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus};
use rusty_storage::{PAGE_SIZE, Page, RelationFile};
use rusty_types::Datum;

use crate::autovacuum::{
    AutoVacuum, AutoVacuumAction, AutoVacuumConfig, AutoVacuumQueue, AutoVacuumTask, TableActivity,
};
use crate::bloat::estimate_bloat;
use crate::change_log::{Change, MemoryChangeSource};
use crate::driver::{VacuumDriver, VacuumOptions, VacuumOutcome, VacuumParams};
use crate::error::VacuumError;
use crate::index_vacuum::{IndexVacuum, index_tid, vacuum_indexes};
use crate::rewrite::{
    IndexRebuildSpec, OnlineRewrite, SHADOW_SUFFIX, SWAP_STEPS, SwapRecovery, full_vacuum,
    rebuild_indexes, recover_online_rewrite, recover_relation_swap, rewrite_table,
    swap_files_with_crash, truncate_toast, visible_rows,
};
use crate::test_support::TempDir;
use crate::wraparound::{WraparoundConfig, WraparoundGuard};

fn xid(raw: u32) -> TransactionId {
    TransactionId::from_u32(raw)
}

fn cid(raw: u32) -> CommandId {
    CommandId::from_u32(raw)
}

fn snapshot(xmin: u32, xmax: u32, xip: &[u32], curcid: u32) -> Snapshot {
    Snapshot::new(
        xid(xmin),
        xid(xmax),
        xip.iter().copied().map(xid).collect(),
        cid(curcid),
    )
}

fn visible_snapshot() -> Snapshot {
    snapshot(1, 100_000, &[], 100)
}

fn insert(table: &mut HeapTable, clog: &mut Clog, xmin: u32, values: &[Datum]) -> Tid {
    let tid = table
        .insert(HeapTupleHeader::new(xid(xmin), cid(0)), values)
        .unwrap();
    clog.set_status(xid(xmin), TransactionStatus::Committed)
        .unwrap();
    tid
}

fn vacuum(
    path: &Path,
    snap: &Snapshot,
    clog: &Clog,
    oldest: u32,
    options: VacuumOptions,
) -> VacuumOutcome {
    VacuumDriver::new(path, options)
        .vacuum(&VacuumParams::new(
            snap,
            clog,
            TransactionId::INVALID,
            xid(oldest),
        ))
        .unwrap()
}

fn task(table_id: u32) -> AutoVacuumTask {
    AutoVacuumTask {
        table_id,
        actions: vec![AutoVacuumAction::Vacuum],
        activity: TableActivity::new(table_id, xid(10)),
        cost_delay: Duration::ZERO,
    }
}

#[test]
fn vacuum_reclaims_dead_tuple_space() {
    let dir = TempDir::new("reclaim");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(usize::MAX);
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    let dead = insert(&mut table, &mut clog, 11, &[Datum::Text("x".repeat(200))]);
    assert!(table.delete(dead, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    let before = table.free_space(0);
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let outcome = vacuum(
        &path,
        &snap,
        &clog,
        1000,
        VacuumOptions::default().with_truncate(false),
    );
    assert_eq!(outcome.stats.pages_scanned, 1);
    assert_eq!(outcome.stats.tuples_removed, 1);
    assert!(outcome.stats.bytes_reclaimed > 0);

    let table = HeapTable::open(&path).unwrap();
    assert!(table.free_space(0) > before);
    let tid = table
        .insert(
            HeapTupleHeader::new(xid(30), cid(0)),
            &[Datum::Text("y".repeat(200))],
        )
        .unwrap();
    assert_eq!(tid.block(), 0, "the reclaimed space is reused");
    assert_eq!(table.nblocks(), 1);
}

#[test]
fn empty_pages_at_the_tail_are_truncated() {
    let dir = TempDir::new("truncate");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(usize::MAX);
    let mut clog = Clog::in_memory();
    for index in 0..800u32 {
        insert(
            &mut table,
            &mut clog,
            10 + index,
            &[
                Datum::Int4(index as i32),
                Datum::Text(format!("row-{index:05}")),
            ],
        );
    }
    let blocks = table.nblocks();
    assert!(blocks >= 3, "800 rows must span several pages");
    let snap = visible_snapshot();
    let tids = table.scan(&snap, &clog, TransactionId::INVALID).unwrap();
    let last_block = blocks - 1;
    let doomed: Vec<Tid> = tids
        .iter()
        .filter(|tuple| tuple.tid.block() == last_block)
        .map(|tuple| tuple.tid)
        .collect();
    assert!(!doomed.is_empty());
    let remaining = tids.len() - doomed.len();
    for tid in doomed {
        assert!(table.delete(tid, xid(90), cid(0)).unwrap());
    }
    clog.set_status(xid(90), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let outcome = vacuum(&path, &snap, &clog, 1000, VacuumOptions::default());
    assert_eq!(outcome.stats.pages_scanned, u64::from(blocks));
    assert!(outcome.stats.pages_truncated >= 1);
    assert!(
        outcome.stats.bytes_reclaimed
            >= u64::from(outcome.stats.pages_truncated) * PAGE_SIZE as u64
    );
    let table = HeapTable::open(&path).unwrap();
    assert_eq!(table.nblocks(), last_block);
    assert_eq!(
        table
            .scan(&snap, &clog, TransactionId::INVALID)
            .unwrap()
            .len(),
        remaining
    );
}

#[test]
fn freeze_horizon_advances_and_old_xids_become_frozen() {
    let dir = TempDir::new("freeze");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Int4(7)]);
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let options = VacuumOptions::default()
        .with_freeze_min_age(900)
        .with_relfrozenxid(xid(3));
    let outcome = vacuum(&path, &snap, &clog, 1000, options);
    assert_eq!(outcome.stats.tuples_frozen, 1);
    assert!(outcome.stats.horizon_advanced);
    assert_eq!(outcome.relfrozenxid, xid(1000));
    assert!(outcome.visibility_map.is_visible(0));

    let table = HeapTable::open(&path).unwrap();
    let rows = table.scan(&snap, &clog, TransactionId::INVALID).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].header.is_frozen());
}

#[test]
fn relfrozenxid_never_moves_backward() {
    let dir = TempDir::new("relfrozen");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let options = VacuumOptions::default()
        .with_freeze_min_age(0)
        .with_relfrozenxid(xid(5000));
    let outcome = vacuum(&path, &snap, &clog, 1000, options);
    assert_eq!(outcome.relfrozenxid, xid(5000));
    assert!(!outcome.stats.horizon_advanced);
}

#[test]
fn vacuum_updates_the_free_space_map() {
    let dir = TempDir::new("fsm");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    let dead = insert(&mut table, &mut clog, 11, &[Datum::Text("z".repeat(300))]);
    assert!(table.delete(dead, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    vacuum(
        &path,
        &snap,
        &clog,
        1000,
        VacuumOptions::default().with_truncate(false),
    );
    let fsm = FreeSpaceMap::open_or_create(fork_path(&path, FSM_FORK_SUFFIX), 1).unwrap();
    assert!(fsm.get(0) > 0);
    assert_eq!(fsm.find(1000), Some(0));
}

#[test]
fn vacuum_updates_the_visibility_map() {
    let dir = TempDir::new("vm");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    let dead = insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
    assert!(table.delete(dead, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let outcome = vacuum(
        &path,
        &snap,
        &clog,
        1000,
        VacuumOptions::default().with_truncate(false),
    );
    assert!(outcome.visibility_map.is_visible(0));

    let blocked = TempDir::new("vm_in_progress");
    let blocked_path = blocked.join("heap");
    let mut table = HeapTable::create(&blocked_path).unwrap();
    let mut clog = Clog::in_memory();
    let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    assert!(table.delete(tid, xid(20), cid(0)).unwrap());
    table.flush().unwrap();
    drop(table);
    let outcome = vacuum(
        &blocked_path,
        &snap,
        &clog,
        1000,
        VacuumOptions::default().with_truncate(false),
    );
    assert!(!outcome.visibility_map.is_visible(0));
}

#[test]
fn btree_index_entries_for_dead_tuples_are_removed() {
    let dir = TempDir::new("btree");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    let live = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    let dead = insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
    assert!(table.delete(dead, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let mut btree: BTreeIndex = BTreeIndex::create(dir.join("btree"), false).unwrap();
    btree.insert(b"live", index_tid(live)).unwrap();
    btree.insert(b"dead", index_tid(dead)).unwrap();

    let snap = visible_snapshot();
    let options = VacuumOptions::default().with_truncate(false);
    let mut indexes: [&mut dyn IndexVacuum; 1] = [&mut btree];
    let outcome = VacuumDriver::new(&path, options)
        .vacuum_with_indexes(
            &VacuumParams::new(&snap, &clog, TransactionId::INVALID, xid(1000)),
            &mut indexes,
            &[],
        )
        .unwrap();
    assert_eq!(outcome.dead_tids.len(), 1);
    assert_eq!(outcome.indexes_vacuumed, 1);
    assert!(btree.search(b"dead").unwrap().is_empty());
    assert_eq!(btree.search(b"live").unwrap(), vec![index_tid(live)]);
}

#[test]
fn hash_index_entries_for_dead_tuples_are_removed() {
    let dir = TempDir::new("hash");
    let mut hash = HashIndex::create(dir.join("hash"), false).unwrap();
    let live = index_tid(Tid::new(0, 1));
    let dead = index_tid(Tid::new(0, 2));
    hash.insert(b"live", live).unwrap();
    hash.insert(b"dead", dead).unwrap();
    let dead_set: BTreeSet<_> = [dead].into_iter().collect();
    let hints = vec![b"live".to_vec(), b"dead".to_vec()];
    let mut indexes: [&mut dyn IndexVacuum; 1] = [&mut hash];
    let removed = vacuum_indexes(&mut indexes, &dead_set, &hints).unwrap();
    assert_eq!(removed, 1);
    assert!(hash.search(b"dead").unwrap().is_empty());
    assert_eq!(hash.search(b"live").unwrap(), vec![live]);
}

#[test]
fn gin_vacuum_is_a_documented_stub() {
    let dir = TempDir::new("gin");
    let mut gin = GinIndex::create(dir.join("gin"), false).unwrap();
    let mut indexes: [&mut dyn IndexVacuum; 1] = [&mut gin];
    let error = vacuum_indexes(&mut indexes, &BTreeSet::new(), &[]).unwrap_err();
    match error {
        VacuumError::Index(IndexError::Unsupported(message)) => {
            assert!(message.contains("GIN"));
        }
        other => panic!("unexpected error {other:?}"),
    }
}

#[test]
fn analyze_refresh_updates_table_statistics() {
    let dir = TempDir::new("analyze");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    let dead = insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
    assert!(table.delete(dead, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let outcome = vacuum(
        &path,
        &snap,
        &clog,
        1000,
        VacuumOptions::default()
            .with_truncate(false)
            .with_analyze(true),
    );
    let stats = outcome.table_stats.expect("analyze runs after vacuum");
    assert_eq!(stats.row_count, 1);
    assert_eq!(stats.columns.len(), 1);
    assert_eq!(stats.columns[0].null_fraction, 0.0);

    let outcome = vacuum(
        &path,
        &snap,
        &clog,
        1000,
        VacuumOptions::default()
            .with_truncate(false)
            .with_analyze(false),
    );
    assert!(outcome.table_stats.is_none());
}

#[test]
fn autovacuum_thresholds_select_the_right_tables() {
    let config = AutoVacuumConfig {
        vacuum_threshold: 5,
        vacuum_scale_factor: 0.1,
        analyze_threshold: 10,
        analyze_scale_factor: 0.0,
        ..AutoVacuumConfig::default()
    };
    let autovacuum = AutoVacuum::new(config.clone()).unwrap();
    let now = xid(1000);
    let quiet = TableActivity::new(1, xid(900))
        .with_live_tuples(100)
        .with_dead_tuples(14);
    let busy = TableActivity::new(2, xid(900))
        .with_live_tuples(100)
        .with_dead_tuples(16);
    let stale = TableActivity::new(3, xid(900))
        .with_live_tuples(0)
        .with_modifications_since_analyze(12);

    assert_eq!(config.effective_vacuum_threshold(100), 15.0);
    assert!(!config.vacuum_needed(&quiet));
    assert!(config.vacuum_needed(&busy));
    assert!(autovacuum.queue_table(&quiet, now).is_none());
    let queued = autovacuum.queue_table(&busy, now).unwrap();
    assert_eq!(queued.table_id, 2);
    assert!(queued.includes(AutoVacuumAction::Vacuum));
    let queued = autovacuum.queue_table(&stale, now).unwrap();
    assert_eq!(queued.table_id, 3);
    assert!(queued.includes(AutoVacuumAction::Analyze));
    assert!(!queued.includes(AutoVacuumAction::Vacuum));
    assert_eq!(autovacuum.pending(), 2);
}

#[test]
fn autovacuum_insert_threshold_triggers_a_vacuum() {
    let config = AutoVacuumConfig {
        insert_threshold: 10,
        insert_scale_factor: 0.5,
        ..AutoVacuumConfig::default()
    };
    let activity = TableActivity::new(4, xid(900))
        .with_live_tuples(100)
        .with_inserts_since_vacuum(59);
    assert!(!config.insert_vacuum_needed(&activity));
    let activity = activity.with_inserts_since_vacuum(60);
    assert!(
        !config.insert_vacuum_needed(&activity),
        "the threshold itself does not trigger"
    );
    let activity = activity.with_inserts_since_vacuum(61);
    assert!(config.insert_vacuum_needed(&activity));
    assert_eq!(config.effective_insert_threshold(100), 60.0);
    assert!(
        config
            .actions_for(&activity, xid(1000))
            .contains(&AutoVacuumAction::Vacuum)
    );
}

#[test]
fn autovacuum_forces_freezing_for_old_relfrozenxid() {
    let config = AutoVacuumConfig {
        freeze_max_age: 100,
        ..AutoVacuumConfig::default()
    };
    let activity = TableActivity::new(7, xid(10)).with_live_tuples(1);
    assert!(config.freeze_needed(&activity, xid(110)));
    assert!(!config.freeze_needed(&activity, xid(109)));
    assert!(
        config
            .actions_for(&activity, xid(110))
            .contains(&AutoVacuumAction::Freeze)
    );
}

#[test]
fn queue_is_first_in_first_out() {
    let mut queue = AutoVacuumQueue::new();
    assert!(queue.is_empty());
    for table in 0..3 {
        queue.push(task(table));
    }
    assert_eq!(queue.len(), 3);
    assert_eq!(queue.pop().unwrap().table_id, 0);
    assert_eq!(queue.pop().unwrap().table_id, 1);
    let rest = queue.drain();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].table_id, 2);
    assert!(queue.is_empty());
    assert!(queue.pop().is_none());
}

#[test]
fn workers_shut_down_promptly() {
    let config = AutoVacuumConfig {
        naptime: Duration::from_secs(3_600),
        max_workers: 2,
        ..AutoVacuumConfig::default()
    };
    let mut autovacuum = AutoVacuum::new(config).unwrap();
    autovacuum.start_workers();
    assert_eq!(autovacuum.worker_count(), 2);
    autovacuum.start_workers();
    assert_eq!(autovacuum.worker_count(), 2, "the pool is started once");
    let start = Instant::now();
    autovacuum.shutdown();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(autovacuum.is_shutdown());
    assert_eq!(autovacuum.worker_count(), 0);
}

#[test]
fn workers_process_the_queue_up_to_the_limit() {
    let config = AutoVacuumConfig {
        naptime: Duration::from_millis(5),
        max_workers: 2,
        ..AutoVacuumConfig::default()
    };
    let mut autovacuum = AutoVacuum::new(config).unwrap();
    autovacuum.start_workers();
    for table in 0..5 {
        autovacuum.enqueue(task(table));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while autovacuum.completed().len() < 5 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    let completed = autovacuum.completed();
    assert_eq!(completed.len(), 5);
    let ids: BTreeSet<u32> = completed.iter().map(|task| task.table_id).collect();
    assert_eq!(ids, (0..5).collect());
    autovacuum.shutdown();
}

#[test]
fn bloat_estimation_splits_live_dead_and_free() {
    let dir = TempDir::new("bloat");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(usize::MAX);
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Text("a".repeat(100))]);
    let dead = insert(&mut table, &mut clog, 11, &[Datum::Text("b".repeat(100))]);
    assert!(table.delete(dead, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    let blocks = table.nblocks();
    drop(table);

    let snap = visible_snapshot();
    let stats = estimate_bloat(&path, &snap, &clog, TransactionId::INVALID, xid(1000)).unwrap();
    assert_eq!(stats.relation_blocks, blocks);
    assert_eq!(stats.total_bytes, u64::from(blocks) * PAGE_SIZE as u64);
    assert_eq!(stats.live_tuples, 1);
    assert_eq!(stats.dead_tuples, 1);
    assert!(stats.live_bytes > 0);
    assert!(stats.dead_bytes > 0);
    assert!(stats.free_bytes > 0);
    assert!(stats.dead_tuple_percent() > 0.0);
    assert!(stats.dead_tuple_percent() < 100.0);
    assert!(stats.bloat_percent() >= stats.dead_tuple_percent());
    assert_eq!(stats.dead_tuple_ratio(), 0.5);
}

#[test]
fn a_corrupt_page_is_reported_not_panicked() {
    let dir = TempDir::new("corrupt");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    table.flush().unwrap();
    drop(table);

    let mut relation = RelationFile::open(&path).unwrap();
    let mut page = Page::new();
    page.as_bytes_mut().fill(0xFF);
    relation.write_block(0, &page).unwrap();
    drop(relation);

    let snap = visible_snapshot();
    let result = VacuumDriver::new(&path, VacuumOptions::default()).vacuum(&VacuumParams::new(
        &snap,
        &clog,
        TransactionId::INVALID,
        xid(1000),
    ));
    assert!(matches!(result, Err(VacuumError::Storage(_))));
}

#[test]
fn vacuum_prunes_redirects_to_dead_tuples() {
    let dir = TempDir::new("redirect");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    let target = insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
    assert!(table.delete(target, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let store = PageStore::open(&path).unwrap();
    let mut page = store.read(0).unwrap();
    redirect_item(&mut page, 0, usize::from(target.offset())).unwrap();
    store.write(0, &page).unwrap();
    drop(store);

    let snap = visible_snapshot();
    let outcome = vacuum(&path, &snap, &clog, 1000, VacuumOptions::default());
    assert_eq!(outcome.stats.tuples_removed, 1);
    assert_eq!(outcome.stats.pages_truncated, 1);
    let store = PageStore::open(&path).unwrap();
    assert_eq!(store.nblocks().unwrap(), 0);
}

#[test]
fn xmax_newer_than_the_horizon_keeps_the_tuple() {
    let dir = TempDir::new("horizon");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    assert!(table.delete(tid, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let options = VacuumOptions::default()
        .with_truncate(false)
        .with_freeze_min_age(0);
    let outcome = vacuum(&path, &snap, &clog, 5, options);
    assert_eq!(
        outcome.stats.tuples_removed, 0,
        "a snapshot may still need it"
    );
    let outcome = vacuum(&path, &snap, &clog, 30, options);
    assert_eq!(outcome.stats.tuples_removed, 1, "now it is provably dead");
}

#[test]
fn snapshot_xip_protects_a_committed_deleter() {
    let dir = TempDir::new("xip");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    assert!(table.delete(tid, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let snap = snapshot(1, 100_000, &[20], 100);
    let outcome = vacuum(
        &path,
        &snap,
        &clog,
        1000,
        VacuumOptions::default()
            .with_truncate(false)
            .with_freeze_min_age(0),
    );
    assert_eq!(outcome.stats.tuples_removed, 0);
}

#[test]
fn aborted_inserts_are_removed() {
    let dir = TempDir::new("aborted");
    let path = dir.join("heap");
    let table = HeapTable::create(&path).unwrap();
    let clog = Clog::in_memory();
    table
        .insert(HeapTupleHeader::new(xid(10), cid(0)), &[Datum::Int4(1)])
        .unwrap();
    clog.set_status(xid(10), TransactionStatus::Aborted)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let outcome = vacuum(&path, &snap, &clog, 1000, VacuumOptions::default());
    assert_eq!(outcome.stats.tuples_removed, 1);
    let table = HeapTable::open(&path).unwrap();
    assert!(
        table
            .scan(&snap, &clog, TransactionId::INVALID)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn in_progress_deleters_keep_the_tuple() {
    let dir = TempDir::new("in_progress");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    let tid = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    assert!(table.delete(tid, xid(20), cid(0)).unwrap());
    table.flush().unwrap();
    drop(table);

    let snap = snapshot(1, 100_000, &[20], 100);
    let outcome = vacuum(
        &path,
        &snap,
        &clog,
        1000,
        VacuumOptions::default().with_truncate(false),
    );
    assert_eq!(outcome.stats.tuples_removed, 0);
    let table = HeapTable::open(&path).unwrap();
    assert_eq!(
        table
            .scan(&snap, &clog, TransactionId::INVALID)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn empty_relation_vacuums_to_zero() {
    let dir = TempDir::new("empty");
    let path = dir.join("heap");
    let table = HeapTable::create(&path).unwrap();
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let clog = Clog::in_memory();
    let outcome = vacuum(&path, &snap, &clog, 1000, VacuumOptions::default());
    assert_eq!(outcome.stats.pages_scanned, 0);
    assert_eq!(outcome.stats.tuples_removed, 0);
    assert_eq!(outcome.stats.tuples_frozen, 0);
    assert!(outcome.dead_tids.is_empty());
    assert!(outcome.visibility_map.is_empty());
    assert!(outcome.table_stats.is_none());
    assert_eq!(outcome.relation_blocks, 0);
    assert_eq!(outcome.visible_fraction(), 0.0);
}

#[test]
fn aggressive_freeze_ignores_the_freeze_horizon() {
    let dir = TempDir::new("aggressive");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 1500, &[Datum::Int4(1)]);
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let options = VacuumOptions::default()
        .with_freeze_min_age(0)
        .with_relfrozenxid(xid(3));
    let normal = vacuum(&path, &snap, &clog, 1000, options);
    assert_eq!(normal.stats.tuples_frozen, 0, "1500 is above the horizon");

    let aggressive = vacuum(
        &path,
        &snap,
        &clog,
        1000,
        options.with_aggressive_freeze(true),
    );
    assert_eq!(aggressive.stats.tuples_frozen, 1);
    let table = HeapTable::open(&path).unwrap();
    let rows = table.scan(&snap, &clog, TransactionId::INVALID).unwrap();
    assert!(rows[0].header.is_frozen());
}

#[test]
fn aggressive_freeze_skips_in_progress_xids() {
    let dir = TempDir::new("aggressive_xip");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 1500, &[Datum::Int4(1)]);
    table.flush().unwrap();
    drop(table);

    let snap = snapshot(1, 100_000, &[1500], 100);
    let options = VacuumOptions::default()
        .with_freeze_min_age(0)
        .with_aggressive_freeze(true);
    let outcome = vacuum(&path, &snap, &clog, 1000, options);
    assert_eq!(outcome.stats.tuples_frozen, 0);
}

#[test]
fn dead_tid_budget_spills_and_the_index_vacuum_still_runs() {
    let dir = TempDir::new("dead_spill_driver");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    let live = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    let dead = insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
    let also_dead = insert(&mut table, &mut clog, 12, &[Datum::Int4(3)]);
    assert!(table.delete(dead, xid(20), cid(0)).unwrap());
    assert!(table.delete(also_dead, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let mut btree: BTreeIndex = BTreeIndex::create(dir.join("btree"), false).unwrap();
    btree.insert(b"live", index_tid(live)).unwrap();
    btree.insert(b"dead", index_tid(dead)).unwrap();
    btree.insert(b"also_dead", index_tid(also_dead)).unwrap();

    let snap = visible_snapshot();
    let options = VacuumOptions::default()
        .with_truncate(false)
        .with_dead_tid_budget(1);
    let mut indexes: [&mut dyn IndexVacuum; 1] = [&mut btree];
    let outcome = VacuumDriver::new(&path, options)
        .vacuum_with_indexes(
            &VacuumParams::new(&snap, &clog, TransactionId::INVALID, xid(1000)),
            &mut indexes,
            &[],
        )
        .unwrap();
    assert!(outcome.dead_tid_stats.spilled > 0);
    assert!(outcome.dead_tid_stats.spill_batches > 0);
    assert_eq!(outcome.dead_tids.len(), 2);
    assert_eq!(outcome.indexes_vacuumed, 2);
    assert_eq!(outcome.index_stats.len(), 1);
    assert_eq!(outcome.index_stats[0].dead_entries, 2);
    assert_eq!(outcome.index_stats[0].live_entries, 1);
    assert!(btree.search(b"dead").unwrap().is_empty());
}

#[test]
fn visibility_map_fraction_is_measured_across_pages() {
    let dir = TempDir::new("vm_fraction");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(usize::MAX);
    let mut clog = Clog::in_memory();
    for index in 0..800u32 {
        insert(
            &mut table,
            &mut clog,
            10 + index,
            &[
                Datum::Int4(index as i32),
                Datum::Text(format!("row-{index:05}")),
            ],
        );
    }
    let blocks = table.nblocks();
    assert!(blocks >= 3);
    let snap = visible_snapshot();
    let tids = table.scan(&snap, &clog, TransactionId::INVALID).unwrap();
    let last_block = blocks - 1;
    let doomed = tids
        .iter()
        .find(|tuple| tuple.tid.block() == last_block)
        .unwrap()
        .tid;
    assert!(table.delete(doomed, xid(90_000), cid(0)).unwrap());
    table.flush().unwrap();
    drop(table);

    let outcome = vacuum(
        &path,
        &snap,
        &clog,
        1000,
        VacuumOptions::default().with_truncate(false),
    );
    assert_eq!(outcome.relation_blocks, blocks);
    assert!(outcome.is_all_visible(0));
    assert!(!outcome.is_all_visible(last_block));
    let expected = f64::from(blocks - 1) / f64::from(blocks);
    assert!((outcome.visible_fraction() - expected).abs() < f64::EPSILON);
}

#[test]
fn visibility_map_respects_the_oldest_snapshot() {
    let dir = TempDir::new("vm_oldest");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(usize::MAX);
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 500, &[Datum::Int4(1)]);
    table.flush().unwrap();
    drop(table);

    let snap = snapshot(100, 1000, &[], 1);
    let outcome = vacuum(
        &path,
        &snap,
        &clog,
        100,
        VacuumOptions::default().with_truncate(false),
    );
    assert!(
        !outcome.is_all_visible(0),
        "a snapshot older than the inserter must not treat the page as all-visible"
    );

    let outcome = vacuum(
        &path,
        &snap,
        &clog,
        600,
        VacuumOptions::default().with_truncate(false),
    );
    assert!(outcome.is_all_visible(0));
}

#[test]
fn parallel_driver_vacuums_disjoint_indexes() {
    let dir = TempDir::new("parallel_driver");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    let live = insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    let dead = insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
    assert!(table.delete(dead, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let mut first: BTreeIndex = BTreeIndex::create(dir.join("first"), false).unwrap();
    let mut second: BTreeIndex = BTreeIndex::create(dir.join("second"), false).unwrap();
    let mut third: BTreeIndex = BTreeIndex::create(dir.join("third"), false).unwrap();
    for index in [&mut first, &mut second, &mut third] {
        index.insert(b"live", index_tid(live)).unwrap();
        index.insert(b"dead", index_tid(dead)).unwrap();
    }
    let snap = visible_snapshot();
    let options = VacuumOptions::default().with_truncate(false);
    let mut indexes: [&mut dyn IndexVacuum; 3] = [&mut first, &mut second, &mut third];
    let outcome = VacuumDriver::new(&path, options)
        .vacuum_with_indexes_parallel(
            &VacuumParams::new(&snap, &clog, TransactionId::INVALID, xid(1000)),
            &mut indexes,
            &[],
            3,
        )
        .unwrap();
    assert_eq!(outcome.index_stats.len(), 3);
    assert_eq!(outcome.index_workers, 3);
    assert_eq!(outcome.indexes_vacuumed, 3);
    assert_eq!(outcome.index_bloat().total_entries(), 6);
    for index in [&mut first, &mut second, &mut third] {
        assert!(index.search(b"dead").unwrap().is_empty());
        assert_eq!(index.search(b"live").unwrap().len(), 1);
    }
}

#[test]
fn wraparound_guard_drives_aggressive_freeze() {
    let config = WraparoundConfig {
        warn_age: 100,
        emergency_age: 200,
        refuse_writes_age: 300,
        max_age: 400,
    };
    let guard = WraparoundGuard::new(config, xid(1000), xid(1250)).unwrap();
    assert!(guard.needs_aggressive_freeze());
    assert!(guard.check_write().is_ok());
    let refusing = WraparoundGuard::new(config, xid(1000), xid(1300)).unwrap();
    assert!(refusing.check_write().is_err());

    let dir = TempDir::new("wraparound_driver");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 1500, &[Datum::Int4(1)]);
    table.flush().unwrap();
    drop(table);
    let snap = visible_snapshot();
    let options = VacuumOptions::default()
        .with_freeze_min_age(0)
        .with_wraparound_guard(&guard);
    let outcome = vacuum(&path, &snap, &clog, 1000, options);
    assert_eq!(outcome.stats.tuples_frozen, 1);
}

fn int_values(table: &HeapTable, snap: &Snapshot, clog: &Clog) -> Vec<i32> {
    let mut values: Vec<i32> = table
        .scan(snap, clog, TransactionId::INVALID)
        .unwrap()
        .iter()
        .map(|row| match &row.values[0] {
            Datum::Int4(value) => *value,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    values.sort_unstable();
    values
}

#[test]
fn rewrite_preserves_visible_rows_and_reclaims_space() {
    let dir = TempDir::new("rewrite");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(usize::MAX);
    let mut clog = Clog::in_memory();
    for index in 0..200u32 {
        insert(
            &mut table,
            &mut clog,
            10 + index,
            &[
                Datum::Int4(index as i32),
                Datum::Text(format!("payload-{index:04}")),
            ],
        );
    }
    let snap = visible_snapshot();
    let tids = table.scan(&snap, &clog, TransactionId::INVALID).unwrap();
    for tuple in &tids {
        let value = match &tuple.values[0] {
            Datum::Int4(value) => *value,
            other => panic!("unexpected {other:?}"),
        };
        if value < 100 {
            assert!(table.delete(tuple.tid, xid(5000), cid(0)).unwrap());
        }
    }
    clog.set_status(xid(5000), TransactionStatus::Committed)
        .unwrap();
    let old_blocks = table.nblocks();
    table.flush().unwrap();
    drop(table);

    let outcome = rewrite_table(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    assert_eq!(outcome.rows_copied, 100);
    assert!(outcome.old_bytes > outcome.new_bytes);
    assert!(outcome.bytes_reclaimed > 0);

    let table = HeapTable::open(&path).unwrap();
    assert!(table.nblocks() <= old_blocks);
    assert_eq!(
        int_values(&table, &snap, &clog),
        (100..200).collect::<Vec<_>>()
    );
}

#[test]
fn rewrite_then_rebuild_indexes_points_at_new_tids() {
    let dir = TempDir::new("rewrite_index");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(usize::MAX);
    let mut clog = Clog::in_memory();
    for index in 0..50u32 {
        insert(
            &mut table,
            &mut clog,
            10 + index,
            &[Datum::Int4(index as i32)],
        );
    }
    table.flush().unwrap();
    drop(table);
    let snap = visible_snapshot();
    rewrite_table(&path, &snap, &clog, TransactionId::INVALID).unwrap();

    let rows = visible_rows(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    assert_eq!(rows.len(), 50);
    let index_path = dir.join("btree");
    let spec = IndexRebuildSpec {
        path: index_path.clone(),
        kind: IndexKind::BTree,
        columns: vec![0],
    };
    let stats = rebuild_indexes(std::slice::from_ref(&spec), &rows).unwrap();
    assert_eq!(stats[0].kind, IndexKind::BTree);
    assert_eq!(stats[0].entries, 50);
    assert_eq!(stats[0].old_bytes, 0);
    assert!(stats[0].new_bytes > 0);

    let mut index: BTreeIndex = BTreeIndex::open(&index_path).unwrap();
    let key = rusty_heap::tuple::encode_tuple(
        &HeapTupleHeader::new(TransactionId::INVALID, CommandId::FIRST),
        &[Datum::Int4(25)],
    )
    .unwrap();
    let found = index.search(&key).unwrap();
    assert_eq!(found.len(), 1);
    let target = found[0];
    let table = HeapTable::open(&path).unwrap();
    let rows = table.scan(&snap, &clog, TransactionId::INVALID).unwrap();
    let row = rows
        .iter()
        .find(|row| index_tid(row.tid) == target)
        .unwrap();
    assert_eq!(row.values[0], Datum::Int4(25));
}

#[test]
fn interrupted_swap_is_recovered_atomically() {
    let dir = TempDir::new("rewrite_crash");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    insert(&mut table, &mut clog, 10, &[Datum::Int4(1)]);
    insert(&mut table, &mut clog, 11, &[Datum::Int4(2)]);
    table.flush().unwrap();
    drop(table);
    let snap = visible_snapshot();

    let shadow = fork_path(&path, SHADOW_SUFFIX);
    {
        let target = HeapTable::create(&shadow).unwrap();
        target
            .insert(HeapTupleHeader::new(xid(10), cid(0)), &[Datum::Int4(7)])
            .unwrap();
        target.flush().unwrap();
    }
    assert!(swap_files_with_crash(&path, &shadow, 2).is_err());
    assert_eq!(
        recover_relation_swap(&path).unwrap(),
        SwapRecovery::Completed
    );
    let table = HeapTable::open(&path).unwrap();
    assert_eq!(int_values(&table, &snap, &clog), vec![7]);
    drop(table);

    let shadow = fork_path(&path, SHADOW_SUFFIX);
    {
        let target = HeapTable::create(&shadow).unwrap();
        target
            .insert(HeapTupleHeader::new(xid(10), cid(0)), &[Datum::Int4(8)])
            .unwrap();
        target
            .insert(HeapTupleHeader::new(xid(11), cid(0)), &[Datum::Int4(9)])
            .unwrap();
        target.flush().unwrap();
    }
    assert!(swap_files_with_crash(&path, &shadow, SWAP_STEPS).is_err());
    assert_eq!(
        recover_relation_swap(&path).unwrap(),
        SwapRecovery::RolledBack
    );
    let table = HeapTable::open(&path).unwrap();
    assert_eq!(int_values(&table, &snap, &clog), vec![7]);
}

#[test]
fn online_rewrite_catches_up_changes_before_swap() {
    let dir = TempDir::new("online_rewrite");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    let mut tids = Vec::new();
    for index in 0..5u32 {
        tids.push(insert(
            &mut table,
            &mut clog,
            10 + index,
            &[Datum::Int4(index as i32)],
        ));
    }
    table.flush().unwrap();
    drop(table);
    let snap = visible_snapshot();

    let online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    assert_eq!(online.rows_copied(), 5);

    let mut writer = HeapTable::open(&path).unwrap();
    insert(&mut writer, &mut clog, 100, &[Datum::Int4(100)]);
    insert(&mut writer, &mut clog, 101, &[Datum::Int4(101)]);
    assert!(writer.delete(tids[2], xid(200), cid(0)).unwrap());
    clog.set_status(xid(200), TransactionStatus::Committed)
        .unwrap();
    writer.flush().unwrap();
    drop(writer);

    let outcome = online.commit(&snap, &clog, TransactionId::INVALID).unwrap();
    assert_eq!(outcome.rows_copied, 6);
    assert!(!fork_path(&path, SHADOW_SUFFIX).exists());
    let table = HeapTable::open(&path).unwrap();
    assert_eq!(int_values(&table, &snap, &clog), vec![0, 1, 3, 4, 100, 101]);
}

#[test]
fn online_rewrite_abort_keeps_the_original() {
    let dir = TempDir::new("online_abort");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    let mut clog = Clog::in_memory();
    for index in 0..3u32 {
        insert(
            &mut table,
            &mut clog,
            10 + index,
            &[Datum::Int4(index as i32)],
        );
    }
    table.flush().unwrap();
    drop(table);
    let snap = visible_snapshot();

    let online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    assert!(fork_path(&path, SHADOW_SUFFIX).exists());
    online.abort().unwrap();
    assert!(!fork_path(&path, SHADOW_SUFFIX).exists());
    let table = HeapTable::open(&path).unwrap();
    assert_eq!(int_values(&table, &snap, &clog), vec![0, 1, 2]);
}

#[test]
fn toast_orphans_are_removed_by_the_table_vacuum() {
    let dir = TempDir::new("toast_orphan");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(64);
    let mut clog = Clog::in_memory();
    let tid = insert(
        &mut table,
        &mut clog,
        10,
        &[Datum::Text("toast me ".repeat(1_000))],
    );
    assert!(table.toast_blocks().unwrap() > 0);
    assert!(table.delete(tid, xid(20), cid(0)).unwrap());
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let outcome = vacuum(&path, &snap, &clog, 1000, VacuumOptions::default());
    assert!(outcome.toast.values_removed > 0);
    assert!(outcome.toast.chunks_removed > 0);
    assert!(outcome.toast.pages_compacted > 0);
}

#[test]
fn toast_chunks_of_live_rows_survive_vacuum() {
    let dir = TempDir::new("toast_live");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(64);
    let mut clog = Clog::in_memory();
    let payload = "persisted toast ".repeat(1_000);
    insert(&mut table, &mut clog, 10, &[Datum::Text(payload.clone())]);
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let outcome = vacuum(&path, &snap, &clog, 1000, VacuumOptions::default());
    assert_eq!(outcome.toast.values_removed, 0);
    assert_eq!(outcome.toast.chunks_removed, 0);
    let table = HeapTable::open(&path).unwrap();
    let rows = table.scan(&snap, &clog, TransactionId::INVALID).unwrap();
    assert_eq!(rows.len(), 1);
    match &rows[0].values[0] {
        Datum::Text(text) => assert_eq!(text, &payload),
        other => panic!("unexpected {other:?}"),
    }
}

fn build_scan_relation(dir: &TempDir, name: &str) -> (PathBuf, Clog, Snapshot) {
    let path = dir.join(name);
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(usize::MAX);
    let mut clog = Clog::in_memory();
    let mut tids = Vec::new();
    for index in 0..400u32 {
        tids.push(insert(
            &mut table,
            &mut clog,
            10 + index,
            &[
                Datum::Int4(index as i32),
                Datum::Text(format!("row-{index:04}")),
            ],
        ));
    }
    for (position, tid) in tids.iter().enumerate() {
        if position % 7 == 0 {
            assert!(table.delete(*tid, xid(5000), cid(0)).unwrap());
        }
    }
    clog.set_status(xid(5000), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    drop(table);
    (path, clog, visible_snapshot())
}

#[test]
fn parallel_heap_scan_matches_the_serial_pass() {
    let dir = TempDir::new("parallel_scan");
    let (serial_path, serial_clog, snap) = build_scan_relation(&dir, "serial");
    let (parallel_path, parallel_clog, _) = build_scan_relation(&dir, "parallel");
    let options = VacuumOptions::default()
        .with_truncate(false)
        .with_toast_vacuum(false);
    let serial = vacuum(&serial_path, &snap, &serial_clog, 1000, options);
    let parallel = vacuum(
        &parallel_path,
        &snap,
        &parallel_clog,
        1000,
        options.with_scan_workers(4),
    );
    assert_eq!(serial.scan_workers, 1);
    assert_eq!(parallel.scan_workers, 4);
    assert_eq!(serial.stats, parallel.stats);
    assert_eq!(serial.dead_tids, parallel.dead_tids);
    let serial_fsm = FreeSpaceMap::open_or_create(
        fork_path(&serial_path, FSM_FORK_SUFFIX),
        serial.relation_blocks,
    )
    .unwrap();
    let parallel_fsm = FreeSpaceMap::open_or_create(
        fork_path(&parallel_path, FSM_FORK_SUFFIX),
        parallel.relation_blocks,
    )
    .unwrap();
    for block in 0..serial.relation_blocks {
        assert_eq!(
            serial_fsm.get(block),
            parallel_fsm.get(block),
            "free space differs on block {block}"
        );
    }
}

#[test]
fn full_vacuum_rewrites_toast_and_rebuilds_indexes() {
    let dir = TempDir::new("full_vacuum");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(64);
    let mut clog = Clog::in_memory();
    insert(
        &mut table,
        &mut clog,
        10,
        &[Datum::Int4(1), Datum::Text("live ".repeat(500))],
    );
    let dead = insert(
        &mut table,
        &mut clog,
        11,
        &[Datum::Int4(2), Datum::Text("dead ".repeat(500))],
    );
    assert!(table.delete(dead, xid(20), cid(0)).unwrap());
    for index in 0..50u32 {
        let garbage = insert(
            &mut table,
            &mut clog,
            100 + index,
            &[
                Datum::Int4(100 + index as i32),
                Datum::Text("garbage ".repeat(40)),
            ],
        );
        assert!(table.delete(garbage, xid(20), cid(0)).unwrap());
    }
    clog.set_status(xid(20), TransactionStatus::Committed)
        .unwrap();
    assert!(table.toast_blocks().unwrap() > 0);
    table.flush().unwrap();
    drop(table);

    let snap = visible_snapshot();
    let index_path = dir.join("btree");
    let spec = IndexRebuildSpec {
        path: index_path.clone(),
        kind: IndexKind::BTree,
        columns: vec![0],
    };
    let outcome = full_vacuum(&path, &snap, &clog, TransactionId::INVALID, &[spec]).unwrap();
    assert!(outcome.bytes_returned > 0);
    assert_eq!(outcome.indexes.len(), 1);
    assert_eq!(outcome.indexes[0].entries, 1);
    assert!(outcome.toast.new_blocks <= outcome.toast.old_blocks);

    let table = HeapTable::open(&path).unwrap();
    let rows = table.scan(&snap, &clog, TransactionId::INVALID).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].values[0], Datum::Int4(1));

    let mut index: BTreeIndex = BTreeIndex::open(&index_path).unwrap();
    let key = rusty_heap::tuple::encode_tuple(
        &HeapTupleHeader::new(TransactionId::INVALID, CommandId::FIRST),
        &[Datum::Int4(1)],
    )
    .unwrap();
    assert_eq!(index.search(&key).unwrap().len(), 1);
}

#[test]
fn truncate_toast_returns_empty_tail_pages() {
    let dir = TempDir::new("toast_truncate");
    let path = dir.join("heap");
    let mut table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(64);
    let mut clog = Clog::in_memory();
    insert(
        &mut table,
        &mut clog,
        10,
        &[Datum::Text("truncate me ".repeat(500))],
    );
    table.flush().unwrap();
    let blocks = table.toast_blocks().unwrap();
    assert!(blocks > 0);
    drop(table);

    let toast_path = fork_path(&path, rusty_heap::heap::TOAST_FORK_SUFFIX);
    let store = PageStore::open(&toast_path).unwrap();
    let mut empty = rusty_storage::Page::new();
    empty.init();
    assert_eq!(
        store.append(&empty).unwrap(),
        u32::try_from(blocks).unwrap()
    );
    drop(store);

    let stats = truncate_toast(&path).unwrap();
    assert_eq!(u64::from(stats.old_blocks), blocks + 1);
    assert_eq!(u64::from(stats.new_blocks), blocks);
    assert_eq!(stats.bytes_reclaimed, PAGE_SIZE as u64);
}

fn online_table(dir: &TempDir, rows: u32) -> (PathBuf, Snapshot, Clog, Vec<rusty_heap::ScanTuple>) {
    let path = dir.join("heap");
    let table = HeapTable::create(&path).unwrap();
    table.set_toast_threshold(usize::MAX);
    let clog = Clog::in_memory();
    for index in 0..rows {
        table
            .insert(
                HeapTupleHeader::new(xid(10), cid(0)),
                &[Datum::Int4(index as i32)],
            )
            .unwrap();
    }
    clog.set_status(xid(10), TransactionStatus::Committed)
        .unwrap();
    table.flush().unwrap();
    let snap = visible_snapshot();
    let scanned = table.scan(&snap, &clog, TransactionId::INVALID).unwrap();
    drop(table);
    (path, snap, clog, scanned)
}

fn change_header() -> HeapTupleHeader {
    HeapTupleHeader::new(xid(10), cid(0))
}

fn insert_change(tid: Tid, value: i32) -> Change {
    Change::Insert {
        tid: index_tid(tid),
        header: change_header(),
        values: vec![Datum::Int4(value)],
    }
}

fn update_change(old: Tid, new: Tid, value: i32) -> Change {
    Change::Update {
        old_tid: index_tid(old),
        new_tid: index_tid(new),
        header: change_header(),
        values: vec![Datum::Int4(value)],
    }
}

fn delete_change(tid: Tid) -> Change {
    Change::Delete {
        tid: index_tid(tid),
    }
}

fn sorted_online_values(path: &Path, snap: &Snapshot, clog: &Clog) -> Vec<i32> {
    let table = HeapTable::open(path).unwrap();
    let mut values: Vec<i32> = table
        .scan(snap, clog, TransactionId::INVALID)
        .unwrap()
        .iter()
        .map(|row| match &row.values[0] {
            Datum::Int4(value) => *value,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    values.sort_unstable();
    values
}

fn int_value(values: &[Datum]) -> i32 {
    match &values[0] {
        Datum::Int4(value) => *value,
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn online_change_log_applies_inserts() {
    let dir = TempDir::new("online_insert");
    let (path, snap, clog, _rows) = online_table(&dir, 3);
    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    source.push(insert_change(Tid::new(0, 100), 42));
    online.catch_up(&mut source).unwrap();
    online.final_sync(&mut source).unwrap();
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 1, 2, 42]);
}

#[test]
fn online_change_log_applies_updates() {
    let dir = TempDir::new("online_update");
    let (path, snap, clog, rows) = online_table(&dir, 3);
    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    source.push(update_change(rows[1].tid, Tid::new(0, 100), 41));
    online.catch_up(&mut source).unwrap();
    online.final_sync(&mut source).unwrap();
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 2, 41]);
}

#[test]
fn online_change_log_applies_deletes() {
    let dir = TempDir::new("online_delete");
    let (path, snap, clog, rows) = online_table(&dir, 3);
    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    source.push(delete_change(rows[1].tid));
    online.catch_up(&mut source).unwrap();
    online.final_sync(&mut source).unwrap();
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 2]);
}

#[test]
fn online_change_log_keeps_only_the_latest_double_update() {
    let dir = TempDir::new("online_double_update");
    let (path, snap, clog, rows) = online_table(&dir, 3);
    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    source.push(update_change(rows[1].tid, Tid::new(0, 100), 41));
    source.push(update_change(Tid::new(0, 100), Tid::new(0, 101), 42));
    online.catch_up(&mut source).unwrap();
    online.final_sync(&mut source).unwrap();
    let values = sorted_online_values(&path, &snap, &clog);
    assert_eq!(values, vec![0, 2, 42]);
    assert!(!values.contains(&41));
}

#[test]
fn online_change_log_handles_insert_then_delete() {
    let dir = TempDir::new("online_insert_delete");
    let (path, snap, clog, _rows) = online_table(&dir, 3);
    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    source.push(insert_change(Tid::new(0, 100), 42));
    source.push(delete_change(Tid::new(0, 100)));
    online.catch_up(&mut source).unwrap();
    online.final_sync(&mut source).unwrap();
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 1, 2]);
}

#[test]
fn online_change_log_handles_delete_then_reinsert() {
    let dir = TempDir::new("online_delete_reinsert");
    let (path, snap, clog, rows) = online_table(&dir, 3);
    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    source.push(delete_change(rows[1].tid));
    source.push(insert_change(rows[1].tid, 42));
    online.catch_up(&mut source).unwrap();
    online.final_sync(&mut source).unwrap();
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 2, 42]);
}

#[test]
fn online_change_log_treats_a_key_change_as_delete_plus_insert() {
    let dir = TempDir::new("online_key_change");
    let (path, snap, clog, rows) = online_table(&dir, 3);
    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    source.push(update_change(rows[1].tid, Tid::new(0, 100), 99));
    online.catch_up(&mut source).unwrap();
    online.final_sync(&mut source).unwrap();
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 2, 99]);
}

#[test]
fn online_final_rows_match_a_serial_replay() {
    let dir = TempDir::new("online_replay");
    let (path, snap, clog, rows) = online_table(&dir, 3);
    let changes = vec![
        insert_change(Tid::new(0, 100), 10),
        update_change(rows[0].tid, Tid::new(0, 101), 20),
        delete_change(rows[1].tid),
        insert_change(rows[1].tid, 30),
        update_change(Tid::new(0, 101), Tid::new(0, 102), 40),
    ];
    let mut expected: BTreeMap<u64, i32> = rows
        .iter()
        .map(|row| (index_tid(row.tid).raw(), int_value(&row.values)))
        .collect();
    for change in &changes {
        match change {
            Change::Insert { tid, values, .. } => {
                expected.insert(tid.raw(), int_value(values));
            }
            Change::Update {
                old_tid,
                new_tid,
                values,
                ..
            } => {
                expected.remove(&old_tid.raw());
                expected.insert(new_tid.raw(), int_value(values));
            }
            Change::Delete { tid } => {
                expected.remove(&tid.raw());
            }
        }
    }
    let mut expected_values: Vec<i32> = expected.values().copied().collect();
    expected_values.sort_unstable();

    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    for change in changes {
        source.push(change);
    }
    online.catch_up(&mut source).unwrap();
    online.final_sync(&mut source).unwrap();
    assert_eq!(sorted_online_values(&path, &snap, &clog), expected_values);
}

#[test]
fn online_change_log_spills_past_its_budget() {
    let dir = TempDir::new("online_spill");
    let (path, snap, clog, _rows) = online_table(&dir, 2);
    let mut online =
        OnlineRewrite::begin_with_budget(&path, &snap, &clog, TransactionId::INVALID, 1).unwrap();
    let mut source = MemoryChangeSource::new();
    for index in 0..20u16 {
        source.push(insert_change(Tid::new(0, 200 + index), i32::from(index)));
    }
    online.capture(&mut source).unwrap();
    assert!(online.log_stats().spilled_entries > 0);
    online.final_sync(&mut source).unwrap();
    assert_eq!(
        sorted_online_values(&path, &snap, &clog).len(),
        22,
        "two original rows plus twenty inserts"
    );
}

#[test]
fn online_crash_before_swap_discards_the_shadow() {
    let dir = TempDir::new("online_crash_before");
    let (path, snap, clog, _rows) = online_table(&dir, 3);
    let mut online =
        OnlineRewrite::begin_with_budget(&path, &snap, &clog, TransactionId::INVALID, 1).unwrap();
    let shadow = online.shadow_path().to_path_buf();
    let log = online.change_log_path().to_path_buf();
    let mut source = MemoryChangeSource::new();
    source.push(insert_change(Tid::new(0, 100), 42));
    source.push(insert_change(Tid::new(0, 101), 43));
    online.capture(&mut source).unwrap();
    assert!(log.exists());
    std::mem::forget(online);

    let recovery = recover_online_rewrite(&path).unwrap();
    assert_eq!(recovery, SwapRecovery::Nothing);
    assert!(!shadow.exists());
    assert!(!log.exists());
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 1, 2]);
}

#[test]
fn online_crash_during_swap_is_completed() {
    let dir = TempDir::new("online_crash_during");
    let (path, snap, clog, _rows) = online_table(&dir, 3);
    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    source.push(insert_change(Tid::new(0, 100), 42));
    online.catch_up(&mut source).unwrap();
    let shadow = online.shadow_path().to_path_buf();
    std::mem::forget(online);

    assert!(swap_files_with_crash(&path, &shadow, 2).is_err());
    let recovery = recover_online_rewrite(&path).unwrap();
    assert_eq!(recovery, SwapRecovery::Completed);
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 1, 2, 42]);
}

#[test]
fn online_crash_after_swap_rolls_back() {
    let dir = TempDir::new("online_crash_after");
    let (path, snap, clog, _rows) = online_table(&dir, 3);
    let mut online = OnlineRewrite::begin(&path, &snap, &clog, TransactionId::INVALID).unwrap();
    let mut source = MemoryChangeSource::new();
    source.push(insert_change(Tid::new(0, 100), 42));
    online.catch_up(&mut source).unwrap();
    let shadow = online.shadow_path().to_path_buf();
    std::mem::forget(online);

    assert!(swap_files_with_crash(&path, &shadow, SWAP_STEPS).is_err());
    let recovery = recover_online_rewrite(&path).unwrap();
    assert_eq!(recovery, SwapRecovery::RolledBack);
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 1, 2]);
}

#[test]
fn online_abort_removes_shadow_and_log() {
    let dir = TempDir::new("online_abort_cleanup");
    let (path, snap, clog, _rows) = online_table(&dir, 2);
    let mut online =
        OnlineRewrite::begin_with_budget(&path, &snap, &clog, TransactionId::INVALID, 1).unwrap();
    let shadow = online.shadow_path().to_path_buf();
    let log = online.change_log_path().to_path_buf();
    let mut source = MemoryChangeSource::new();
    for index in 0..10u16 {
        source.push(insert_change(Tid::new(0, 100 + index), i32::from(index)));
    }
    online.capture(&mut source).unwrap();
    assert!(log.exists());
    online.abort().unwrap();
    assert!(!shadow.exists());
    assert!(!log.exists());
    assert_eq!(sorted_online_values(&path, &snap, &clog), vec![0, 1]);
}
