//! Shared tuple-liveness rules used by the vacuum driver and bloat estimation.

use rusty_heap::tuple::decode_header;
use rusty_mvcc::{Clog, HeapTupleHeader, Snapshot, TransactionId, TransactionStatus};
use rusty_storage::{LP_REDIRECT, LP_UNUSED, Page};

use crate::error::VacuumError;

/// Resolves the effective status of a tuple's inserting transaction.
///
/// A frozen tuple is treated as committed regardless of the commit log.
pub(crate) fn xmin_status(header: &HeapTupleHeader, clog: &Clog) -> TransactionStatus {
    xmin_status_with(header, |xid| clog.get_status(xid))
}

/// Resolves the inserting transaction's status through a status lookup.
pub(crate) fn xmin_status_with(
    header: &HeapTupleHeader,
    status_of: impl Fn(TransactionId) -> TransactionStatus,
) -> TransactionStatus {
    if header.is_frozen() {
        TransactionStatus::Committed
    } else {
        status_of(header.xmin())
    }
}

/// Returns `true` when no snapshot can ever see this tuple version again.
///
/// A tuple is dead when its inserter aborted, or when its `xmax` committed and
/// is older than the oldest xmin any live snapshot can see. In-progress
/// inserters, in-progress deleters and the current transaction's own deletions
/// are always kept.
pub(crate) fn tuple_dead(
    header: &HeapTupleHeader,
    xmin_status: TransactionStatus,
    clog: &Clog,
    snapshot: &Snapshot,
    current_xid: TransactionId,
    oldest_xmin: TransactionId,
) -> bool {
    tuple_dead_with(
        header,
        xmin_status,
        |xid| clog.get_status(xid),
        snapshot,
        current_xid,
        oldest_xmin,
    )
}

/// Returns `true` when no snapshot can ever see this tuple version again,
/// resolving `xmax` through a status lookup.
pub(crate) fn tuple_dead_with(
    header: &HeapTupleHeader,
    xmin_status: TransactionStatus,
    xmax_status: impl Fn(TransactionId) -> TransactionStatus,
    snapshot: &Snapshot,
    current_xid: TransactionId,
    oldest_xmin: TransactionId,
) -> bool {
    match xmin_status {
        TransactionStatus::Aborted => return true,
        TransactionStatus::InProgress | TransactionStatus::SubCommitted => return false,
        TransactionStatus::Committed => {}
    }
    if !header.has_xmax() {
        return false;
    }
    let xmax = header.xmax();
    if xmax == current_xid || snapshot.xid_in_progress(xmax) {
        return false;
    }
    match xmax_status(xmax) {
        TransactionStatus::Committed => xmax.is_older_than(oldest_xmin),
        _ => false,
    }
}

/// Returns `true` when every tuple on the page is visible to every snapshot.
///
/// Redirect stubs, inserters that are in progress or not yet below
/// `oldest_xmin`, and deleters that did not abort keep a page out of the
/// visibility map. An empty page counts as all-visible.
pub(crate) fn page_all_visible(
    page: &Page,
    clog: &Clog,
    oldest_xmin: TransactionId,
) -> Result<bool, VacuumError> {
    for index in 0..page.item_count() {
        let id = page.item_id(index)?;
        match id.flags() {
            LP_UNUSED => {}
            LP_REDIRECT => return Ok(false),
            _ => {
                let header = decode_header(page.get_item(index)?)?;
                if header.is_frozen() {
                    continue;
                }
                if clog.get_status(header.xmin()) != TransactionStatus::Committed {
                    return Ok(false);
                }
                // A tuple inserted by a transaction newer than the oldest live
                // snapshot is not visible to that snapshot yet.
                if !header.xmin().is_older_than(oldest_xmin) {
                    return Ok(false);
                }
                if header.has_xmax() && clog.get_status(header.xmax()) != TransactionStatus::Aborted
                {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}
