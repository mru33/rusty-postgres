//! Transaction lifecycle and snapshot acquisition.
//!
//! [`TransactionManager`] owns the transaction table, the next transaction id
//! and the [`Clog`]. Transaction ids are assigned lazily: [`begin`] only
//! creates an entry, and [`assign_xid`] hands out an id the first time a
//! transaction actually writes something.
//!
//! Subtransactions form a stack: [`begin_subtransaction`] nests above the
//! current transaction, and commits/aborts must happen in stack order. A
//! subtransaction that commits is recorded as
//! [`TransactionStatus::SubCommitted`] until its top-level parent commits or
//! aborts, at which point every descendant is resolved.
//!
//! # Thread safety
//!
//! This is a **single-writer** design: all mutation goes through `&mut self`,
//! so one backend owns a manager at a time and no locking is required inside.
//! The commit log files are assumed to have exactly one writer process. A
//! future shared version will keep a process table behind a lock and give each
//! backend its own transaction state; [`TransactionTable`] already abstracts
//! the snapshot-relevant part of that table.
//!
//! [`begin`]: TransactionManager::begin
//! [`assign_xid`]: TransactionManager::assign_xid
//! [`begin_subtransaction`]: TransactionManager::begin_subtransaction

use std::collections::BTreeMap;

use crate::clog::{Clog, TransactionStatus};
use crate::error::MvccError;
use crate::snapshot::{MAX_SUBXIDS, Snapshot, SnapshotBuilder, TransactionTable};
use crate::xid::{CommandId, TransactionId};

/// A handle to a transaction or subtransaction.
///
/// Handles stay valid after the transaction finishes so callers can still ask
/// for its xid or final state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransactionHandle(u64);

impl TransactionHandle {
    /// Returns the raw slot number.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransactionState {
    InProgress,
    Committed,
    Aborted,
    SubCommitted,
}

#[derive(Debug)]
struct TransactionData {
    xid: TransactionId,
    cid: CommandId,
    state: TransactionState,
    parent: Option<TransactionHandle>,
    children: Vec<TransactionHandle>,
}

/// Owns the transaction table, the next xid and the commit log.
#[derive(Debug)]
pub struct TransactionManager {
    next_xid: TransactionId,
    next_handle: u64,
    transactions: BTreeMap<TransactionHandle, TransactionData>,
    active: Vec<TransactionHandle>,
    clog: Clog,
}

impl TransactionManager {
    /// Creates a manager with an in-memory commit log.
    ///
    /// `start_xid` is the first id that will be assigned; special ids are
    /// advanced to [`TransactionId::FIRST_NORMAL`].
    #[must_use]
    pub fn new(start_xid: TransactionId) -> Self {
        Self::with_clog(start_xid, Clog::in_memory())
    }

    /// Creates a manager that uses `clog` for transaction status.
    #[must_use]
    pub fn with_clog(start_xid: TransactionId, clog: Clog) -> Self {
        let start_xid = if start_xid.is_normal() {
            start_xid
        } else {
            TransactionId::FIRST_NORMAL
        };
        Self {
            next_xid: start_xid,
            next_handle: 1,
            transactions: BTreeMap::new(),
            active: Vec::new(),
            clog,
        }
    }

    /// Returns the commit log.
    #[must_use]
    pub fn clog(&self) -> &Clog {
        &self.clog
    }

    /// Returns the commit log for checkpointing or truncation.
    pub fn clog_mut(&mut self) -> &mut Clog {
        &mut self.clog
    }

    /// Returns the next transaction id that will be assigned.
    #[must_use]
    pub fn next_xid(&self) -> TransactionId {
        self.next_xid
    }

    /// Returns the number of nested transactions currently open.
    #[must_use]
    pub fn active_depth(&self) -> usize {
        self.active.len()
    }

    /// Returns the number of transaction entries ever created.
    #[must_use]
    pub fn transaction_count(&self) -> usize {
        self.transactions.len()
    }

    /// Starts a transaction, or a subtransaction when one is already active.
    pub fn begin(&mut self) -> TransactionHandle {
        let handle = TransactionHandle(self.next_handle);
        self.next_handle = self.next_handle.wrapping_add(1);
        let parent = self.active.last().copied();
        self.transactions.insert(
            handle,
            TransactionData {
                xid: TransactionId::INVALID,
                cid: CommandId::FIRST,
                state: TransactionState::InProgress,
                parent,
                children: Vec::new(),
            },
        );
        if let Some(parent) = parent
            && let Some(data) = self.transactions.get_mut(&parent)
        {
            data.children.push(handle);
        }
        self.active.push(handle);
        handle
    }

    /// Starts a subtransaction nested in the current transaction.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when no transaction is active and
    /// [`MvccError::SubXidOverflow`] when the nesting limit is reached. The
    /// overflow case is the stub for PostgreSQL's `pg_subtrans` fallback.
    pub fn begin_subtransaction(&mut self) -> Result<TransactionHandle, MvccError> {
        if self.active.is_empty() {
            return Err(MvccError::Unsupported(
                "subtransaction requires a parent transaction".into(),
            ));
        }
        if self.active.len() >= MAX_SUBXIDS {
            return Err(MvccError::SubXidOverflow);
        }
        Ok(self.begin())
    }

    /// Assigns a transaction id to `handle` if it does not have one yet.
    ///
    /// Repeated calls return the same id.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] for an unknown handle,
    /// [`MvccError::Unsupported`] for a finished transaction and any commit-log
    /// error from storing the initial `InProgress` status.
    pub fn assign_xid(&mut self, handle: TransactionHandle) -> Result<TransactionId, MvccError> {
        let existing = self.transaction(handle)?.xid;
        if existing.is_valid() {
            return Ok(existing);
        }
        if self.transaction(handle)?.state != TransactionState::InProgress {
            return Err(MvccError::Unsupported(
                "cannot assign an xid to a finished transaction".into(),
            ));
        }
        let xid = self.next_xid;
        self.next_xid = xid.next();
        self.transaction_mut(handle)?.xid = xid;
        self.clog.set_status(xid, TransactionStatus::InProgress)?;
        Ok(xid)
    }

    /// Commits `handle`, which must be the innermost active transaction.
    ///
    /// A subtransaction becomes [`TransactionStatus::SubCommitted`]; a
    /// top-level commit resolves every descendant to
    /// [`TransactionStatus::Committed`].
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when the commit is out of stack order
    /// and any commit-log error.
    pub fn commit(&mut self, handle: TransactionHandle) -> Result<(), MvccError> {
        if self.active.last().copied() != Some(handle) {
            return Err(MvccError::Unsupported(
                "transactions must be committed in stack order".into(),
            ));
        }
        let (xid, parent) = {
            let data = self.transaction(handle)?;
            (data.xid, data.parent)
        };
        let status = if parent.is_some() {
            TransactionStatus::SubCommitted
        } else {
            TransactionStatus::Committed
        };
        if xid.is_valid() {
            self.clog.set_status(xid, status)?;
        }
        {
            let data = self.transaction_mut(handle)?;
            data.state = if parent.is_some() {
                TransactionState::SubCommitted
            } else {
                TransactionState::Committed
            };
        }
        if parent.is_none() {
            self.resolve_descendants(handle, TransactionStatus::Committed)?;
        }
        self.active.pop();
        Ok(())
    }

    /// Aborts `handle`, which must be the innermost active transaction.
    ///
    /// Every descendant is aborted as well.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when the abort is out of stack order
    /// and any commit-log error.
    pub fn abort(&mut self, handle: TransactionHandle) -> Result<(), MvccError> {
        if self.active.last().copied() != Some(handle) {
            return Err(MvccError::Unsupported(
                "transactions must be aborted in stack order".into(),
            ));
        }
        self.abort_tree(handle)?;
        self.active.pop();
        Ok(())
    }

    /// Takes a snapshot without limiting the number of in-progress ids.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        let mut builder = SnapshotBuilder::new()
            .with_bounds(self.snapshot_xmin(), self.snapshot_xmax())
            .with_curcid(self.current_command_id())
            .with_max_subxids(usize::MAX);
        for xid in self.in_progress_xids() {
            // The limit is usize::MAX, so this cannot overflow.
            let _ = builder.add_xip(xid);
        }
        builder.build()
    }

    /// Takes a snapshot, reporting an error when more than [`MAX_SUBXIDS`]
    /// transactions are in progress.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::SubXidOverflow`] when the subxid limit is reached.
    pub fn try_snapshot(&self) -> Result<Snapshot, MvccError> {
        Ok(SnapshotBuilder::from_table(self)?.build())
    }

    /// Returns the oldest transaction id that may still be needed, or the next
    /// id when nothing is active.
    ///
    /// This is the `oldestXmin` horizon used for vacuum and commit-log
    /// truncation.
    #[must_use]
    pub fn oldest_xmin(&self) -> TransactionId {
        let mut oldest = self.next_xid;
        for data in self.transactions.values() {
            if matches!(
                data.state,
                TransactionState::InProgress | TransactionState::SubCommitted
            ) && data.xid.is_valid()
                && data.xid.is_older_than(oldest)
            {
                oldest = data.xid;
            }
        }
        oldest
    }

    /// Returns the xid of the innermost active transaction, or
    /// [`TransactionId::INVALID`].
    #[must_use]
    pub fn current_xid(&self) -> TransactionId {
        self.active
            .last()
            .and_then(|handle| self.transactions.get(handle))
            .map_or(TransactionId::INVALID, |data| data.xid)
    }

    /// Returns `true` when `xid` belongs to an active transaction or one of its
    /// subtransactions.
    #[must_use]
    pub fn is_current_xid(&self, xid: TransactionId) -> bool {
        self.transactions.values().any(|data| {
            data.xid == xid
                && matches!(
                    data.state,
                    TransactionState::InProgress | TransactionState::SubCommitted
                )
        })
    }

    /// Advances the command id of the innermost active transaction and returns
    /// the new value.
    ///
    /// Returns [`CommandId::INVALID`] when no transaction is active.
    pub fn advance_command_id(&mut self) -> CommandId {
        let Some(handle) = self.active.last().copied() else {
            return CommandId::INVALID;
        };
        match self.transactions.get_mut(&handle) {
            Some(data) => {
                data.cid = data.cid.next();
                data.cid
            }
            None => CommandId::INVALID,
        }
    }

    /// Returns the commit-log status of `xid`.
    #[must_use]
    pub fn status(&self, xid: TransactionId) -> TransactionStatus {
        self.clog.get_status(xid)
    }

    /// Persists pending commit-log changes.
    ///
    /// # Errors
    ///
    /// Returns any [`MvccError`] reported by [`Clog::checkpoint`].
    pub fn checkpoint(&mut self) -> Result<(), MvccError> {
        self.clog.checkpoint()
    }

    /// Truncates commit-log state older than the current [`oldest_xmin`]
    /// horizon and returns the number of dropped pages.
    ///
    /// The caller must have frozen or removed every tuple that could still
    /// reference the discarded ids, exactly like PostgreSQL's vacuum
    /// truncation step.
    ///
    /// # Errors
    ///
    /// Returns any [`MvccError`] reported by [`Clog::truncate`].
    ///
    /// [`oldest_xmin`]: TransactionManager::oldest_xmin
    pub fn truncate_clog(&mut self) -> Result<u64, MvccError> {
        let horizon = self.oldest_xmin();
        self.clog.truncate(horizon)
    }

    fn transaction(&self, handle: TransactionHandle) -> Result<&TransactionData, MvccError> {
        self.transactions.get(&handle).ok_or_else(|| {
            MvccError::Corrupt(format!("unknown transaction handle {}", handle.raw()))
        })
    }

    fn transaction_mut(
        &mut self,
        handle: TransactionHandle,
    ) -> Result<&mut TransactionData, MvccError> {
        self.transactions.get_mut(&handle).ok_or_else(|| {
            MvccError::Corrupt(format!("unknown transaction handle {}", handle.raw()))
        })
    }

    fn abort_tree(&mut self, handle: TransactionHandle) -> Result<(), MvccError> {
        let children = self.transaction(handle)?.children.clone();
        for child in children {
            self.abort_tree(child)?;
        }
        let xid = self.transaction(handle)?.xid;
        if xid.is_valid() {
            self.clog.set_status(xid, TransactionStatus::Aborted)?;
        }
        self.transaction_mut(handle)?.state = TransactionState::Aborted;
        Ok(())
    }

    fn resolve_descendants(
        &mut self,
        handle: TransactionHandle,
        status: TransactionStatus,
    ) -> Result<(), MvccError> {
        let children = self.transaction(handle)?.children.clone();
        for child in children {
            self.resolve_descendants(child, status)?;
            let (xid, state) = {
                let data = self.transaction(child)?;
                (data.xid, data.state)
            };
            if xid.is_valid() && state == TransactionState::SubCommitted {
                self.clog.set_status(xid, status)?;
                let new_state = match status {
                    TransactionStatus::Committed => TransactionState::Committed,
                    TransactionStatus::Aborted => TransactionState::Aborted,
                    _ => state,
                };
                self.transaction_mut(child)?.state = new_state;
            }
        }
        Ok(())
    }
}

impl TransactionTable for TransactionManager {
    fn snapshot_xmin(&self) -> TransactionId {
        self.oldest_xmin()
    }

    fn snapshot_xmax(&self) -> TransactionId {
        self.next_xid
    }

    fn in_progress_xids(&self) -> Vec<TransactionId> {
        self.transactions
            .values()
            .filter(|data| {
                matches!(
                    data.state,
                    TransactionState::InProgress | TransactionState::SubCommitted
                ) && data.xid.is_valid()
            })
            .map(|data| data.xid)
            .collect()
    }

    fn current_command_id(&self) -> CommandId {
        self.active
            .last()
            .and_then(|handle| self.transactions.get(handle))
            .map_or(CommandId::FIRST, |data| data.cid)
    }
}

#[cfg(test)]
mod tests {
    use super::TransactionManager;
    use crate::clog::{Clog, TransactionStatus};
    use crate::snapshot::MAX_SUBXIDS;
    use crate::xid::{CommandId, TransactionId};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    fn manager() -> TransactionManager {
        TransactionManager::new(xid(100))
    }

    #[test]
    fn begin_is_lazy_about_xid_assignment() {
        let mut m = manager();
        let handle = m.begin();
        assert_eq!(m.next_xid(), xid(100));
        assert_eq!(m.current_xid(), TransactionId::INVALID);
        assert_eq!(m.assign_xid(handle).unwrap(), xid(100));
        assert_eq!(m.next_xid(), xid(101));
        assert_eq!(m.assign_xid(handle).unwrap(), xid(100), "idempotent");
        assert_eq!(m.next_xid(), xid(101));
    }

    #[test]
    fn special_start_xid_is_advanced() {
        let m = TransactionManager::new(TransactionId::FROZEN);
        assert_eq!(m.next_xid(), TransactionId::FIRST_NORMAL);
    }

    #[test]
    fn commit_marks_the_clog() {
        let mut m = manager();
        let handle = m.begin();
        let assigned = m.assign_xid(handle).unwrap();
        m.commit(handle).unwrap();
        assert_eq!(m.status(assigned), TransactionStatus::Committed);
        assert_eq!(m.active_depth(), 0);
        assert_eq!(m.current_xid(), TransactionId::INVALID);
    }

    #[test]
    fn abort_marks_the_clog() {
        let mut m = manager();
        let handle = m.begin();
        let assigned = m.assign_xid(handle).unwrap();
        m.abort(handle).unwrap();
        assert_eq!(m.status(assigned), TransactionStatus::Aborted);
        assert_eq!(m.active_depth(), 0);
    }

    #[test]
    fn snapshot_lists_in_progress_xids() {
        let mut m = manager();
        let top = m.begin();
        let top_xid = m.assign_xid(top).unwrap();
        let sub = m.begin_subtransaction().unwrap();
        let sub_xid = m.assign_xid(sub).unwrap();

        let snap = m.snapshot();
        assert_eq!(snap.xmin(), top_xid);
        assert_eq!(snap.xmax(), xid(102));
        assert_eq!(snap.xip(), &[top_xid, sub_xid]);
        assert!(snap.xid_in_progress(top_xid));
        assert!(snap.xid_in_progress(sub_xid));
    }

    #[test]
    fn subtransaction_commit_waits_for_parent() {
        let mut m = manager();
        let top = m.begin();
        let top_xid = m.assign_xid(top).unwrap();
        let sub = m.begin_subtransaction().unwrap();
        let sub_xid = m.assign_xid(sub).unwrap();

        m.commit(sub).unwrap();
        assert_eq!(m.status(sub_xid), TransactionStatus::SubCommitted);
        assert_eq!(m.status(top_xid), TransactionStatus::InProgress);

        m.commit(top).unwrap();
        assert_eq!(m.status(sub_xid), TransactionStatus::Committed);
        assert_eq!(m.status(top_xid), TransactionStatus::Committed);
        assert_eq!(m.active_depth(), 0);
    }

    #[test]
    fn subtransaction_abort_is_final() {
        let mut m = manager();
        let top = m.begin();
        let _ = m.assign_xid(top).unwrap();
        let sub = m.begin_subtransaction().unwrap();
        let sub_xid = m.assign_xid(sub).unwrap();

        m.abort(sub).unwrap();
        assert_eq!(m.status(sub_xid), TransactionStatus::Aborted);
        m.commit(top).unwrap();
        assert_eq!(
            m.status(sub_xid),
            TransactionStatus::Aborted,
            "a committed parent does not revive an aborted child"
        );
    }

    #[test]
    fn aborting_parent_aborts_committed_children() {
        let mut m = manager();
        let top = m.begin();
        let top_xid = m.assign_xid(top).unwrap();
        let sub = m.begin_subtransaction().unwrap();
        let sub_xid = m.assign_xid(sub).unwrap();
        m.commit(sub).unwrap();
        assert_eq!(m.status(sub_xid), TransactionStatus::SubCommitted);
        m.abort(top).unwrap();
        assert_eq!(m.status(sub_xid), TransactionStatus::Aborted);
        assert_eq!(m.status(top_xid), TransactionStatus::Aborted);
    }

    #[test]
    fn out_of_order_commit_is_rejected() {
        let mut m = manager();
        let top = m.begin();
        let _sub = m.begin_subtransaction().unwrap();
        let err = m.commit(top).unwrap_err();
        assert!(matches!(err, crate::error::MvccError::Unsupported(_)));
    }

    #[test]
    fn subtransaction_requires_a_parent() {
        let mut m = manager();
        assert!(matches!(
            m.begin_subtransaction(),
            Err(crate::error::MvccError::Unsupported(_))
        ));
    }

    #[test]
    fn subxid_overflow_is_a_stub() {
        let mut m = manager();
        let _top = m.begin();
        let mut overflowed = false;
        for _ in 0..MAX_SUBXIDS {
            if m.begin_subtransaction().is_err() {
                overflowed = true;
                break;
            }
        }
        assert!(overflowed, "nesting must stop at MAX_SUBXIDS");
    }

    #[test]
    fn oldest_xmin_tracks_active_transactions() {
        let mut m = manager();
        let top = m.begin();
        let top_xid = m.assign_xid(top).unwrap();
        let sub = m.begin_subtransaction().unwrap();
        let sub_xid = m.assign_xid(sub).unwrap();
        assert_eq!(m.oldest_xmin(), top_xid);
        m.commit(sub).unwrap();
        assert_eq!(m.oldest_xmin(), top_xid);
        m.commit(top).unwrap();
        assert_eq!(m.oldest_xmin(), xid(102));
        assert_eq!(m.oldest_xmin(), sub_xid.next());
    }

    #[test]
    fn command_ids_advance_per_transaction() {
        let mut m = manager();
        let handle = m.begin();
        assert_eq!(m.snapshot().curcid(), CommandId::FIRST);
        assert_eq!(m.advance_command_id(), CommandId::from_u32(1));
        assert_eq!(m.advance_command_id(), CommandId::from_u32(2));
        assert_eq!(m.snapshot().curcid(), CommandId::from_u32(2));
        m.commit(handle).unwrap();
        assert_eq!(m.advance_command_id(), CommandId::INVALID);
    }

    #[test]
    fn try_snapshot_reports_subxid_overflow() {
        let mut m = manager();
        let _top = m.begin();
        for _ in 0..MAX_SUBXIDS - 1 {
            if m.begin_subtransaction().is_err() {
                break;
            }
        }
        // Give every nested transaction an xid: exactly MAX_SUBXIDS are active.
        let handles = m.active.clone();
        for handle in handles {
            let _ = m.assign_xid(handle);
        }
        assert_eq!(m.snapshot().xip().len(), MAX_SUBXIDS);

        // A committed subtransaction stays in progress for other snapshots, so
        // freeing its stack slot lets another xid push us over the limit.
        let sub = *m.active.last().unwrap();
        m.commit(sub).unwrap();
        let extra = m.begin_subtransaction().unwrap();
        let _ = m.assign_xid(extra).unwrap();

        assert!(matches!(
            m.try_snapshot(),
            Err(crate::error::MvccError::SubXidOverflow)
        ));
        // The unlimited snapshot always works.
        assert_eq!(m.snapshot().xip().len(), MAX_SUBXIDS + 1);
    }

    #[test]
    fn is_current_xid_covers_subtransactions() {
        let mut m = manager();
        let top = m.begin();
        let top_xid = m.assign_xid(top).unwrap();
        let sub = m.begin_subtransaction().unwrap();
        let sub_xid = m.assign_xid(sub).unwrap();
        assert!(m.is_current_xid(top_xid));
        assert!(m.is_current_xid(sub_xid));
        assert!(!m.is_current_xid(xid(999)));
    }

    #[test]
    fn checkpoint_with_in_memory_clog_succeeds() {
        let mut m = manager();
        let handle = m.begin();
        let _ = m.assign_xid(handle).unwrap();
        m.checkpoint().unwrap();
        m.commit(handle).unwrap();
    }

    #[test]
    fn truncate_clog_uses_the_oldest_xmin_horizon() {
        let mut clog = Clog::in_memory();
        clog.set_status(xid(5), TransactionStatus::Committed)
            .unwrap();
        let mut m = TransactionManager::with_clog(xid(32_768), clog);
        let handle = m.begin();
        let _ = m.assign_xid(handle).unwrap();
        // The horizon is page 1, so the old page-0 entry is discarded.
        assert_eq!(m.truncate_clog().unwrap(), 1);
        assert_eq!(m.clog().oldest_page(), 1);
    }
}
