//! Crash-safety test hooks.
//!
//! A [`Failpoint`] is consulted at the points where a crash would leave the
//! write-ahead log and the data files in different states.  Production builds
//! install no failpoint; tests install a [`CrashFailpoint`] to turn a chosen
//! point into an error and then verify that recovery from the log reproduces
//! every committed change.

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::error::StorageError;

/// A point in the write path where a simulated crash can be injected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailpointKind {
    /// The WAL record is durable but the data page has not been written.
    AfterWalFlush,
    /// The data page write is about to start.
    DuringDataWrite,
    /// Every data page has been written but the durability barrier has not
    /// completed.
    DuringFsync,
}

impl FailpointKind {
    /// Returns a short stable name for diagnostics.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AfterWalFlush => "after-wal-flush",
            Self::DuringDataWrite => "during-data-write",
            Self::DuringFsync => "during-fsync",
        }
    }
}

impl fmt::Display for FailpointKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A hook that can fail an operation at a named point.
///
/// Implementations run while the buffer pool latch is held, so they must not
/// call back into the pool.
pub trait Failpoint: Send + Sync + fmt::Debug {
    /// Called when execution reaches `kind`.
    ///
    /// # Errors
    ///
    /// Returns an error to simulate a crash at this point.
    fn hit(&self, kind: FailpointKind) -> Result<(), StorageError>;
}

/// A failpoint that fails once at a chosen point, after a number of passes.
#[derive(Debug)]
pub struct CrashFailpoint {
    kind: FailpointKind,
    skip: usize,
    hits: AtomicUsize,
}

impl CrashFailpoint {
    /// Fails the first time `kind` is reached.
    #[must_use]
    pub fn new(kind: FailpointKind) -> Self {
        Self::with_skip(kind, 0)
    }

    /// Fails the `(skip + 1)`-th time `kind` is reached.
    #[must_use]
    pub fn with_skip(kind: FailpointKind, skip: usize) -> Self {
        Self {
            kind,
            skip,
            hits: AtomicUsize::new(0),
        }
    }

    /// Returns how many times the chosen point has been reached.
    #[must_use]
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Failpoint for CrashFailpoint {
    fn hit(&self, kind: FailpointKind) -> Result<(), StorageError> {
        if kind != self.kind {
            return Ok(());
        }
        let seen = self.hits.fetch_add(1, Ordering::SeqCst);
        if seen >= self.skip {
            return Err(StorageError::Recovery(format!(
                "simulated crash at {}",
                kind.as_str()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{CrashFailpoint, Failpoint, FailpointKind};
    use crate::error::StorageError;

    #[test]
    fn crash_failpoint_only_fires_at_its_kind() {
        let failpoint = CrashFailpoint::new(FailpointKind::DuringDataWrite);
        assert!(failpoint.hit(FailpointKind::AfterWalFlush).is_ok());
        assert!(failpoint.hit(FailpointKind::DuringFsync).is_ok());
        assert_eq!(failpoint.hits(), 0);
        assert!(matches!(
            failpoint.hit(FailpointKind::DuringDataWrite),
            Err(StorageError::Recovery(_))
        ));
        assert_eq!(failpoint.hits(), 1);
    }

    #[test]
    fn skip_lets_earlier_passes_succeed() {
        let failpoint = CrashFailpoint::with_skip(FailpointKind::DuringFsync, 2);
        assert!(failpoint.hit(FailpointKind::DuringFsync).is_ok());
        assert!(failpoint.hit(FailpointKind::DuringFsync).is_ok());
        assert!(failpoint.hit(FailpointKind::DuringFsync).is_err());
        assert_eq!(failpoint.hits(), 3);
    }

    #[test]
    fn kind_names_are_stable_and_displayed() {
        assert_eq!(FailpointKind::AfterWalFlush.as_str(), "after-wal-flush");
        assert_eq!(FailpointKind::DuringFsync.to_string(), "during-fsync");
    }
}
