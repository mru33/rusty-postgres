//! Serializable conflict detection built on [`rusty_mvcc::ssi`].
//!
//! [`SsiTracker`] records serializable transactions, takes predicate locks on
//! the relations and tuples they read or write, and checks for dangerous
//! structures when a transaction commits. Reads take `SIRead` locks, writes
//! take write predicate locks; a read followed by an overlapping write is the
//! rw-antidependency that SSI analyzes.
//!
//! Read-only transactions are exempt from the commit check: they can never be
//! the pivot that makes a schedule non-serializable, but their conflicts stay
//! in the graph so a read-write pivot is still detected.
//!
//! Unique-index checks participate too: a probe of an index range is a read of
//! that range, so a concurrent insert of the same key creates a conflict. This
//! is the "SSI-safe index check" rule: an index lookup that is used to decide
//! visibility or uniqueness must take a predicate lock instead of trusting the
//! MVCC snapshot alone.

use std::collections::BTreeSet;

use rusty_mvcc::ssi::{LockTag, PredicateLocks, SsiStats};
use rusty_mvcc::xid::TransactionId;

use crate::error::TxnError;

/// Serializable-transaction conflict tracker.
#[derive(Debug)]
pub struct SsiTracker {
    locks: PredicateLocks,
    serializable: BTreeSet<TransactionId>,
}

impl Default for SsiTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SsiTracker {
    /// Creates an empty tracker with the default predicate-lock capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(PredicateLocks::DEFAULT_MAX_LOCKS)
    }

    /// Creates an empty tracker with an explicit predicate-lock capacity.
    #[must_use]
    pub fn with_capacity(max_locks: usize) -> Self {
        Self {
            locks: PredicateLocks::with_capacity(max_locks),
            serializable: BTreeSet::new(),
        }
    }

    /// Registers a transaction. Only serializable ones are tracked.
    pub fn begin(&mut self, xid: TransactionId, serializable: bool) {
        if serializable && xid.is_normal() {
            self.serializable.insert(xid);
        }
    }

    /// Whether `xid` runs at `SERIALIZABLE`.
    #[must_use]
    pub fn is_tracked(&self, xid: TransactionId) -> bool {
        self.serializable.contains(&xid)
    }

    /// Records a read of `tag`.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError::Corrupt`] when the predicate-lock table cannot be
    /// promoted further.
    pub fn read(&mut self, xid: TransactionId, tag: LockTag) -> Result<(), TxnError> {
        if !self.is_tracked(xid) {
            return Ok(());
        }
        self.locks
            .lock_read(xid, tag)
            .map_err(|error| TxnError::Corrupt(error.to_string()))
    }

    /// Records a write of `tag`.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError::Corrupt`] when the predicate-lock table cannot be
    /// promoted further.
    pub fn write(&mut self, xid: TransactionId, tag: LockTag) -> Result<(), TxnError> {
        if !self.is_tracked(xid) {
            return Ok(());
        }
        self.locks
            .lock_write(xid, tag)
            .map_err(|error| TxnError::Corrupt(error.to_string()))
    }

    /// Records a read of a whole relation.
    ///
    /// # Errors
    ///
    /// See [`SsiTracker::read`].
    pub fn read_relation(&mut self, xid: TransactionId, relation: u32) -> Result<(), TxnError> {
        self.read(xid, LockTag::relation(relation))
    }

    /// Records a write of a whole relation.
    ///
    /// # Errors
    ///
    /// See [`SsiTracker::write`].
    pub fn write_relation(&mut self, xid: TransactionId, relation: u32) -> Result<(), TxnError> {
        self.write(xid, LockTag::relation(relation))
    }

    /// Records a uniqueness or visibility probe of one index page.
    ///
    /// # Errors
    ///
    /// See [`SsiTracker::read`].
    pub fn index_probe(
        &mut self,
        xid: TransactionId,
        index: u32,
        page: u32,
    ) -> Result<(), TxnError> {
        self.read(xid, LockTag::page(index, page))
    }

    /// Records a tuple read.
    ///
    /// # Errors
    ///
    /// See [`SsiTracker::read`].
    pub fn read_tuple(
        &mut self,
        xid: TransactionId,
        relation: u32,
        block: u32,
        offset: u16,
    ) -> Result<(), TxnError> {
        self.read(xid, LockTag::tuple(relation, block, offset))
    }

    /// Records a tuple write.
    ///
    /// # Errors
    ///
    /// See [`SsiTracker::write`].
    pub fn write_tuple(
        &mut self,
        xid: TransactionId,
        relation: u32,
        block: u32,
        offset: u16,
    ) -> Result<(), TxnError> {
        self.write(xid, LockTag::tuple(relation, block, offset))
    }

    /// Checks a committing transaction for a dangerous structure.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError::Serialization`] when the transaction must abort
    /// with SQLSTATE `40001`.
    pub fn commit(&mut self, xid: TransactionId) -> Result<(), TxnError> {
        if !self.is_tracked(xid) {
            return Ok(());
        }
        match self.locks.check_for_serialization_failure(xid) {
            Some(failure) => Err(TxnError::Serialization {
                can_retry: failure.can_retry,
                reason: if failure.can_retry {
                    "Canceled on identification as a pivot"
                } else {
                    "Canceled on commit"
                },
            }),
            None => {
                self.locks.mark_committed(xid);
                Ok(())
            }
        }
    }

    /// Releases everything held by an aborted transaction.
    pub fn abort(&mut self, xid: TransactionId) {
        self.locks.release(xid);
        self.serializable.remove(&xid);
    }

    /// Drops a transaction after its outcome is final.
    pub fn finish(&mut self, xid: TransactionId) {
        self.locks.release(xid);
        self.serializable.remove(&xid);
    }

    /// Whether `xid` has taken no write predicate lock.
    #[must_use]
    pub fn is_read_only(&self, xid: TransactionId) -> bool {
        self.locks.is_read_only(xid)
    }

    /// Returns the underlying predicate-lock table.
    #[must_use]
    pub fn predicate_locks(&self) -> &PredicateLocks {
        &self.locks
    }

    /// Returns current counters.
    #[must_use]
    pub fn stats(&self) -> SsiStats {
        self.locks.stats()
    }
}

#[cfg(test)]
mod tests {
    use super::SsiTracker;
    use crate::error::TxnError;
    use rusty_mvcc::xid::TransactionId;

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(100 + raw)
    }

    #[test]
    fn non_serializable_transactions_are_ignored() {
        let mut tracker = SsiTracker::new();
        tracker.begin(xid(1), false);
        tracker.read_relation(xid(1), 1).unwrap();
        tracker.write_relation(xid(2), 1).unwrap();
        assert_eq!(tracker.stats().locks, 0);
        assert!(tracker.commit(xid(1)).is_ok());
    }

    #[test]
    fn write_skew_is_aborted() {
        let mut tracker = SsiTracker::new();
        for txn in 1..=2 {
            tracker.begin(xid(txn), true);
        }
        // T1 reads A, T2 reads B, T1 writes B, T2 writes A.
        tracker.read_relation(xid(1), 10).unwrap();
        tracker.read_relation(xid(2), 11).unwrap();
        tracker.write_relation(xid(1), 11).unwrap();
        tracker.write_relation(xid(2), 10).unwrap();
        let error = tracker
            .commit(xid(1))
            .expect_err("one writer must be aborted");
        assert!(matches!(error, TxnError::Serialization { .. }));
        assert_eq!(error.sqlstate(), "40001");
    }

    #[test]
    fn read_only_transaction_never_fails() {
        let mut tracker = SsiTracker::new();
        tracker.begin(xid(1), true);
        tracker.begin(xid(2), true);
        tracker.read_relation(xid(1), 10).unwrap();
        tracker.write_relation(xid(2), 10).unwrap();
        assert!(tracker.is_read_only(xid(1)));
        assert!(!tracker.is_read_only(xid(2)));
        assert!(tracker.commit(xid(1)).is_ok());
    }

    #[test]
    fn index_probes_conflict_with_inserts() {
        let mut tracker = SsiTracker::new();
        tracker.begin(xid(1), true);
        tracker.begin(xid(2), true);
        tracker.index_probe(xid(1), 20, 0).unwrap();
        tracker.write_tuple(xid(2), 20, 0, 1).unwrap();
        // The probe is a read of the index page and the insert is a write of
        // a tuple on it, so an rw-antidependency from the prober to the
        // inserter must exist. One edge alone is not yet an anomaly.
        assert!(tracker.predicate_locks().graph().has_edge(xid(1), xid(2)));
    }

    #[test]
    fn abort_releases_conflicts() {
        let mut tracker = SsiTracker::new();
        tracker.begin(xid(1), true);
        tracker.read_relation(xid(1), 10).unwrap();
        assert_eq!(tracker.stats().locks, 1);
        tracker.abort(xid(1));
        assert_eq!(tracker.stats().locks, 0);
        assert!(!tracker.is_tracked(xid(1)));
    }
}
