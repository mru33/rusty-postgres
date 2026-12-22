//! Snapshots and the transaction-table view used to build them.
//!
//! A [`Snapshot`] is an immutable picture of which transactions were running
//! when it was taken. It stores the `xmin`/`xmax` bounds and the sorted list of
//! in-progress ids (`xip`), following PostgreSQL's `SnapshotData`:
//!
//! * ids below `xmin` had already finished,
//! * ids at or above `xmax` had not started yet,
//! * ids in between are running exactly when they appear in `xip`.
//!
//! The [`SnapshotBuilder`] can be fed from any [`TransactionTable`], which is
//! the seam a shared process table will implement later.

use crate::error::MvccError;
use crate::xid::{CommandId, TransactionId};

/// Maximum number of subtransaction ids a limited snapshot may hold.
///
/// PostgreSQL caps subxids per snapshot to keep the snapshot small; once a
/// transaction has more, it falls back to `pg_subtrans`. This crate only has
/// the stub: [`SnapshotBuilder::from_table`] reports
/// [`MvccError::SubXidOverflow`] instead.
pub const MAX_SUBXIDS: usize = 64;

/// Read-only view of a transaction table, used to build snapshots.
pub trait TransactionTable {
    /// The oldest transaction id that is still relevant (the `xmin` bound).
    fn snapshot_xmin(&self) -> TransactionId;
    /// The next transaction id that will be assigned (the `xmax` bound).
    fn snapshot_xmax(&self) -> TransactionId;
    /// Every in-progress transaction id, in any order.
    fn in_progress_xids(&self) -> Vec<TransactionId>;
    /// The command id of the currently running transaction.
    fn current_command_id(&self) -> CommandId;
}

/// An immutable MVCC snapshot.
///
/// Use [`Snapshot::new`] or [`SnapshotBuilder`] to construct one, and
/// [`Snapshot::xid_in_progress`] to test transaction ids against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    xmin: TransactionId,
    xmax: TransactionId,
    xip: Vec<TransactionId>,
    curcid: CommandId,
}

impl Snapshot {
    /// Builds a snapshot, sorting and deduplicating `xip` numerically.
    ///
    /// Entries outside `[xmin, xmax)` are kept but never consulted, matching
    /// PostgreSQL's boundary rules.
    #[must_use]
    pub fn new(
        xmin: TransactionId,
        xmax: TransactionId,
        mut xip: Vec<TransactionId>,
        curcid: CommandId,
    ) -> Self {
        xip.sort_unstable_by_key(|xid| xid.as_u32());
        xip.dedup();
        Self {
            xmin,
            xmax,
            xip,
            curcid,
        }
    }

    /// The lower bound: transactions older than this are finished.
    #[must_use]
    pub fn xmin(&self) -> TransactionId {
        self.xmin
    }

    /// The upper bound: transactions at or above this are not visible.
    #[must_use]
    pub fn xmax(&self) -> TransactionId {
        self.xmax
    }

    /// The sorted in-progress transaction ids.
    #[must_use]
    pub fn xip(&self) -> &[TransactionId] {
        &self.xip
    }

    /// The command id of the transaction that took the snapshot.
    #[must_use]
    pub fn curcid(&self) -> CommandId {
        self.curcid
    }

    /// Replaces the current command id.
    ///
    /// PostgreSQL does this between commands so a snapshot can be reused
    /// within one transaction.
    pub fn set_curcid(&mut self, curcid: CommandId) {
        self.curcid = curcid;
    }

    /// Returns `true` when `xid` was still running when the snapshot was taken.
    ///
    /// Special ids (invalid, bootstrap, frozen) are never in progress. Normal
    /// ids follow PostgreSQL's `XidInMVCCSnapshot` rule: below `xmin` is
    /// finished, at or above `xmax` is in progress, and in between is decided by
    /// `xip`.
    #[must_use]
    pub fn xid_in_progress(&self, xid: TransactionId) -> bool {
        if !xid.is_normal() {
            return false;
        }
        if xid.is_older_than(self.xmin) {
            return false;
        }
        if !xid.is_older_than(self.xmax) {
            return true;
        }
        self.xip
            .binary_search_by_key(&xid.as_u32(), |entry| entry.as_u32())
            .is_ok()
    }

    /// Returns `true` when the snapshot can already see the outcome of `xid`,
    /// i.e. the transaction is not in progress according to this snapshot.
    ///
    /// This says nothing about whether the transaction committed: combine it
    /// with the commit log to decide visibility.
    #[must_use]
    pub fn xid_visible(&self, xid: TransactionId) -> bool {
        !self.xid_in_progress(xid)
    }

    /// Returns `true` when a command with id `cid` takes effect only after this
    /// snapshot, i.e. `cid >= curcid`.
    ///
    /// This implements the "current command" rule used for a transaction's own
    /// changes: a tuple written by the command that is still running is not
    /// visible to it.
    #[must_use]
    pub fn takes_effect_after(&self, cid: CommandId) -> bool {
        cid >= self.curcid
    }
}

/// Builder for [`Snapshot`]s.
///
/// # Examples
///
/// ```
/// use rusty_mvcc::{CommandId, SnapshotBuilder, TransactionId};
///
/// let mut builder = SnapshotBuilder::new()
///     .with_bounds(TransactionId::from_u32(10), TransactionId::from_u32(20))
///     .with_curcid(CommandId::from_u32(1));
/// builder.add_xip(TransactionId::from_u32(12)).unwrap();
/// let snapshot = builder.build();
/// assert!(snapshot.xid_in_progress(TransactionId::from_u32(12)));
/// ```
#[derive(Debug, Clone)]
pub struct SnapshotBuilder {
    xmin: TransactionId,
    xmax: TransactionId,
    xip: Vec<TransactionId>,
    curcid: CommandId,
    max_subxids: usize,
}

impl SnapshotBuilder {
    /// Creates an empty builder that accepts up to [`MAX_SUBXIDS`] entries.
    #[must_use]
    pub fn new() -> Self {
        Self {
            xmin: TransactionId::INVALID,
            xmax: TransactionId::FIRST_NORMAL,
            xip: Vec::new(),
            curcid: CommandId::FIRST,
            max_subxids: MAX_SUBXIDS,
        }
    }

    /// Sets the `xmin` and `xmax` bounds.
    #[must_use]
    pub fn with_bounds(mut self, xmin: TransactionId, xmax: TransactionId) -> Self {
        self.xmin = xmin;
        self.xmax = xmax;
        self
    }

    /// Sets the current command id.
    #[must_use]
    pub fn with_curcid(mut self, curcid: CommandId) -> Self {
        self.curcid = curcid;
        self
    }

    /// Sets the maximum number of in-progress ids this builder accepts.
    #[must_use]
    pub fn with_max_subxids(mut self, max_subxids: usize) -> Self {
        self.max_subxids = max_subxids;
        self
    }

    /// Adds one in-progress id.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::SubXidOverflow`] when the configured limit is
    /// reached.
    pub fn add_xip(&mut self, xid: TransactionId) -> Result<(), MvccError> {
        if self.xip.len() >= self.max_subxids {
            return Err(MvccError::SubXidOverflow);
        }
        self.xip.push(xid);
        Ok(())
    }

    /// Adds several in-progress ids.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::SubXidOverflow`] when the configured limit is
    /// exceeded.
    pub fn add_xips(
        &mut self,
        xids: impl IntoIterator<Item = TransactionId>,
    ) -> Result<(), MvccError> {
        for xid in xids {
            self.add_xip(xid)?;
        }
        Ok(())
    }

    /// Builds a builder from a transaction table, enforcing [`MAX_SUBXIDS`].
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::SubXidOverflow`] when the table has more
    /// in-progress ids than [`MAX_SUBXIDS`].
    pub fn from_table(table: &impl TransactionTable) -> Result<Self, MvccError> {
        let mut builder = Self::new()
            .with_bounds(table.snapshot_xmin(), table.snapshot_xmax())
            .with_curcid(table.current_command_id());
        builder.add_xips(table.in_progress_xids())?;
        Ok(builder)
    }

    /// Finishes the snapshot.
    #[must_use]
    pub fn build(self) -> Snapshot {
        Snapshot::new(self.xmin, self.xmax, self.xip, self.curcid)
    }
}

impl Default for SnapshotBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{Snapshot, SnapshotBuilder, TransactionTable};
    use crate::error::MvccError;
    use crate::xid::{CommandId, TransactionId};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    fn snapshot(xmin: u32, xmax: u32, xip: &[u32], curcid: u32) -> Snapshot {
        Snapshot::new(
            xid(xmin),
            xid(xmax),
            xip.iter().copied().map(xid).collect(),
            CommandId::from_u32(curcid),
        )
    }

    #[test]
    fn xid_below_xmin_is_not_in_progress() {
        let snap = snapshot(10, 20, &[15], 0);
        assert!(!snap.xid_in_progress(xid(9)));
        assert!(snap.xid_visible(xid(9)));
    }

    #[test]
    fn xid_at_or_above_xmax_is_in_progress() {
        let snap = snapshot(10, 20, &[], 0);
        assert!(snap.xid_in_progress(xid(20)));
        assert!(snap.xid_in_progress(xid(21)));
        assert!(snap.xid_in_progress(xid(1000)));
        assert!(!snap.xid_visible(xid(20)));
    }

    #[test]
    fn xid_in_xip_is_in_progress() {
        let snap = snapshot(10, 20, &[12, 15, 18], 0);
        assert!(snap.xid_in_progress(xid(12)));
        assert!(snap.xid_in_progress(xid(15)));
        assert!(snap.xid_in_progress(xid(18)));
    }

    #[test]
    fn xid_between_bounds_but_not_in_xip_is_not_in_progress() {
        let snap = snapshot(10, 20, &[12, 15], 0);
        assert!(!snap.xid_in_progress(xid(13)));
        assert!(!snap.xid_in_progress(xid(19)));
        assert!(snap.xid_visible(xid(13)));
    }

    #[test]
    fn special_xids_are_never_in_progress() {
        let snap = snapshot(10, 20, &[], 0);
        for special in [
            TransactionId::INVALID,
            TransactionId::BOOTSTRAP,
            TransactionId::FROZEN,
        ] {
            assert!(!snap.xid_in_progress(special));
        }
    }

    #[test]
    fn xip_boundaries_follow_postgresql_rules() {
        // xip entries outside [xmin, xmax) are ignored by the boundary checks.
        let snap = snapshot(10, 20, &[5, 15, 25], 0);
        assert!(!snap.xid_in_progress(xid(5)));
        assert!(snap.xid_in_progress(xid(15)));
        assert!(snap.xid_in_progress(xid(25)));
    }

    #[test]
    fn takes_effect_after_uses_curcid() {
        let snap = snapshot(10, 20, &[], 3);
        assert!(!snap.takes_effect_after(CommandId::from_u32(2)));
        assert!(snap.takes_effect_after(CommandId::from_u32(3)));
        assert!(snap.takes_effect_after(CommandId::from_u32(4)));
    }

    #[test]
    fn builder_sorts_and_deduplicates_xip() {
        let mut builder = SnapshotBuilder::new()
            .with_bounds(xid(10), xid(20))
            .with_curcid(CommandId::from_u32(1));
        for raw in [18, 12, 15, 12] {
            builder.add_xip(xid(raw)).unwrap();
        }
        let snap = builder.build();
        assert_eq!(snap.xip(), &[xid(12), xid(15), xid(18)]);
    }

    #[test]
    fn builder_reports_subxid_overflow() {
        let mut builder = SnapshotBuilder::new().with_max_subxids(2);
        builder.add_xip(xid(10)).unwrap();
        builder.add_xip(xid(11)).unwrap();
        assert!(matches!(
            builder.add_xip(xid(12)),
            Err(MvccError::SubXidOverflow)
        ));
    }

    struct FakeTable {
        xmin: TransactionId,
        xmax: TransactionId,
        in_progress: Vec<TransactionId>,
        curcid: CommandId,
    }

    impl TransactionTable for FakeTable {
        fn snapshot_xmin(&self) -> TransactionId {
            self.xmin
        }
        fn snapshot_xmax(&self) -> TransactionId {
            self.xmax
        }
        fn in_progress_xids(&self) -> Vec<TransactionId> {
            self.in_progress.clone()
        }
        fn current_command_id(&self) -> CommandId {
            self.curcid
        }
    }

    #[test]
    fn builder_from_table_copies_the_table_view() {
        let table = FakeTable {
            xmin: xid(7),
            xmax: xid(9),
            in_progress: vec![xid(8)],
            curcid: CommandId::from_u32(2),
        };
        let snap = SnapshotBuilder::from_table(&table).unwrap().build();
        assert_eq!(snap.xmin(), xid(7));
        assert_eq!(snap.xmax(), xid(9));
        assert_eq!(snap.xip(), &[xid(8)]);
        assert_eq!(snap.curcid(), CommandId::from_u32(2));
        assert!(snap.xid_in_progress(xid(8)));
    }

    #[test]
    fn builder_from_table_enforces_subxid_limit() {
        let table = FakeTable {
            xmin: xid(3),
            xmax: xid(1000),
            in_progress: (3..(3 + super::MAX_SUBXIDS as u32 + 1)).map(xid).collect(),
            curcid: CommandId::FIRST,
        };
        assert!(matches!(
            SnapshotBuilder::from_table(&table),
            Err(MvccError::SubXidOverflow)
        ));
    }
}
