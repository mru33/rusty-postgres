//! Heap tuple headers and MVCC visibility.
//!
//! This is *our own* tuple format, not PostgreSQL's byte layout: a
//! [`HeapTupleHeader`] is a plain Rust struct with `xmin`, `xmax`, a command id
//! and an [`InfoMask`]. The on-disk encoding of heap tuples lives in the
//! storage/executor layers; MVCC only needs these fields.
//!
//! [`HeapTupleHeader::visibility`] implements the `HeapTupleSatisfiesMVCC`
//! rules against a [`Snapshot`] and the [`Clog`], including the special cases
//! for the transaction's own changes:
//!
//! * a tuple inserted by the current transaction is visible only when its
//!   command id is older than the snapshot's `curcid`;
//! * a tuple deleted by the current transaction is invisible only when the
//!   deleting command is older than `curcid`.

use std::fmt;

use crate::clog::{Clog, TransactionStatus};
use crate::snapshot::Snapshot;
use crate::xid::{CommandId, TransactionId};

/// Bit flags describing what a tuple header carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct InfoMask(u8);

impl InfoMask {
    /// No flags set.
    pub const EMPTY: Self = Self(0);
    /// `xmax` is valid.
    pub const HAS_XMAX: Self = Self(1 << 0);
    /// The tuple was superseded by an update.
    pub const UPDATED: Self = Self(1 << 1);
    /// The tuple was deleted.
    pub const DELETED: Self = Self(1 << 2);
    /// The inserting transaction is frozen.
    pub const FROZEN: Self = Self(1 << 3);

    /// Builds a mask from raw bits.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Returns the raw bits.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` when every flag in `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Sets every flag in `other`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Clears every flag in `other`.
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// Returns the union of both masks.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOr for InfoMask {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl fmt::Display for InfoMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:02x}", self.0)
    }
}

/// Whether a tuple is visible to a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Visibility {
    /// The tuple's changes are committed and visible.
    Visible,
    /// The tuple's changes are final but not visible (aborted, deleted or
    /// written by a later command of the current transaction).
    NotVisible,
    /// The outcome depends on a transaction that is still running.
    InProgress,
}

/// A multi-transaction id.
///
/// Multixacts (several transactions locking or updating one tuple) are not
/// implemented yet; this type only reserves the API. Every operation that
/// would need real multixact data returns [`crate::MvccError::Unsupported`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MultiXactId(u32);

impl MultiXactId {
    /// The invalid multixact id (0).
    pub const INVALID: Self = Self(0);

    /// Builds a multixact id from its raw representation.
    #[must_use]
    pub const fn from_u32(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the raw 32-bit representation.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns the transaction members of this multixact.
    ///
    /// # Errors
    ///
    /// Always returns [`crate::MvccError::Unsupported`]: multixact storage is
    /// not implemented.
    pub fn members(self) -> Result<Vec<TransactionId>, crate::MvccError> {
        Err(crate::MvccError::Unsupported(format!(
            "multixact {} membership",
            self.0
        )))
    }
}

impl fmt::Display for MultiXactId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Header fields of one heap tuple that MVCC cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapTupleHeader {
    xmin: TransactionId,
    xmax: TransactionId,
    cid: CommandId,
    infomask: InfoMask,
}

impl HeapTupleHeader {
    /// Creates the header of a freshly inserted tuple.
    #[must_use]
    pub fn new(xmin: TransactionId, cid: CommandId) -> Self {
        Self {
            xmin,
            xmax: TransactionId::INVALID,
            cid,
            infomask: InfoMask::EMPTY,
        }
    }

    /// Returns the inserting transaction id.
    #[must_use]
    pub fn xmin(&self) -> TransactionId {
        self.xmin
    }

    /// Returns the deleting/updating transaction id.
    #[must_use]
    pub fn xmax(&self) -> TransactionId {
        self.xmax
    }

    /// Returns the command id of the last change.
    #[must_use]
    pub fn cid(&self) -> CommandId {
        self.cid
    }

    /// Returns the info mask.
    #[must_use]
    pub fn infomask(&self) -> InfoMask {
        self.infomask
    }

    /// Returns `true` when `xmax` is valid.
    #[must_use]
    pub fn has_xmax(&self) -> bool {
        self.infomask.contains(InfoMask::HAS_XMAX)
    }

    /// Returns `true` when the tuple was updated.
    #[must_use]
    pub fn is_updated(&self) -> bool {
        self.infomask.contains(InfoMask::UPDATED)
    }

    /// Returns `true` when the tuple was deleted.
    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.infomask.contains(InfoMask::DELETED)
    }

    /// Returns `true` when the inserting transaction is frozen.
    #[must_use]
    pub fn is_frozen(&self) -> bool {
        self.infomask.contains(InfoMask::FROZEN)
    }

    /// Marks the tuple as updated by `xmax` in command `cid`.
    pub fn mark_updated(&mut self, xmax: TransactionId, cid: CommandId) {
        self.xmax = xmax;
        self.cid = cid;
        self.infomask.insert(InfoMask::HAS_XMAX | InfoMask::UPDATED);
    }

    /// Marks the tuple as deleted by `xmax` in command `cid`.
    pub fn mark_deleted(&mut self, xmax: TransactionId, cid: CommandId) {
        self.xmax = xmax;
        self.cid = cid;
        self.infomask.insert(InfoMask::HAS_XMAX | InfoMask::DELETED);
    }

    /// Marks the inserting transaction as frozen.
    ///
    /// A frozen tuple is visible regardless of the commit log, which is what
    /// lets vacuum discard the old transaction status.
    pub fn mark_frozen(&mut self) {
        self.infomask.insert(InfoMask::FROZEN);
    }

    /// Computes visibility against `snapshot` and `clog`.
    ///
    /// `current_xid` is the xid of the transaction doing the lookup (or
    /// [`TransactionId::INVALID`] outside a transaction); it selects the
    /// "own transaction" rules. Subtransaction ids should be resolved to the
    /// caller's own xid set by the caller when needed.
    #[must_use]
    pub fn visibility(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Visibility {
        // Check the inserting transaction first.
        if self.is_frozen() || self.xmin == TransactionId::FROZEN {
            // Frozen tuples are visible from the xmin side.
        } else if self.xmin == current_xid {
            // Inserted by this transaction: only earlier commands are visible.
            if snapshot.takes_effect_after(self.cid) {
                return Visibility::NotVisible;
            }
        } else if snapshot.xid_in_progress(self.xmin) {
            return Visibility::InProgress;
        } else {
            match clog.get_status(self.xmin) {
                TransactionStatus::Committed => {}
                TransactionStatus::Aborted => return Visibility::NotVisible,
                TransactionStatus::InProgress | TransactionStatus::SubCommitted => {
                    return Visibility::InProgress;
                }
            }
        }

        // The insertion is visible; now check for a deletion or update.
        if !self.has_xmax() {
            return Visibility::Visible;
        }
        if self.xmax == current_xid {
            // Deleted/updated by this transaction: effective only for earlier
            // commands.
            return if snapshot.takes_effect_after(self.cid) {
                Visibility::Visible
            } else {
                Visibility::NotVisible
            };
        }
        if snapshot.xid_in_progress(self.xmax) {
            // The deleting transaction has not finished: the tuple stays
            // visible to this snapshot.
            return Visibility::Visible;
        }
        match clog.get_status(self.xmax) {
            TransactionStatus::Committed => Visibility::NotVisible,
            TransactionStatus::Aborted
            | TransactionStatus::InProgress
            | TransactionStatus::SubCommitted => Visibility::Visible,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HeapTupleHeader, InfoMask, MultiXactId, Visibility};
    use crate::clog::{Clog, TransactionStatus};
    use crate::snapshot::Snapshot;
    use crate::xid::{CommandId, TransactionId};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    fn cid(raw: u32) -> CommandId {
        CommandId::from_u32(raw)
    }

    fn snapshot(curcid: u32) -> Snapshot {
        Snapshot::new(xid(5), xid(100), vec![], cid(curcid))
    }

    fn clog_with(entries: &[(u32, TransactionStatus)]) -> Clog {
        let mut clog = Clog::in_memory();
        for &(raw, status) in entries {
            clog.set_status(xid(raw), status).unwrap();
        }
        clog
    }

    #[test]
    fn insert_by_committed_is_visible() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let tuple = HeapTupleHeader::new(xid(10), cid(0));
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn insert_by_aborted_is_not_visible() {
        let clog = clog_with(&[(10, TransactionStatus::Aborted)]);
        let tuple = HeapTupleHeader::new(xid(10), cid(0));
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::NotVisible
        );
    }

    #[test]
    fn insert_in_progress_is_in_progress() {
        let clog = Clog::in_memory();
        let tuple = HeapTupleHeader::new(xid(10), cid(0));
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::InProgress
        );
    }

    #[test]
    fn insert_by_future_transaction_is_in_progress() {
        let clog = clog_with(&[(150, TransactionStatus::Committed)]);
        let tuple = HeapTupleHeader::new(xid(150), cid(0));
        // xmax is 100, so xid 150 is "not started" for this snapshot.
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::InProgress
        );
    }

    #[test]
    fn insert_by_xip_member_is_in_progress() {
        let snap = Snapshot::new(xid(5), xid(100), vec![xid(10)], cid(0));
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let tuple = HeapTupleHeader::new(xid(10), cid(0));
        assert_eq!(
            tuple.visibility(&snap, &clog, TransactionId::INVALID),
            Visibility::InProgress,
            "the snapshot remembers it was running even though it committed later"
        );
    }

    #[test]
    fn insert_by_self_obeys_command_boundary() {
        let clog = Clog::in_memory();
        let current = xid(10);
        let tuple = HeapTupleHeader::new(current, cid(2));
        assert_eq!(
            tuple.visibility(&snapshot(3), &clog, current),
            Visibility::Visible
        );
        assert_eq!(
            tuple.visibility(&snapshot(2), &clog, current),
            Visibility::NotVisible
        );
        assert_eq!(
            tuple.visibility(&snapshot(1), &clog, current),
            Visibility::NotVisible
        );
    }

    #[test]
    fn delete_by_committed_hides_tuple() {
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (20, TransactionStatus::Committed),
        ]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_deleted(xid(20), cid(1));
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::NotVisible
        );
    }

    #[test]
    fn delete_by_aborted_keeps_tuple_visible() {
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (20, TransactionStatus::Aborted),
        ]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_deleted(xid(20), cid(1));
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn delete_in_progress_keeps_tuple_visible() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_deleted(xid(20), cid(1));
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn delete_by_self_obeys_command_boundary() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let current = xid(20);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_deleted(current, cid(2));
        assert_eq!(
            tuple.visibility(&snapshot(2), &clog, current),
            Visibility::Visible,
            "the deletion command is still running"
        );
        assert_eq!(
            tuple.visibility(&snapshot(3), &clog, current),
            Visibility::NotVisible,
            "the deletion command already ran"
        );
    }

    #[test]
    fn frozen_tuple_is_visible() {
        let clog = Clog::in_memory();
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_frozen();
        assert!(tuple.is_frozen());
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn update_chain_old_and_new_tuple() {
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (20, TransactionStatus::Committed),
        ]);
        let snap = snapshot(0);
        let old = {
            let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
            tuple.mark_updated(xid(20), cid(1));
            tuple
        };
        let new = HeapTupleHeader::new(xid(20), cid(1));
        assert_eq!(
            old.visibility(&snap, &clog, TransactionId::INVALID),
            Visibility::NotVisible
        );
        assert_eq!(
            new.visibility(&snap, &clog, TransactionId::INVALID),
            Visibility::Visible
        );
        assert!(old.is_updated());
        assert!(!new.has_xmax());
    }

    #[test]
    fn update_by_in_progress_keeps_old_tuple_visible() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let mut old = HeapTupleHeader::new(xid(10), cid(0));
        old.mark_updated(xid(20), cid(1));
        assert_eq!(
            old.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn infomask_flags_compose() {
        let mask = InfoMask::HAS_XMAX | InfoMask::UPDATED;
        assert!(mask.contains(InfoMask::HAS_XMAX));
        assert!(mask.contains(InfoMask::HAS_XMAX | InfoMask::UPDATED));
        assert!(!mask.contains(InfoMask::DELETED));
        assert_eq!(mask.bits(), 0b011);
        let mut mask = mask;
        mask.insert(InfoMask::DELETED);
        assert!(mask.contains(InfoMask::DELETED));
        mask.remove(InfoMask::UPDATED);
        assert!(!mask.contains(InfoMask::UPDATED));
        assert_eq!(InfoMask::EMPTY.to_string(), "0x00");
    }

    #[test]
    fn multixact_paths_are_unsupported() {
        let multi = MultiXactId::from_u32(7);
        assert_eq!(multi.as_u32(), 7);
        assert_eq!(MultiXactId::INVALID.as_u32(), 0);
        assert_eq!(multi.to_string(), "7");
        assert!(matches!(
            multi.members(),
            Err(crate::MvccError::Unsupported(_))
        ));
    }
}
