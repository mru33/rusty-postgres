//! Transaction lifecycle, snapshots, subtransactions and two-phase commit.
//!
//! [`TransactionManager`] is shared through an [`Arc`] and synchronises its
//! state internally, so several threads can begin, commit, abort and take
//! snapshots concurrently.
//!
//! # Lock order
//!
//! Locks are acquired in this order. Skipping levels is allowed; acquiring a
//! lower-numbered lock while holding a higher-numbered one is not:
//!
//! 1. `manager` - `inner`, the transaction table, active set, next xid and
//!    prepared state,
//! 2. `snapshots` - the registry of live snapshots,
//! 3. `clog` - transaction commit status,
//! 4. `subtrans` - subtransaction parent links,
//! 5. `multixact` - multixact members and offsets (used standalone or by
//!    callers that also hold earlier locks),
//! 6. `commit_ts` - commit and abort timestamps,
//! 7. `xidgen` - the batch-reservation lock inside [`XidGen`],
//! 8. `exports` - the exported-snapshot registry.
//!
//! Most methods take a single lock at a time. `assign_xid` takes `manager`,
//! `clog`, then `subtrans`; `commit` and `abort` take `manager`, `clog`, then
//! `commit_ts`; a snapshot takes `manager` and later `subtrans`. No path holds
//! `subtrans` and then `commit_ts`, so the relative order of the middle levels
//! never reverses.
//!
//! # Subtransactions
//!
//! Subtransactions nest above a parent and must finish before it. A committed
//! subtransaction is recorded as [`TransactionStatus::SubCommitted`] until its
//! top-level transaction resolves. Parent links live in a
//! [`SubtransStore`], which lets a compressed snapshot resolve any subxid to
//! its top-level transaction.
//!
//! # Two-phase commit
//!
//! [`TransactionManager::prepare`] writes the GID and participating xids to a
//! [`TwoPhaseStore`], removes the transaction from the active set and leaves
//! its xids in progress. [`TransactionManager::commit_prepared`] and
//! [`TransactionManager::rollback_prepared`] resolve them later, possibly in a
//! new process after [`TransactionManager::open`] has reloaded the directory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::clog::{Clog, TransactionStatus};
use crate::commit_ts::{CommitTimestamp, CommitTimestampStore};
use crate::error::MvccError;
use crate::exports::{ExportedSnapshots, IsolationLevel};
use crate::snapshot::{Snapshot, SnapshotBuilder, TransactionTable};
use crate::snapshot_registry::{SnapshotGuard, SnapshotRegistry};
use crate::subtrans::SubtransStore;
use crate::twophase::{PreparedTransaction, TwoPhaseStore};
use crate::vacuum::FreezeHorizon;
use crate::xid::{CommandId, TransactionId};
use crate::xidgen::XidGen;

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
    Prepared,
}

#[derive(Debug)]
struct TransactionData {
    xid: TransactionId,
    cid: CommandId,
    state: TransactionState,
    parent: Option<TransactionHandle>,
    children: Vec<TransactionHandle>,
    isolation: IsolationLevel,
    imported_snapshot: Option<Snapshot>,
    imported_from: Option<String>,
    snapshot_taken: bool,
    did_work: bool,
}

#[derive(Debug)]
struct Inner {
    next_xid: TransactionId,
    next_handle: u64,
    transactions: BTreeMap<TransactionHandle, TransactionData>,
    active: BTreeSet<TransactionHandle>,
    prepared_handles: BTreeMap<String, TransactionHandle>,
    twophase: TwoPhaseStore,
}

impl Inner {
    fn new(next_xid: TransactionId, twophase: TwoPhaseStore) -> Self {
        Self {
            next_xid,
            next_handle: 1,
            transactions: BTreeMap::new(),
            active: BTreeSet::new(),
            prepared_handles: BTreeMap::new(),
            twophase,
        }
    }

    fn transaction(&self, handle: TransactionHandle) -> Result<&TransactionData, MvccError> {
        self.transactions
            .get(&handle)
            .ok_or_else(|| unknown_handle(handle))
    }

    fn transaction_mut(
        &mut self,
        handle: TransactionHandle,
    ) -> Result<&mut TransactionData, MvccError> {
        self.transactions
            .get_mut(&handle)
            .ok_or_else(|| unknown_handle(handle))
    }

    fn is_descendant(&self, child: TransactionHandle, ancestor: TransactionHandle) -> bool {
        let mut current = Some(child);
        let mut steps = 0usize;
        while let Some(handle) = current {
            if handle == ancestor {
                return true;
            }
            steps += 1;
            if steps > self.transactions.len() {
                return false;
            }
            current = self.transactions.get(&handle).and_then(|data| data.parent);
        }
        false
    }

    fn has_active_descendant(&self, handle: TransactionHandle) -> bool {
        self.active
            .iter()
            .copied()
            .any(|other| other != handle && self.is_descendant(other, handle))
    }

    fn in_progress_xids(&self) -> Vec<TransactionId> {
        let mut xids = BTreeSet::new();
        for data in self.transactions.values() {
            if matches!(
                data.state,
                TransactionState::InProgress
                    | TransactionState::SubCommitted
                    | TransactionState::Prepared
            ) && data.xid.is_valid()
            {
                xids.insert(data.xid);
            }
        }
        for record in self.twophase.recover() {
            for xid in record.xids() {
                xids.insert(*xid);
            }
        }
        xids.into_iter().collect()
    }

    fn local_oldest_xmin(&self) -> TransactionId {
        self.in_progress_xids()
            .into_iter()
            .reduce(TransactionId::min)
            .unwrap_or(self.next_xid)
    }

    fn current_command_id(&self) -> CommandId {
        self.active
            .iter()
            .next_back()
            .and_then(|handle| self.transactions.get(handle))
            .map_or(CommandId::FIRST, |data| data.cid)
    }

    fn resolve_descendants(
        &mut self,
        handle: TransactionHandle,
        status: TransactionStatus,
        clog: &mut Clog,
    ) -> Result<(), MvccError> {
        let children = self.transaction(handle)?.children.clone();
        for child in children {
            self.resolve_descendants(child, status, clog)?;
            let (xid, state) = {
                let data = self.transaction(child)?;
                (data.xid, data.state)
            };
            if xid.is_valid() && state == TransactionState::SubCommitted {
                clog.set_status(xid, status)?;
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

    fn abort_tree(&mut self, handle: TransactionHandle, clog: &mut Clog) -> Result<(), MvccError> {
        let children = self.transaction(handle)?.children.clone();
        for child in children {
            self.abort_tree(child, clog)?;
        }
        let xid = self.transaction(handle)?.xid;
        if xid.is_valid() {
            clog.set_status(xid, TransactionStatus::Aborted)?;
        }
        self.transaction_mut(handle)?.state = TransactionState::Aborted;
        Ok(())
    }

    fn collect_xids(&self, handle: TransactionHandle, out: &mut Vec<TransactionId>) {
        if let Some(data) = self.transactions.get(&handle) {
            if data.xid.is_valid() {
                out.push(data.xid);
            }
            for child in &data.children {
                self.collect_xids(*child, out);
            }
        }
    }
}

fn unknown_handle(handle: TransactionHandle) -> MvccError {
    MvccError::Corrupt(format!("unknown transaction handle {}", handle.raw()))
}

/// Shared transaction manager with interior synchronisation.
#[derive(Debug)]
pub struct TransactionManager {
    inner: Mutex<Inner>,
    clog: Mutex<Clog>,
    commit_ts: Mutex<CommitTimestampStore>,
    subtrans: Arc<Mutex<SubtransStore>>,
    snapshots: Arc<SnapshotRegistry>,
    exports: ExportedSnapshots,
    xidgen: XidGen,
}

impl TransactionManager {
    /// Creates a manager with in-memory commit log, subtransaction store and
    /// two-phase state.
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
        Self::with_clog_and_twophase(start_xid, clog, TwoPhaseStore::in_memory())
    }

    /// Creates a manager backed by a `pg_twophase`-style directory.
    ///
    /// Prepared transactions found in the directory are loaded and the next
    /// xid is advanced past them.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError`] when the directory cannot be read or a prepared
    /// record is corrupt.
    pub fn open(
        start_xid: TransactionId,
        clog: Clog,
        twophase_dir: impl AsRef<Path>,
    ) -> Result<Self, MvccError> {
        Self::open_with_xidgen(start_xid, clog, twophase_dir, XidGen::new(start_xid))
    }

    /// Like [`TransactionManager::open`], but resumes an existing
    /// [`XidGen`] so reserved transaction ids are never reused.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError`] when the directory cannot be read or a prepared
    /// record is corrupt.
    pub fn open_with_xidgen(
        start_xid: TransactionId,
        clog: Clog,
        twophase_dir: impl AsRef<Path>,
        xidgen: XidGen,
    ) -> Result<Self, MvccError> {
        let twophase = TwoPhaseStore::open(twophase_dir)?;
        let manager = Self::with_parts(start_xid, clog, twophase, xidgen);
        {
            let mut inner = crate::lock(&manager.inner);
            let recovered = inner
                .twophase
                .recover()
                .iter()
                .flat_map(|record| record.xids().iter().copied())
                .reduce(TransactionId::max);
            let mut floor = manager.xidgen.peek();
            if let Some(max) = recovered {
                floor = floor.max(max.next());
            }
            if inner.next_xid.is_older_than(floor) {
                inner.next_xid = floor;
            }
        }
        Ok(manager)
    }

    /// Creates a manager from an existing commit log and two-phase store.
    #[must_use]
    pub fn with_clog_and_twophase(
        start_xid: TransactionId,
        clog: Clog,
        twophase: TwoPhaseStore,
    ) -> Self {
        Self::with_parts(start_xid, clog, twophase, XidGen::new(start_xid))
    }

    fn with_parts(
        start_xid: TransactionId,
        clog: Clog,
        twophase: TwoPhaseStore,
        xidgen: XidGen,
    ) -> Self {
        let start_xid = if start_xid.is_normal() {
            start_xid
        } else {
            TransactionId::FIRST_NORMAL
        };
        let next_xid = start_xid.max(xidgen.peek());
        Self {
            inner: Mutex::new(Inner::new(next_xid, twophase)),
            clog: Mutex::new(clog),
            commit_ts: Mutex::new(CommitTimestampStore::in_memory()),
            subtrans: Arc::new(Mutex::new(SubtransStore::in_memory())),
            snapshots: Arc::new(SnapshotRegistry::new()),
            exports: ExportedSnapshots::new(),
            xidgen,
        }
    }

    /// Returns the transaction id generator.
    #[must_use]
    pub fn xidgen(&self) -> &XidGen {
        &self.xidgen
    }

    /// Returns the commit log.
    pub fn clog(&self) -> MutexGuard<'_, Clog> {
        crate::lock(&self.clog)
    }

    /// Returns the commit log. The guard is the same as [`TransactionManager::clog`].
    pub fn clog_mut(&self) -> MutexGuard<'_, Clog> {
        crate::lock(&self.clog)
    }

    /// Returns the subtransaction parent store.
    pub fn subtrans(&self) -> MutexGuard<'_, SubtransStore> {
        crate::lock(&self.subtrans)
    }

    /// Returns the commit timestamp store.
    pub fn commit_ts(&self) -> MutexGuard<'_, CommitTimestampStore> {
        crate::lock(&self.commit_ts)
    }

    /// Returns the recorded commit timestamp outcome for `xid`.
    #[must_use]
    pub fn commit_timestamp(&self, xid: TransactionId) -> CommitTimestamp {
        crate::lock(&self.commit_ts).commit_timestamp(xid)
    }

    /// SQL entry point `pg_xact_commit_timestamp(xid)`.
    ///
    /// Returns the commit time in microseconds since the Unix epoch, or
    /// `None` for aborted, in-progress and unknown transaction ids.
    #[must_use]
    pub fn pg_xact_commit_timestamp(&self, xid: TransactionId) -> Option<u64> {
        match self.commit_timestamp(xid) {
            CommitTimestamp::Committed(micros) => Some(micros),
            CommitTimestamp::Aborted | CommitTimestamp::InProgress => None,
        }
    }

    /// SQL entry point `pg_last_committed_xact()`.
    ///
    /// Returns the most recently committed `(xid, timestamp)` pair, or `None`
    /// when no commit has been recorded.
    #[must_use]
    pub fn pg_last_committed_xact(&self) -> Option<(TransactionId, u64)> {
        crate::lock(&self.commit_ts).last_committed()
    }

    /// Returns the snapshot registry.
    #[must_use]
    pub fn snapshot_registry(&self) -> &SnapshotRegistry {
        &self.snapshots
    }

    /// Returns the next transaction id that will be assigned.
    #[must_use]
    pub fn next_xid(&self) -> TransactionId {
        crate::lock(&self.inner).next_xid
    }

    /// Returns the number of open transactions and subtransactions.
    #[must_use]
    pub fn active_depth(&self) -> usize {
        crate::lock(&self.inner).active.len()
    }

    /// Returns the open transaction handles, in ascending order.
    #[must_use]
    pub fn active_handles(&self) -> Vec<TransactionHandle> {
        crate::lock(&self.inner).active.iter().copied().collect()
    }

    /// Returns the number of transaction entries ever created.
    #[must_use]
    pub fn transaction_count(&self) -> usize {
        crate::lock(&self.inner).transactions.len()
    }

    /// Starts a top-level transaction with read-committed isolation.
    pub fn begin(&self) -> TransactionHandle {
        self.begin_with_isolation(IsolationLevel::ReadCommitted)
    }

    /// Starts a top-level transaction at `isolation`.
    pub fn begin_with_isolation(&self, isolation: IsolationLevel) -> TransactionHandle {
        let mut inner = crate::lock(&self.inner);
        let handle = TransactionHandle(inner.next_handle);
        inner.next_handle = inner.next_handle.wrapping_add(1);
        inner.transactions.insert(
            handle,
            TransactionData {
                xid: TransactionId::INVALID,
                cid: CommandId::FIRST,
                state: TransactionState::InProgress,
                parent: None,
                children: Vec::new(),
                isolation,
                imported_snapshot: None,
                imported_from: None,
                snapshot_taken: false,
                did_work: false,
            },
        );
        inner.active.insert(handle);
        handle
    }

    /// Starts a subtransaction below the most recently started transaction.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when no transaction is active.
    pub fn begin_subtransaction(&self) -> Result<TransactionHandle, MvccError> {
        let parent = {
            let inner = crate::lock(&self.inner);
            inner.active.iter().next_back().copied()
        };
        match parent {
            Some(parent) => self.begin_subtransaction_of(parent),
            None => Err(MvccError::Unsupported(
                "subtransaction requires a parent transaction".into(),
            )),
        }
    }

    /// Starts a subtransaction below `parent`.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when `parent` is not active.
    pub fn begin_subtransaction_of(
        &self,
        parent: TransactionHandle,
    ) -> Result<TransactionHandle, MvccError> {
        let mut inner = crate::lock(&self.inner);
        if !inner.active.contains(&parent) {
            return Err(MvccError::Unsupported(format!(
                "transaction {} is not active",
                parent.raw()
            )));
        }
        let isolation = inner
            .transactions
            .get(&parent)
            .map_or(IsolationLevel::ReadCommitted, |data| data.isolation);
        let handle = TransactionHandle(inner.next_handle);
        inner.next_handle = inner.next_handle.wrapping_add(1);
        inner.transactions.insert(
            handle,
            TransactionData {
                xid: TransactionId::INVALID,
                cid: CommandId::FIRST,
                state: TransactionState::InProgress,
                parent: Some(parent),
                children: Vec::new(),
                isolation,
                imported_snapshot: None,
                imported_from: None,
                snapshot_taken: false,
                did_work: false,
            },
        );
        if let Some(data) = inner.transactions.get_mut(&parent) {
            data.children.push(handle);
        }
        inner.active.insert(handle);
        Ok(handle)
    }

    /// Assigns transaction ids to `handle` and any ancestors that lack one.
    ///
    /// Repeated calls return the same id.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] for an unknown handle,
    /// [`MvccError::Unsupported`] for a finished transaction and any commit-log
    /// or subtransaction-store error.
    pub fn assign_xid(&self, handle: TransactionHandle) -> Result<TransactionId, MvccError> {
        let mut inner = crate::lock(&self.inner);
        let existing = inner.transaction(handle)?.xid;
        if existing.is_valid() {
            return Ok(existing);
        }

        let mut chain = Vec::new();
        let mut cursor = Some(handle);
        while let Some(current) = cursor {
            chain.push(current);
            cursor = inner
                .transactions
                .get(&current)
                .and_then(|data| data.parent);
        }
        chain.reverse();

        let mut assignments = Vec::new();
        for current in chain {
            let parent_xid = inner
                .transactions
                .get(&current)
                .and_then(|data| data.parent)
                .and_then(|parent| inner.transactions.get(&parent))
                .map(|data| data.xid);
            let (state, has_xid) = {
                let data = inner
                    .transactions
                    .get(&current)
                    .ok_or_else(|| unknown_handle(current))?;
                (data.state, data.xid.is_valid())
            };
            if has_xid {
                continue;
            }
            if state != TransactionState::InProgress {
                return Err(MvccError::Unsupported(
                    "cannot assign an xid to a finished transaction".into(),
                ));
            }
            let xid = self.xidgen.next_xid()?;
            inner.next_xid = xid.next();
            if let Some(data) = inner.transactions.get_mut(&current) {
                data.xid = xid;
                data.did_work = true;
            }
            assignments.push((xid, parent_xid));
        }

        let xid = inner.transaction(handle)?.xid;
        let clog = crate::lock(&self.clog);
        for (assigned, _) in &assignments {
            clog.set_status(*assigned, TransactionStatus::InProgress)?;
        }
        let subtrans = crate::lock(&self.subtrans);
        for (assigned, parent) in assignments {
            if let Some(parent) = parent
                && parent.is_valid()
            {
                subtrans.set_parent(assigned, parent)?;
            }
        }
        Ok(xid)
    }

    /// Commits `handle`, which must have no active descendants.
    ///
    /// A subtransaction becomes [`TransactionStatus::SubCommitted`]; a
    /// top-level commit resolves every descendant to
    /// [`TransactionStatus::Committed`].
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when the transaction is not active or
    /// still has active descendants, and any commit-log error.
    pub fn commit(&self, handle: TransactionHandle) -> Result<(), MvccError> {
        let mut inner = crate::lock(&self.inner);
        let mut clog = crate::lock(&self.clog);
        if !inner.active.contains(&handle) {
            return Err(MvccError::Unsupported(format!(
                "transaction {} is not active",
                handle.raw()
            )));
        }
        if inner.has_active_descendant(handle) {
            return Err(MvccError::Unsupported(
                "subtransactions must finish before their parent".into(),
            ));
        }
        let (xid, parent) = {
            let data = inner.transaction(handle)?;
            (data.xid, data.parent)
        };
        let status = if parent.is_some() {
            TransactionStatus::SubCommitted
        } else {
            TransactionStatus::Committed
        };
        if xid.is_valid() {
            clog.set_status(xid, status)?;
        }
        {
            let data = inner.transaction_mut(handle)?;
            data.state = if parent.is_some() {
                TransactionState::SubCommitted
            } else {
                TransactionState::Committed
            };
        }
        inner.active.remove(&handle);
        self.release_export_state(&mut inner, handle);
        if parent.is_none() {
            inner.resolve_descendants(handle, TransactionStatus::Committed, &mut clog)?;
            let mut xids = Vec::new();
            inner.collect_xids(handle, &mut xids);
            let commit_ts = crate::lock(&self.commit_ts);
            for xid in xids {
                commit_ts.record_commit_now(xid)?;
            }
        }
        Ok(())
    }

    /// Aborts `handle` and every descendant.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when the transaction is not active or
    /// still has active descendants, and any commit-log error.
    pub fn abort(&self, handle: TransactionHandle) -> Result<(), MvccError> {
        let mut inner = crate::lock(&self.inner);
        let mut clog = crate::lock(&self.clog);
        if !inner.active.contains(&handle) {
            return Err(MvccError::Unsupported(format!(
                "transaction {} is not active",
                handle.raw()
            )));
        }
        if inner.has_active_descendant(handle) {
            return Err(MvccError::Unsupported(
                "subtransactions must finish before their parent".into(),
            ));
        }
        inner.abort_tree(handle, &mut clog)?;
        inner.active.remove(&handle);
        self.release_export_state(&mut inner, handle);
        let mut xids = Vec::new();
        inner.collect_xids(handle, &mut xids);
        let commit_ts = crate::lock(&self.commit_ts);
        for xid in xids {
            commit_ts.record_abort(xid)?;
        }
        Ok(())
    }

    /// Takes a snapshot of the current transaction table.
    ///
    /// Uses the imported snapshot of the most recently started transaction
    /// when one is installed.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        match self.current_handle() {
            Some(handle) => self.snapshot_for(handle),
            None => self.build_snapshot(),
        }
    }

    /// Takes a snapshot for `handle`, honouring an imported snapshot.
    #[must_use]
    pub fn snapshot_for(&self, handle: TransactionHandle) -> Snapshot {
        let (imported, curcid) = {
            let mut inner = crate::lock(&self.inner);
            let curcid = inner.current_command_id();
            let imported = inner
                .transactions
                .get(&handle)
                .and_then(|data| data.imported_snapshot.clone());
            if let Some(data) = inner.transactions.get_mut(&handle) {
                data.snapshot_taken = true;
            }
            (imported, curcid)
        };
        if let Some(mut snapshot) = imported {
            snapshot.set_curcid(curcid);
            return snapshot;
        }
        self.build_snapshot()
    }

    /// Takes a snapshot, keeping the fallible signature for callers that want
    /// to handle a hard capacity error.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::SubXidOverflow`] only if the snapshot's hard cap is
    /// reached without a subtransaction store to compress it.
    pub fn try_snapshot(&self) -> Result<Snapshot, MvccError> {
        match self.current_handle() {
            Some(handle) => Ok(self.snapshot_for(handle)),
            None => self.try_build_snapshot(),
        }
    }

    fn current_handle(&self) -> Option<TransactionHandle> {
        crate::lock(&self.inner).active.iter().next_back().copied()
    }

    fn build_snapshot(&self) -> Snapshot {
        self.try_build_snapshot().unwrap_or_else(|_| {
            let inner = crate::lock(&self.inner);
            Snapshot::new(
                inner.local_oldest_xmin(),
                inner.next_xid,
                Vec::new(),
                inner.current_command_id(),
            )
        })
    }

    fn try_build_snapshot(&self) -> Result<Snapshot, MvccError> {
        let (xmin, xmax, curcid, xids) = {
            let inner = crate::lock(&self.inner);
            (
                inner.local_oldest_xmin(),
                inner.next_xid,
                inner.current_command_id(),
                inner.in_progress_xids(),
            )
        };
        let mut builder = SnapshotBuilder::new()
            .with_bounds(xmin, xmax)
            .with_curcid(curcid)
            .with_subtrans(Arc::clone(&self.subtrans));
        builder.add_xips(xids)?;
        Ok(builder.build())
    }

    /// Registers a snapshot and returns a guard that unregisters it on drop.
    #[must_use]
    pub fn register_snapshot(&self) -> SnapshotGuard {
        let snapshot = self.snapshot();
        self.snapshots.register(snapshot)
    }

    /// Returns the `pg_export_snapshot()` id for the current transaction.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when no transaction is active.
    pub fn pg_export_snapshot(&self) -> Result<String, MvccError> {
        let handle = self.current_handle().ok_or_else(|| {
            MvccError::Unsupported("no active transaction to export a snapshot from".into())
        })?;
        self.pg_export_snapshot_for(handle)
    }

    /// Exports the snapshot of `handle` under a generated id.
    ///
    /// The exported snapshot stays live until the transaction ends and every
    /// importer has released it.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when `handle` is not active.
    pub fn pg_export_snapshot_for(&self, handle: TransactionHandle) -> Result<String, MvccError> {
        let isolation = {
            let inner = crate::lock(&self.inner);
            if !inner.active.contains(&handle) {
                return Err(MvccError::Unsupported(format!(
                    "transaction {} is not active",
                    handle.raw()
                )));
            }
            inner
                .transactions
                .get(&handle)
                .map_or(IsolationLevel::ReadCommitted, |data| data.isolation)
        };
        let snapshot = self.snapshot_for(handle);
        let guard = self.snapshots.register(snapshot);
        Ok(self.exports.export(guard, handle, isolation))
    }

    /// Returns the current snapshot as `pg_current_snapshot()` text.
    #[must_use]
    pub fn pg_current_snapshot(&self) -> String {
        self.snapshot().to_pg_snapshot()
    }

    /// Implements `SET TRANSACTION SNAPSHOT 'id'`.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::InvalidTransactionState`] (SQLSTATE 25001) when the
    /// transaction already took a snapshot or did work, and
    /// [`MvccError::Unsupported`] when the id is not live or was not exported
    /// from a repeatable-read or serializable transaction.
    pub fn set_transaction_snapshot(
        &self,
        handle: TransactionHandle,
        id: &str,
    ) -> Result<(), MvccError> {
        let mut inner = crate::lock(&self.inner);
        let data = inner.transaction(handle)?;
        if data.parent.is_some() {
            return Err(MvccError::Unsupported(
                "SET TRANSACTION SNAPSHOT is only allowed for a top-level transaction".into(),
            ));
        }
        if !inner.active.contains(&handle) {
            return Err(MvccError::Unsupported(format!(
                "transaction {} is not active",
                handle.raw()
            )));
        }
        if data.snapshot_taken || data.did_work || data.imported_from.is_some() {
            return Err(MvccError::InvalidTransactionState(
                "SET TRANSACTION SNAPSHOT must be called before any query or write".into(),
            ));
        }
        let acquired = self.exports.acquire(id)?;
        if !acquired.isolation().allows_snapshot_import() {
            self.exports.release_import(id);
            return Err(MvccError::Unsupported(format!(
                "exported snapshot {id} is not from a repeatable-read or serializable transaction"
            )));
        }
        let snapshot = acquired.snapshot().clone();
        let data = inner.transaction_mut(handle)?;
        data.imported_snapshot = Some(snapshot);
        data.imported_from = Some(id.to_string());
        data.snapshot_taken = true;
        Ok(())
    }

    /// Returns the isolation level of `handle`.
    #[must_use]
    pub fn isolation(&self, handle: TransactionHandle) -> Option<IsolationLevel> {
        crate::lock(&self.inner)
            .transactions
            .get(&handle)
            .map(|data| data.isolation)
    }

    /// Returns the number of live exported snapshots.
    #[must_use]
    pub fn exported_snapshot_count(&self) -> usize {
        self.exports.len()
    }

    /// Returns the number of importers holding exported snapshot `id`.
    #[must_use]
    pub fn exported_snapshot_importers(&self, id: &str) -> Option<usize> {
        self.exports.importers(id)
    }

    fn release_export_state(&self, inner: &mut Inner, handle: TransactionHandle) {
        let (imported_from, is_top) = match inner.transactions.get(&handle) {
            Some(data) => (data.imported_from.clone(), data.parent.is_none()),
            None => (None, false),
        };
        if let Some(id) = imported_from {
            self.exports.release_import(&id);
        }
        if is_top {
            self.exports.release_exporter(handle);
        }
    }

    /// Returns the oldest transaction id that may still be needed by an active
    /// transaction or a registered snapshot, or the next id when there is
    /// none.
    #[must_use]
    pub fn oldest_xmin(&self) -> TransactionId {
        let local = crate::lock(&self.inner).local_oldest_xmin();
        match self.snapshots.oldest_xmin() {
            Some(registered) => local.min(registered),
            None => local,
        }
    }

    /// Computes the freeze horizon from the current oldest-xmin horizon.
    #[must_use]
    pub fn freeze_horizon(&self, freeze_min_age: u32) -> FreezeHorizon {
        FreezeHorizon::from_age(self.oldest_xmin(), freeze_min_age)
    }

    /// Returns the xid of the most recently started active transaction, or
    /// [`TransactionId::INVALID`].
    #[must_use]
    pub fn current_xid(&self) -> TransactionId {
        let inner = crate::lock(&self.inner);
        inner
            .active
            .iter()
            .next_back()
            .and_then(|handle| inner.transactions.get(handle))
            .map_or(TransactionId::INVALID, |data| data.xid)
    }

    /// Returns `true` when `xid` belongs to an open or prepared transaction.
    #[must_use]
    pub fn is_current_xid(&self, xid: TransactionId) -> bool {
        crate::lock(&self.inner).transactions.values().any(|data| {
            data.xid == xid
                && matches!(
                    data.state,
                    TransactionState::InProgress
                        | TransactionState::SubCommitted
                        | TransactionState::Prepared
                )
        })
    }

    /// Advances the command id of the most recently started transaction.
    ///
    /// Returns [`CommandId::INVALID`] when no transaction is active.
    pub fn advance_command_id(&self) -> CommandId {
        let handle = {
            let inner = crate::lock(&self.inner);
            inner.active.iter().next_back().copied()
        };
        match handle {
            Some(handle) => self
                .advance_command_id_for(handle)
                .unwrap_or(CommandId::INVALID),
            None => CommandId::INVALID,
        }
    }

    /// Advances the command id of `handle` and returns the new value.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] for an unknown handle.
    pub fn advance_command_id_for(
        &self,
        handle: TransactionHandle,
    ) -> Result<CommandId, MvccError> {
        let mut inner = crate::lock(&self.inner);
        let data = inner.transaction_mut(handle)?;
        data.cid = data.cid.next();
        data.did_work = true;
        Ok(data.cid)
    }

    /// Returns the commit-log status of `xid`.
    #[must_use]
    pub fn status(&self, xid: TransactionId) -> TransactionStatus {
        crate::lock(&self.clog).get_status(xid)
    }

    /// Persists pending commit-log changes.
    ///
    /// # Errors
    ///
    /// Returns any [`MvccError`] reported by [`Clog::checkpoint`].
    pub fn checkpoint(&self) -> Result<(), MvccError> {
        crate::lock(&self.clog).checkpoint()
    }

    /// Truncates commit-log state older than the current oldest-xmin horizon.
    ///
    /// The caller must have frozen or removed every tuple that could still
    /// reference the discarded ids.
    ///
    /// # Errors
    ///
    /// Returns any [`MvccError`] reported by [`Clog::truncate`].
    pub fn truncate_clog(&self) -> Result<u64, MvccError> {
        let horizon = self.oldest_xmin();
        crate::lock(&self.clog).truncate(horizon)
    }

    /// Prepares the top-level transaction `handle` under `gid`.
    ///
    /// The GID and every participating xid are persisted, the transaction
    /// leaves the active set, and its xids remain in progress until
    /// [`TransactionManager::commit_prepared`] or
    /// [`TransactionManager::rollback_prepared`] runs.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::DuplicateGid`] when `gid` is already prepared
    /// (SQLSTATE 42710), [`MvccError::Unsupported`] for invalid transaction
    /// shapes, and any store error.
    pub fn prepare(&self, handle: TransactionHandle, gid: &str) -> Result<(), MvccError> {
        let mut inner = crate::lock(&self.inner);
        if inner.twophase.get(gid).is_some() || inner.prepared_handles.contains_key(gid) {
            return Err(MvccError::DuplicateGid(gid.to_string()));
        }
        let data = inner.transaction(handle)?;
        if data.parent.is_some() {
            return Err(MvccError::Unsupported(
                "only top-level transactions can be prepared".into(),
            ));
        }
        if !data.xid.is_valid() {
            return Err(MvccError::Unsupported(
                "prepared transaction requires an assigned xid".into(),
            ));
        }
        if !inner.active.contains(&handle) {
            return Err(MvccError::Unsupported(format!(
                "transaction {} is not active",
                handle.raw()
            )));
        }
        if inner.has_active_descendant(handle) {
            return Err(MvccError::Unsupported(
                "subtransactions must finish before prepare".into(),
            ));
        }
        let mut xids = Vec::new();
        inner.collect_xids(handle, &mut xids);
        let record = PreparedTransaction::new(gid.to_string(), xids)?;
        inner.twophase.prepare(record)?;
        inner.prepared_handles.insert(gid.to_string(), handle);
        inner.transaction_mut(handle)?.state = TransactionState::Prepared;
        inner.active.remove(&handle);
        self.release_export_state(&mut inner, handle);
        Ok(())
    }

    /// Commits the prepared transaction `gid`.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when no such GID is prepared and any
    /// commit-log or two-phase store error.
    pub fn commit_prepared(&self, gid: &str) -> Result<(), MvccError> {
        self.finish_prepared(gid, TransactionStatus::Committed)
    }

    /// Rolls back the prepared transaction `gid`.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Unsupported`] when no such GID is prepared and any
    /// commit-log or two-phase store error.
    pub fn rollback_prepared(&self, gid: &str) -> Result<(), MvccError> {
        self.finish_prepared(gid, TransactionStatus::Aborted)
    }

    fn finish_prepared(&self, gid: &str, status: TransactionStatus) -> Result<(), MvccError> {
        let mut inner = crate::lock(&self.inner);
        let record = inner.twophase.get(gid).ok_or_else(|| {
            MvccError::Unsupported(format!("no prepared transaction with GID {gid}"))
        })?;
        let mut clog = crate::lock(&self.clog);
        for xid in record.xids() {
            clog.set_status(*xid, status)?;
        }
        match status {
            TransactionStatus::Committed => {
                inner.twophase.commit(gid)?;
            }
            _ => {
                inner.twophase.rollback(gid)?;
            }
        }
        if let Some(handle) = inner.prepared_handles.remove(gid) {
            inner.resolve_descendants(handle, status, &mut clog)?;
            if let Some(data) = inner.transactions.get_mut(&handle) {
                data.state = match status {
                    TransactionStatus::Committed => TransactionState::Committed,
                    _ => TransactionState::Aborted,
                };
            }
        }
        let commit_ts = crate::lock(&self.commit_ts);
        for xid in record.xids() {
            match status {
                TransactionStatus::Committed => commit_ts.record_commit_now(*xid)?,
                _ => commit_ts.record_abort(*xid)?,
            }
        }
        Ok(())
    }

    /// Returns the prepared transactions currently known, including those
    /// loaded from disk at startup.
    #[must_use]
    pub fn recover_prepared(&self) -> Vec<PreparedTransaction> {
        crate::lock(&self.inner).twophase.recover()
    }

    /// Returns the prepared GIDs currently known.
    #[must_use]
    pub fn prepared_gids(&self) -> Vec<String> {
        crate::lock(&self.inner).twophase.gids()
    }
}

impl TransactionTable for TransactionManager {
    fn snapshot_xmin(&self) -> TransactionId {
        crate::lock(&self.inner).local_oldest_xmin()
    }

    fn snapshot_xmax(&self) -> TransactionId {
        crate::lock(&self.inner).next_xid
    }

    fn in_progress_xids(&self) -> Vec<TransactionId> {
        crate::lock(&self.inner).in_progress_xids()
    }

    fn current_command_id(&self) -> CommandId {
        crate::lock(&self.inner).current_command_id()
    }

    fn subtrans(&self) -> Option<Arc<Mutex<SubtransStore>>> {
        Some(Arc::clone(&self.subtrans))
    }
}

#[cfg(test)]
mod tests {
    use super::{TransactionHandle, TransactionManager};
    use crate::clog::{Clog, TransactionStatus};
    use crate::exports::IsolationLevel;
    use crate::snapshot::{MAX_SUBXIDS, PgSnapshot, Snapshot};
    use crate::xid::{CommandId, TransactionId};
    use crate::xidgen::{XID_BATCH_SIZE, XidGen};
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    fn manager() -> TransactionManager {
        TransactionManager::new(xid(100))
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "rusty_mvcc_{prefix}_{}_{sequence}_{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn begin_is_lazy_about_xid_assignment() {
        let m = manager();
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
        let m = manager();
        let handle = m.begin();
        let assigned = m.assign_xid(handle).unwrap();
        m.commit(handle).unwrap();
        assert_eq!(m.status(assigned), TransactionStatus::Committed);
        assert_eq!(m.active_depth(), 0);
        assert_eq!(m.current_xid(), TransactionId::INVALID);
    }

    #[test]
    fn abort_marks_the_clog() {
        let m = manager();
        let handle = m.begin();
        let assigned = m.assign_xid(handle).unwrap();
        m.abort(handle).unwrap();
        assert_eq!(m.status(assigned), TransactionStatus::Aborted);
        assert_eq!(m.active_depth(), 0);
    }

    #[test]
    fn snapshot_lists_in_progress_xids() {
        let m = manager();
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
        let m = manager();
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
        let m = manager();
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
        let m = manager();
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
        let m = manager();
        let top = m.begin();
        let _sub = m.begin_subtransaction().unwrap();
        let err = m.commit(top).unwrap_err();
        assert!(matches!(err, crate::error::MvccError::Unsupported(_)));
    }

    #[test]
    fn subtransaction_requires_a_parent() {
        let m = manager();
        assert!(matches!(
            m.begin_subtransaction(),
            Err(crate::error::MvccError::Unsupported(_))
        ));
    }

    #[test]
    fn deep_subtransactions_compress_snapshot() {
        let m = manager();
        let top = m.begin();
        let top_xid = m.assign_xid(top).unwrap();
        let mut current = top;
        let mut last_xid = top_xid;
        for _ in 0..(MAX_SUBXIDS * 2) {
            current = m.begin_subtransaction_of(current).unwrap();
            last_xid = m.assign_xid(current).unwrap();
        }
        let snap = m.snapshot();
        assert!(snap.suboverflowed());
        assert_eq!(snap.xip(), &[top_xid]);
        assert!(snap.xid_in_progress(last_xid));
        assert_eq!(m.subtrans().top_parent(last_xid), top_xid);
    }

    #[test]
    fn try_snapshot_compresses_instead_of_overflowing() {
        let m = manager();
        let top = m.begin();
        let top_xid = m.assign_xid(top).unwrap();
        let mut current = top;
        for _ in 0..=MAX_SUBXIDS {
            current = m.begin_subtransaction_of(current).unwrap();
            let _ = m.assign_xid(current).unwrap();
        }
        let snap = m.try_snapshot().unwrap();
        assert!(snap.suboverflowed());
        assert_eq!(snap.xip(), &[top_xid]);
    }

    #[test]
    fn oldest_xmin_tracks_active_transactions() {
        let m = manager();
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
        let m = manager();
        let handle = m.begin();
        assert_eq!(m.snapshot().curcid(), CommandId::FIRST);
        assert_eq!(m.advance_command_id(), CommandId::from_u32(1));
        assert_eq!(m.advance_command_id(), CommandId::from_u32(2));
        assert_eq!(m.snapshot().curcid(), CommandId::from_u32(2));
        m.commit(handle).unwrap();
        assert_eq!(m.advance_command_id(), CommandId::INVALID);
    }

    #[test]
    fn is_current_xid_covers_subtransactions() {
        let m = manager();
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
        let m = manager();
        let handle = m.begin();
        let _ = m.assign_xid(handle).unwrap();
        m.checkpoint().unwrap();
        m.commit(handle).unwrap();
    }

    #[test]
    fn truncate_clog_uses_the_oldest_xmin_horizon() {
        let clog = Clog::in_memory();
        clog.set_status(xid(5), TransactionStatus::Committed)
            .unwrap();
        let m = TransactionManager::with_clog(xid(32_768), clog);
        let handle = m.begin();
        let _ = m.assign_xid(handle).unwrap();
        assert_eq!(m.truncate_clog().unwrap(), 1);
        assert_eq!(m.clog().oldest_page(), 1);
    }

    #[test]
    fn prepare_commit_roundtrip() {
        let m = manager();
        let handle = m.begin();
        let assigned = m.assign_xid(handle).unwrap();
        m.prepare(handle, "gid-commit").unwrap();
        assert_eq!(m.active_depth(), 0);
        assert_eq!(m.status(assigned), TransactionStatus::InProgress);
        assert!(m.snapshot().xid_in_progress(assigned));
        assert_eq!(m.recover_prepared().len(), 1);
        m.commit_prepared("gid-commit").unwrap();
        assert_eq!(m.status(assigned), TransactionStatus::Committed);
        assert!(m.recover_prepared().is_empty());
    }

    #[test]
    fn prepare_rollback_roundtrip() {
        let m = manager();
        let handle = m.begin();
        let assigned = m.assign_xid(handle).unwrap();
        m.prepare(handle, "gid-rollback").unwrap();
        m.rollback_prepared("gid-rollback").unwrap();
        assert_eq!(m.status(assigned), TransactionStatus::Aborted);
        assert!(m.recover_prepared().is_empty());
    }

    #[test]
    fn duplicate_gid_is_rejected() {
        let m = manager();
        let first = m.begin();
        let _ = m.assign_xid(first).unwrap();
        m.prepare(first, "same-gid").unwrap();
        let second = m.begin();
        let _ = m.assign_xid(second).unwrap();
        let err = m.prepare(second, "same-gid").unwrap_err();
        assert!(matches!(
            err,
            crate::error::MvccError::DuplicateGid(ref gid) if gid == "same-gid"
        ));
        assert!(err.to_string().contains("42710"));
    }

    #[test]
    fn prepared_survives_reopen_and_commits() {
        let dir = TempDir::new("manager_2pc_commit");
        let assigned;
        {
            let m = TransactionManager::open(xid(100), Clog::in_memory(), dir.path()).unwrap();
            let handle = m.begin();
            assigned = m.assign_xid(handle).unwrap();
            m.prepare(handle, "persisted").unwrap();
        }
        let m = TransactionManager::open(xid(100), Clog::in_memory(), dir.path()).unwrap();
        assert_eq!(m.next_xid(), assigned.next());
        assert!(m.snapshot().xid_in_progress(assigned));
        assert_eq!(m.recover_prepared()[0].gid(), "persisted");
        m.commit_prepared("persisted").unwrap();
        assert_eq!(m.status(assigned), TransactionStatus::Committed);
    }

    #[test]
    fn prepared_survives_reopen_and_rolls_back() {
        let dir = TempDir::new("manager_2pc_rollback");
        let assigned;
        {
            let m = TransactionManager::open(xid(100), Clog::in_memory(), dir.path()).unwrap();
            let handle = m.begin();
            assigned = m.assign_xid(handle).unwrap();
            m.prepare(handle, "persisted").unwrap();
        }
        let m = TransactionManager::open(xid(100), Clog::in_memory(), dir.path()).unwrap();
        m.rollback_prepared("persisted").unwrap();
        assert_eq!(m.status(assigned), TransactionStatus::Aborted);
        assert!(m.recover_prepared().is_empty());
    }

    #[test]
    fn prepare_requires_an_assigned_xid() {
        let m = manager();
        let handle = m.begin();
        assert!(matches!(
            m.prepare(handle, "gid"),
            Err(crate::error::MvccError::Unsupported(_))
        ));
    }

    #[test]
    fn horizon_is_held_by_registered_snapshots() {
        let m = manager();
        let first = m.begin();
        let first_xid = m.assign_xid(first).unwrap();
        let guard = m.register_snapshot();
        assert_eq!(guard.xmin(), first_xid);
        let second = m.begin();
        let _ = m.assign_xid(second).unwrap();
        m.commit(second).unwrap();
        m.commit(first).unwrap();

        assert_eq!(m.oldest_xmin(), first_xid);
        let horizon = m.freeze_horizon(10);
        assert_eq!(horizon.oldest_xmin(), first_xid);

        drop(guard);
        assert_eq!(m.oldest_xmin(), xid(102));
        assert!(m.snapshot_registry().is_empty());
    }

    #[test]
    fn persisted_xidgen_is_not_reused_after_reopen() {
        let dir = TempDir::new("manager_xidgen");
        let watermark = dir.path().join("xid_high_water");
        let twophase = dir.path().join("twophase");
        let first;
        {
            let xidgen = XidGen::open(&watermark, xid(100)).unwrap();
            let m = TransactionManager::open_with_xidgen(
                xid(100),
                Clog::in_memory(),
                &twophase,
                xidgen,
            )
            .unwrap();
            let handle = m.begin();
            first = m.assign_xid(handle).unwrap();
        }
        let xidgen = XidGen::open(&watermark, xid(100)).unwrap();
        let m =
            TransactionManager::open_with_xidgen(xid(100), Clog::in_memory(), &twophase, xidgen)
                .unwrap();
        assert_eq!(m.next_xid(), xid(100 + XID_BATCH_SIZE));
        assert!(first.is_older_than(m.next_xid()));
        let handle = m.begin();
        assert_eq!(m.assign_xid(handle).unwrap(), xid(100 + XID_BATCH_SIZE));
    }

    #[test]
    fn commit_timestamps_are_recorded() {
        let m = manager();
        let handle = m.begin();
        let assigned = m.assign_xid(handle).unwrap();
        assert!(m.commit_timestamp(assigned).is_in_progress());
        m.commit(handle).unwrap();
        assert!(m.commit_timestamp(assigned).is_committed());
        assert!(m.commit_timestamp(assigned).as_micros().unwrap() > 0);
    }

    #[test]
    fn abort_timestamps_are_recorded() {
        let m = manager();
        let handle = m.begin();
        let assigned = m.assign_xid(handle).unwrap();
        m.abort(handle).unwrap();
        assert!(m.commit_timestamp(assigned).is_aborted());
    }

    #[test]
    fn subtransaction_timestamp_resolves_with_parent() {
        let m = manager();
        let top = m.begin();
        let top_xid = m.assign_xid(top).unwrap();
        let sub = m.begin_subtransaction().unwrap();
        let sub_xid = m.assign_xid(sub).unwrap();
        m.commit(sub).unwrap();
        assert!(m.commit_timestamp(sub_xid).is_in_progress());
        m.commit(top).unwrap();
        assert!(m.commit_timestamp(top_xid).is_committed());
        assert!(m.commit_timestamp(sub_xid).is_committed());
    }

    #[test]
    fn sql_commit_timestamp_functions() {
        let m = manager();
        let handle = m.begin();
        let assigned = m.assign_xid(handle).unwrap();
        assert_eq!(m.pg_xact_commit_timestamp(assigned), None);
        assert_eq!(m.pg_last_committed_xact(), None);
        m.commit(handle).unwrap();
        let timestamp = m.pg_xact_commit_timestamp(assigned).unwrap();
        assert!(timestamp > 0);
        assert_eq!(m.pg_last_committed_xact(), Some((assigned, timestamp)));
    }

    #[test]
    fn sql_timestamp_functions_for_aborted_and_in_progress() {
        let m = manager();
        let aborted = m.begin();
        let aborted_xid = m.assign_xid(aborted).unwrap();
        m.abort(aborted).unwrap();
        assert_eq!(m.pg_xact_commit_timestamp(aborted_xid), None);
        assert_eq!(m.pg_last_committed_xact(), None);

        let running = m.begin();
        let running_xid = m.assign_xid(running).unwrap();
        assert_eq!(m.pg_xact_commit_timestamp(running_xid), None);
    }

    #[test]
    fn export_and_import_snapshot() {
        let m = TransactionManager::new(xid(100));
        let exporter = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let exporter_xid = m.assign_xid(exporter).unwrap();
        let id = m.pg_export_snapshot_for(exporter).unwrap();
        let exported_text = m.snapshot_for(exporter).to_pg_snapshot();

        let importer = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        m.set_transaction_snapshot(importer, &id).unwrap();
        let imported = m.snapshot_for(importer);
        let exported = Snapshot::from_pg_snapshot(&exported_text).unwrap();
        assert_eq!(imported.xmin(), exported.xmin());
        assert_eq!(imported.xmax(), exported.xmax());
        assert_eq!(imported.xip(), exported.xip());
        assert!(imported.xip().contains(&exporter_xid));
    }

    #[test]
    fn import_after_work_fails() {
        let m = TransactionManager::new(xid(100));
        let exporter = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let _ = m.assign_xid(exporter).unwrap();
        let id = m.pg_export_snapshot_for(exporter).unwrap();

        let importer = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let _ = m.assign_xid(importer).unwrap();
        let err = m.set_transaction_snapshot(importer, &id).unwrap_err();
        assert!(matches!(
            err,
            crate::error::MvccError::InvalidTransactionState(_)
        ));
        assert!(err.to_string().contains("25001"));
    }

    #[test]
    fn import_after_snapshot_fails() {
        let m = TransactionManager::new(xid(100));
        let exporter = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let _ = m.assign_xid(exporter).unwrap();
        let id = m.pg_export_snapshot_for(exporter).unwrap();

        let importer = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let _ = m.snapshot_for(importer);
        assert!(matches!(
            m.set_transaction_snapshot(importer, &id),
            Err(crate::error::MvccError::InvalidTransactionState(_))
        ));
    }

    #[test]
    fn exported_snapshot_is_released_at_transaction_end() {
        let m = TransactionManager::new(xid(100));
        let exporter = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let _ = m.assign_xid(exporter).unwrap();
        let id = m.pg_export_snapshot_for(exporter).unwrap();
        assert_eq!(m.exported_snapshot_count(), 1);
        m.commit(exporter).unwrap();
        assert_eq!(m.exported_snapshot_count(), 0);

        let importer = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        assert!(m.set_transaction_snapshot(importer, &id).is_err());
    }

    #[test]
    fn importer_reference_keeps_the_export_alive() {
        let m = TransactionManager::new(xid(100));
        let exporter = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let _ = m.assign_xid(exporter).unwrap();
        let id = m.pg_export_snapshot_for(exporter).unwrap();

        let importer = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        m.set_transaction_snapshot(importer, &id).unwrap();
        m.commit(exporter).unwrap();
        assert_eq!(m.exported_snapshot_count(), 1);
        assert_eq!(m.exported_snapshot_importers(&id), Some(1));
        m.abort(importer).unwrap();
        assert_eq!(m.exported_snapshot_count(), 0);
    }

    #[test]
    fn concurrent_exports_get_distinct_ids() {
        let m = TransactionManager::new(xid(100));
        let first = m.begin_with_isolation(IsolationLevel::Serializable);
        let second = m.begin_with_isolation(IsolationLevel::Serializable);
        let first_id = m.pg_export_snapshot_for(first).unwrap();
        let second_id = m.pg_export_snapshot_for(second).unwrap();
        assert_ne!(first_id, second_id);
        assert_eq!(m.exported_snapshot_count(), 2);
    }

    #[test]
    fn import_from_a_committed_transaction_fails() {
        let m = TransactionManager::new(xid(100));
        let exporter = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let _ = m.assign_xid(exporter).unwrap();
        let id = m.pg_export_snapshot_for(exporter).unwrap();
        m.commit(exporter).unwrap();

        let importer = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        assert!(m.set_transaction_snapshot(importer, &id).is_err());
    }

    #[test]
    fn import_requires_repeatable_read_or_serializable_exporter() {
        let m = TransactionManager::new(xid(100));
        let exporter = m.begin();
        let _ = m.assign_xid(exporter).unwrap();
        let id = m.pg_export_snapshot_for(exporter).unwrap();

        let importer = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        assert!(matches!(
            m.set_transaction_snapshot(importer, &id),
            Err(crate::error::MvccError::Unsupported(_))
        ));
    }

    #[test]
    fn import_into_a_subtransaction_is_rejected() {
        let m = TransactionManager::new(xid(100));
        let exporter = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let _ = m.assign_xid(exporter).unwrap();
        let id = m.pg_export_snapshot_for(exporter).unwrap();

        let top = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let sub = m.begin_subtransaction_of(top).unwrap();
        assert!(matches!(
            m.set_transaction_snapshot(sub, &id),
            Err(crate::error::MvccError::Unsupported(_))
        ));
    }

    #[test]
    fn second_import_into_the_same_transaction_fails() {
        let m = TransactionManager::new(xid(100));
        let exporter = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        let _ = m.assign_xid(exporter).unwrap();
        let id = m.pg_export_snapshot_for(exporter).unwrap();

        let importer = m.begin_with_isolation(IsolationLevel::RepeatableRead);
        m.set_transaction_snapshot(importer, &id).unwrap();
        assert!(matches!(
            m.set_transaction_snapshot(importer, &id),
            Err(crate::error::MvccError::InvalidTransactionState(_))
        ));
    }

    #[test]
    fn current_snapshot_display_roundtrips() {
        let m = TransactionManager::new(xid(100));
        let handle = m.begin();
        let _ = m.assign_xid(handle).unwrap();
        let text = m.pg_current_snapshot();
        let parsed = PgSnapshot::parse(&text).unwrap();
        assert_eq!(parsed.to_string(), text);
        assert_eq!(text, m.snapshot().to_pg_snapshot());
    }

    #[test]
    fn arc_manager_eight_thread_stress() {
        let manager = Arc::new(TransactionManager::new(xid(1000)));
        let threads = 8u32;
        let per_thread = 25u32;
        let mut joins = Vec::new();
        for thread in 0..threads {
            let manager = Arc::clone(&manager);
            joins.push(std::thread::spawn(move || {
                let mut results = Vec::new();
                for index in 0..per_thread {
                    let handle = manager.begin();
                    let assigned = manager.assign_xid(handle).unwrap();
                    let snapshot = manager.snapshot();
                    assert!(snapshot.xmax().as_u32() >= assigned.as_u32());
                    let _ = manager.advance_command_id_for(handle).unwrap();
                    assert_eq!(manager.status(assigned), TransactionStatus::InProgress);
                    if (thread + index) % 3 == 0 {
                        manager.abort(handle).unwrap();
                        results.push((assigned, TransactionStatus::Aborted));
                    } else {
                        manager.commit(handle).unwrap();
                        results.push((assigned, TransactionStatus::Committed));
                    }
                }
                results
            }));
        }

        let mut all = Vec::new();
        for join in joins {
            all.extend(join.join().unwrap());
        }
        let unique: BTreeSet<TransactionId> = all.iter().map(|(xid, _)| *xid).collect();
        assert_eq!(unique.len(), all.len(), "xids must be unique");
        for (xid, expected) in &all {
            assert_eq!(manager.status(*xid), *expected);
        }
        assert_eq!(manager.active_depth(), 0);
        assert_eq!(manager.next_xid(), xid(1000 + threads * per_thread));
    }

    #[test]
    fn documented_lock_order_is_acyclic() {
        let order = [
            "manager",
            "snapshots",
            "clog",
            "subtrans",
            "multixact",
            "commit_ts",
            "xidgen",
            "exports",
        ];
        let position = |name: &str| {
            order
                .iter()
                .position(|entry| *entry == name)
                .unwrap_or_else(|| panic!("unknown lock {name}"))
        };
        let paths: [&[&str]; 5] = [
            &["manager", "clog", "subtrans"],
            &["manager", "clog", "commit_ts", "exports"],
            &["manager", "snapshots"],
            &["manager", "subtrans"],
            &["manager", "xidgen"],
        ];
        for path in paths {
            let indices: Vec<usize> = path.iter().map(|name| position(name)).collect();
            assert!(
                indices.windows(2).all(|pair| pair[0] < pair[1]),
                "path {path:?} violates the documented lock order"
            );
        }
        let canonical = ["manager", "clog", "subtrans", "multixact", "commit_ts"];
        let indices: Vec<usize> = canonical.iter().map(|name| position(name)).collect();
        assert!(indices.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn concurrent_snapshot_registration_and_export() {
        let manager = Arc::new(TransactionManager::new(xid(100)));
        let barrier = Arc::new(Barrier::new(8));
        let mut joins = Vec::new();
        for _ in 0..8 {
            let manager = Arc::clone(&manager);
            let barrier = Arc::clone(&barrier);
            joins.push(std::thread::spawn(move || {
                let handle = manager.begin_with_isolation(IsolationLevel::Serializable);
                let _ = manager.assign_xid(handle).unwrap();
                let guard = manager.register_snapshot();
                let id = manager.pg_export_snapshot_for(handle).unwrap();
                barrier.wait();
                let oldest = guard.xmin();
                drop(guard);
                manager.commit(handle).unwrap();
                (id, oldest)
            }));
        }
        let mut ids = BTreeSet::new();
        for join in joins {
            let (id, oldest) = join.join().unwrap();
            assert!(oldest.is_normal());
            assert!(ids.insert(id));
        }
    }

    #[test]
    fn concurrent_transactions_are_correct() {
        let m = Arc::new(TransactionManager::new(xid(1000)));
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let mut joins = Vec::new();
        for index in 0..threads {
            let m = Arc::clone(&m);
            let barrier = Arc::clone(&barrier);
            joins.push(std::thread::spawn(move || {
                barrier.wait();
                let top: TransactionHandle = m.begin();
                let top_xid = m.assign_xid(top).unwrap();
                let sub = m.begin_subtransaction_of(top).unwrap();
                let sub_xid = m.assign_xid(sub).unwrap();
                let snap = m.snapshot();
                if index % 2 == 0 {
                    m.commit(sub).unwrap();
                    m.commit(top).unwrap();
                } else {
                    m.abort(sub).unwrap();
                    m.abort(top).unwrap();
                }
                (top_xid, sub_xid, snap)
            }));
        }

        let mut xids = Vec::new();
        let mut snapshots = Vec::new();
        for join in joins {
            let (top, sub, snap) = join.join().unwrap();
            xids.push(top);
            xids.push(sub);
            snapshots.push(snap);
        }

        let unique: BTreeSet<TransactionId> = xids.iter().copied().collect();
        assert_eq!(unique.len(), xids.len(), "xids must be unique");
        assert_eq!(m.active_depth(), 0);
        assert_eq!(m.next_xid(), xid(1000 + 16));
        for xid in &xids {
            assert!(matches!(
                m.status(*xid),
                TransactionStatus::Committed | TransactionStatus::Aborted
            ));
        }
        for snap in snapshots {
            check_snapshot(&snap, &unique);
        }
    }

    fn check_snapshot(snapshot: &Snapshot, assigned: &BTreeSet<TransactionId>) {
        assert!(snapshot.xmin().as_u32() <= snapshot.xmax().as_u32());
        let mut previous = 0;
        for xid in snapshot.xip() {
            assert!(assigned.contains(xid), "snapshot lists an unassigned xid");
            assert!(xid.as_u32() >= previous, "xip must be sorted and unique");
            previous = xid.as_u32();
            assert!(!xid.is_older_than(snapshot.xmin()));
            assert!(xid.is_older_than(snapshot.xmax()));
        }
    }
}
