//! Serializable snapshot isolation (SSI) foundations.
//!
//! SSI tracks the read/write dependencies between concurrent transactions and
//! aborts one of them when a serialization anomaly becomes possible. This
//! module implements the pieces an executor needs:
//!
//! * [`PredicateLocks`] records reads and writes at relation, page or tuple
//!   granularity. A read followed by an overlapping write creates an
//!   rw-antidependency from the reader to the writer.
//! * [`ConflictGraph`] stores those edges as `in_conflicts` and
//!   `out_conflicts` per transaction.
//! * A **dangerous structure** is two adjacent rw edges `T1 -> T2 -> T3`: the
//!   middle transaction `T2` is the pivot. If the pivot commits, the schedule
//!   may not be serializable and one transaction gets a
//!   [`SerializationFailure`] (SQLSTATE `40001`).
//!
//! # Deoptimization rules
//!
//! * A transaction that has only taken read locks is read-only and is never
//!   reported as a serialization failure. Its conflicts are kept so that a
//!   read-write pivot can still be detected.
//! * Commit-order optimization: a transaction that already committed cannot
//!   be retried. [`SerializationFailure::can_retry`] is `false` for it and the
//!   caller must abort another participant of the dangerous structure.
//! * Otherwise the failing transaction has not committed and
//!   `can_retry` is `true`; the client can replay the whole transaction.
//!
//! # Bounded memory
//!
//! The lock table has a configurable maximum number of distinct lock tags.
//! When it is exceeded, tuple locks are promoted to page locks and then page
//! locks to relation locks. Promotion only broadens coverage, so it can add
//! conflicts but never hide one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::xid::TransactionId;

/// The granularity of a predicate lock within a relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PageOrTuple {
    /// One tuple on one page.
    Tuple {
        /// Heap page number.
        page: u32,
        /// Offset within the page.
        offset: u16,
    },
    /// A whole heap page.
    Page(u32),
    /// A whole relation.
    Relation,
}

/// A predicate-lock address: a relation plus a granularity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LockTag {
    relation: u32,
    page_or_tuple: PageOrTuple,
}

impl LockTag {
    /// A relation-level tag.
    #[must_use]
    pub const fn relation(relation: u32) -> Self {
        Self {
            relation,
            page_or_tuple: PageOrTuple::Relation,
        }
    }

    /// A page-level tag.
    #[must_use]
    pub const fn page(relation: u32, page: u32) -> Self {
        Self {
            relation,
            page_or_tuple: PageOrTuple::Page(page),
        }
    }

    /// A tuple-level tag.
    #[must_use]
    pub const fn tuple(relation: u32, page: u32, offset: u16) -> Self {
        Self {
            relation,
            page_or_tuple: PageOrTuple::Tuple { page, offset },
        }
    }

    /// Returns the relation id.
    #[must_use]
    pub const fn relation_id(self) -> u32 {
        self.relation
    }

    /// Returns the granularity.
    #[must_use]
    pub const fn page_or_tuple(self) -> PageOrTuple {
        self.page_or_tuple
    }

    /// Returns the page number, if the tag is page- or tuple-level.
    #[must_use]
    pub const fn page_number(self) -> Option<u32> {
        match self.page_or_tuple {
            PageOrTuple::Tuple { page, .. } | PageOrTuple::Page(page) => Some(page),
            PageOrTuple::Relation => None,
        }
    }

    /// Returns `true` when the two tags cover at least one common tuple.
    #[must_use]
    pub fn overlaps(self, other: Self) -> bool {
        if self.relation != other.relation {
            return false;
        }
        match (self.page_or_tuple, other.page_or_tuple) {
            (PageOrTuple::Relation, _) | (_, PageOrTuple::Relation) => true,
            (PageOrTuple::Page(a), PageOrTuple::Page(b)) => a == b,
            (PageOrTuple::Page(a), PageOrTuple::Tuple { page, .. })
            | (PageOrTuple::Tuple { page, .. }, PageOrTuple::Page(a)) => a == page,
            (
                PageOrTuple::Tuple {
                    page: a,
                    offset: ao,
                },
                PageOrTuple::Tuple {
                    page: b,
                    offset: bo,
                },
            ) => a == b && ao == bo,
        }
    }
}

/// Whether a lock records a read or a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockMode {
    /// A read (SIREAD) lock.
    Read,
    /// A write lock.
    Write,
}

impl fmt::Display for LockMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Read => "read",
            Self::Write => "write",
        })
    }
}

/// One transaction's lock at one address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SireadLock {
    /// Holding transaction.
    pub xid: TransactionId,
    /// Relation id.
    pub relation: u32,
    /// Granularity within the relation.
    pub page_or_tuple: PageOrTuple,
    /// Read or write.
    pub mode: LockMode,
}

impl SireadLock {
    /// Returns the corresponding lock tag.
    #[must_use]
    pub const fn tag(&self) -> LockTag {
        LockTag {
            relation: self.relation,
            page_or_tuple: self.page_or_tuple,
        }
    }
}

/// All holders of one predicate-lock tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredicateLock {
    tag: LockTag,
    readers: BTreeSet<TransactionId>,
    writers: BTreeSet<TransactionId>,
}

impl PredicateLock {
    fn new(tag: LockTag) -> Self {
        Self {
            tag,
            readers: BTreeSet::new(),
            writers: BTreeSet::new(),
        }
    }

    /// Returns the lock tag.
    #[must_use]
    pub const fn tag(&self) -> LockTag {
        self.tag
    }

    /// Returns the reading transactions.
    #[must_use]
    pub fn readers(&self) -> &BTreeSet<TransactionId> {
        &self.readers
    }

    /// Returns the writing transactions.
    #[must_use]
    pub fn writers(&self) -> &BTreeSet<TransactionId> {
        &self.writers
    }

    /// Returns the number of holders.
    #[must_use]
    pub fn holder_count(&self) -> usize {
        self.readers.len() + self.writers.len()
    }

    /// Returns `true` when nobody holds the lock.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.readers.is_empty() && self.writers.is_empty()
    }
}

/// A detected dangerous structure `before -> pivot -> after`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DangerousStructure {
    /// The transaction at the start of the first rw edge.
    pub before: TransactionId,
    /// The pivot with one incoming and one outgoing rw edge.
    pub pivot: TransactionId,
    /// The transaction at the end of the second rw edge.
    pub after: TransactionId,
}

/// rw-antidependency edges between transactions.
#[derive(Debug, Clone, Default)]
pub struct ConflictGraph {
    in_conflicts: BTreeMap<TransactionId, BTreeSet<TransactionId>>,
    out_conflicts: BTreeMap<TransactionId, BTreeSet<TransactionId>>,
}

impl ConflictGraph {
    /// Creates an empty graph.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an edge `from -> to`. Returns `false` for a self edge or a
    /// duplicate.
    pub fn add_edge(&mut self, from: TransactionId, to: TransactionId) -> bool {
        if from == to {
            return false;
        }
        let inserted = self.out_conflicts.entry(from).or_default().insert(to);
        self.in_conflicts.entry(to).or_default().insert(from);
        inserted
    }

    /// Returns the transactions that depend on `xid` (its incoming edges).
    #[must_use]
    pub fn in_conflicts(&self, xid: TransactionId) -> Option<&BTreeSet<TransactionId>> {
        self.in_conflicts.get(&xid)
    }

    /// Returns the transactions `xid` depends on (its outgoing edges).
    #[must_use]
    pub fn out_conflicts(&self, xid: TransactionId) -> Option<&BTreeSet<TransactionId>> {
        self.out_conflicts.get(&xid)
    }

    /// Returns `true` when `from -> to` exists.
    #[must_use]
    pub fn has_edge(&self, from: TransactionId, to: TransactionId) -> bool {
        self.out_conflicts
            .get(&from)
            .is_some_and(|set| set.contains(&to))
    }

    /// Returns the number of edges.
    #[must_use]
    pub fn edge_count(&self) -> usize {
        self.out_conflicts.values().map(BTreeSet::len).sum()
    }

    /// Returns every transaction that appears in the graph.
    #[must_use]
    pub fn xids(&self) -> BTreeSet<TransactionId> {
        let mut xids = BTreeSet::new();
        xids.extend(self.in_conflicts.keys().copied());
        xids.extend(self.out_conflicts.keys().copied());
        for set in self.in_conflicts.values() {
            xids.extend(set.iter().copied());
        }
        for set in self.out_conflicts.values() {
            xids.extend(set.iter().copied());
        }
        xids
    }

    /// Returns `true` when `xid` has both an incoming and an outgoing edge.
    #[must_use]
    pub fn is_pivot(&self, xid: TransactionId) -> bool {
        self.in_conflicts
            .get(&xid)
            .is_some_and(|set| !set.is_empty())
            && self
                .out_conflicts
                .get(&xid)
                .is_some_and(|set| !set.is_empty())
    }

    /// Returns every dangerous structure in the graph.
    #[must_use]
    pub fn dangerous_structures(&self) -> Vec<DangerousStructure> {
        let mut found = Vec::new();
        for (&pivot, outgoing) in &self.out_conflicts {
            let Some(incoming) = self.in_conflicts.get(&pivot) else {
                continue;
            };
            for &before in incoming {
                for &after in outgoing {
                    found.push(DangerousStructure {
                        before,
                        pivot,
                        after,
                    });
                }
            }
        }
        found
    }

    /// Removes every edge touching `xid`.
    pub fn remove_xid(&mut self, xid: TransactionId) {
        if let Some(outgoing) = self.out_conflicts.remove(&xid) {
            for target in outgoing {
                if let Some(incoming) = self.in_conflicts.get_mut(&target) {
                    incoming.remove(&xid);
                    if incoming.is_empty() {
                        self.in_conflicts.remove(&target);
                    }
                }
            }
        }
        if let Some(incoming) = self.in_conflicts.remove(&xid) {
            for source in incoming {
                if let Some(outgoing) = self.out_conflicts.get_mut(&source) {
                    outgoing.remove(&xid);
                    if outgoing.is_empty() {
                        self.out_conflicts.remove(&source);
                    }
                }
            }
        }
    }

    /// Removes one edge.
    pub fn remove_edge(&mut self, from: TransactionId, to: TransactionId) {
        if let Some(outgoing) = self.out_conflicts.get_mut(&from) {
            outgoing.remove(&to);
            if outgoing.is_empty() {
                self.out_conflicts.remove(&from);
            }
        }
        if let Some(incoming) = self.in_conflicts.get_mut(&to) {
            incoming.remove(&from);
            if incoming.is_empty() {
                self.in_conflicts.remove(&to);
            }
        }
    }
}

/// A serialization failure reported to the client (SQLSTATE `40001`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerializationFailure {
    /// Whether the failing transaction can be retried as a whole.
    pub can_retry: bool,
}

impl fmt::Display for SerializationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "could not serialize access due to read/write dependencies among transactions (SQLSTATE 40001)",
        )
    }
}

impl std::error::Error for SerializationFailure {}

/// Counters and gauges for the SSI machinery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SsiStats {
    /// Distinct lock tags currently held.
    pub locks: usize,
    /// Relation-level lock tags.
    pub relation_locks: usize,
    /// Page-level lock tags.
    pub page_locks: usize,
    /// Tuple-level lock tags.
    pub tuple_locks: usize,
    /// Promotion rounds performed.
    pub promotions: u64,
    /// rw-antidependency edges.
    pub rw_conflicts: usize,
    /// Dangerous structures currently present.
    pub dangerous_structures: usize,
    /// Serialization failures reported.
    pub serialization_failures: u64,
}

/// Predicate-lock table with conflict tracking.
#[derive(Debug)]
pub struct PredicateLocks {
    locks: BTreeMap<LockTag, PredicateLock>,
    graph: ConflictGraph,
    read_only: BTreeSet<TransactionId>,
    writers: BTreeSet<TransactionId>,
    committed: BTreeSet<TransactionId>,
    doomed: BTreeSet<TransactionId>,
    max_locks: usize,
    promotions: u64,
    serialization_failures: u64,
}

impl PredicateLocks {
    /// Default maximum number of distinct lock tags.
    pub const DEFAULT_MAX_LOCKS: usize = 1024;

    /// Creates a table with [`PredicateLocks::DEFAULT_MAX_LOCKS`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(Self::DEFAULT_MAX_LOCKS)
    }

    /// Creates a table with an explicit lock-tag cap.
    #[must_use]
    pub fn with_capacity(max_locks: usize) -> Self {
        Self {
            locks: BTreeMap::new(),
            graph: ConflictGraph::new(),
            read_only: BTreeSet::new(),
            writers: BTreeSet::new(),
            committed: BTreeSet::new(),
            doomed: BTreeSet::new(),
            max_locks: max_locks.max(1),
            promotions: 0,
            serialization_failures: 0,
        }
    }

    /// Returns the lock-tag cap.
    #[must_use]
    pub fn max_locks(&self) -> usize {
        self.max_locks
    }

    /// Returns the conflict graph.
    #[must_use]
    pub fn graph(&self) -> &ConflictGraph {
        &self.graph
    }

    /// Returns the lock entry for `tag`.
    #[must_use]
    pub fn lock(&self, tag: LockTag) -> Option<&PredicateLock> {
        self.locks.get(&tag)
    }

    /// Returns every lock holder as a [`SireadLock`].
    #[must_use]
    pub fn siread_locks(&self) -> Vec<SireadLock> {
        let mut out = Vec::new();
        for (tag, entry) in &self.locks {
            for &xid in &entry.readers {
                out.push(SireadLock {
                    xid,
                    relation: tag.relation,
                    page_or_tuple: tag.page_or_tuple,
                    mode: LockMode::Read,
                });
            }
            for &xid in &entry.writers {
                out.push(SireadLock {
                    xid,
                    relation: tag.relation,
                    page_or_tuple: tag.page_or_tuple,
                    mode: LockMode::Write,
                });
            }
        }
        out
    }

    /// Returns `true` when `xid` has never taken a write lock.
    #[must_use]
    pub fn is_read_only(&self, xid: TransactionId) -> bool {
        self.read_only.contains(&xid)
    }

    /// Records that `xid` committed, disabling retry for it.
    pub fn mark_committed(&mut self, xid: TransactionId) {
        self.committed.insert(xid);
    }

    /// Records a read lock.
    ///
    /// A later overlapping write by another transaction creates the
    /// rw-antidependency from `xid` to that writer.
    ///
    /// # Errors
    ///
    /// Returns [`crate::MvccError::InvalidXid`] for a special xid and
    /// [`crate::MvccError::Unsupported`] when the table cannot be promoted
    /// further.
    pub fn lock_read(&mut self, xid: TransactionId, tag: LockTag) -> Result<(), crate::MvccError> {
        self.check_xid(xid)?;
        if !self.writers.contains(&xid) {
            self.read_only.insert(xid);
        }
        self.insert(xid, tag, LockMode::Read)
    }

    /// Records a write lock. Overlapping readers gain an edge to `xid`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::MvccError::InvalidXid`] for a special xid and
    /// [`crate::MvccError::Unsupported`] when the table cannot be promoted
    /// further.
    pub fn lock_write(&mut self, xid: TransactionId, tag: LockTag) -> Result<(), crate::MvccError> {
        self.check_xid(xid)?;
        self.writers.insert(xid);
        self.read_only.remove(&xid);
        let overlapping: Vec<LockTag> = self
            .locks
            .keys()
            .copied()
            .filter(|key| key.overlaps(tag))
            .collect();
        for key in overlapping {
            if let Some(entry) = self.locks.get(&key) {
                let readers: Vec<TransactionId> = entry
                    .readers
                    .iter()
                    .copied()
                    .filter(|reader| *reader != xid)
                    .collect();
                for reader in readers {
                    self.graph.add_edge(reader, xid);
                }
            }
        }
        self.insert(xid, tag, LockMode::Write)
    }

    fn check_xid(&self, xid: TransactionId) -> Result<(), crate::MvccError> {
        if xid.is_normal() {
            Ok(())
        } else {
            Err(crate::MvccError::InvalidXid(xid))
        }
    }

    fn insert(
        &mut self,
        xid: TransactionId,
        tag: LockTag,
        mode: LockMode,
    ) -> Result<(), crate::MvccError> {
        let entry = self
            .locks
            .entry(tag)
            .or_insert_with(|| PredicateLock::new(tag));
        match mode {
            LockMode::Read => {
                entry.readers.insert(xid);
            }
            LockMode::Write => {
                entry.writers.insert(xid);
            }
        }
        self.enforce_capacity()
    }

    fn enforce_capacity(&mut self) -> Result<(), crate::MvccError> {
        while self.locks.len() > self.max_locks {
            if !self.promote() {
                return Err(crate::MvccError::Unsupported(
                    "predicate lock table is full at relation granularity".into(),
                ));
            }
        }
        Ok(())
    }

    fn promote(&mut self) -> bool {
        let mut changed = self.promote_tuples();
        if self.locks.len() > self.max_locks {
            changed |= self.promote_pages();
        }
        changed
    }

    fn promote_tuples(&mut self) -> bool {
        let tuples: Vec<LockTag> = self
            .locks
            .keys()
            .copied()
            .filter(|tag| matches!(tag.page_or_tuple, PageOrTuple::Tuple { .. }))
            .collect();
        if tuples.is_empty() {
            return false;
        }
        for tag in tuples {
            if let Some(entry) = self.locks.remove(&tag)
                && let Some(page) = tag.page_number()
            {
                merge_lock(
                    &mut self.locks,
                    &mut self.graph,
                    LockTag::page(tag.relation, page),
                    entry,
                );
            }
        }
        self.promotions += 1;
        true
    }

    fn promote_pages(&mut self) -> bool {
        let pages: Vec<LockTag> = self
            .locks
            .keys()
            .copied()
            .filter(|tag| matches!(tag.page_or_tuple, PageOrTuple::Page(_)))
            .collect();
        if pages.is_empty() {
            return false;
        }
        for tag in pages {
            if let Some(entry) = self.locks.remove(&tag) {
                merge_lock(
                    &mut self.locks,
                    &mut self.graph,
                    LockTag::relation(tag.relation),
                    entry,
                );
            }
        }
        self.promotions += 1;
        true
    }

    /// Checks `xid` for a dangerous structure at commit time.
    ///
    /// Returns `None` for read-only transactions and when no dangerous
    /// structure involves `xid`.
    pub fn check_for_serialization_failure(
        &mut self,
        xid: TransactionId,
    ) -> Option<SerializationFailure> {
        if self.read_only.contains(&xid) && !self.doomed.contains(&xid) {
            return None;
        }
        let mut failed = self.doomed.contains(&xid);
        if self.graph.is_pivot(xid) {
            failed = true;
        }
        if !failed {
            for structure in self.graph.dangerous_structures() {
                if (structure.before == xid || structure.after == xid)
                    && self.committed.contains(&structure.pivot)
                {
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            self.doomed.insert(xid);
            self.serialization_failures += 1;
            Some(SerializationFailure {
                can_retry: !self.committed.contains(&xid),
            })
        } else {
            None
        }
    }

    /// Releases every lock and conflict edge held by `xid`.
    pub fn release(&mut self, xid: TransactionId) {
        for entry in self.locks.values_mut() {
            entry.readers.remove(&xid);
            entry.writers.remove(&xid);
        }
        self.locks.retain(|_, entry| !entry.is_empty());
        self.graph.remove_xid(xid);
        self.read_only.remove(&xid);
        self.writers.remove(&xid);
        self.committed.remove(&xid);
        self.doomed.remove(&xid);
    }

    /// Returns current statistics.
    #[must_use]
    pub fn stats(&self) -> SsiStats {
        let mut relation_locks = 0;
        let mut page_locks = 0;
        let mut tuple_locks = 0;
        for tag in self.locks.keys() {
            match tag.page_or_tuple {
                PageOrTuple::Relation => relation_locks += 1,
                PageOrTuple::Page(_) => page_locks += 1,
                PageOrTuple::Tuple { .. } => tuple_locks += 1,
            }
        }
        SsiStats {
            locks: self.locks.len(),
            relation_locks,
            page_locks,
            tuple_locks,
            promotions: self.promotions,
            rw_conflicts: self.graph.edge_count(),
            dangerous_structures: self.graph.dangerous_structures().len(),
            serialization_failures: self.serialization_failures,
        }
    }
}

impl Default for PredicateLocks {
    fn default() -> Self {
        Self::new()
    }
}

fn merge_lock(
    locks: &mut BTreeMap<LockTag, PredicateLock>,
    graph: &mut ConflictGraph,
    tag: LockTag,
    source: PredicateLock,
) {
    let target = locks.entry(tag).or_insert_with(|| PredicateLock::new(tag));
    target.readers.extend(source.readers);
    target.writers.extend(source.writers);
    let readers: Vec<TransactionId> = target.readers.iter().copied().collect();
    let writers: Vec<TransactionId> = target.writers.iter().copied().collect();
    for reader in readers {
        for &writer in &writers {
            graph.add_edge(reader, writer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ConflictGraph, DangerousStructure, LockMode, LockTag, PageOrTuple, PredicateLocks,
        SerializationFailure,
    };
    use crate::xid::TransactionId;
    use std::collections::BTreeSet;

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(100 + raw)
    }

    fn tag(item: u32) -> LockTag {
        LockTag::tuple(1, item / 100, (item % 100) as u16)
    }

    #[test]
    fn lock_tag_granularity_overlaps() {
        let relation = LockTag::relation(1);
        let page = LockTag::page(1, 2);
        let tuple = LockTag::tuple(1, 2, 7);
        let other_page = LockTag::page(2, 2);
        assert!(relation.overlaps(tuple));
        assert!(page.overlaps(tuple));
        assert!(tuple.overlaps(page));
        assert!(!tuple.overlaps(LockTag::tuple(1, 2, 8)));
        assert!(!page.overlaps(other_page));
        assert_eq!(tuple.page_number(), Some(2));
        assert_eq!(relation.page_number(), None);
        assert_eq!(
            tuple.page_or_tuple(),
            PageOrTuple::Tuple { page: 2, offset: 7 }
        );
        assert_eq!(tuple.relation_id(), 1);
    }

    #[test]
    fn conflict_graph_tracks_in_and_out_edges() {
        let mut graph = ConflictGraph::new();
        assert!(graph.add_edge(xid(1), xid(2)));
        assert!(!graph.add_edge(xid(1), xid(2)));
        assert!(!graph.add_edge(xid(1), xid(1)));
        assert!(graph.has_edge(xid(1), xid(2)));
        assert_eq!(graph.out_conflicts(xid(1)).unwrap().len(), 1);
        assert_eq!(graph.in_conflicts(xid(2)).unwrap().len(), 1);
        assert_eq!(graph.edge_count(), 1);
        graph.remove_edge(xid(1), xid(2));
        assert_eq!(graph.edge_count(), 0);
    }

    #[test]
    fn dangerous_structure_needs_a_pivot() {
        let mut graph = ConflictGraph::new();
        graph.add_edge(xid(1), xid(2));
        assert!(!graph.is_pivot(xid(2)));
        graph.add_edge(xid(2), xid(3));
        assert!(graph.is_pivot(xid(2)));
        assert_eq!(
            graph.dangerous_structures(),
            vec![DangerousStructure {
                before: xid(1),
                pivot: xid(2),
                after: xid(3),
            }]
        );
    }

    #[test]
    fn read_then_write_creates_an_rw_edge() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(10), tag(1)).unwrap();
        locks.lock_write(xid(11), tag(1)).unwrap();
        assert!(locks.graph().has_edge(xid(10), xid(11)));
        assert!(!locks.graph().has_edge(xid(11), xid(10)));
    }

    #[test]
    fn write_before_read_does_not_create_an_rw_edge() {
        let mut locks = PredicateLocks::new();
        locks.lock_write(xid(11), tag(1)).unwrap();
        locks.lock_read(xid(10), tag(1)).unwrap();
        assert!(!locks.graph().has_edge(xid(10), xid(11)));
    }

    #[test]
    fn read_write_cycle_is_detected() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(1), tag(1)).unwrap();
        locks.lock_write(xid(2), tag(1)).unwrap();
        locks.lock_read(xid(2), tag(2)).unwrap();
        locks.lock_write(xid(1), tag(2)).unwrap();
        assert!(locks.graph().has_edge(xid(1), xid(2)));
        assert!(locks.graph().has_edge(xid(2), xid(1)));
        let failure = locks.check_for_serialization_failure(xid(1)).unwrap();
        assert!(failure.can_retry);
        assert!(failure.to_string().contains("40001"));
    }

    #[test]
    fn conflicting_writers_are_caught_through_their_reads() {
        // Classic write skew: T1 reads A and writes B, T2 reads B and writes A.
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(1), tag(10)).unwrap();
        locks.lock_read(xid(2), tag(11)).unwrap();
        locks.lock_write(xid(1), tag(11)).unwrap();
        locks.lock_write(xid(2), tag(10)).unwrap();
        assert!(locks.graph().has_edge(xid(1), xid(2)));
        assert!(locks.graph().has_edge(xid(2), xid(1)));
        assert!(locks.check_for_serialization_failure(xid(1)).is_some());
        assert!(locks.check_for_serialization_failure(xid(2)).is_some());
    }

    #[test]
    fn read_only_transactions_are_exempt() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(1), tag(1)).unwrap();
        locks.lock_write(xid(2), tag(1)).unwrap();
        assert!(locks.graph().has_edge(xid(1), xid(2)));
        assert!(locks.is_read_only(xid(1)));
        assert_eq!(locks.check_for_serialization_failure(xid(1)), None);
        assert!(!locks.is_read_only(xid(2)));
    }

    #[test]
    fn can_retry_is_false_after_commit() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(1), tag(1)).unwrap();
        locks.lock_write(xid(2), tag(1)).unwrap();
        locks.lock_read(xid(2), tag(2)).unwrap();
        locks.lock_write(xid(1), tag(2)).unwrap();
        locks.mark_committed(xid(1));
        let failure = locks.check_for_serialization_failure(xid(1)).unwrap();
        assert!(!failure.can_retry);
        assert_eq!(failure, SerializationFailure { can_retry: false });
    }

    #[test]
    fn release_clears_locks_and_edges() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(1), tag(1)).unwrap();
        locks.lock_write(xid(2), tag(1)).unwrap();
        assert_eq!(locks.graph().edge_count(), 1);
        locks.release(xid(1));
        assert_eq!(locks.graph().edge_count(), 0);
        assert!(locks.siread_locks().iter().all(|lock| lock.xid != xid(1)));
        assert!(!locks.is_read_only(xid(1)));
        locks.release(xid(2));
        assert_eq!(locks.stats().locks, 0);
    }

    #[test]
    fn tuple_locks_promote_to_pages_and_relations() {
        let mut locks = PredicateLocks::with_capacity(3);
        for offset in 0..10u16 {
            locks
                .lock_read(xid(1), LockTag::tuple(1, 0, offset))
                .unwrap();
        }
        let stats = locks.stats();
        assert!(stats.promotions > 0);
        assert!(stats.tuple_locks < 10);
        assert!(stats.page_locks >= 1 || stats.relation_locks >= 1);
        assert!(locks.stats().locks <= locks.max_locks());
    }

    #[test]
    fn promotion_preserves_conflicts() {
        let mut locks = PredicateLocks::with_capacity(2);
        locks.lock_read(xid(1), LockTag::tuple(1, 0, 1)).unwrap();
        locks.lock_read(xid(1), LockTag::tuple(1, 0, 2)).unwrap();
        locks.lock_write(xid(2), LockTag::tuple(1, 0, 3)).unwrap();
        // The page/relation promotion of T1's reads must still conflict with
        // T2's write.
        assert!(locks.graph().has_edge(xid(1), xid(2)));
    }

    #[test]
    fn lock_table_stays_bounded() {
        let mut locks = PredicateLocks::with_capacity(5);
        for index in 0..1000u32 {
            locks
                .lock_read(xid(1), LockTag::tuple(1 + index % 3, index, 0))
                .unwrap();
        }
        assert!(locks.stats().locks <= 5);
        assert!(locks.stats().promotions > 0);
    }

    #[test]
    fn stats_report_holders_and_conflicts() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(1), tag(1)).unwrap();
        locks.lock_write(xid(2), tag(1)).unwrap();
        let stats = locks.stats();
        assert_eq!(stats.locks, 1);
        assert_eq!(stats.tuple_locks, 1);
        assert_eq!(stats.rw_conflicts, 1);
        assert_eq!(stats.dangerous_structures, 0);
        assert_eq!(locks.siread_locks().len(), 2);
        assert!(
            locks
                .siread_locks()
                .iter()
                .any(|lock| lock.mode == LockMode::Read)
        );
    }

    #[test]
    fn invalid_xids_are_rejected() {
        let mut locks = PredicateLocks::new();
        assert!(matches!(
            locks.lock_read(TransactionId::INVALID, tag(1)),
            Err(crate::MvccError::InvalidXid(_))
        ));
        assert!(matches!(
            locks.lock_write(TransactionId::FROZEN, tag(1)),
            Err(crate::MvccError::InvalidXid(_))
        ));
    }

    #[test]
    fn self_locks_do_not_conflict() {
        let mut locks = PredicateLocks::new();
        locks.lock_read(xid(1), tag(1)).unwrap();
        locks.lock_write(xid(1), tag(1)).unwrap();
        assert_eq!(locks.graph().edge_count(), 0);
    }

    #[test]
    fn brute_force_small_schedules_have_no_false_negatives() {
        // Two items, three transactions, each either reads or writes each item.
        // All 64 operation assignments are fed through the lock table in one
        // fixed interleaving. Whenever the rw-antidependency graph computed
        // directly from the schedule has a cycle, SSI must see a pivot.
        let items = 2u32;
        let transactions = 3u32;
        let combinations = 1u32 << (items * transactions);
        for mask in 0..combinations {
            let mut locks = PredicateLocks::new();
            let mut ops = Vec::new();
            for item in 0..items {
                for txn in 0..transactions {
                    let bit = item * transactions + txn;
                    let write = mask & (1 << bit) != 0;
                    ops.push((txn + 1, item, write));
                }
            }
            let mut rw_edges = BTreeSet::new();
            let mut reads: Vec<(u32, u32)> = Vec::new();
            for &(txn, item, write) in &ops {
                if write {
                    for &(reader, read_item) in &reads {
                        if read_item == item && reader != txn {
                            rw_edges.insert((reader, txn));
                        }
                    }
                    locks.lock_write(xid(txn), tag(item * 10)).unwrap();
                } else {
                    reads.push((txn, item));
                    locks.lock_read(xid(txn), tag(item * 10)).unwrap();
                }
            }
            let has_cycle = {
                let mut reach = [[false; 4]; 4];
                for &(from, to) in &rw_edges {
                    reach[from as usize][to as usize] = true;
                }
                for via in 1..=3usize {
                    for from in 1..=3usize {
                        for to in 1..=3usize {
                            if reach[from][via] && reach[via][to] {
                                reach[from][to] = true;
                            }
                        }
                    }
                }
                (1..=3usize).any(|node| reach[node][node])
            };
            if has_cycle {
                let pivot = (1..=transactions)
                    .find(|txn| locks.graph().is_pivot(xid(*txn)))
                    .expect("a cycle always contains a pivot");
                assert!(locks.check_for_serialization_failure(xid(pivot)).is_some());
            }
        }
    }
}
