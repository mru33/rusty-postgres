//! Row-level locking for `LockRows`.
//!
//! [`LockManager`] is the executor's interface to a lock table;
//! [`InMemoryLockManager`] is a shared, wait-capable implementation used by
//! tests. Lock conflicts follow PostgreSQL's row-lock compatibility matrix.
//! Waiters block on a condition variable; a wait-for cycle is reported as
//! [`ExecError::Deadlock`].

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};

use crate::error::ExecError;
use crate::index::Tid;

/// A row lock mode, matching PostgreSQL's `FOR ...` strengths.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LockMode {
    /// `FOR UPDATE`.
    Update,
    /// `FOR SHARE`.
    Share,
    /// `FOR NO KEY UPDATE`.
    NoKeyUpdate,
    /// `FOR KEY SHARE`.
    KeyShare,
}

impl LockMode {
    /// Returns the SQL spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Update => "FOR UPDATE",
            Self::Share => "FOR SHARE",
            Self::NoKeyUpdate => "FOR NO KEY UPDATE",
            Self::KeyShare => "FOR KEY SHARE",
        }
    }
}

/// What to do when a row lock conflicts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockWaitPolicy {
    /// Wait until the holder releases the lock.
    Block,
    /// Fail immediately with [`ExecError::LockNotAvailable`].
    NoWait,
    /// Skip the row.
    SkipLocked,
}

/// The result of a successful lock request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockOutcome {
    /// The lock was acquired.
    Acquired,
    /// The row was skipped because of `SKIP LOCKED`.
    Skipped,
}

/// Acquires and releases row locks.
pub trait LockManager {
    /// Requests `mode` on `tid` for transaction `xid`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::LockNotAvailable`] for a `NOWAIT` conflict and
    /// [`ExecError::Deadlock`] when a wait cycle is detected.
    fn lock(
        &mut self,
        tid: Tid,
        mode: LockMode,
        xid: u32,
        wait: LockWaitPolicy,
    ) -> Result<LockOutcome, ExecError>;

    /// Releases every lock `xid` holds on `tid`.
    fn unlock(&mut self, tid: Tid, xid: u32);
}

/// One lock holder.
#[derive(Clone, Copy, Debug)]
struct Holder {
    xid: u32,
    mode: LockMode,
}

/// Shared lock-table state.
#[derive(Debug, Default)]
struct LockState {
    holders: HashMap<Tid, Vec<Holder>>,
    waiting: HashMap<u32, Tid>,
}

/// A wait-capable in-memory lock manager.
#[derive(Clone, Debug, Default)]
pub struct InMemoryLockManager {
    shared: Arc<(Mutex<LockState>, Condvar)>,
}

impl InMemoryLockManager {
    /// Creates an empty lock manager.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Returns whether two row lock modes conflict.
fn conflicts(left: LockMode, right: LockMode) -> bool {
    use LockMode::{NoKeyUpdate, Share, Update};
    matches!(
        (left, right),
        (Update, _)
            | (_, Update)
            | (NoKeyUpdate, Share)
            | (Share, NoKeyUpdate)
            | (NoKeyUpdate, NoKeyUpdate)
            | (Share, Share)
    )
}

/// Follows the wait-for graph from `start` and reports a cycle.
fn has_cycle(state: &LockState, start: u32) -> bool {
    let mut seen = HashSet::new();
    let mut current = start;
    loop {
        if !seen.insert(current) {
            return true;
        }
        let Some(tid) = state.waiting.get(&current) else {
            return false;
        };
        let Some(next) = state.holders.get(tid).and_then(|holders| {
            holders
                .iter()
                .map(|holder| holder.xid)
                .find(|xid| *xid != current)
        }) else {
            return false;
        };
        current = next;
    }
}

impl LockManager for InMemoryLockManager {
    fn lock(
        &mut self,
        tid: Tid,
        mode: LockMode,
        xid: u32,
        wait: LockWaitPolicy,
    ) -> Result<LockOutcome, ExecError> {
        let (mutex, condvar) = &*self.shared;
        let mut state = mutex.lock().expect("lock table");
        loop {
            let blocked = state.holders.get(&tid).is_some_and(|holders| {
                holders
                    .iter()
                    .any(|holder| holder.xid != xid && conflicts(mode, holder.mode))
            });
            if !blocked {
                state
                    .holders
                    .entry(tid)
                    .or_default()
                    .push(Holder { xid, mode });
                state.waiting.remove(&xid);
                condvar.notify_all();
                return Ok(LockOutcome::Acquired);
            }
            match wait {
                LockWaitPolicy::NoWait => {
                    return Err(ExecError::LockNotAvailable(format!(
                        "could not obtain {mode:?} lock on tuple {tid:?}"
                    )));
                }
                LockWaitPolicy::SkipLocked => return Ok(LockOutcome::Skipped),
                LockWaitPolicy::Block => {
                    state.waiting.insert(xid, tid);
                    if has_cycle(&state, xid) {
                        state.waiting.remove(&xid);
                        return Err(ExecError::Deadlock(format!(
                            "transaction {xid} waits on tuple {tid:?}"
                        )));
                    }
                    state = condvar.wait(state).expect("lock table");
                }
            }
        }
    }

    fn unlock(&mut self, tid: Tid, xid: u32) {
        let (mutex, condvar) = &*self.shared;
        let mut state = mutex.lock().expect("lock table");
        if let Some(holders) = state.holders.get_mut(&tid) {
            holders.retain(|holder| holder.xid != xid);
            if holders.is_empty() {
                state.holders.remove(&tid);
            }
        }
        state.waiting.remove(&xid);
        condvar.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Holder, InMemoryLockManager, LockManager, LockMode, LockOutcome, LockState, LockWaitPolicy,
        conflicts, has_cycle,
    };
    use crate::index::Tid;
    use std::time::Duration;

    #[test]
    fn compatibility_matrix_matches_postgres() {
        assert!(conflicts(LockMode::Update, LockMode::KeyShare));
        assert!(conflicts(LockMode::Share, LockMode::NoKeyUpdate));
        assert!(!conflicts(LockMode::KeyShare, LockMode::Share));
        assert!(!conflicts(LockMode::KeyShare, LockMode::KeyShare));
    }

    #[test]
    fn nowait_and_skip_locked() {
        let mut manager = InMemoryLockManager::new();
        manager
            .lock(Tid::new(1), LockMode::Update, 1, LockWaitPolicy::NoWait)
            .unwrap();
        let error = manager
            .lock(Tid::new(1), LockMode::Update, 2, LockWaitPolicy::NoWait)
            .unwrap_err();
        assert_eq!(error.sqlstate(), "55P03");
        assert_eq!(
            manager
                .lock(Tid::new(1), LockMode::Update, 2, LockWaitPolicy::SkipLocked)
                .unwrap(),
            LockOutcome::Skipped
        );
    }

    #[test]
    fn blocking_lock_waits_for_release() {
        let manager = InMemoryLockManager::new();
        let mut first = manager.clone();
        first
            .lock(Tid::new(1), LockMode::Update, 1, LockWaitPolicy::NoWait)
            .unwrap();
        let releaser = manager.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut releaser = releaser;
            releaser.unlock(Tid::new(1), 1);
        });
        let mut waiter = manager;
        let outcome = waiter
            .lock(Tid::new(1), LockMode::Update, 2, LockWaitPolicy::Block)
            .unwrap();
        handle.join().unwrap();
        assert_eq!(outcome, LockOutcome::Acquired);
    }

    #[test]
    fn wait_for_cycle_is_detected() {
        let mut state = LockState::default();
        state.holders.insert(
            Tid::new(1),
            vec![Holder {
                xid: 1,
                mode: LockMode::Update,
            }],
        );
        state.holders.insert(
            Tid::new(2),
            vec![Holder {
                xid: 2,
                mode: LockMode::Update,
            }],
        );
        state.waiting.insert(1, Tid::new(2));
        state.waiting.insert(2, Tid::new(1));
        assert!(has_cycle(&state, 1));
        let _ = state.waiting.remove(&2);
        assert!(!has_cycle(&state, 1));
    }
}
