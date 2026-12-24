//! Heap-backed [`TableProvider`] and [`TableSink`] implementations used by
//! the executor while an SPI statement runs.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rusty_catalog::Oid;
use rusty_exec::{Batch, ExecError, TableCursor, TableProvider, TableSink, Tid as ExecTid};
use rusty_heap::{HeapTable, Tid, fork_path};
use rusty_mvcc::{Clog, CommandId, HeapTupleHeader, Snapshot, TransactionId};
use rusty_planner::plan::PlanColumn;
use rusty_types::Datum;

use crate::error::SpiBridgeError;

const FSM_SUFFIX: &str = ".fsm";
const TOAST_SUFFIX: &str = ".toast";
const VM_SUFFIX: &str = ".vm";

/// Relations and the MVCC view of one statement, shared by every provider and
/// sink the executor registers.
pub(crate) struct HeapStore {
    /// Heap file of every relation known to the session.
    pub(crate) paths: HashMap<u32, PathBuf>,
    /// Open heap relations.
    pub(crate) relations: BTreeMap<u32, HeapTable>,
    /// Commit log used for visibility.
    pub(crate) clog: Clog,
    /// Snapshot of the running statement.
    pub(crate) snapshot: Snapshot,
    /// Transaction id of the running statement.
    pub(crate) xid: TransactionId,
    /// Command id of the running statement.
    pub(crate) command_id: CommandId,
    /// Relation the modification sink writes to.
    pub(crate) sink_oid: Oid,
    /// Tuples already consumed by the running modification.
    pub(crate) consumed: BTreeSet<Tid>,
    /// Rows inserted by the running statement.
    pub(crate) inserted: u64,
    /// Rows updated by the running statement.
    pub(crate) updated: u64,
    /// Rows deleted by the running statement.
    pub(crate) deleted: u64,
}

impl HeapStore {
    /// Opens a relation on first use.
    pub(crate) fn relation<'a>(
        relations: &'a mut BTreeMap<u32, HeapTable>,
        paths: &HashMap<u32, PathBuf>,
        oid: Oid,
    ) -> Result<&'a mut HeapTable, SpiBridgeError> {
        let key = oid.value();
        if let std::collections::btree_map::Entry::Vacant(entry) = relations.entry(key) {
            let path = paths.get(&key).cloned().ok_or_else(|| {
                SpiBridgeError::Internal(format!("no heap storage registered for relation {oid}"))
            })?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let table = if path.exists() {
                HeapTable::open(&path)?
            } else {
                HeapTable::create(&path)?
            };
            entry.insert(table);
        }
        relations.get_mut(&key).ok_or_else(|| {
            SpiBridgeError::Internal(format!("relation {oid} disappeared from the heap store"))
        })
    }

    /// Finds the heap tuple a modification refers to, skipping rows already
    /// consumed by the same statement.
    fn find_tid(&mut self, row: &[Datum]) -> Result<Tid, SpiBridgeError> {
        let tuples = {
            let table = Self::relation(&mut self.relations, &self.paths, self.sink_oid)?;
            table.scan(&self.snapshot, &self.clog, self.xid)?
        };
        tuples
            .into_iter()
            .find(|tuple| tuple.values == row && !self.consumed.contains(&tuple.tid))
            .map(|tuple| {
                self.consumed.insert(tuple.tid);
                tuple.tid
            })
            .ok_or_else(|| {
                SpiBridgeError::Internal(
                    "the modified row disappeared from the relation".to_owned(),
                )
            })
    }
}

/// Returns the main fork path of a relation inside `data_dir`.
pub(crate) fn relation_path(data_dir: &Path, oid: Oid) -> PathBuf {
    data_dir.join("base").join(oid.value().to_string())
}

/// A [`TableProvider`] over one heap relation.
pub(crate) struct HeapProvider {
    /// Shared statement state.
    pub(crate) store: Rc<RefCell<HeapStore>>,
    /// Relation to scan.
    pub(crate) oid: Oid,
    /// Column names and types.
    pub(crate) schema: Vec<PlanColumn>,
}

impl TableProvider for HeapProvider {
    fn schema(&self) -> Vec<PlanColumn> {
        self.schema.clone()
    }

    fn scan(&self, batch_size: usize) -> Result<Box<dyn TableCursor>, ExecError> {
        let mut store = self.store.borrow_mut();
        let heap = &mut *store;
        let table =
            HeapStore::relation(&mut heap.relations, &heap.paths, self.oid).map_err(exec_bridge)?;
        let tuples = table
            .scan(&heap.snapshot, &heap.clog, heap.xid)
            .map_err(exec_heap)?;
        let types: Vec<u32> = self.schema.iter().map(|column| column.type_oid).collect();
        Ok(Box::new(HeapCursor {
            rows: tuples.iter().map(|tuple| tuple.values.clone()).collect(),
            tids: tuples
                .iter()
                .map(|tuple| encode_heap_tid(tuple.tid))
                .collect(),
            types,
            position: 0,
            batch_size: batch_size.max(1),
        }))
    }
}

/// A [`TableCursor`] over materialized heap rows.
struct HeapCursor {
    rows: Vec<Vec<Datum>>,
    tids: Vec<u64>,
    types: Vec<u32>,
    position: usize,
    batch_size: usize,
}

impl TableCursor for HeapCursor {
    fn next_batch(&mut self) -> Result<Option<Batch>, ExecError> {
        Ok(self.next_batch_with_tids()?.map(|(batch, _)| batch))
    }

    fn next_batch_with_tids(&mut self) -> Result<Option<(Batch, Vec<ExecTid>)>, ExecError> {
        if self.position >= self.rows.len() {
            return Ok(None);
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(self.rows.len());
        let batch = Batch::from_rows(&self.rows[self.position..end], &self.types)?;
        let tids = self.tids[self.position..end]
            .iter()
            .map(|raw| ExecTid::new(*raw))
            .collect();
        self.position = end;
        Ok(Some((batch, tids)))
    }
}

/// Encodes a heap tuple identifier as an executor tuple id.
fn encode_heap_tid(tid: Tid) -> u64 {
    (u64::from(tid.block()) << 16) | u64::from(tid.offset())
}

/// Decodes an executor tuple id into a heap tuple identifier.
fn decode_heap_tid(tid: ExecTid) -> Tid {
    Tid::new((tid.raw() >> 16) as u32, (tid.raw() & 0xffff) as u16)
}

/// A [`TableSink`] that writes through the heap using the statement's MVCC
/// identity.
pub(crate) struct HeapSink {
    /// Shared statement state.
    pub(crate) store: Rc<RefCell<HeapStore>>,
    /// Column names and types of the target relation.
    pub(crate) schema: Vec<PlanColumn>,
}

impl TableSink for HeapSink {
    fn schema(&self) -> Vec<PlanColumn> {
        self.schema.clone()
    }

    fn insert(&mut self, rows: &[Vec<Datum>]) -> Result<Vec<Vec<Datum>>, ExecError> {
        let mut store = self.store.borrow_mut();
        let heap = &mut *store;
        let oid = heap.sink_oid;
        let mut stored = Vec::with_capacity(rows.len());
        for row in rows {
            let table =
                HeapStore::relation(&mut heap.relations, &heap.paths, oid).map_err(exec_bridge)?;
            table
                .insert(HeapTupleHeader::new(heap.xid, heap.command_id), row)
                .map_err(exec_heap)?;
            heap.inserted += 1;
            stored.push(row.clone());
        }
        Ok(stored)
    }

    fn update(&mut self, old: &[Datum], new: Vec<Datum>) -> Result<Vec<Datum>, ExecError> {
        let mut store = self.store.borrow_mut();
        let heap = &mut *store;
        let tid = heap.find_tid(old).map_err(exec_bridge)?;
        let oid = heap.sink_oid;
        let table =
            HeapStore::relation(&mut heap.relations, &heap.paths, oid).map_err(exec_bridge)?;
        table
            .update(tid, heap.xid, heap.command_id, &new)
            .map_err(exec_heap)?;
        heap.updated += 1;
        Ok(new)
    }

    fn delete(&mut self, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        let mut store = self.store.borrow_mut();
        let heap = &mut *store;
        let tid = heap.find_tid(row).map_err(exec_bridge)?;
        let oid = heap.sink_oid;
        let table =
            HeapStore::relation(&mut heap.relations, &heap.paths, oid).map_err(exec_bridge)?;
        table
            .delete(tid, heap.xid, heap.command_id)
            .map_err(exec_heap)?;
        heap.deleted += 1;
        Ok(row.to_vec())
    }

    fn update_at(
        &mut self,
        tid: ExecTid,
        _old: &[Datum],
        new: Vec<Datum>,
    ) -> Result<Vec<Datum>, ExecError> {
        let mut store = self.store.borrow_mut();
        let heap = &mut *store;
        let oid = heap.sink_oid;
        let heap_tid = decode_heap_tid(tid);
        let table =
            HeapStore::relation(&mut heap.relations, &heap.paths, oid).map_err(exec_bridge)?;
        table
            .update(heap_tid, heap.xid, heap.command_id, &new)
            .map_err(exec_heap)?;
        heap.updated += 1;
        Ok(new)
    }

    fn delete_at(&mut self, tid: ExecTid, row: &[Datum]) -> Result<Vec<Datum>, ExecError> {
        let mut store = self.store.borrow_mut();
        let heap = &mut *store;
        let oid = heap.sink_oid;
        let heap_tid = decode_heap_tid(tid);
        let table =
            HeapStore::relation(&mut heap.relations, &heap.paths, oid).map_err(exec_bridge)?;
        table
            .delete(heap_tid, heap.xid, heap.command_id)
            .map_err(exec_heap)?;
        heap.deleted += 1;
        Ok(row.to_vec())
    }
}

/// Converts a bridge error into an executor error.
fn exec_bridge(error: SpiBridgeError) -> ExecError {
    ExecError::Plan(error.message())
}

/// Converts a heap error into an executor error.
fn exec_heap(error: rusty_heap::HeapError) -> ExecError {
    ExecError::Plan(format!("storage error: {error}"))
}

/// Copies the heap forks of `path` into `backup_dir`, naming them by OID.
pub(crate) fn backup_relation(
    path: &Path,
    oid: Oid,
    backup_dir: &Path,
) -> Result<(), SpiBridgeError> {
    let name = oid.value().to_string();
    copy_if_exists(path, &backup_dir.join(&name))?;
    copy_if_exists(
        &fork_path(path, FSM_SUFFIX),
        &backup_dir.join(format!("{name}{FSM_SUFFIX}")),
    )?;
    copy_if_exists(
        &fork_path(path, TOAST_SUFFIX),
        &backup_dir.join(format!("{name}{TOAST_SUFFIX}")),
    )?;
    copy_if_exists(
        &fork_path(path, VM_SUFFIX),
        &backup_dir.join(format!("{name}{VM_SUFFIX}")),
    )?;
    Ok(())
}

/// Restores the heap forks of `path` from `backup_dir`.
pub(crate) fn restore_relation(
    path: &Path,
    oid: Oid,
    backup_dir: &Path,
) -> Result<(), SpiBridgeError> {
    let name = oid.value().to_string();
    restore_if_exists(&backup_dir.join(&name), path)?;
    restore_if_exists(
        &backup_dir.join(format!("{name}{FSM_SUFFIX}")),
        &fork_path(path, FSM_SUFFIX),
    )?;
    restore_if_exists(
        &backup_dir.join(format!("{name}{TOAST_SUFFIX}")),
        &fork_path(path, TOAST_SUFFIX),
    )?;
    restore_if_exists(
        &backup_dir.join(format!("{name}{VM_SUFFIX}")),
        &fork_path(path, VM_SUFFIX),
    )?;
    Ok(())
}

/// Removes the heap forks of a relation.
pub(crate) fn remove_relation_files(path: &Path) -> Result<(), SpiBridgeError> {
    remove_if_exists(path)?;
    remove_if_exists(&fork_path(path, FSM_SUFFIX))?;
    remove_if_exists(&fork_path(path, TOAST_SUFFIX))?;
    remove_if_exists(&fork_path(path, VM_SUFFIX))?;
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<(), SpiBridgeError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SpiBridgeError::Io(error)),
    }
}

fn copy_if_exists(from: &Path, to: &Path) -> Result<(), SpiBridgeError> {
    if from.exists() {
        std::fs::copy(from, to)?;
    }
    Ok(())
}

fn restore_if_exists(from: &Path, to: &Path) -> Result<(), SpiBridgeError> {
    if from.exists() {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(from, to)?;
    }
    Ok(())
}
