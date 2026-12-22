//! Cancellation flags for running queries.
//!
//! Each query is registered under the HTTP request id that started it. A
//! cancel request flips the shared flag; the connector checks it between
//! result batches and while converting rows a client has already received.
//! The flag cannot interrupt a socket read because `rusty_client` exposes no
//! cross-thread cancellation hook, so a query blocked in the server is marked
//! cancelled as soon as it produces output.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A shared cancellation flag.
#[derive(Debug, Clone, Default)]
pub struct CancelFlag {
    cancelled: Arc<AtomicBool>,
}

impl CancelFlag {
    /// Creates a flag that is not set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the operation as cancelled.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[derive(Debug)]
struct Entry {
    flag: CancelFlag,
}

/// Registry of running queries, keyed by user and request id.
#[derive(Debug, Default)]
pub struct QueryRegistry {
    entries: Mutex<HashMap<(String, String), Entry>>,
}

impl QueryRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a running query and returns its cancellation flag.
    ///
    /// Re-registering the same user and request id replaces the previous
    /// entry.
    pub fn register(&self, request_id: &str, user: &str) -> CancelFlag {
        let flag = CancelFlag::new();
        self.lock().insert(
            (user.to_owned(), request_id.to_owned()),
            Entry { flag: flag.clone() },
        );
        flag
    }

    /// Requests cancellation of `request_id` on behalf of `user`.
    ///
    /// Returns `false` when the query is unknown for that user, so ownership
    /// is not leaked.
    pub fn cancel(&self, request_id: &str, user: &str) -> bool {
        let guard = self.lock();
        match guard.get(&(user.to_owned(), request_id.to_owned())) {
            Some(entry) => {
                entry.flag.cancel();
                true
            }
            None => false,
        }
    }

    /// Removes a finished query from the registry.
    pub fn finish(&self, request_id: &str, user: &str) -> bool {
        self.lock()
            .remove(&(user.to_owned(), request_id.to_owned()))
            .is_some()
    }

    /// Number of registered queries.
    pub fn active(&self) -> usize {
        self.lock().len()
    }

    /// Whether a query is registered for `user`.
    pub fn is_active(&self, request_id: &str, user: &str) -> bool {
        self.lock()
            .contains_key(&(user.to_owned(), request_id.to_owned()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_is_scoped_to_the_owner() {
        let registry = QueryRegistry::new();
        let flag = registry.register("req-1", "alice");
        assert!(registry.is_active("req-1", "alice"));
        assert!(!registry.cancel("req-1", "bob"));
        assert!(!flag.is_cancelled());
        assert!(registry.cancel("req-1", "alice"));
        assert!(flag.is_cancelled());
        assert!(registry.finish("req-1", "alice"));
        assert!(!registry.is_active("req-1", "alice"));
        assert!(!registry.cancel("req-1", "alice"));
        // The same id can exist independently for another user.
        let other = registry.register("req-1", "bob");
        assert!(!registry.cancel("req-1", "alice"));
        assert!(!other.is_cancelled());
        assert!(registry.cancel("req-1", "bob"));
        assert!(other.is_cancelled());
    }
}
