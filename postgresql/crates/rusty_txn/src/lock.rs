//! Heavyweight locks: table, row, advisory and transaction-level.
//!
//! [`LockManager`] is shared by every backend of one server. A request names an
//! [`LockOwner`] (a backend pid plus, for transaction-scoped locks, its
//! transaction id), a [`LockTag`] and a [`LockMode`]. Conflicting requests
//! queue in arrival order and wait on a condition variable; the waiter that has
//! been queued longest is served first, and a later request is only granted
//! when it conflicts with neither a holder nor an earlier waiter.
//!
//! Waits honor `lock_timeout`, observe cancellation flags and detect
//! wait-for cycles before blocking, reporting PostgreSQL's `40P01` deadlock
//! error with the cycle in the `DETAIL` line.
//!
//! Locks carry a nesting level so a savepoint rollback can release only the
//! locks acquired after it ([`LockManager::release_above`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::error::TxnError;

/// How long a waiter sleeps before rechecking a cancellation flag when no
/// notification arrives.
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// What a lock protects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockTag {
    /// A whole relation.
    Relation {
        /// Database OID.
        database: u32,
        /// Relation OID.
        relation: u32,
    },
    /// One heap tuple.
    Tuple {
        /// Database OID.
        database: u32,
        /// Relation OID.
        relation: u32,
        /// Heap block number.
        block: u32,
        /// Offset within the block.
        offset: u16,
    },
    /// One row identified by a storage-specific 64-bit row id.
    Row {
        /// Database OID.
        database: u32,
        /// Relation OID.
        relation: u32,
        /// Encoded heap tuple id or columnar row id.
        row: u64,
    },
    /// A transaction id.
    Transaction {
        /// The transaction.
        xid: u32,
    },
    /// A backend's virtual transaction id.
    VirtualXid {
        /// Backend pid.
        pid: i32,
        /// Local sequence number.
        local: u32,
    },
    /// An advisory lock object.
    Advisory {
        /// First key.
        classid: u32,
        /// Second key.
        objid: u32,
        /// Sub-key (1 for one-key locks, 2 for two-key locks).
        objsubid: u32,
    },
}

impl LockTag {
    /// A relation lock tag.
    #[must_use]
    pub const fn relation(database: u32, relation: u32) -> Self {
        Self::Relation { database, relation }
    }

    /// A tuple lock tag.
    #[must_use]
    pub const fn tuple(database: u32, relation: u32, block: u32, offset: u16) -> Self {
        Self::Tuple {
            database,
            relation,
            block,
            offset,
        }
    }

    /// A row lock tag keyed by a storage-specific row identifier.
    #[must_use]
    pub const fn row(database: u32, relation: u32, row: u64) -> Self {
        Self::Row {
            database,
            relation,
            row,
        }
    }

    /// A transaction lock tag.
    #[must_use]
    pub const fn transaction(xid: u32) -> Self {
        Self::Transaction { xid }
    }

    /// A one-key advisory lock tag.
    #[must_use]
    pub const fn advisory(key: u32) -> Self {
        Self::Advisory {
            classid: key,
            objid: 0,
            objsubid: 1,
        }
    }

    /// A two-key advisory lock tag.
    #[must_use]
    pub const fn advisory_two(key1: u32, key2: u32) -> Self {
        Self::Advisory {
            classid: key1,
            objid: key2,
            objsubid: 2,
        }
    }

    /// The `pg_locks.locktype` name.
    #[must_use]
    pub const fn locktype(self) -> &'static str {
        match self {
            Self::Relation { .. } => "relation",
            Self::Tuple { .. } | Self::Row { .. } => "tuple",
            Self::Transaction { .. } => "transactionid",
            Self::VirtualXid { .. } => "virtualxid",
            Self::Advisory { .. } => "advisory",
        }
    }

    /// The database OID, for relation and tuple locks.
    #[must_use]
    pub const fn database_oid(self) -> Option<u32> {
        match self {
            Self::Relation { database, .. }
            | Self::Tuple { database, .. }
            | Self::Row { database, .. } => Some(database),
            _ => None,
        }
    }

    /// The relation OID, for relation and tuple locks.
    #[must_use]
    pub const fn relation_oid(self) -> Option<u32> {
        match self {
            Self::Relation { relation, .. }
            | Self::Tuple { relation, .. }
            | Self::Row { relation, .. } => Some(relation),
            _ => None,
        }
    }

    /// The block number of a tuple lock.
    #[must_use]
    pub const fn page_number(self) -> Option<u32> {
        match self {
            Self::Tuple { block, .. } => Some(block),
            _ => None,
        }
    }

    /// The offset of a tuple lock.
    #[must_use]
    pub const fn tuple_offset(self) -> Option<u16> {
        match self {
            Self::Tuple { offset, .. } => Some(offset),
            _ => None,
        }
    }

    /// The transaction id of a transaction lock.
    #[must_use]
    pub const fn transaction_xid(self) -> Option<u32> {
        match self {
            Self::Transaction { xid } => Some(xid),
            _ => None,
        }
    }

    /// A human-readable description for error messages, such as
    /// `relation 16384 of database 5` or `transaction 42`.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::Relation { database, relation } => {
                format!("relation {relation} of database {database}")
            }
            Self::Tuple {
                database,
                relation,
                block,
                offset,
            } => format!("tuple ({block},{offset}) of relation {relation} of database {database}"),
            Self::Row {
                database,
                relation,
                row,
            } => format!("row {row} of relation {relation} of database {database}"),
            Self::Transaction { xid } => format!("transaction {xid}"),
            Self::VirtualXid { pid, local } => {
                format!("virtual transaction {local} of process {pid}")
            }
            Self::Advisory {
                classid,
                objid,
                objsubid,
            } => {
                if objsubid == 2 {
                    format!("advisory lock [{classid}, {objid}]")
                } else {
                    format!("advisory lock [{classid}]")
                }
            }
        }
    }

    fn is_relation(&self) -> bool {
        matches!(self, Self::Relation { .. })
    }

    fn is_tuple(&self) -> bool {
        matches!(self, Self::Tuple { .. } | Self::Row { .. })
    }

    fn is_advisory(&self) -> bool {
        matches!(self, Self::Advisory { .. })
    }
}

/// A lock strength.
///
/// Table modes are PostgreSQL's eight heavyweight relation modes. `KeyShare`,
/// `NoKeyUpdate` and `Update` are row modes, `Share` doubles as `FOR SHARE`,
/// and `AdvisoryShared`/`AdvisoryExclusive` are advisory modes. Conflict rules
/// depend on the tag kind, not just the mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockMode {
    /// `ACCESS SHARE`
    AccessShare,
    /// `ROW SHARE`
    RowShare,
    /// `ROW EXCLUSIVE`
    RowExclusive,
    /// `SHARE UPDATE EXCLUSIVE`
    ShareUpdateExclusive,
    /// `SHARE`
    Share,
    /// `SHARE ROW EXCLUSIVE`
    ShareRowExclusive,
    /// `EXCLUSIVE`
    Exclusive,
    /// `ACCESS EXCLUSIVE`
    AccessExclusive,
    /// `FOR KEY SHARE`
    KeyShare,
    /// `FOR NO KEY UPDATE`
    NoKeyUpdate,
    /// `FOR UPDATE`
    Update,
    /// Advisory lock, shared.
    AdvisoryShared,
    /// Advisory lock, exclusive.
    AdvisoryExclusive,
}

impl LockMode {
    /// The `pg_locks.mode` name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::AccessShare => "AccessShareLock",
            Self::RowShare => "RowShareLock",
            Self::RowExclusive => "RowExclusiveLock",
            Self::ShareUpdateExclusive => "ShareUpdateExclusiveLock",
            Self::Share => "ShareLock",
            Self::ShareRowExclusive => "ShareRowExclusiveLock",
            Self::Exclusive => "ExclusiveLock",
            Self::AccessExclusive => "AccessExclusiveLock",
            Self::KeyShare => "KeyShareLock",
            Self::NoKeyUpdate => "NoKeyUpdateLock",
            Self::Update => "UpdateLock",
            Self::AdvisoryShared => "ShareLock",
            Self::AdvisoryExclusive => "ExclusiveLock",
        }
    }

    /// A stable numeric code used when lock modes are persisted with a
    /// prepared transaction.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::AccessShare => 1,
            Self::RowShare => 2,
            Self::RowExclusive => 3,
            Self::ShareUpdateExclusive => 4,
            Self::Share => 5,
            Self::ShareRowExclusive => 6,
            Self::Exclusive => 7,
            Self::AccessExclusive => 8,
            Self::KeyShare => 9,
            Self::NoKeyUpdate => 10,
            Self::Update => 11,
            Self::AdvisoryShared => 12,
            Self::AdvisoryExclusive => 13,
        }
    }

    /// Decodes a mode written by [`LockMode::code`].
    #[must_use]
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::AccessShare,
            2 => Self::RowShare,
            3 => Self::RowExclusive,
            4 => Self::ShareUpdateExclusive,
            5 => Self::Share,
            6 => Self::ShareRowExclusive,
            7 => Self::Exclusive,
            8 => Self::AccessExclusive,
            9 => Self::KeyShare,
            10 => Self::NoKeyUpdate,
            11 => Self::Update,
            12 => Self::AdvisoryShared,
            13 => Self::AdvisoryExclusive,
            _ => return None,
        })
    }

    /// A strength rank used to detect upgrades: a request whose rank is not
    /// greater than a held grant is already satisfied.
    #[must_use]
    const fn rank(self) -> u8 {
        match self {
            Self::AccessShare => 1,
            Self::RowShare => 2,
            Self::RowExclusive => 3,
            Self::ShareUpdateExclusive => 4,
            Self::Share => 5,
            Self::ShareRowExclusive => 6,
            Self::Exclusive => 7,
            Self::AccessExclusive => 8,
            Self::KeyShare => 1,
            Self::NoKeyUpdate => 2,
            Self::Update => 3,
            Self::AdvisoryShared => 1,
            Self::AdvisoryExclusive => 2,
        }
    }

    /// Whether two modes conflict for locks on `tag`.
    #[must_use]
    pub fn conflicts(self, other: Self, tag: LockTag) -> bool {
        if tag.is_tuple() {
            tuple_conflicts(self, other)
        } else if tag.is_advisory() {
            matches!(
                (self, other),
                (Self::AdvisoryExclusive, _) | (_, Self::AdvisoryExclusive)
            )
        } else if tag.is_relation() {
            table_conflicts(self, other)
        } else {
            // Transaction and virtual transaction locks are exclusive.
            matches!(
                (self, other),
                (Self::Exclusive | Self::AccessExclusive, _)
                    | (_, Self::Exclusive | Self::AccessExclusive)
            )
        }
    }
}

/// PostgreSQL's relation-level conflict matrix.
fn table_conflicts(left: LockMode, right: LockMode) -> bool {
    use LockMode::{
        AccessExclusive, AccessShare, Exclusive, RowExclusive, RowShare, Share, ShareRowExclusive,
        ShareUpdateExclusive,
    };
    let conflicts = |a: LockMode, b: LockMode| -> bool {
        matches!(
            a,
            AccessExclusive
                | Exclusive
                | Share
                | ShareRowExclusive
                | ShareUpdateExclusive
                | RowExclusive
                | RowShare
                | AccessShare
        ) && match a {
            AccessShare => b == AccessExclusive,
            RowShare => matches!(b, Exclusive | AccessExclusive),
            RowExclusive => matches!(b, Share | ShareRowExclusive | Exclusive | AccessExclusive),
            ShareUpdateExclusive => matches!(
                b,
                ShareUpdateExclusive | Share | ShareRowExclusive | Exclusive | AccessExclusive
            ),
            Share => matches!(
                b,
                RowExclusive
                    | ShareUpdateExclusive
                    | ShareRowExclusive
                    | Exclusive
                    | AccessExclusive
            ),
            ShareRowExclusive => matches!(
                b,
                RowExclusive
                    | ShareUpdateExclusive
                    | Share
                    | ShareRowExclusive
                    | Exclusive
                    | AccessExclusive
            ),
            Exclusive => matches!(
                b,
                RowShare
                    | RowExclusive
                    | ShareUpdateExclusive
                    | Share
                    | ShareRowExclusive
                    | Exclusive
                    | AccessExclusive
            ),
            AccessExclusive => true,
            _ => false,
        }
    };
    conflicts(left, right) || conflicts(right, left)
}

/// The row-level conflict matrix.
fn tuple_conflicts(left: LockMode, right: LockMode) -> bool {
    use LockMode::{NoKeyUpdate, Share, Update};
    matches!(
        (left, right),
        (Update, _) | (_, Update) | (NoKeyUpdate, Share | NoKeyUpdate) | (Share, NoKeyUpdate)
    )
}

/// Who holds or waits for a lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LockOwner {
    /// Backend process id.
    pub pid: i32,
    /// Transaction id for transaction-scoped locks, or 0 for session-scoped
    /// locks such as advisory session locks.
    pub xid: u32,
}

impl LockOwner {
    /// A session-scoped owner.
    #[must_use]
    pub const fn session(pid: i32) -> Self {
        Self { pid, xid: 0 }
    }

    /// A transaction-scoped owner.
    #[must_use]
    pub const fn transaction(pid: i32, xid: u32) -> Self {
        Self { pid, xid }
    }

    /// Whether this owner is session-scoped.
    #[must_use]
    pub const fn is_session(self) -> bool {
        self.xid == 0
    }
}

/// What to do when a lock request conflicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitPolicy {
    /// Wait until the lock is available.
    Block,
    /// Fail immediately.
    NoWait,
    /// Report the lock as skipped.
    SkipLocked,
}

/// One lock request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockRequest {
    /// Requester.
    pub owner: LockOwner,
    /// What is locked.
    pub tag: LockTag,
    /// Requested strength.
    pub mode: LockMode,
    /// Savepoint nesting level at acquisition time.
    pub level: u32,
}

impl LockRequest {
    /// Creates a request at savepoint level 0.
    #[must_use]
    pub const fn new(owner: LockOwner, tag: LockTag, mode: LockMode) -> Self {
        Self {
            owner,
            tag,
            mode,
            level: 0,
        }
    }

    /// Sets the savepoint nesting level.
    #[must_use]
    pub const fn with_level(mut self, level: u32) -> Self {
        self.level = level;
        self
    }
}

#[derive(Debug, Clone, Copy)]
struct Grant {
    owner: LockOwner,
    mode: LockMode,
    level: u32,
}

#[derive(Debug, Clone, Copy)]
struct Waiter {
    seq: u64,
    owner: LockOwner,
    mode: LockMode,
    level: u32,
}

#[derive(Debug, Default)]
struct State {
    grants: BTreeMap<LockTag, Vec<Grant>>,
    waiters: BTreeMap<LockTag, Vec<Waiter>>,
    waiting: BTreeMap<LockOwner, LockTag>,
    next_seq: u64,
}

impl State {
    fn holders(&self, tag: LockTag) -> &[Grant] {
        self.grants.get(&tag).map_or(&[], Vec::as_slice)
    }

    fn has_conflicting_holder(&self, owner: LockOwner, tag: LockTag, mode: LockMode) -> bool {
        self.holders(tag)
            .iter()
            .any(|grant| grant.owner != owner && mode.conflicts(grant.mode, tag))
    }

    /// Whether a request may be granted now: no conflicting holder and no
    /// conflicting waiter that arrived earlier.
    fn can_grant(&self, owner: LockOwner, tag: LockTag, mode: LockMode, seq: u64) -> bool {
        if self.has_conflicting_holder(owner, tag, mode) {
            return false;
        }
        if self.waiting.is_empty() {
            return true;
        }
        self.waiters.get(&tag).is_none_or(|queue| {
            queue.iter().all(|waiter| {
                waiter.owner == owner || waiter.seq > seq || !mode.conflicts(waiter.mode, tag)
            })
        })
    }

    fn grant(&mut self, request: LockRequest) {
        let grants = self.grants.entry(request.tag).or_default();
        if let Some(existing) = grants.iter_mut().find(|grant| grant.owner == request.owner) {
            if request.mode.rank() > existing.mode.rank() {
                existing.mode = request.mode;
            }
            existing.level = existing.level.max(request.level);
        } else {
            grants.push(Grant {
                owner: request.owner,
                mode: request.mode,
                level: request.level,
            });
        }
    }

    fn remove_waiter(&mut self, owner: LockOwner, tag: LockTag) {
        let empty = match self.waiters.get_mut(&tag) {
            Some(queue) => {
                queue.retain(|waiter| waiter.owner != owner);
                queue.is_empty()
            }
            None => false,
        };
        if empty {
            self.waiters.remove(&tag);
        }
        self.waiting.remove(&owner);
    }

    fn enqueue(&mut self, request: LockRequest) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.waiters.entry(request.tag).or_default().push(Waiter {
            seq,
            owner: request.owner,
            mode: request.mode,
            level: request.level,
        });
        self.waiting.insert(request.owner, request.tag);
        seq
    }

    fn seq_of(&self, owner: LockOwner, tag: LockTag) -> Option<u64> {
        self.waiters
            .get(&tag)
            .and_then(|queue| queue.iter().find(|waiter| waiter.owner == owner))
            .map(|waiter| waiter.seq)
    }

    fn release_tag(&mut self, tag: LockTag, owner: LockOwner) {
        if let Some(grants) = self.grants.get_mut(&tag) {
            grants.retain(|grant| grant.owner != owner);
            if grants.is_empty() {
                self.grants.remove(&tag);
            }
        }
    }

    fn release_owner(&mut self, owner: LockOwner) {
        let tags: Vec<LockTag> = self.grants.keys().copied().collect();
        for tag in tags {
            self.release_tag(tag, owner);
        }
        let tags: Vec<LockTag> = self.waiters.keys().copied().collect();
        for tag in tags {
            self.remove_waiter(owner, tag);
        }
    }

    fn release_above(&mut self, owner: LockOwner, level: u32) {
        let tags: Vec<LockTag> = self.grants.keys().copied().collect();
        for tag in tags {
            if let Some(grants) = self.grants.get_mut(&tag) {
                grants.retain(|grant| grant.owner != owner || grant.level <= level);
                if grants.is_empty() {
                    self.grants.remove(&tag);
                }
            }
        }
        let tags: Vec<LockTag> = self.waiters.keys().copied().collect();
        for tag in tags {
            let empty = match self.waiters.get_mut(&tag) {
                Some(queue) => {
                    queue.retain(|waiter| waiter.owner != owner || waiter.level <= level);
                    queue.is_empty()
                }
                None => false,
            };
            if empty {
                self.waiters.remove(&tag);
            }
        }
        if !self
            .waiters
            .values()
            .any(|queue| queue.iter().any(|waiter| waiter.owner == owner))
        {
            self.waiting.remove(&owner);
        }
    }

    /// Returns the wait-for cycle reachable from `start`, as a list of
    /// `(from, to, tag, mode)` edges, or `None` when there is no cycle.
    fn deadlock_cycle(
        &self,
        start: LockOwner,
    ) -> Option<Vec<(LockOwner, LockOwner, LockTag, LockMode)>> {
        fn visit(
            state: &State,
            start: LockOwner,
            current: LockOwner,
            path: &mut Vec<(LockOwner, LockOwner, LockTag, LockMode)>,
            seen: &mut BTreeSet<LockOwner>,
        ) -> bool {
            let Some(tag) = state.waiting.get(&current).copied() else {
                return false;
            };
            let Some(waiter) = state
                .waiters
                .get(&tag)
                .and_then(|queue| queue.iter().find(|waiter| waiter.owner == current))
            else {
                return false;
            };
            for grant in state.holders(tag) {
                if grant.owner == current || !waiter.mode.conflicts(grant.mode, tag) {
                    continue;
                }
                path.push((current, grant.owner, tag, grant.mode));
                if grant.owner == start {
                    return true;
                }
                if seen.insert(grant.owner) && visit(state, start, grant.owner, path, seen) {
                    return true;
                }
                path.pop();
            }
            false
        }

        let mut path = Vec::new();
        let mut seen = BTreeSet::from([start]);
        if visit(self, start, start, &mut path, &mut seen) {
            Some(path)
        } else {
            None
        }
    }
}

/// Formats PostgreSQL's deadlock `DETAIL` text from a cycle.
fn deadlock_detail(cycle: &[(LockOwner, LockOwner, LockTag, LockMode)]) -> String {
    let mut out = String::new();
    for (from, to, tag, mode) in cycle {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!(
            "Process {} waits for {} on {}; blocked by process {}.",
            from.pid,
            mode.name(),
            tag.describe(),
            to.pid
        ));
    }
    out
}

/// One row of the `pg_locks` view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockRow {
    /// `locktype`.
    pub locktype: &'static str,
    /// Database OID.
    pub database: Option<u32>,
    /// Relation OID.
    pub relation: Option<u32>,
    /// Page number.
    pub page: Option<u32>,
    /// Tuple offset.
    pub tuple: Option<u16>,
    /// Virtual transaction id.
    pub virtualxid: Option<String>,
    /// Transaction id.
    pub transactionid: Option<u32>,
    /// Advisory class id.
    pub classid: Option<u32>,
    /// Advisory object id.
    pub objid: Option<u32>,
    /// Advisory sub-id.
    pub objsubid: Option<i32>,
    /// Holding backend.
    pub pid: i32,
    /// Lock mode.
    pub mode: &'static str,
    /// Whether the lock is granted or still waiting.
    pub granted: bool,
}

/// Aggregate lock-table counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LockStats {
    /// Granted lock tags.
    pub granted_tags: usize,
    /// Granted lock entries (one per holder).
    pub granted: usize,
    /// Waiting requests.
    pub waiting: usize,
    /// Number of wait-for cycles broken.
    pub deadlocks: u64,
    /// Number of requests that timed out.
    pub timeouts: u64,
}

/// Shared heavyweight lock table.
#[derive(Debug)]
pub struct LockManager {
    state: Mutex<State>,
    changed: Condvar,
    deadlocks: Mutex<u64>,
    timeouts: Mutex<u64>,
}

impl Default for LockManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LockManager {
    /// Creates an empty lock manager.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            deadlocks: Mutex::new(0),
            timeouts: Mutex::new(0),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Acquires a lock, waiting according to `policy`.
    ///
    /// `timeout` bounds the wait (`lock_timeout`, or the remaining
    /// `statement_timeout`, whichever is shorter). `cancel` is polled while
    /// waiting so a `CancelRequest` can interrupt the wait.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError::LockNotAvailable`] for `NOWAIT`,
    /// [`TxnError::Skipped`] for `SKIP LOCKED`, [`TxnError::LockTimeout`] on
    /// timeout, [`TxnError::Cancelled`] when cancelled and
    /// [`TxnError::Deadlock`] for a wait-for cycle.
    pub fn acquire(
        &self,
        request: LockRequest,
        policy: WaitPolicy,
        timeout: Option<Duration>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<(), TxnError> {
        let started = timeout.is_some().then(Instant::now);
        let mut state = self.lock_state();
        loop {
            let waiting_seq = if state.waiting.is_empty() {
                None
            } else {
                state.seq_of(request.owner, request.tag)
            };
            let seq = waiting_seq.unwrap_or(state.next_seq);
            if state.can_grant(request.owner, request.tag, request.mode, seq) {
                state.grant(request);
                if waiting_seq.is_some() {
                    state.remove_waiter(request.owner, request.tag);
                    // A removed waiter can unblock later waiters in the same queue.
                    if !state.waiting.is_empty() {
                        self.changed.notify_all();
                    }
                }
                return Ok(());
            }
            if policy == WaitPolicy::NoWait {
                return Err(TxnError::LockNotAvailable {
                    resource: request.tag.describe(),
                });
            }
            if policy == WaitPolicy::SkipLocked {
                return Err(TxnError::Skipped);
            }
            if waiting_seq.is_none() {
                state.enqueue(request);
                if let Some(cycle) = state.deadlock_cycle(request.owner) {
                    state.remove_waiter(request.owner, request.tag);
                    if !state.waiting.is_empty() {
                        self.changed.notify_all();
                    }
                    *self
                        .deadlocks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
                    return Err(TxnError::Deadlock {
                        detail: deadlock_detail(&cycle),
                    });
                }
            }
            if let Some(cancel) = cancel
                && cancel.load(std::sync::atomic::Ordering::SeqCst)
            {
                state.remove_waiter(request.owner, request.tag);
                if !state.waiting.is_empty() {
                    self.changed.notify_all();
                }
                return Err(TxnError::Cancelled);
            }
            let remaining = match timeout {
                Some(limit) => {
                    let elapsed = started.unwrap_or_else(Instant::now).elapsed();
                    if elapsed >= limit {
                        state.remove_waiter(request.owner, request.tag);
                        if !state.waiting.is_empty() {
                            self.changed.notify_all();
                        }
                        *self
                            .timeouts
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
                        return Err(TxnError::LockTimeout);
                    }
                    limit - elapsed
                }
                None => Duration::MAX,
            };
            let slice = remaining.min(CANCEL_POLL);
            let (guard, _) = self
                .changed
                .wait_timeout(state, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = guard;
        }
    }

    /// Moves every granted lock and queued request from `from` to `to`.
    ///
    /// Used when a transaction is prepared for two-phase commit: the
    /// backend's locks continue to be held for the prepared transaction.
    pub fn transfer(&self, from: LockOwner, to: LockOwner) {
        let mut state = self.lock_state();
        let tags: Vec<LockTag> = state.grants.keys().copied().collect();
        for tag in tags {
            if let Some(grants) = state.grants.get_mut(&tag) {
                for grant in grants.iter_mut() {
                    if grant.owner == from {
                        grant.owner = to;
                    }
                }
            }
        }
        let tags: Vec<LockTag> = state.waiters.keys().copied().collect();
        for tag in tags {
            if let Some(queue) = state.waiters.get_mut(&tag) {
                for waiter in queue.iter_mut() {
                    if waiter.owner == from {
                        waiter.owner = to;
                    }
                }
            }
        }
        if state.waiting.get(&from).is_some() {
            state.waiting.remove(&from);
            state.waiting.insert(
                to,
                LockTag::VirtualXid {
                    pid: to.pid,
                    local: 0,
                },
            );
        }
        self.changed.notify_all();
    }

    /// Releases one lock held by `owner`.
    pub fn release(&self, tag: LockTag, owner: LockOwner) {
        let mut state = self.lock_state();
        state.release_tag(tag, owner);
        if !state.waiting.is_empty() {
            self.changed.notify_all();
        }
    }

    /// Releases every lock held or awaited by `owner`.
    pub fn release_owner(&self, owner: LockOwner) {
        let mut state = self.lock_state();
        state.release_owner(owner);
        if !state.waiting.is_empty() {
            self.changed.notify_all();
        }
    }

    /// Releases every lock of a backend, session- and transaction-scoped.
    pub fn release_backend(&self, pid: i32) {
        let mut state = self.lock_state();
        let owners: BTreeSet<LockOwner> = state
            .grants
            .values()
            .flat_map(|grants| grants.iter().map(|grant| grant.owner))
            .chain(state.waiting.keys().copied())
            .filter(|owner| owner.pid == pid)
            .collect();
        for owner in owners {
            state.release_owner(owner);
        }
        if !state.waiting.is_empty() {
            self.changed.notify_all();
        }
    }

    /// Releases locks acquired at a savepoint level deeper than `level`.
    pub fn release_above(&self, owner: LockOwner, level: u32) {
        let mut state = self.lock_state();
        state.release_above(owner, level);
        if !state.waiting.is_empty() {
            self.changed.notify_all();
        }
    }

    /// Whether `owner` currently holds a granted lock on `tag`.
    #[must_use]
    pub fn holds(&self, owner: LockOwner, tag: LockTag) -> bool {
        let state = self.lock_state();
        state.holders(tag).iter().any(|grant| grant.owner == owner)
    }

    /// Returns every row the `pg_locks` view would show.
    #[must_use]
    pub fn rows(&self) -> Vec<LockRow> {
        let state = self.lock_state();
        let mut rows = Vec::new();
        for (tag, grants) in &state.grants {
            for grant in grants {
                rows.push(row_for(*tag, grant.owner, grant.mode, true));
            }
        }
        for (tag, queue) in &state.waiters {
            for waiter in queue {
                rows.push(row_for(*tag, waiter.owner, waiter.mode, false));
            }
        }
        rows
    }

    /// Returns the sorted PIDs of sessions whose held or queued locks block a
    /// waiter belonging to `pid`.
    #[must_use]
    pub fn blocking_pids(&self, pid: i32) -> Vec<i32> {
        let state = self.lock_state();
        let mut blockers = BTreeSet::new();
        for (tag, queue) in &state.waiters {
            for (position, waiter) in queue.iter().enumerate() {
                if waiter.owner.pid != pid {
                    continue;
                }
                for grant in state.holders(*tag) {
                    if grant.owner.pid != pid && waiter.mode.conflicts(grant.mode, *tag) {
                        blockers.insert(grant.owner.pid);
                    }
                }
                for earlier in &queue[..position] {
                    if earlier.owner.pid != pid && waiter.mode.conflicts(earlier.mode, *tag) {
                        blockers.insert(earlier.owner.pid);
                    }
                }
            }
        }
        blockers.into_iter().collect()
    }

    /// Returns the current counters.
    #[must_use]
    pub fn stats(&self) -> LockStats {
        let state = self.lock_state();
        LockStats {
            granted_tags: state.grants.len(),
            granted: state.grants.values().map(Vec::len).sum(),
            waiting: state.waiters.values().map(Vec::len).sum(),
            deadlocks: *self
                .deadlocks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            timeouts: *self
                .timeouts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        }
    }
}

fn row_for(tag: LockTag, owner: LockOwner, mode: LockMode, granted: bool) -> LockRow {
    let (classid, objid, objsubid) = match tag {
        LockTag::Advisory {
            classid,
            objid,
            objsubid,
        } => (Some(classid), Some(objid), Some(objsubid as i32)),
        _ => (None, None, None),
    };
    LockRow {
        locktype: tag.locktype(),
        database: tag.database_oid(),
        relation: tag.relation_oid(),
        page: tag.page_number(),
        tuple: tag.tuple_offset(),
        virtualxid: match tag {
            LockTag::VirtualXid { pid, local } => Some(format!("{local}/{pid}")),
            _ => None,
        },
        transactionid: tag.transaction_xid(),
        classid,
        objid,
        objsubid,
        pid: owner.pid,
        mode: mode.name(),
        granted,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LockManager, LockMode, LockOwner, LockRequest, LockTag, WaitPolicy, table_conflicts,
        tuple_conflicts,
    };
    use crate::error::TxnError;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    const DB: u32 = 5;

    fn table(oid: u32) -> LockTag {
        LockTag::relation(DB, oid)
    }

    fn owner(pid: i32, xid: u32) -> LockOwner {
        LockOwner::transaction(pid, xid)
    }

    fn acquire(
        manager: &LockManager,
        owner: LockOwner,
        tag: LockTag,
        mode: LockMode,
    ) -> Result<(), TxnError> {
        manager.acquire(
            LockRequest::new(owner, tag, mode),
            WaitPolicy::Block,
            None,
            None,
        )
    }

    #[test]
    fn table_conflict_matrix_matches_postgres() {
        use LockMode::{
            AccessExclusive, AccessShare, Exclusive, RowExclusive, RowShare, Share,
            ShareRowExclusive, ShareUpdateExclusive,
        };
        let conflicts = |a, b| table_conflicts(a, b);
        assert!(conflicts(AccessShare, AccessExclusive));
        assert!(conflicts(AccessExclusive, AccessShare));
        assert!(!conflicts(AccessShare, AccessShare));
        assert!(conflicts(RowShare, Exclusive));
        assert!(!conflicts(RowShare, RowShare));
        assert!(conflicts(RowExclusive, Share));
        assert!(!conflicts(RowExclusive, RowShare));
        assert!(conflicts(ShareUpdateExclusive, ShareUpdateExclusive));
        assert!(!conflicts(ShareUpdateExclusive, RowExclusive));
        assert!(conflicts(Share, ShareRowExclusive));
        assert!(conflicts(Exclusive, RowShare));
        assert!(!conflicts(Share, AccessShare));
    }

    #[test]
    fn tuple_conflict_matrix_matches_postgres() {
        use LockMode::{KeyShare, NoKeyUpdate, Share, Update};
        assert!(tuple_conflicts(Update, KeyShare));
        assert!(tuple_conflicts(Share, NoKeyUpdate));
        assert!(tuple_conflicts(NoKeyUpdate, NoKeyUpdate));
        assert!(!tuple_conflicts(KeyShare, Share));
        assert!(!tuple_conflicts(KeyShare, KeyShare));
        assert!(!tuple_conflicts(Share, Share));
    }

    #[test]
    fn mode_codes_round_trip() {
        for mode in [
            LockMode::AccessShare,
            LockMode::Share,
            LockMode::AccessExclusive,
            LockMode::KeyShare,
            LockMode::Update,
            LockMode::AdvisoryExclusive,
        ] {
            assert_eq!(LockMode::from_code(mode.code()), Some(mode));
        }
        assert_eq!(LockMode::from_code(0), None);
    }

    #[test]
    fn compatible_table_locks_are_granted_together() {
        let manager = LockManager::new();
        acquire(&manager, owner(1, 10), table(1), LockMode::AccessShare).unwrap();
        acquire(&manager, owner(2, 11), table(1), LockMode::AccessShare).unwrap();
        acquire(&manager, owner(3, 12), table(1), LockMode::RowExclusive).unwrap();
        assert_eq!(manager.stats().granted, 3);
        manager.release_backend(1);
        manager.release_backend(2);
        manager.release_backend(3);
        assert_eq!(manager.stats().granted, 0);
    }

    #[test]
    fn conflicting_lock_waits_for_release() {
        let manager = Arc::new(LockManager::new());
        acquire(&manager, owner(1, 10), table(1), LockMode::AccessExclusive).unwrap();
        let waiter = Arc::clone(&manager);
        let handle = thread::spawn(move || {
            let started = Instant::now();
            acquire(&waiter, owner(2, 11), table(1), LockMode::AccessShare).unwrap();
            started.elapsed()
        });
        thread::sleep(Duration::from_millis(30));
        assert_eq!(manager.stats().waiting, 1);
        assert_eq!(manager.stats().granted, 1);
        manager.release(table(1), owner(1, 10));
        let waited = handle.join().unwrap();
        assert!(waited >= Duration::from_millis(20));
        assert_eq!(manager.stats().waiting, 0);
        manager.release_backend(2);
    }

    #[test]
    fn nowait_reports_lock_not_available() {
        let manager = LockManager::new();
        acquire(&manager, owner(1, 10), table(1), LockMode::AccessExclusive).unwrap();
        let error = manager
            .acquire(
                LockRequest::new(owner(2, 11), table(1), LockMode::AccessShare),
                WaitPolicy::NoWait,
                None,
                None,
            )
            .unwrap_err();
        assert!(matches!(error, TxnError::LockNotAvailable { .. }));
        assert_eq!(error.sqlstate(), "55P03");
    }

    #[test]
    fn skip_locked_reports_skipped() {
        let manager = LockManager::new();
        let tag = LockTag::tuple(DB, 1, 0, 1);
        acquire(&manager, owner(1, 10), tag, LockMode::Update).unwrap();
        let error = manager
            .acquire(
                LockRequest::new(owner(2, 11), tag, LockMode::Update),
                WaitPolicy::SkipLocked,
                None,
                None,
            )
            .unwrap_err();
        assert!(matches!(error, TxnError::Skipped));
    }

    #[test]
    fn lock_timeout_expires() {
        let manager = LockManager::new();
        acquire(&manager, owner(1, 10), table(1), LockMode::AccessExclusive).unwrap();
        let started = Instant::now();
        let error = manager
            .acquire(
                LockRequest::new(owner(2, 11), table(1), LockMode::AccessShare),
                WaitPolicy::Block,
                Some(Duration::from_millis(30)),
                None,
            )
            .unwrap_err();
        assert!(matches!(error, TxnError::LockTimeout));
        assert!(started.elapsed() >= Duration::from_millis(20));
        assert_eq!(manager.stats().timeouts, 1);
    }

    #[test]
    fn deadlock_is_detected_with_a_detail_chain() {
        let manager = Arc::new(LockManager::new());
        acquire(&manager, owner(1, 10), table(1), LockMode::AccessExclusive).unwrap();
        let waiter = Arc::clone(&manager);
        let handle = thread::spawn(move || {
            acquire(&waiter, owner(2, 11), table(2), LockMode::AccessExclusive).unwrap();
            acquire(&waiter, owner(2, 11), table(1), LockMode::AccessShare)
        });
        thread::sleep(Duration::from_millis(30));
        let error = acquire(&manager, owner(1, 10), table(2), LockMode::AccessShare)
            .expect_err("the second waiter closes the cycle");
        let TxnError::Deadlock { detail } = &error else {
            panic!("expected a deadlock, got {error:?}");
        };
        assert_eq!(error.sqlstate(), "40P01");
        assert!(detail.contains("Process 1 waits for"));
        assert!(detail.contains("blocked by process 2"));
        manager.release(table(1), owner(1, 10));
        handle.join().unwrap().unwrap();
        manager.release_backend(2);
        assert!(manager.stats().deadlocks >= 1);
    }

    #[test]
    fn cancellation_interrupts_a_wait() {
        let manager = Arc::new(LockManager::new());
        acquire(&manager, owner(1, 10), table(1), LockMode::AccessExclusive).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let waiter = Arc::clone(&manager);
        let cancel = Arc::clone(&flag);
        let handle = thread::spawn(move || {
            waiter
                .acquire(
                    LockRequest::new(owner(2, 11), table(1), LockMode::AccessShare),
                    WaitPolicy::Block,
                    None,
                    Some(&cancel),
                )
                .unwrap_err()
        });
        thread::sleep(Duration::from_millis(20));
        flag.store(true, Ordering::SeqCst);
        let error = handle.join().unwrap();
        assert!(matches!(error, TxnError::Cancelled));
        assert_eq!(error.sqlstate(), "57014");
    }

    #[test]
    fn savepoint_release_drops_nested_locks_only() {
        let manager = LockManager::new();
        let me = owner(1, 10);
        manager
            .acquire(
                LockRequest::new(me, table(1), LockMode::AccessShare).with_level(0),
                WaitPolicy::Block,
                None,
                None,
            )
            .unwrap();
        manager
            .acquire(
                LockRequest::new(me, table(2), LockMode::AccessShare).with_level(1),
                WaitPolicy::Block,
                None,
                None,
            )
            .unwrap();
        manager
            .acquire(
                LockRequest::new(me, table(3), LockMode::AccessShare).with_level(2),
                WaitPolicy::Block,
                None,
                None,
            )
            .unwrap();
        manager.release_above(me, 1);
        assert!(manager.holds(me, table(1)));
        assert!(manager.holds(me, table(2)));
        assert!(!manager.holds(me, table(3)));
        manager.release_above(me, 0);
        assert!(manager.holds(me, table(1)));
        assert!(!manager.holds(me, table(2)));
    }

    #[test]
    fn advisory_session_locks_are_shared_or_exclusive() {
        let manager = LockManager::new();
        let session = LockOwner::session(1);
        let other = LockOwner::session(2);
        manager
            .acquire(
                LockRequest::new(session, LockTag::advisory(7), LockMode::AdvisoryShared),
                WaitPolicy::Block,
                None,
                None,
            )
            .unwrap();
        manager
            .acquire(
                LockRequest::new(other, LockTag::advisory(7), LockMode::AdvisoryShared),
                WaitPolicy::Block,
                None,
                None,
            )
            .unwrap();
        let error = manager
            .acquire(
                LockRequest::new(other, LockTag::advisory(7), LockMode::AdvisoryExclusive),
                WaitPolicy::NoWait,
                None,
                None,
            )
            .unwrap_err();
        assert!(matches!(error, TxnError::LockNotAvailable { .. }));
        manager.release_backend(1);
        manager.release_backend(2);
        assert_eq!(manager.stats().granted, 0);
    }

    #[test]
    fn fairness_does_not_let_later_requests_barge() {
        let manager = Arc::new(LockManager::new());
        acquire(&manager, owner(1, 10), table(1), LockMode::AccessExclusive).unwrap();
        let order = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let first = Arc::clone(&manager);
        let first_order = Arc::clone(&order);
        let first_handle = thread::spawn(move || {
            acquire(&first, owner(2, 11), table(1), LockMode::RowExclusive).unwrap();
            assert_eq!(first_order.fetch_add(1, Ordering::SeqCst), 0);
            first.release_backend(2);
        });
        thread::sleep(Duration::from_millis(20));
        let second = Arc::clone(&manager);
        let second_order = Arc::clone(&order);
        let second_handle = thread::spawn(move || {
            acquire(&second, owner(3, 12), table(1), LockMode::Share).unwrap();
            assert_eq!(second_order.fetch_add(1, Ordering::SeqCst), 1);
            second.release_backend(3);
        });
        thread::sleep(Duration::from_millis(20));
        assert_eq!(manager.stats().waiting, 2);
        manager.release(table(1), owner(1, 10));
        first_handle.join().unwrap();
        second_handle.join().unwrap();
        assert_eq!(manager.stats().waiting, 0);
    }

    #[test]
    fn pg_locks_rows_describe_holders_and_waiters() {
        let manager = LockManager::new();
        let tag = LockTag::tuple(DB, 9, 3, 4);
        acquire(&manager, owner(1, 10), tag, LockMode::Update).unwrap();
        let rows = manager.rows();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.locktype, "tuple");
        assert_eq!(row.database, Some(DB));
        assert_eq!(row.relation, Some(9));
        assert_eq!(row.page, Some(3));
        assert_eq!(row.tuple, Some(4));
        assert_eq!(row.pid, 1);
        assert_eq!(row.mode, "UpdateLock");
        assert!(row.granted);
    }
}
