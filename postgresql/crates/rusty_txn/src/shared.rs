//! The transaction services shared by every backend of one server.
//!
//! [`SharedTransactions`] bundles the heavyweight lock manager, the
//! serializable conflict tracker, the durable prepared-transaction registry
//! and the per-backend cancellation flags. The server owns one instance and
//! passes it to sessions and to the storage engine, so a statement executed on
//! the engine thread can take locks and predicate locks that a waiting session
//! on another thread observes.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::lock::LockManager;
use crate::ssi::SsiTracker;
use crate::twophase::PreparedTransactions;

/// Transaction services shared by all backends.
#[derive(Debug)]
pub struct SharedTransactions {
    /// Heavyweight lock table.
    pub locks: LockManager,
    /// Serializable conflict tracker.
    pub ssi: Mutex<SsiTracker>,
    /// Durable prepared transactions.
    pub prepared: PreparedTransactions,
    cancellations: Mutex<BTreeMap<i32, Arc<AtomicBool>>>,
}

impl SharedTransactions {
    /// Creates the shared state around an existing prepared-transaction
    /// registry.
    #[must_use]
    pub fn new(prepared: PreparedTransactions) -> Self {
        Self {
            locks: LockManager::new(),
            ssi: Mutex::new(SsiTracker::new()),
            prepared,
            cancellations: Mutex::new(BTreeMap::new()),
        }
    }

    /// Creates the shared state with an in-memory prepared registry.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::new(PreparedTransactions::in_memory())
    }

    fn cancellations(&self) -> std::sync::MutexGuard<'_, BTreeMap<i32, Arc<AtomicBool>>> {
        self.cancellations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Registers a backend and returns its cancellation flag.
    pub fn register_backend(&self, pid: i32) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        self.cancellations().insert(pid, Arc::clone(&flag));
        flag
    }

    /// Forgets a backend, releasing its locks and flags.
    pub fn unregister_backend(&self, pid: i32) {
        self.cancellations().remove(&pid);
        self.locks.release_backend(pid);
    }

    /// Requests cancellation of a backend. Returns whether it was running.
    pub fn cancel(&self, pid: i32) -> bool {
        match self.cancellations().get(&pid) {
            Some(flag) => {
                flag.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    /// Whether cancellation was requested for a backend.
    #[must_use]
    pub fn is_cancelled(&self, pid: i32) -> bool {
        self.cancellations()
            .get(&pid)
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    /// Clears a backend's cancellation flag at the start of a statement.
    pub fn reset_cancellation(&self, pid: i32) {
        if let Some(flag) = self.cancellations().get(&pid) {
            flag.store(false, Ordering::SeqCst);
        }
    }

    /// Returns a backend's cancellation flag.
    #[must_use]
    pub fn cancellation_flag(&self, pid: i32) -> Option<Arc<AtomicBool>> {
        self.cancellations().get(&pid).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::SharedTransactions;

    #[test]
    fn cancellation_flags_are_per_backend() {
        let shared = SharedTransactions::in_memory();
        let flag = shared.register_backend(7);
        assert!(!shared.is_cancelled(7));
        assert!(shared.cancel(7));
        assert!(flag.load(std::sync::atomic::Ordering::SeqCst));
        assert!(shared.is_cancelled(7));
        assert!(!shared.cancel(8));
        shared.reset_cancellation(7);
        assert!(!shared.is_cancelled(7));
        shared.unregister_backend(7);
        assert!(!shared.cancel(7));
    }
}
