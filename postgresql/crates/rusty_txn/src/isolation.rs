//! SQL isolation levels and the snapshot policy each one implies.
//!
//! PostgreSQL accepts four isolation levels. `READ UNCOMMITTED` is accepted
//! for compatibility but behaves exactly like `READ COMMITTED`: dirty reads
//! are never allowed. `REPEATABLE READ` and `SERIALIZABLE` keep one snapshot
//! for the whole transaction; `SERIALIZABLE` additionally runs snapshot
//! isolation conflict detection over that snapshot.

use std::fmt;

/// One of the four SQL transaction isolation levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum IsolationLevel {
    /// `READ UNCOMMITTED`; accepted but executed as `READ COMMITTED`.
    ReadUncommitted,
    /// One snapshot per statement.
    #[default]
    ReadCommitted,
    /// One snapshot for the whole transaction.
    RepeatableRead,
    /// Repeatable read plus serializable conflict detection.
    Serializable,
}

/// How often a transaction takes a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotPolicy {
    /// A fresh snapshot for every statement.
    PerStatement,
    /// The first snapshot is kept until the transaction ends.
    PerTransaction,
}

impl IsolationLevel {
    /// Parses a level from its SQL spelling, case-insensitively. `READ
    /// UNCOMMITTED`, `READ COMMITTED`, `REPEATABLE READ` and `SERIALIZABLE`
    /// are accepted, as is the single word `repeatable`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let normalized = text
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>()
            .join(" ");
        match normalized.as_str() {
            "read uncommitted" => Some(Self::ReadUncommitted),
            "read committed" => Some(Self::ReadCommitted),
            "repeatable read" | "repeatable" => Some(Self::RepeatableRead),
            "serializable" => Some(Self::Serializable),
            _ => None,
        }
    }

    /// The level actually executed. `READ UNCOMMITTED` maps to `READ
    /// COMMITTED`.
    #[must_use]
    pub fn effective(self) -> Self {
        match self {
            Self::ReadUncommitted => Self::ReadCommitted,
            other => other,
        }
    }

    /// The SQL name reported by `SHOW transaction_isolation`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::ReadUncommitted => "read uncommitted",
            Self::ReadCommitted => "read committed",
            Self::RepeatableRead => "repeatable read",
            Self::Serializable => "serializable",
        }
    }

    /// The snapshot policy of the effective level.
    #[must_use]
    pub fn snapshot_policy(self) -> SnapshotPolicy {
        match self.effective() {
            Self::RepeatableRead | Self::Serializable => SnapshotPolicy::PerTransaction,
            _ => SnapshotPolicy::PerStatement,
        }
    }

    /// Whether the transaction keeps a single snapshot for its whole life.
    #[must_use]
    pub fn uses_transaction_snapshot(self) -> bool {
        self.snapshot_policy() == SnapshotPolicy::PerTransaction
    }

    /// Whether serializable conflict detection runs.
    #[must_use]
    pub fn uses_ssi(self) -> bool {
        self.effective() == Self::Serializable
    }

    /// Whether an exported snapshot may be imported at this level.
    #[must_use]
    pub fn allows_snapshot_import(self) -> bool {
        self.uses_transaction_snapshot()
    }

    /// The `rusty_mvcc` spelling of the effective level.
    #[must_use]
    pub fn to_mvcc(self) -> rusty_mvcc::IsolationLevel {
        match self.effective() {
            Self::RepeatableRead => rusty_mvcc::IsolationLevel::RepeatableRead,
            Self::Serializable => rusty_mvcc::IsolationLevel::Serializable,
            _ => rusty_mvcc::IsolationLevel::ReadCommitted,
        }
    }
}

impl fmt::Display for IsolationLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::{IsolationLevel, SnapshotPolicy};

    #[test]
    fn read_uncommitted_executes_as_read_committed() {
        let level = IsolationLevel::ReadUncommitted;
        assert_eq!(level.effective(), IsolationLevel::ReadCommitted);
        assert_eq!(level.name(), "read uncommitted");
        assert_eq!(level.effective().name(), "read committed");
        assert_eq!(level.snapshot_policy(), SnapshotPolicy::PerStatement);
        assert!(!level.uses_ssi());
    }

    #[test]
    fn repeatable_read_and_serializable_share_one_snapshot() {
        for level in [IsolationLevel::RepeatableRead, IsolationLevel::Serializable] {
            assert_eq!(level.snapshot_policy(), SnapshotPolicy::PerTransaction);
            assert!(level.uses_transaction_snapshot());
            assert!(level.allows_snapshot_import());
        }
        assert!(IsolationLevel::Serializable.uses_ssi());
        assert!(!IsolationLevel::RepeatableRead.uses_ssi());
    }

    #[test]
    fn parsing_accepts_sql_spellings() {
        assert_eq!(
            IsolationLevel::parse("SERIALIZABLE"),
            Some(IsolationLevel::Serializable)
        );
        assert_eq!(
            IsolationLevel::parse("repeatable read"),
            Some(IsolationLevel::RepeatableRead)
        );
        assert_eq!(
            IsolationLevel::parse("Read  Uncommitted"),
            Some(IsolationLevel::ReadUncommitted)
        );
        assert_eq!(IsolationLevel::parse("snapshot"), None);
    }

    #[test]
    fn levels_order_from_weakest_to_strongest() {
        assert!(IsolationLevel::ReadUncommitted < IsolationLevel::ReadCommitted);
        assert!(IsolationLevel::ReadCommitted < IsolationLevel::RepeatableRead);
        assert!(IsolationLevel::RepeatableRead < IsolationLevel::Serializable);
    }
}
