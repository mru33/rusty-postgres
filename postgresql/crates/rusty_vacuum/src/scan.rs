//! Heap scanning for vacuum, with an optional parallel mode.
//!
//! A pass over a block range marks dead line pointers, freezes eligible
//! tuples and records the free space of every page it touched. The serial
//! path resolves transaction status directly from the commit log.
//!
//! The commit log is single-writer and not shareable across threads, so the
//! parallel path works in two stages: worker threads first collect the
//! transaction ids referenced by their block ranges, the coordinator resolves
//! them against the commit log once into a [`StatusMap`], and worker threads
//! then run the pass with their own storage handle over disjoint ranges. The
//! coordinator merges the per-worker counters, dead tuple ids and free-space
//! records.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::thread;

use rusty_heap::{
    PageStore, Tid,
    page::{set_item_id, with_item_mut},
    tuple::{decode_header, overwrite_header},
};
use rusty_mvcc::{Clog, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus};
use rusty_storage::{ItemId, LP_DEAD, LP_NORMAL, LP_REDIRECT, LP_UNUSED};

use crate::error::VacuumError;
use crate::horizon::VacuumHorizon;
use crate::index_vacuum::{IndexTid, index_tid};
use crate::liveness::{tuple_dead_with, xmin_status_with};
use crate::stats::VacuumStats;

/// Immutable inputs shared by every worker of one heap pass.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PassContext<'a> {
    pub path: &'a Path,
    pub current_xid: TransactionId,
    pub oldest_xmin: TransactionId,
    pub aggressive: bool,
    pub horizon: &'a VacuumHorizon,
}

/// A source of transaction outcomes for tuple classification.
pub(crate) trait StatusSource {
    /// Returns the outcome recorded for `xid`.
    fn status(&self, xid: TransactionId) -> TransactionStatus;
}

impl StatusSource for Clog {
    fn status(&self, xid: TransactionId) -> TransactionStatus {
        self.get_status(xid)
    }
}

/// An immutable snapshot of the transaction outcomes referenced by a scan.
#[derive(Debug, Default, Clone)]
pub(crate) struct StatusMap {
    statuses: BTreeMap<u32, TransactionStatus>,
}

impl StatusMap {
    fn from_clog(clog: &Clog, xids: &BTreeSet<TransactionId>) -> Self {
        let statuses = xids
            .iter()
            .map(|xid| (xid.as_u32(), clog.get_status(*xid)))
            .collect();
        Self { statuses }
    }
}

impl StatusSource for StatusMap {
    fn status(&self, xid: TransactionId) -> TransactionStatus {
        self.statuses
            .get(&xid.as_u32())
            .copied()
            .unwrap_or(TransactionStatus::InProgress)
    }
}

/// Result of one heap pass over a block range.
#[derive(Debug, Default)]
pub(crate) struct HeapPassOutcome {
    /// Worker partitions that produced this result.
    pub workers: usize,
    /// Counters.
    pub stats: VacuumStats,
    /// Dead tuple identifiers, unsorted across workers.
    pub dead_tids: Vec<IndexTid>,
    /// Free space recorded per block.
    pub free_space: Vec<(u32, u16)>,
    /// Smallest xmin of a tuple that was neither frozen nor removed.
    pub oldest_unfrozen: Option<TransactionId>,
}

impl HeapPassOutcome {
    fn merge(&mut self, other: Self) {
        self.workers = self.workers.max(other.workers);
        self.stats.merge(&other.stats);
        self.dead_tids.extend(other.dead_tids);
        self.free_space.extend(other.free_space);
        self.oldest_unfrozen = match (self.oldest_unfrozen, other.oldest_unfrozen) {
            (Some(left), Some(right)) => Some(if left.is_older_than(right) {
                left
            } else {
                right
            }),
            (left, right) => left.or(right),
        };
    }
}

/// Runs one heap pass over `0..blocks` on the calling thread.
pub(crate) fn heap_pass(
    context: &PassContext<'_>,
    snapshot: &Snapshot,
    clog: &Clog,
    blocks: u32,
) -> Result<HeapPassOutcome, VacuumError> {
    let mut outcome = heap_pass_range(context, snapshot, clog, 0, blocks)?;
    outcome.workers = 1;
    Ok(outcome)
}

/// Runs one heap pass over `0..blocks` on `workers` threads.
///
/// With one worker, or an empty relation, this is the serial pass.
pub(crate) fn parallel_heap_pass(
    context: &PassContext<'_>,
    snapshot: &Snapshot,
    clog: &Clog,
    blocks: u32,
    workers: usize,
) -> Result<HeapPassOutcome, VacuumError> {
    if blocks == 0 {
        return heap_pass(context, snapshot, clog, blocks);
    }
    let workers = workers.clamp(1, blocks as usize);
    if workers <= 1 {
        return heap_pass(context, snapshot, clog, blocks);
    }
    let ranges = block_ranges(blocks, workers);

    // Stage one: collect every referenced transaction id without touching the
    // single-writer commit log from more than one place.
    let xids = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(ranges.len());
        for &(start, end) in &ranges {
            let path = context.path;
            handles.push(scope.spawn(move || collect_xids_range(path, start, end)));
        }
        let mut all = BTreeSet::new();
        for handle in handles {
            match handle.join() {
                Ok(Ok(part)) => all.extend(part),
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    return Err(VacuumError::Config(
                        "heap scan worker panicked while collecting xids".into(),
                    ));
                }
            }
        }
        Ok::<_, VacuumError>(all)
    })?;
    let statuses = StatusMap::from_clog(clog, &xids);

    // Stage two: run the pass with an immutable status view in every worker.
    let mut merged = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(ranges.len());
        for &(start, end) in &ranges {
            let snapshot = snapshot.clone();
            let statuses = &statuses;
            let context = *context;
            handles.push(
                scope.spawn(move || heap_pass_range(&context, &snapshot, statuses, start, end)),
            );
        }
        let mut merged = HeapPassOutcome::default();
        for handle in handles {
            match handle.join() {
                Ok(Ok(part)) => merged.merge(part),
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    return Err(VacuumError::Config(
                        "heap scan worker panicked during vacuum".into(),
                    ));
                }
            }
        }
        Ok::<_, VacuumError>(merged)
    })?;
    merged.workers = ranges.len();
    Ok(merged)
}

fn block_ranges(blocks: u32, workers: usize) -> Vec<(u32, u32)> {
    let workers = u32::try_from(workers).unwrap_or(u32::MAX).max(1);
    let chunk = blocks.div_ceil(workers);
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < blocks {
        let end = start.saturating_add(chunk).min(blocks);
        ranges.push((start, end));
        start = end;
    }
    ranges
}

fn heap_pass_range<S: StatusSource>(
    context: &PassContext<'_>,
    snapshot: &Snapshot,
    statuses: &S,
    start: u32,
    end: u32,
) -> Result<HeapPassOutcome, VacuumError> {
    let store = PageStore::open(context.path)?;
    let mut outcome = HeapPassOutcome::default();
    for block in start..end {
        outcome.stats.pages_scanned += 1;
        let mut page = store.read(block)?;
        page.validate()?;
        let count = page.item_count();
        for index in 0..count {
            let id = page.item_id(index)?;
            let offset = u16::try_from(index)
                .map_err(|_| VacuumError::Config("line pointer index exceeds u16".into()))?;
            if id.flags() == LP_DEAD {
                outcome.dead_tids.push(index_tid(Tid::new(block, offset)));
                continue;
            }
            if matches!(id.flags(), LP_UNUSED | LP_REDIRECT) {
                continue;
            }
            let header = decode_header(page.get_item(index)?)?;
            let status = xmin_status_with(&header, |xid| statuses.status(xid));
            if tuple_dead_with(
                &header,
                status,
                |xid| statuses.status(xid),
                snapshot,
                context.current_xid,
                context.oldest_xmin,
            ) {
                let marker = ItemId::encode(id.offset(), id.length(), LP_DEAD)?;
                set_item_id(&mut page, index, marker)?;
                outcome.stats.tuples_removed += 1;
                outcome.stats.bytes_reclaimed += u64::from(id.length());
                outcome.dead_tids.push(index_tid(Tid::new(block, offset)));
                continue;
            }
            if header.is_frozen() {
                continue;
            }
            let freezable = if context.aggressive {
                aggressive_freeze_candidate(&header, status, snapshot, context.current_xid)
            } else {
                status == TransactionStatus::Committed && context.horizon.can_freeze(header.xmin())
            };
            if freezable {
                let mut frozen = header;
                frozen.mark_frozen();
                with_item_mut(&mut page, index, |bytes| overwrite_header(bytes, &frozen))?;
                outcome.stats.tuples_frozen += 1;
            } else {
                outcome.oldest_unfrozen = Some(match outcome.oldest_unfrozen {
                    Some(current) if current.is_older_than(header.xmin()) => current,
                    _ => header.xmin(),
                });
            }
        }
        store.write(block, &page)?;
        outcome
            .free_space
            .push((block, u16::try_from(page.free_space()).unwrap_or(u16::MAX)));
    }
    Ok(outcome)
}

fn aggressive_freeze_candidate(
    header: &HeapTupleHeader,
    status: TransactionStatus,
    snapshot: &Snapshot,
    current_xid: TransactionId,
) -> bool {
    status == TransactionStatus::Committed
        && header.xmin() != current_xid
        && !snapshot.xid_in_progress(header.xmin())
        && header.xmin().is_older_than(snapshot.xmax())
}

fn collect_xids_range(
    path: &Path,
    start: u32,
    end: u32,
) -> Result<BTreeSet<TransactionId>, VacuumError> {
    let store = PageStore::open(path)?;
    let mut xids = BTreeSet::new();
    for block in start..end {
        let page = store.read(block)?;
        page.validate()?;
        for index in 0..page.item_count() {
            let id = page.item_id(index)?;
            if id.flags() != LP_NORMAL {
                continue;
            }
            let header = decode_header(page.get_item(index)?)?;
            if !header.is_frozen() {
                xids.insert(header.xmin());
            }
            if header.has_xmax() {
                xids.insert(header.xmax());
            }
        }
    }
    Ok(xids)
}
