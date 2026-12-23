//! Transaction-id wraparound protection.
//!
//! A 32-bit transaction id wraps after roughly four billion ids, so a relation
//! whose `relfrozenxid` is too old must be frozen before the counter reaches
//! the wrap point. [`WraparoundConfig`] defines the age thresholds:
//!
//! * at [`WraparoundConfig::warn_age`] the state becomes
//!   [`WraparoundState::Warning`],
//! * at [`WraparoundConfig::emergency_age`] it becomes
//!   [`WraparoundState::Emergency`] and vacuum switches to aggressive freezing,
//! * at [`WraparoundConfig::refuse_writes_age`] it becomes
//!   [`WraparoundState::RejectWrites`] and new write transactions are refused
//!   with SQLSTATE `54000`.
//!
//! [`WraparoundGuard`] records the current state and is the value a server
//! keeps per relation or per cluster to make those decisions.

use std::fmt;

use rusty_mvcc::TransactionId;

use crate::error::VacuumError;
use crate::horizon::xid_age;

/// SQLSTATE code for "program limit exceeded", used when writes are refused
/// for wraparound protection.
pub const SQLSTATE_PROGRAM_LIMIT_EXCEEDED: &str = "54000";

/// Age thresholds that drive wraparound protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WraparoundConfig {
    /// Age at which the state becomes a warning.
    pub warn_age: u32,
    /// Age at which aggressive freezing starts.
    pub emergency_age: u32,
    /// Age at which new write transactions are refused.
    pub refuse_writes_age: u32,
    /// Hard limit the refuse threshold must not exceed.
    pub max_age: u32,
}

impl WraparoundConfig {
    /// Returns the default thresholds.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks that `warn_age < emergency_age < refuse_writes_age <= max_age`.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Config`] when the thresholds are out of order or
    /// the refuse threshold exceeds the hard limit.
    pub fn validate(&self) -> Result<(), VacuumError> {
        if self.warn_age >= self.emergency_age {
            return Err(VacuumError::Config(
                "wraparound warn_age must be below emergency_age".into(),
            ));
        }
        if self.emergency_age >= self.refuse_writes_age {
            return Err(VacuumError::Config(
                "wraparound emergency_age must be below refuse_writes_age".into(),
            ));
        }
        if self.refuse_writes_age > self.max_age {
            return Err(VacuumError::Config(
                "wraparound refuse_writes_age must not exceed max_age".into(),
            ));
        }
        Ok(())
    }
}

impl Default for WraparoundConfig {
    fn default() -> Self {
        Self {
            warn_age: 1_000_000_000,
            emergency_age: 1_500_000_000,
            refuse_writes_age: 1_800_000_000,
            max_age: 2_000_000_000,
        }
    }
}

/// Severity of the wraparound state, ordered from least to most urgent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WraparoundState {
    /// Age is below every threshold.
    Normal,
    /// Age crossed the warning threshold.
    Warning,
    /// Age crossed the emergency threshold; freeze aggressively.
    Emergency,
    /// Age crossed the refuse threshold; reject new write transactions.
    RejectWrites,
}

impl WraparoundState {
    /// Returns a short lowercase name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warning => "warning",
            Self::Emergency => "emergency",
            Self::RejectWrites => "reject-writes",
        }
    }
}

impl fmt::Display for WraparoundState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A recorded wraparound state with the age that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WraparoundStatus {
    state: WraparoundState,
    age: u32,
    relfrozenxid: TransactionId,
    max_age: u32,
}

impl WraparoundStatus {
    /// Classifies `relfrozenxid` at `now` against `config`.
    #[must_use]
    pub fn classify(
        config: &WraparoundConfig,
        relfrozenxid: TransactionId,
        now: TransactionId,
    ) -> Self {
        let age = xid_age(relfrozenxid, now);
        let state = if age >= config.refuse_writes_age {
            WraparoundState::RejectWrites
        } else if age >= config.emergency_age {
            WraparoundState::Emergency
        } else if age >= config.warn_age {
            WraparoundState::Warning
        } else {
            WraparoundState::Normal
        };
        Self {
            state,
            age,
            relfrozenxid,
            max_age: config.max_age,
        }
    }

    /// Returns the classified state.
    #[must_use]
    pub fn state(&self) -> WraparoundState {
        self.state
    }

    /// Returns the age that produced the state.
    #[must_use]
    pub fn age(&self) -> u32 {
        self.age
    }

    /// Returns the `relfrozenxid` that was classified.
    #[must_use]
    pub fn relfrozenxid(&self) -> TransactionId {
        self.relfrozenxid
    }

    /// Returns the hard age limit.
    #[must_use]
    pub fn max_age(&self) -> u32 {
        self.max_age
    }

    /// Returns `true` when the state calls for aggressive freezing.
    #[must_use]
    pub fn needs_aggressive_freeze(&self) -> bool {
        self.state >= WraparoundState::Emergency
    }

    /// Returns `true` when new write transactions must be refused.
    #[must_use]
    pub fn rejects_writes(&self) -> bool {
        self.state == WraparoundState::RejectWrites
    }
}

impl fmt::Display for WraparoundStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "wraparound {}: age {} of {} (relfrozenxid {})",
            self.state, self.age, self.max_age, self.relfrozenxid
        )
    }
}

/// The error returned when a write transaction is refused for wraparound
/// protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WraparoundError {
    age: u32,
    limit: u32,
}

impl WraparoundError {
    /// Creates an error for an age that crossed `limit`.
    #[must_use]
    pub fn new(age: u32, limit: u32) -> Self {
        Self { age, limit }
    }

    /// Returns the SQLSTATE code, always
    /// [`SQLSTATE_PROGRAM_LIMIT_EXCEEDED`] (`54000`).
    #[must_use]
    pub fn sqlstate(&self) -> &'static str {
        SQLSTATE_PROGRAM_LIMIT_EXCEEDED
    }

    /// Returns the observed transaction-id age.
    #[must_use]
    pub fn age(&self) -> u32 {
        self.age
    }

    /// Returns the age limit that was crossed.
    #[must_use]
    pub fn limit(&self) -> u32 {
        self.limit
    }
}

impl fmt::Display for WraparoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot start a write transaction: transaction id wraparound protection \
             (SQLSTATE {}): age {} reached limit {}",
            SQLSTATE_PROGRAM_LIMIT_EXCEEDED, self.age, self.limit
        )
    }
}

impl std::error::Error for WraparoundError {}

/// Records the wraparound state and answers write-admission questions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WraparoundGuard {
    config: WraparoundConfig,
    status: WraparoundStatus,
}

impl WraparoundGuard {
    /// Creates a guard for `relfrozenxid` at `now`.
    ///
    /// # Errors
    ///
    /// Returns [`VacuumError::Config`] when the thresholds are invalid.
    pub fn new(
        config: WraparoundConfig,
        relfrozenxid: TransactionId,
        now: TransactionId,
    ) -> Result<Self, VacuumError> {
        config.validate()?;
        Ok(Self {
            config,
            status: WraparoundStatus::classify(&config, relfrozenxid, now),
        })
    }

    /// Returns the configuration.
    #[must_use]
    pub fn config(&self) -> &WraparoundConfig {
        &self.config
    }

    /// Returns the recorded status.
    #[must_use]
    pub fn status(&self) -> WraparoundStatus {
        self.status
    }

    /// Reclassifies after `relfrozenxid` or the current xid changed.
    pub fn refresh(&mut self, relfrozenxid: TransactionId, now: TransactionId) {
        self.status = WraparoundStatus::classify(&self.config, relfrozenxid, now);
    }

    /// Returns `true` when vacuum must freeze aggressively.
    #[must_use]
    pub fn needs_aggressive_freeze(&self) -> bool {
        self.status.needs_aggressive_freeze()
    }

    /// Admits a new write transaction, or refuses it near the wrap point.
    ///
    /// # Errors
    ///
    /// Returns [`WraparoundError`] (SQLSTATE `54000`) once the refuse
    /// threshold is crossed.
    pub fn check_write(&self) -> Result<(), WraparoundError> {
        if self.status.rejects_writes() {
            return Err(WraparoundError::new(
                self.status.age(),
                self.config.refuse_writes_age,
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SQLSTATE_PROGRAM_LIMIT_EXCEEDED, WraparoundConfig, WraparoundError, WraparoundGuard,
        WraparoundState,
    };
    use crate::error::VacuumError;
    use rusty_mvcc::TransactionId;

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    const CONFIG: WraparoundConfig = WraparoundConfig {
        warn_age: 100,
        emergency_age: 200,
        refuse_writes_age: 300,
        max_age: 400,
    };

    #[test]
    fn classification_follows_the_thresholds() {
        assert_eq!(
            WraparoundGuard::new(CONFIG, xid(1000), xid(1099))
                .unwrap()
                .status()
                .state(),
            WraparoundState::Normal
        );
        assert_eq!(
            WraparoundGuard::new(CONFIG, xid(1000), xid(1100))
                .unwrap()
                .status()
                .state(),
            WraparoundState::Warning
        );
        assert_eq!(
            WraparoundGuard::new(CONFIG, xid(1000), xid(1200))
                .unwrap()
                .status()
                .state(),
            WraparoundState::Emergency
        );
        assert_eq!(
            WraparoundGuard::new(CONFIG, xid(1000), xid(1300))
                .unwrap()
                .status()
                .state(),
            WraparoundState::RejectWrites
        );
    }

    #[test]
    fn writes_are_refused_with_sqlstate_54000_near_the_limit() {
        let guard = WraparoundGuard::new(CONFIG, xid(1000), xid(1300)).unwrap();
        let error = guard.check_write().unwrap_err();
        assert_eq!(error.sqlstate(), SQLSTATE_PROGRAM_LIMIT_EXCEEDED);
        assert_eq!(error.age(), 300);
        assert_eq!(error.limit(), 300);
        assert!(error.to_string().contains("54000"));
        assert!(guard.status().rejects_writes());
    }

    #[test]
    fn writes_are_allowed_below_the_refuse_threshold() {
        let guard = WraparoundGuard::new(CONFIG, xid(1000), xid(1299)).unwrap();
        assert!(guard.check_write().is_ok());
        assert!(guard.needs_aggressive_freeze());
        let quiet = WraparoundGuard::new(CONFIG, xid(1000), xid(1050)).unwrap();
        assert!(!quiet.needs_aggressive_freeze());
    }

    #[test]
    fn refresh_tracks_a_new_relfrozenxid() {
        let mut guard = WraparoundGuard::new(CONFIG, xid(1000), xid(1300)).unwrap();
        assert!(guard.status().rejects_writes());
        guard.refresh(xid(1250), xid(1300));
        assert_eq!(guard.status().age(), 50);
        assert_eq!(guard.status().state(), WraparoundState::Normal);
        assert!(guard.check_write().is_ok());
    }

    #[test]
    fn invalid_thresholds_are_rejected() {
        let unordered = WraparoundConfig {
            warn_age: 300,
            emergency_age: 200,
            ..CONFIG
        };
        assert!(matches!(
            WraparoundGuard::new(unordered, xid(1), xid(2)),
            Err(VacuumError::Config(_))
        ));
        let past_limit = WraparoundConfig {
            refuse_writes_age: 500,
            ..CONFIG
        };
        assert!(matches!(
            WraparoundGuard::new(past_limit, xid(1), xid(2)),
            Err(VacuumError::Config(_))
        ));
        assert!(CONFIG.validate().is_ok());
    }

    #[test]
    fn status_display_records_the_state() {
        let guard = WraparoundGuard::new(CONFIG, xid(1000), xid(1250)).unwrap();
        let text = guard.status().to_string();
        assert!(text.contains("emergency"));
        assert!(text.contains("250"));
        assert_eq!(guard.status().relfrozenxid(), xid(1000));
        assert_eq!(guard.status().max_age(), 400);
        assert_eq!(WraparoundState::Emergency.to_string(), "emergency");
        let error = WraparoundError::new(301, 300);
        assert!(error.to_string().contains("wraparound"));
    }
}
