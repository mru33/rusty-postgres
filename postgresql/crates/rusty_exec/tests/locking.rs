//! Lock manager and `LockRows` operator tests.

use std::time::Duration;

use rusty_catalog::Oid;
use rusty_exec::{
    ExecError, Executor, InMemoryLockManager, InMemoryTable, LockManager, LockMode, LockWaitPolicy,
    Tid,
};
use rusty_planner::cost::Cost;
use rusty_planner::plan::{NodeStats, Plan, PlanColumn, SeqScan};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_INT4, OID_TEXT};

fn relation_oid() -> Oid {
    Oid::new(16_384)
}

fn stats() -> NodeStats {
    NodeStats::new(Cost::new(0.0, 1.0), 1.0, 8)
}

fn schema() -> Vec<PlanColumn> {
    vec![
        PlanColumn::new("id", OID_INT4),
        PlanColumn::new("grp", OID_TEXT),
    ]
}

fn table() -> InMemoryTable {
    InMemoryTable::from_rows(
        schema(),
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into())],
            vec![Datum::Int4(2), Datum::Text("b".into())],
            vec![Datum::Int4(3), Datum::Text("c".into())],
            vec![Datum::Int4(4), Datum::Text("d".into())],
            vec![Datum::Int4(5), Datum::Text("e".into())],
        ],
    )
    .unwrap()
}

fn executor_with(manager: InMemoryLockManager) -> Executor {
    let mut executor = Executor::new();
    executor.add_in_memory_table(relation_oid(), table());
    executor.register_lock_manager(manager);
    executor
}

fn scan() -> Plan {
    Plan::SeqScan(SeqScan {
        rte_index: 1,
        alias: "t".into(),
        relation_name: "t".into(),
        relation_oid: relation_oid(),
        filter: None,
        parallel_aware: false,
        schema: schema(),
        stats: stats(),
    })
}

fn count(batches: &[rusty_exec::Batch]) -> usize {
    batches.iter().map(rusty_exec::Batch::len).sum()
}

#[test]
fn lock_rows_acquires_every_row() {
    let executor = executor_with(InMemoryLockManager::new());
    let batches = executor
        .execute_lock_rows_with(&scan(), LockMode::Update, LockWaitPolicy::NoWait, 1)
        .unwrap();
    assert_eq!(count(&batches), 5);
}

#[test]
fn skip_locked_drops_held_rows() {
    let manager = InMemoryLockManager::new();
    let mut holder = manager.clone();
    holder
        .lock(Tid::new(0), LockMode::Update, 1, LockWaitPolicy::NoWait)
        .unwrap();
    let executor = executor_with(manager);
    let batches = executor
        .execute_lock_rows_with(&scan(), LockMode::Update, LockWaitPolicy::SkipLocked, 2)
        .unwrap();
    let rows: Vec<Vec<Datum>> = batches.iter().flat_map(rusty_exec::Batch::rows).collect();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|row| row[0] != Datum::Int4(1)));
}

#[test]
fn nowait_reports_lock_not_available() {
    let manager = InMemoryLockManager::new();
    let mut holder = manager.clone();
    holder
        .lock(Tid::new(0), LockMode::Update, 1, LockWaitPolicy::NoWait)
        .unwrap();
    let executor = executor_with(manager);
    let error = executor
        .execute_lock_rows_with(&scan(), LockMode::Update, LockWaitPolicy::NoWait, 2)
        .unwrap_err();
    assert!(matches!(&error, ExecError::LockNotAvailable(_)));
    assert_eq!(error.sqlstate(), "55P03");
}

#[test]
fn blocking_lock_waits_for_the_holder() {
    let manager = InMemoryLockManager::new();
    let mut holder = manager.clone();
    holder
        .lock(Tid::new(0), LockMode::Update, 1, LockWaitPolicy::NoWait)
        .unwrap();
    let releaser = manager.clone();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        let mut releaser = releaser;
        releaser.unlock(Tid::new(0), 1);
    });
    let executor = executor_with(manager);
    let batches = executor
        .execute_lock_rows_with(&scan(), LockMode::Update, LockWaitPolicy::Block, 2)
        .unwrap();
    handle.join().unwrap();
    assert_eq!(count(&batches), 5);
}

#[test]
fn compatible_modes_do_not_conflict() {
    let manager = InMemoryLockManager::new();
    let mut holder = manager.clone();
    holder
        .lock(Tid::new(0), LockMode::KeyShare, 1, LockWaitPolicy::NoWait)
        .unwrap();
    let executor = executor_with(manager);
    let batches = executor
        .execute_lock_rows_with(&scan(), LockMode::Share, LockWaitPolicy::NoWait, 2)
        .unwrap();
    assert_eq!(count(&batches), 5);
}

#[test]
fn no_key_update_and_share_conflict() {
    let manager = InMemoryLockManager::new();
    let mut holder = manager.clone();
    holder
        .lock(
            Tid::new(0),
            LockMode::NoKeyUpdate,
            1,
            LockWaitPolicy::NoWait,
        )
        .unwrap();
    let executor = executor_with(manager);
    let error = executor
        .execute_lock_rows_with(&scan(), LockMode::Share, LockWaitPolicy::NoWait, 2)
        .unwrap_err();
    assert!(matches!(error, ExecError::LockNotAvailable(_)));
}
