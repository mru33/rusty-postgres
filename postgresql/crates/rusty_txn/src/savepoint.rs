//! Savepoint stack for nested transaction blocks.
//!
//! Each savepoint records the command id, the transaction snapshot and the
//! transaction id in effect when it was created, plus its nesting level. The
//! level is what the lock manager and SSI tracker use to release only the
//! state acquired after a savepoint. `ROLLBACK TO` keeps the target savepoint
//! (so it can be used again) and discards everything nested above it;
//! `RELEASE` destroys the named savepoint and everything above it.

use rusty_mvcc::snapshot::Snapshot;
use rusty_mvcc::xid::TransactionId;

use crate::error::TxnError;

/// One named savepoint.
#[derive(Debug, Clone)]
pub struct Savepoint {
    name: String,
    level: u32,
    command_id: u32,
    snapshot: Option<Snapshot>,
    xid: Option<TransactionId>,
}

impl Savepoint {
    /// The savepoint name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The nesting level, 1 for the first savepoint.
    #[must_use]
    pub fn level(&self) -> u32 {
        self.level
    }

    /// The command id at creation.
    #[must_use]
    pub fn command_id(&self) -> u32 {
        self.command_id
    }

    /// The transaction snapshot at creation.
    #[must_use]
    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.snapshot.as_ref()
    }

    /// The transaction id at creation.
    #[must_use]
    pub fn xid(&self) -> Option<TransactionId> {
        self.xid
    }
}

/// The savepoints of one transaction, oldest first.
#[derive(Debug, Clone, Default)]
pub struct SavepointStack {
    entries: Vec<Savepoint>,
}

impl SavepointStack {
    /// Creates an empty stack.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of active savepoints.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no savepoint is active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Current nesting level: the number of active savepoints.
    #[must_use]
    pub fn level(&self) -> u32 {
        u32::try_from(self.entries.len()).unwrap_or(u32::MAX)
    }

    /// Names from oldest to newest.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.name.as_str())
    }

    /// Returns the most recent savepoint with `name`.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&Savepoint> {
        self.entries.iter().rev().find(|entry| entry.name == name)
    }

    /// Pushes a savepoint and returns its level.
    pub fn begin(
        &mut self,
        name: impl Into<String>,
        command_id: u32,
        snapshot: Option<Snapshot>,
        xid: Option<TransactionId>,
    ) -> u32 {
        let level = self.level() + 1;
        self.entries.push(Savepoint {
            name: name.into(),
            level,
            command_id,
            snapshot,
            xid,
        });
        level
    }

    /// Destroys `name` and every savepoint above it, returning them newest
    /// first.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError::SavepointNotFound`] when no such savepoint exists.
    pub fn release(&mut self, name: &str) -> Result<Vec<Savepoint>, TxnError> {
        let index = self
            .entries
            .iter()
            .rposition(|entry| entry.name == name)
            .ok_or_else(|| TxnError::SavepointNotFound(name.to_owned()))?;
        let mut removed = self.entries.split_off(index);
        removed.reverse();
        Ok(removed)
    }

    /// Discards everything above the most recent savepoint named `name` and
    /// returns a copy of the target.
    ///
    /// # Errors
    ///
    /// Returns [`TxnError::SavepointNotFound`] when no such savepoint exists.
    pub fn rollback_to(&mut self, name: &str) -> Result<Savepoint, TxnError> {
        let index = self
            .entries
            .iter()
            .rposition(|entry| entry.name == name)
            .ok_or_else(|| TxnError::SavepointNotFound(name.to_owned()))?;
        self.entries.truncate(index + 1);
        Ok(self.entries[index].clone())
    }

    /// Removes every savepoint, for transaction end.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::SavepointStack;

    #[test]
    fn levels_count_nesting() {
        let mut stack = SavepointStack::new();
        assert_eq!(stack.level(), 0);
        assert_eq!(stack.begin("a", 1, None, None), 1);
        assert_eq!(stack.begin("b", 2, None, None), 2);
        assert_eq!(stack.level(), 2);
        assert_eq!(stack.names().collect::<Vec<_>>(), vec!["a", "b"]);
    }

    #[test]
    fn release_removes_the_named_savepoint_and_above() {
        let mut stack = SavepointStack::new();
        stack.begin("a", 1, None, None);
        stack.begin("b", 2, None, None);
        stack.begin("c", 3, None, None);
        let removed = stack.release("b").unwrap();
        assert_eq!(removed.len(), 2);
        assert_eq!(removed[0].name(), "c");
        assert_eq!(stack.len(), 1);
        assert!(stack.release("missing").is_err());
    }

    #[test]
    fn rollback_to_keeps_the_target() {
        let mut stack = SavepointStack::new();
        stack.begin("a", 1, None, None);
        stack.begin("b", 2, None, None);
        stack.begin("c", 3, None, None);
        let target = stack.rollback_to("b").unwrap();
        assert_eq!(target.name(), "b");
        assert_eq!(target.command_id(), 2);
        assert_eq!(stack.len(), 2);
        assert_eq!(stack.names().collect::<Vec<_>>(), vec!["a", "b"]);
    }

    #[test]
    fn duplicate_names_resolve_to_the_newest() {
        let mut stack = SavepointStack::new();
        stack.begin("s", 1, None, None);
        stack.begin("s", 2, None, None);
        let target = stack.rollback_to("s").unwrap();
        assert_eq!(target.command_id(), 2);
        assert_eq!(stack.len(), 2);
    }
}
