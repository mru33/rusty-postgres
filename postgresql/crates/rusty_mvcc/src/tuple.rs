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
//!
//! When `xmax` is a multixact, [`HeapTupleHeader::visibility_with_multixact`]
//! looks up its members: pure lockers never hide a tuple, while an update or
//! delete member decides visibility by its commit status.

use std::cell::Cell;
use std::fmt;

use crate::clog::{Clog, TransactionStatus};
use crate::multixact::{MultiXactId, MultiXactStore};
use crate::snapshot::Snapshot;
use crate::xid::{CommandId, TransactionId};

/// Bit flags describing what a tuple header carries.
///
/// The low bits are structural flags. The hint bits
/// ([`InfoMask::XMIN_COMMITTED`] and friends) are a best-effort cache of commit
/// log answers: they are set when visibility consults the clog, are not
/// WAL-logged, and may be lost when the tuple is not written back. Correctness
/// never depends on them, because a hint is only trusted when the snapshot
/// proves the transaction already finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct InfoMask(u16);

impl InfoMask {
    /// No flags set.
    pub const EMPTY: Self = Self(0);
    /// `xmax` is valid.
    pub const HAS_XMAX: Self = Self(1 << 0);
    /// The tuple was superseded by an update.
    pub const UPDATED: Self = Self(1 << 1);
    /// The same bit as [`InfoMask::UPDATED`], named after PostgreSQL's
    /// `HEAP_XMAX_IS_UPDATED` test for multixact members.
    pub const IS_UPDATED: Self = Self::UPDATED;
    /// The tuple was deleted.
    pub const DELETED: Self = Self(1 << 2);
    /// The inserting transaction is frozen.
    pub const FROZEN: Self = Self(1 << 3);
    /// `xmax` is a multixact id rather than a transaction id.
    pub const IS_MULTI: Self = Self(1 << 4);
    /// The multixact contains at least one shared locker.
    pub const IS_SHARED: Self = Self(1 << 5);
    /// The multixact contains at least one key-share locker.
    pub const IS_KEYSHARE: Self = Self(1 << 6);
    /// Hint: `xmin` is known to have committed.
    pub const XMIN_COMMITTED: Self = Self(1 << 7);
    /// Hint: `xmin` is known to have aborted.
    pub const XMIN_ABORTED: Self = Self(1 << 8);
    /// Hint: `xmax` is known to have committed.
    pub const XMAX_COMMITTED: Self = Self(1 << 9);
    /// Hint: `xmax` is known to have aborted.
    pub const XMAX_ABORTED: Self = Self(1 << 10);

    /// Builds a mask from raw bits.
    #[must_use]
    pub const fn from_bits(bits: u16) -> Self {
        Self(bits)
    }

    /// Returns the raw bits.
    #[must_use]
    pub const fn bits(self) -> u16 {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Xmax {
    None,
    Xid(TransactionId),
    Multi(MultiXactId),
}

/// Header fields of one heap tuple that MVCC cares about.
#[derive(Debug, Clone)]
pub struct HeapTupleHeader {
    xmin: TransactionId,
    xmax: Xmax,
    /// Command id that inserted the tuple (`cmin`).
    cmin: CommandId,
    /// Command id of the latest update or delete (`cmax`), when known.
    ///
    /// The on-disk format stores a single command id, so a decoded tuple
    /// carries only `cmin`. In memory the two are tracked separately, which is
    /// what makes a tuple updated earlier in the same command stay visible.
    cmax: Option<CommandId>,
    infomask: InfoMask,
    hints: Cell<InfoMask>,
}

impl PartialEq for HeapTupleHeader {
    fn eq(&self, other: &Self) -> bool {
        self.xmin == other.xmin
            && self.xmax == other.xmax
            && self.cid() == other.cid()
            && self.infomask == other.infomask
    }
}

impl Eq for HeapTupleHeader {}

impl HeapTupleHeader {
    /// Creates the header of a freshly inserted tuple.
    #[must_use]
    pub fn new(xmin: TransactionId, cid: CommandId) -> Self {
        Self {
            xmin,
            xmax: Xmax::None,
            cmin: cid,
            cmax: None,
            infomask: InfoMask::EMPTY,
            hints: Cell::new(InfoMask::EMPTY),
        }
    }

    /// Returns the inserting transaction id.
    #[must_use]
    pub fn xmin(&self) -> TransactionId {
        self.xmin
    }

    /// Returns the deleting/updating transaction id, or
    /// [`TransactionId::INVALID`] when `xmax` is absent or a multixact.
    #[must_use]
    pub fn xmax(&self) -> TransactionId {
        match self.xmax {
            Xmax::Xid(xid) => xid,
            Xmax::None | Xmax::Multi(_) => TransactionId::INVALID,
        }
    }

    /// Returns the multixact id when `xmax` is a multixact.
    #[must_use]
    pub fn xmax_multi(&self) -> Option<MultiXactId> {
        match self.xmax {
            Xmax::Multi(mxid) => Some(mxid),
            Xmax::None | Xmax::Xid(_) => None,
        }
    }

    /// Returns the command id of the last change.
    #[must_use]
    pub fn cid(&self) -> CommandId {
        self.cmax.unwrap_or(self.cmin)
    }

    /// Returns the command id that inserted the tuple.
    #[must_use]
    pub fn cmin(&self) -> CommandId {
        self.cmin
    }

    /// Returns the command id of the latest update or delete, when known.
    #[must_use]
    pub fn cmax(&self) -> Option<CommandId> {
        self.cmax
    }

    /// Returns the info mask.
    #[must_use]
    pub fn infomask(&self) -> InfoMask {
        self.infomask
    }

    /// Returns the hint bits currently cached on this header.
    #[must_use]
    pub fn hints(&self) -> InfoMask {
        self.hints.get()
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

    /// Returns `true` when `xmax` is a multixact.
    #[must_use]
    pub fn is_multi(&self) -> bool {
        self.infomask.contains(InfoMask::IS_MULTI)
    }

    /// Replaces the inserting transaction id.
    ///
    /// Used when undoing an insert by attributing the tuple to an aborted
    /// transaction.
    pub fn set_xmin(&mut self, xmin: TransactionId) {
        self.xmin = xmin;
    }

    /// Replaces the command id of the inserted version.
    ///
    /// Used when restoring a tuple after rolling back an update or delete.
    pub fn set_cmin(&mut self, cmin: CommandId) {
        self.cmin = cmin;
    }

    /// Clears the deletion/update marker and its hint bits.
    ///
    /// Used when rolling back an update or delete to a savepoint.
    pub fn clear_xmax(&mut self) {
        self.xmax = Xmax::None;
        self.cmax = None;
        self.infomask.remove(
            InfoMask::HAS_XMAX
                | InfoMask::UPDATED
                | InfoMask::DELETED
                | InfoMask::IS_MULTI
                | InfoMask::IS_SHARED
                | InfoMask::IS_KEYSHARE,
        );
        self.clear_xmax_hints();
    }

    /// Marks the tuple as updated by `xmax` in command `cid`.
    pub fn mark_updated(&mut self, xmax: TransactionId, cid: CommandId) {
        self.xmax = Xmax::Xid(xmax);
        self.cmax = Some(cid);
        self.infomask.insert(InfoMask::HAS_XMAX | InfoMask::UPDATED);
        self.clear_xmax_hints();
    }

    /// Marks the tuple as deleted by `xmax` in command `cid`.
    pub fn mark_deleted(&mut self, xmax: TransactionId, cid: CommandId) {
        self.xmax = Xmax::Xid(xmax);
        self.cmax = Some(cid);
        self.infomask.insert(InfoMask::HAS_XMAX | InfoMask::DELETED);
        self.clear_xmax_hints();
    }

    /// Records a multixact in `xmax` with the lock/update flags that describe
    /// its members.
    pub fn mark_multixact(&mut self, mxid: MultiXactId, cid: CommandId, flags: InfoMask) {
        self.xmax = Xmax::Multi(mxid);
        self.cmax = Some(cid);
        self.infomask
            .insert(InfoMask::HAS_XMAX | InfoMask::IS_MULTI | flags);
        self.clear_xmax_hints();
    }

    /// Marks the inserting transaction as frozen.
    pub fn mark_frozen(&mut self) {
        self.infomask.insert(InfoMask::FROZEN);
    }

    fn clear_xmax_hints(&self) {
        let mut hints = self.hints.get();
        hints.remove(InfoMask::XMAX_COMMITTED | InfoMask::XMAX_ABORTED);
        self.hints.set(hints);
    }

    /// Computes visibility against `snapshot` and `clog` without multixact
    /// data.
    ///
    /// A tuple whose `xmax` is a multixact reports
    /// [`Visibility::InProgress`] because its members cannot be resolved.
    #[must_use]
    pub fn visibility(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        current_xid: TransactionId,
    ) -> Visibility {
        self.visibility_inner(snapshot, clog, None, current_xid)
    }

    /// Computes visibility against `snapshot`, `clog` and a multixact store.
    ///
    /// `current_xid` is the xid of the transaction doing the lookup (or
    /// [`TransactionId::INVALID`] outside a transaction); it selects the
    /// "own transaction" rules.
    #[must_use]
    pub fn visibility_with_multixact(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        multixact: &MultiXactStore,
        current_xid: TransactionId,
    ) -> Visibility {
        self.visibility_inner(snapshot, clog, Some(multixact), current_xid)
    }

    fn visibility_inner(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        multixact: Option<&MultiXactStore>,
        current_xid: TransactionId,
    ) -> Visibility {
        // Check the inserting transaction first.
        if self.is_frozen() || self.xmin == TransactionId::FROZEN {
            // Frozen tuples are visible from the xmin side.
        } else if self.xmin == current_xid {
            // Inserted by this transaction: only earlier commands are visible.
            // The insert command is `cmin`, not the command of a later update.
            if snapshot.takes_effect_after(self.cmin) {
                return Visibility::NotVisible;
            }
        } else if let Some(status) = self.xmin_hint(snapshot) {
            match status {
                TransactionStatus::Committed => {}
                TransactionStatus::Aborted => return Visibility::NotVisible,
                TransactionStatus::InProgress | TransactionStatus::SubCommitted => {
                    return Visibility::InProgress;
                }
            }
        } else if snapshot.xid_in_progress(self.xmin) {
            return Visibility::InProgress;
        } else {
            let status = clog.get_status(self.xmin);
            self.set_xmin_hint(status);
            match status {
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
        match self.xmax {
            Xmax::None => Visibility::Visible,
            Xmax::Xid(xmax) => self.xmax_visibility(snapshot, clog, xmax, current_xid),
            Xmax::Multi(mxid) => {
                self.multixact_visibility(snapshot, clog, multixact, mxid, current_xid)
            }
        }
    }

    fn xmax_visibility(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        xmax: TransactionId,
        current_xid: TransactionId,
    ) -> Visibility {
        if xmax == current_xid {
            // Deleted/updated by this transaction: effective only for earlier
            // commands.
            return if snapshot.takes_effect_after(self.cid()) {
                Visibility::Visible
            } else {
                Visibility::NotVisible
            };
        }
        if let Some(status) = self.xmax_hint(snapshot) {
            return match status {
                TransactionStatus::Committed => Visibility::NotVisible,
                TransactionStatus::Aborted
                | TransactionStatus::InProgress
                | TransactionStatus::SubCommitted => Visibility::Visible,
            };
        }
        if snapshot.xid_in_progress(xmax) {
            // The deleting transaction has not finished: the tuple stays
            // visible to this snapshot.
            return Visibility::Visible;
        }
        let status = clog.get_status(xmax);
        self.set_xmax_hint(status);
        match status {
            TransactionStatus::Committed => Visibility::NotVisible,
            TransactionStatus::Aborted
            | TransactionStatus::InProgress
            | TransactionStatus::SubCommitted => Visibility::Visible,
        }
    }

    fn hint_status(&self, committed: InfoMask, aborted: InfoMask) -> Option<TransactionStatus> {
        let hints = self.hints.get();
        match (hints.contains(committed), hints.contains(aborted)) {
            (true, false) => Some(TransactionStatus::Committed),
            (false, true) => Some(TransactionStatus::Aborted),
            _ => None,
        }
    }

    fn xmin_hint(&self, snapshot: &Snapshot) -> Option<TransactionStatus> {
        if snapshot.xid_in_progress(self.xmin) {
            return None;
        }
        self.hint_status(InfoMask::XMIN_COMMITTED, InfoMask::XMIN_ABORTED)
    }

    fn xmax_hint(&self, snapshot: &Snapshot) -> Option<TransactionStatus> {
        let xmax = self.xmax();
        if self.is_multi() || snapshot.xid_in_progress(xmax) {
            return None;
        }
        self.hint_status(InfoMask::XMAX_COMMITTED, InfoMask::XMAX_ABORTED)
    }

    fn set_xmin_hint(&self, status: TransactionStatus) {
        let bit = match status {
            TransactionStatus::Committed => InfoMask::XMIN_COMMITTED,
            TransactionStatus::Aborted => InfoMask::XMIN_ABORTED,
            _ => return,
        };
        self.hints.set(self.hints.get() | bit);
    }

    fn set_xmax_hint(&self, status: TransactionStatus) {
        let bit = match status {
            TransactionStatus::Committed => InfoMask::XMAX_COMMITTED,
            TransactionStatus::Aborted => InfoMask::XMAX_ABORTED,
            _ => return,
        };
        self.hints.set(self.hints.get() | bit);
    }

    fn multixact_visibility(
        &self,
        snapshot: &Snapshot,
        clog: &Clog,
        multixact: Option<&MultiXactStore>,
        mxid: MultiXactId,
        current_xid: TransactionId,
    ) -> Visibility {
        let Some(store) = multixact else {
            return Visibility::InProgress;
        };
        let Some(members) = store.members(mxid) else {
            return Visibility::InProgress;
        };

        // Pure lockers never make a tuple invisible.
        let updater = members.iter().find(|member| member.status.is_update());
        if !self.infomask.contains(InfoMask::IS_UPDATED) && updater.is_none() {
            return Visibility::Visible;
        }
        let Some(updater) = updater else {
            return Visibility::InProgress;
        };

        if updater.xid == current_xid {
            return if snapshot.takes_effect_after(self.cid()) {
                Visibility::Visible
            } else {
                Visibility::NotVisible
            };
        }
        if snapshot.xid_in_progress(updater.xid) {
            // The update that produced this multixact was still running when
            // the snapshot was taken (or had not started yet): the tuple is
            // not deleted from that snapshot's point of view.
            return Visibility::Visible;
        }
        match clog.get_status(updater.xid) {
            TransactionStatus::Committed => Visibility::NotVisible,
            TransactionStatus::Aborted => Visibility::Visible,
            TransactionStatus::InProgress | TransactionStatus::SubCommitted => {
                Visibility::InProgress
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HeapTupleHeader, InfoMask, Visibility};
    use crate::clog::{Clog, TransactionStatus};
    use crate::multixact::{MultiXactId, MultiXactMember, MultiXactStatus, MultiXactStore};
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
        let clog = Clog::in_memory();
        for &(raw, status) in entries {
            clog.set_status(xid(raw), status).unwrap();
        }
        clog
    }

    fn multi_store(members: &[MultiXactMember]) -> (MultiXactStore, super::MultiXactId) {
        let store = MultiXactStore::in_memory();
        let id = store.create(members).unwrap();
        (store, id)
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
            Visibility::InProgress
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
            Visibility::Visible
        );
        assert_eq!(
            tuple.visibility(&snapshot(3), &clog, current),
            Visibility::NotVisible
        );
    }

    #[test]
    fn update_by_self_keeps_the_old_version_visible_in_the_same_command() {
        let clog = Clog::in_memory();
        let current = xid(20);
        let mut old = HeapTupleHeader::new(current, cid(1));
        old.mark_updated(current, cid(2));
        assert_eq!(old.cmin(), cid(1));
        assert_eq!(old.cmax(), Some(cid(2)));
        assert_eq!(old.cid(), cid(2));
        // In the updating command the delete is not effective, and the insert
        // is from an earlier command, so the old version is still visible.
        assert_eq!(
            old.visibility(&snapshot(2), &clog, current),
            Visibility::Visible
        );
        // The next command sees the update instead.
        assert_eq!(
            old.visibility(&snapshot(3), &clog, current),
            Visibility::NotVisible
        );
        // The new version only becomes visible to the next command.
        let new = HeapTupleHeader::new(current, cid(2));
        assert_eq!(
            new.visibility(&snapshot(2), &clog, current),
            Visibility::NotVisible
        );
        assert_eq!(
            new.visibility(&snapshot(3), &clog, current),
            Visibility::Visible
        );
    }

    #[test]
    fn multixact_update_running_in_the_snapshot_keeps_tuple_visible() {
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (20, TransactionStatus::Committed),
            (21, TransactionStatus::Committed),
        ]);
        let (store, mxid) = multi_store(&[
            MultiXactMember::new(xid(20), MultiXactStatus::Share),
            MultiXactMember::new(xid(21), MultiXactStatus::Update),
        ]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(mxid, cid(1), InfoMask::IS_SHARED | InfoMask::IS_UPDATED);
        // The updater was still running when this snapshot was taken.
        let snap = Snapshot::new(xid(5), xid(100), vec![xid(21)], cid(0));
        assert_eq!(
            tuple.visibility_with_multixact(&snap, &clog, &store, TransactionId::INVALID),
            Visibility::Visible
        );
        // A snapshot taken afterwards sees the committed update.
        let after = Snapshot::new(xid(5), xid(100), vec![], cid(0));
        assert_eq!(
            tuple.visibility_with_multixact(&after, &clog, &store, TransactionId::INVALID),
            Visibility::NotVisible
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
    fn hint_bits_are_set_and_reused() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let tuple = HeapTupleHeader::new(xid(10), cid(0));
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::Visible
        );
        assert!(tuple.hints().contains(InfoMask::XMIN_COMMITTED));

        // A contradictory clog answer must not override the cached hint.
        clog.set_status(xid(10), TransactionStatus::Aborted)
            .unwrap();
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn aborted_hint_is_set_and_reused() {
        let clog = clog_with(&[(10, TransactionStatus::Aborted)]);
        let tuple = HeapTupleHeader::new(xid(10), cid(0));
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::NotVisible
        );
        assert!(tuple.hints().contains(InfoMask::XMIN_ABORTED));

        clog.set_status(xid(10), TransactionStatus::Committed)
            .unwrap();
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::NotVisible
        );
    }

    #[test]
    fn stale_hint_never_overrides_an_in_progress_snapshot() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let tuple = HeapTupleHeader::new(xid(10), cid(0));
        let finished = Snapshot::new(xid(5), xid(100), vec![], cid(0));
        assert_eq!(
            tuple.visibility(&finished, &clog, TransactionId::INVALID),
            Visibility::Visible
        );
        assert!(tuple.hints().contains(InfoMask::XMIN_COMMITTED));

        let running = Snapshot::new(xid(5), xid(100), vec![xid(10)], cid(0));
        assert_eq!(
            tuple.visibility(&running, &clog, TransactionId::INVALID),
            Visibility::InProgress,
            "the snapshot remembers xid 10 as running"
        );
    }

    #[test]
    fn hint_is_not_trusted_for_an_xid_at_or_above_xmax() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let tuple = HeapTupleHeader::new(xid(10), cid(0));
        let started_before = Snapshot::new(xid(5), xid(100), vec![], cid(0));
        assert_eq!(
            tuple.visibility(&started_before, &clog, TransactionId::INVALID),
            Visibility::Visible
        );
        let taken_earlier = Snapshot::new(xid(5), xid(10), vec![], cid(0));
        assert_eq!(
            tuple.visibility(&taken_earlier, &clog, TransactionId::INVALID),
            Visibility::InProgress
        );
    }

    #[test]
    fn xmax_hints_are_set_and_cleared_when_xmax_changes() {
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
        assert!(tuple.hints().contains(InfoMask::XMAX_COMMITTED));

        tuple.mark_updated(xid(21), cid(2));
        assert!(!tuple.hints().contains(InfoMask::XMAX_COMMITTED));
        assert!(!tuple.hints().contains(InfoMask::XMAX_ABORTED));
    }

    #[test]
    fn infomask_flags_compose() {
        let mask = InfoMask::HAS_XMAX | InfoMask::UPDATED;
        assert!(mask.contains(InfoMask::HAS_XMAX));
        assert!(mask.contains(InfoMask::HAS_XMAX | InfoMask::UPDATED));
        assert!(mask.contains(InfoMask::IS_UPDATED));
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
    fn multixact_shared_locks_only_keep_tuple_visible() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let (store, mxid) = multi_store(&[
            MultiXactMember::new(xid(20), MultiXactStatus::Share),
            MultiXactMember::new(xid(21), MultiXactStatus::Share),
        ]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(mxid, cid(1), InfoMask::IS_SHARED);
        assert!(tuple.is_multi());
        assert_eq!(tuple.xmax_multi(), Some(mxid));
        assert_eq!(tuple.xmax(), TransactionId::INVALID);
        assert_eq!(
            tuple.visibility_with_multixact(&snapshot(0), &clog, &store, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn multixact_keyshare_locks_only_keep_tuple_visible() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let (store, mxid) =
            multi_store(&[MultiXactMember::new(xid(20), MultiXactStatus::KeyShare)]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(mxid, cid(1), InfoMask::IS_KEYSHARE);
        assert_eq!(
            tuple.visibility_with_multixact(&snapshot(0), &clog, &store, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn multixact_combined_shared_and_keyshare_locks_keep_tuple_visible() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let (store, mxid) = multi_store(&[
            MultiXactMember::new(xid(20), MultiXactStatus::Share),
            MultiXactMember::new(xid(21), MultiXactStatus::KeyShare),
        ]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(mxid, cid(1), InfoMask::IS_SHARED | InfoMask::IS_KEYSHARE);
        assert_eq!(
            tuple.visibility_with_multixact(&snapshot(0), &clog, &store, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn multixact_committed_update_hides_tuple() {
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (20, TransactionStatus::Committed),
            (21, TransactionStatus::Committed),
        ]);
        let (store, mxid) = multi_store(&[
            MultiXactMember::new(xid(20), MultiXactStatus::Share),
            MultiXactMember::new(xid(21), MultiXactStatus::Update),
        ]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(mxid, cid(1), InfoMask::IS_SHARED | InfoMask::IS_UPDATED);
        assert_eq!(
            tuple.visibility_with_multixact(&snapshot(0), &clog, &store, TransactionId::INVALID),
            Visibility::NotVisible
        );
    }

    #[test]
    fn multixact_aborted_update_keeps_tuple_visible() {
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (20, TransactionStatus::Committed),
            (21, TransactionStatus::Aborted),
        ]);
        let (store, mxid) = multi_store(&[
            MultiXactMember::new(xid(20), MultiXactStatus::Share),
            MultiXactMember::new(xid(21), MultiXactStatus::Update),
        ]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(mxid, cid(1), InfoMask::IS_SHARED | InfoMask::IS_UPDATED);
        assert_eq!(
            tuple.visibility_with_multixact(&snapshot(0), &clog, &store, TransactionId::INVALID),
            Visibility::Visible
        );
    }

    #[test]
    fn multixact_in_progress_update_is_in_progress() {
        let clog = clog_with(&[
            (10, TransactionStatus::Committed),
            (20, TransactionStatus::Committed),
        ]);
        let (store, mxid) = multi_store(&[
            MultiXactMember::new(xid(20), MultiXactStatus::Share),
            MultiXactMember::new(xid(21), MultiXactStatus::Update),
        ]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(mxid, cid(1), InfoMask::IS_SHARED | InfoMask::IS_UPDATED);
        assert_eq!(
            tuple.visibility_with_multixact(&snapshot(0), &clog, &store, TransactionId::INVALID),
            Visibility::InProgress
        );
    }

    #[test]
    fn multixact_own_update_obeys_command_boundary() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let current = xid(20);
        let (store, mxid) = multi_store(&[MultiXactMember::new(current, MultiXactStatus::Update)]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(mxid, cid(2), InfoMask::IS_UPDATED);
        assert_eq!(
            tuple.visibility_with_multixact(&snapshot(2), &clog, &store, current),
            Visibility::Visible
        );
        assert_eq!(
            tuple.visibility_with_multixact(&snapshot(3), &clog, &store, current),
            Visibility::NotVisible
        );
    }

    #[test]
    fn multixact_without_store_is_in_progress() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let (_, mxid) = multi_store(&[MultiXactMember::new(xid(20), MultiXactStatus::Share)]);
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(mxid, cid(1), InfoMask::IS_SHARED);
        assert_eq!(
            tuple.visibility(&snapshot(0), &clog, TransactionId::INVALID),
            Visibility::InProgress
        );
    }

    #[test]
    fn multixact_missing_members_is_in_progress() {
        let clog = clog_with(&[(10, TransactionStatus::Committed)]);
        let store = MultiXactStore::in_memory();
        let mut tuple = HeapTupleHeader::new(xid(10), cid(0));
        tuple.mark_multixact(MultiXactId::from_u32(99), cid(1), InfoMask::IS_SHARED);
        assert_eq!(
            tuple.visibility_with_multixact(&snapshot(0), &clog, &store, TransactionId::INVALID),
            Visibility::InProgress
        );
    }
}
