//! Synchronous replication policy.
//!
//! [`SyncRepCoordinator`] tracks how far each standby has flushed WAL and
//! decides when a commit is synchronously replicated.  Two rules are
//! supported: a quorum rule ("at least N standbys have flushed") and a
//! priority rule ("the highest-priority standby has flushed").  Waiters block
//! on a condition variable with a timeout instead of polling.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use rusty_wal::Lsn;

use crate::error::ReplicationError;

/// Default time a synchronous commit waits for standbys.
pub const DEFAULT_SYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// Rule used to decide when synchronous replication is satisfied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncRepConfig {
    /// Number of standbys that must flush (quorum rule).
    pub quorum: usize,
    /// Whether to use the highest-priority standby instead of a quorum.
    pub use_priority: bool,
    /// How long a commit waits before failing.
    pub timeout: Duration,
}

impl SyncRepConfig {
    /// A quorum rule requiring `quorum` standbys.
    pub fn quorum(quorum: usize) -> Self {
        Self {
            quorum,
            use_priority: false,
            timeout: DEFAULT_SYNC_TIMEOUT,
        }
    }

    /// A rule following the highest-priority standby.
    pub fn priority() -> Self {
        Self {
            quorum: 1,
            use_priority: true,
            timeout: DEFAULT_SYNC_TIMEOUT,
        }
    }

    /// Sets the wait timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl Default for SyncRepConfig {
    fn default() -> Self {
        Self::quorum(1)
    }
}

/// A standby's reported flush position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncStandby {
    /// Unique standby identifier.
    pub id: u32,
    /// Higher values are preferred by the priority rule.
    pub priority: u32,
    /// Last WAL position the standby flushed.
    pub flush_lsn: Lsn,
}

#[derive(Debug, Default)]
struct SyncState {
    standbys: Vec<SyncStandby>,
}

impl SyncState {
    fn standby(&mut self, id: u32) -> Option<&mut SyncStandby> {
        self.standbys.iter_mut().find(|standby| standby.id == id)
    }

    fn satisfied_lsn(&self, config: &SyncRepConfig) -> Option<Lsn> {
        if self.standbys.is_empty() {
            return None;
        }
        if config.use_priority {
            self.standbys
                .iter()
                .max_by(|left, right| {
                    left.priority
                        .cmp(&right.priority)
                        .then_with(|| right.id.cmp(&left.id))
                })
                .map(|standby| standby.flush_lsn)
        } else {
            if self.standbys.len() < config.quorum {
                return None;
            }
            let mut positions: Vec<Lsn> = self
                .standbys
                .iter()
                .map(|standby| standby.flush_lsn)
                .collect();
            positions.sort_unstable_by(|left, right| right.cmp(left));
            positions.get(config.quorum.saturating_sub(1)).copied()
        }
    }
}

/// Tracks standby flush positions and waits for the configured rule.
#[derive(Debug)]
pub struct SyncRepCoordinator {
    config: SyncRepConfig,
    state: Mutex<SyncState>,
    condvar: Condvar,
}

impl SyncRepCoordinator {
    /// Creates a coordinator.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Config`] when a quorum rule has a zero
    /// quorum.
    pub fn new(config: SyncRepConfig) -> Result<Self, ReplicationError> {
        if !config.use_priority && config.quorum == 0 {
            return Err(ReplicationError::Config(
                "synchronous replication quorum must be at least one".to_owned(),
            ));
        }
        Ok(Self {
            config,
            state: Mutex::new(SyncState::default()),
            condvar: Condvar::new(),
        })
    }

    /// The configured policy.
    pub fn config(&self) -> &SyncRepConfig {
        &self.config
    }

    /// Registers a standby with a starting flush position of zero.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Config`] when the id is already registered.
    pub fn register(&self, id: u32, priority: u32) -> Result<(), ReplicationError> {
        let mut state = self.state.lock().expect("sync rep mutex is not poisoned");
        if state.standbys.iter().any(|standby| standby.id == id) {
            return Err(ReplicationError::Config(format!(
                "standby {id} is already registered"
            )));
        }
        state.standbys.push(SyncStandby {
            id,
            priority,
            flush_lsn: Lsn::ZERO,
        });
        Ok(())
    }

    /// Removes a standby, returning whether it was registered.
    pub fn unregister(&self, id: u32) -> bool {
        let mut state = self.state.lock().expect("sync rep mutex is not poisoned");
        let before = state.standbys.len();
        state.standbys.retain(|standby| standby.id != id);
        let removed = state.standbys.len() != before;
        drop(state);
        if removed {
            self.condvar.notify_all();
        }
        removed
    }

    /// Records a standby's flush position, keeping it monotonic.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::Config`] for an unknown standby.
    pub fn report_flush(&self, id: u32, lsn: Lsn) -> Result<Lsn, ReplicationError> {
        let mut state = self.state.lock().expect("sync rep mutex is not poisoned");
        let standby = state
            .standby(id)
            .ok_or_else(|| ReplicationError::Config(format!("standby {id} is not registered")))?;
        standby.flush_lsn = standby.flush_lsn.max(lsn);
        let flush_lsn = standby.flush_lsn;
        drop(state);
        self.condvar.notify_all();
        Ok(flush_lsn)
    }

    /// The flush position of one standby.
    pub fn standby_flush(&self, id: u32) -> Option<Lsn> {
        let state = self.state.lock().expect("sync rep mutex is not poisoned");
        state
            .standbys
            .iter()
            .find(|standby| standby.id == id)
            .map(|standby| standby.flush_lsn)
    }

    /// The LSN at which the current policy is satisfied, if it can be.
    pub fn satisfied_lsn(&self) -> Option<Lsn> {
        let state = self.state.lock().expect("sync rep mutex is not poisoned");
        state.satisfied_lsn(&self.config)
    }

    /// Waits until the policy has flushed at least `target`.
    ///
    /// Returns the satisfied LSN, which is at least `target`.
    ///
    /// # Errors
    ///
    /// Returns [`ReplicationError::SyncRepTimeout`] when the timeout elapses
    /// before the target is reached.
    pub fn wait_for_flush(&self, target: Lsn, timeout: Duration) -> Result<Lsn, ReplicationError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().expect("sync rep mutex is not poisoned");
        loop {
            if let Some(satisfied) = state.satisfied_lsn(&self.config)
                && satisfied >= target
            {
                return Ok(satisfied);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ReplicationError::SyncRepTimeout { target });
            }
            let remaining = deadline - now;
            let (guard, result) = self
                .condvar
                .wait_timeout(state, remaining)
                .expect("sync rep mutex is not poisoned");
            state = guard;
            if result.timed_out()
                && !state
                    .satisfied_lsn(&self.config)
                    .is_some_and(|satisfied| satisfied >= target)
            {
                return Err(ReplicationError::SyncRepTimeout { target });
            }
        }
    }

    /// Waits with the timeout from the policy.
    ///
    /// # Errors
    ///
    /// Same as [`SyncRepCoordinator::wait_for_flush`].
    pub fn wait(&self, target: Lsn) -> Result<Lsn, ReplicationError> {
        self.wait_for_flush(target, self.config.timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rusty_wal::Lsn;

    use super::{SyncRepConfig, SyncRepCoordinator};
    use crate::error::ReplicationError;

    fn coordinator(config: SyncRepConfig) -> SyncRepCoordinator {
        SyncRepCoordinator::new(config).unwrap()
    }

    #[test]
    fn quorum_uses_the_nth_highest_flush() {
        let coordinator = coordinator(SyncRepConfig::quorum(2));
        coordinator.register(1, 0).unwrap();
        coordinator.register(2, 0).unwrap();
        coordinator.register(3, 0).unwrap();
        assert_eq!(coordinator.satisfied_lsn(), Some(Lsn::ZERO));
        coordinator.report_flush(1, Lsn::new(10)).unwrap();
        coordinator.report_flush(2, Lsn::new(30)).unwrap();
        assert_eq!(coordinator.satisfied_lsn(), Some(Lsn::new(10)));
        coordinator.report_flush(3, Lsn::new(20)).unwrap();
        assert_eq!(coordinator.satisfied_lsn(), Some(Lsn::new(20)));
    }

    #[test]
    fn quorum_needs_enough_standbys() {
        let coordinator = coordinator(SyncRepConfig::quorum(2));
        coordinator.register(1, 0).unwrap();
        coordinator.report_flush(1, Lsn::new(100)).unwrap();
        assert_eq!(coordinator.satisfied_lsn(), None);
    }

    #[test]
    fn priority_rule_follows_the_highest_priority_standby() {
        let coordinator = coordinator(SyncRepConfig::priority());
        coordinator.register(1, 5).unwrap();
        coordinator.register(2, 50).unwrap();
        coordinator.report_flush(1, Lsn::new(100)).unwrap();
        coordinator.report_flush(2, Lsn::new(10)).unwrap();
        assert_eq!(coordinator.satisfied_lsn(), Some(Lsn::new(10)));
        coordinator.report_flush(2, Lsn::new(200)).unwrap();
        assert_eq!(coordinator.satisfied_lsn(), Some(Lsn::new(200)));
    }

    #[test]
    fn flush_positions_are_monotonic() {
        let coordinator = coordinator(SyncRepConfig::quorum(1));
        coordinator.register(1, 0).unwrap();
        assert_eq!(
            coordinator.report_flush(1, Lsn::new(50)).unwrap(),
            Lsn::new(50)
        );
        assert_eq!(
            coordinator.report_flush(1, Lsn::new(20)).unwrap(),
            Lsn::new(50)
        );
        assert_eq!(coordinator.standby_flush(1), Some(Lsn::new(50)));
    }

    #[test]
    fn wait_returns_once_the_target_is_flushed() {
        let coordinator = coordinator(SyncRepConfig::quorum(1));
        coordinator.register(1, 0).unwrap();
        coordinator.report_flush(1, Lsn::new(30)).unwrap();
        assert_eq!(
            coordinator
                .wait_for_flush(Lsn::new(20), Duration::from_millis(10))
                .unwrap(),
            Lsn::new(30)
        );
    }

    #[test]
    fn wait_times_out() {
        let coordinator =
            coordinator(SyncRepConfig::quorum(1).with_timeout(Duration::from_millis(20)));
        coordinator.register(1, 0).unwrap();
        let started = Instant::now();
        match coordinator.wait_for_flush(Lsn::new(50), Duration::from_millis(20)) {
            Err(ReplicationError::SyncRepTimeout { target }) => {
                assert_eq!(target, Lsn::new(50));
            }
            other => panic!("expected timeout, got {other:?}"),
        }
        assert!(started.elapsed() >= Duration::from_millis(10));
    }

    #[test]
    fn reporting_wakes_a_waiter() {
        use std::sync::Arc;

        let coordinator = Arc::new(coordinator(SyncRepConfig::quorum(1)));
        coordinator.register(1, 0).unwrap();
        let waiter = {
            let coordinator = Arc::clone(&coordinator);
            std::thread::spawn(move || {
                coordinator
                    .wait_for_flush(Lsn::new(40), Duration::from_secs(5))
                    .unwrap()
            })
        };
        std::thread::sleep(Duration::from_millis(20));
        coordinator.report_flush(1, Lsn::new(40)).unwrap();
        assert_eq!(waiter.join().unwrap(), Lsn::new(40));
    }

    #[test]
    fn registration_is_validated() {
        let coordinator = coordinator(SyncRepConfig::quorum(1));
        coordinator.register(1, 0).unwrap();
        assert!(matches!(
            coordinator.register(1, 0),
            Err(ReplicationError::Config(_))
        ));
        assert!(matches!(
            coordinator.report_flush(2, Lsn::ZERO),
            Err(ReplicationError::Config(_))
        ));
        assert!(coordinator.unregister(1));
        assert!(!coordinator.unregister(1));
        assert_eq!(coordinator.satisfied_lsn(), None);
    }

    #[test]
    fn zero_quorum_is_rejected() {
        assert!(matches!(
            SyncRepCoordinator::new(SyncRepConfig::quorum(0)),
            Err(ReplicationError::Config(_))
        ));
        assert!(SyncRepCoordinator::new(SyncRepConfig::priority()).is_ok());
    }
}
