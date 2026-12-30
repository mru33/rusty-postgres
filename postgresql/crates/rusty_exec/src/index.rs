//! Index storage interfaces and a sorted in-memory index.
//!
//! The executor reads tuples through [`IndexProvider`]. An index returns heap
//! tuple locations ([`Tid`]) for a [`KeyRange`], optionally the covered
//! payload of a tuple ([`IndexProvider::index_only_fetch`]), or a deduplicated
//! [`TidBitmap`]. [`InMemoryIndex`] is a sorted, duplicate-preserving
//! implementation used by the tests.
//!
//! A [`Tid`] is opaque to the executor: it only orders tids (ascending order is
//! the heap's physical order) and hands them back to the table provider.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use rusty_funcs::Registry;
use rusty_mvcc::{Snapshot, TransactionId};
use rusty_planner::plan::PlanColumn;
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::expr::compare_values;
use crate::vector::Batch;

/// A heap tuple identifier.
///
/// The executor never interprets the value; ascending order is defined to be
/// the heap's physical order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tid(u64);

impl Tid {
    /// A sentinel meaning "no tuple".
    pub const INVALID: Self = Self(u64::MAX);

    /// Wraps a raw tuple identifier.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw tuple identifier.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl From<u64> for Tid {
    fn from(raw: u64) -> Self {
        Self(raw)
    }
}

/// One end of an index key range.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyBound {
    /// The boundary value.
    pub value: Datum,
    /// Whether the boundary itself is part of the range.
    pub inclusive: bool,
}

impl KeyBound {
    /// Builds an inclusive bound.
    #[must_use]
    pub fn inclusive(value: Datum) -> Self {
        Self {
            value,
            inclusive: true,
        }
    }

    /// Builds an exclusive bound.
    #[must_use]
    pub fn exclusive(value: Datum) -> Self {
        Self {
            value,
            inclusive: false,
        }
    }
}

/// The operator of one GIN index condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GinOperator {
    /// `@>`: the indexed document contains the constant document.
    Contains,
    /// `<@`: the indexed document is contained by the constant document.
    ContainedBy,
    /// `&&`: the indexed document overlaps the constant document.
    Overlaps,
    /// `?`: the indexed document has the given object key or array string.
    Exists,
    /// `?|`: the indexed document has any of the given keys.
    ExistsAny,
    /// `?&`: the indexed document has all of the given keys.
    ExistsAll,
}

/// One GIN predicate carried from the planner to the index provider.
#[derive(Clone, Debug, PartialEq)]
pub struct GinCondition {
    /// Attribute number of the indexed column.
    pub column: i16,
    /// The GIN operator.
    pub operator: GinOperator,
    /// The constant operand.
    pub value: Datum,
}

/// A range of index keys: optional lower and upper bounds plus an optional
/// equality set.
///
/// `equal` models `=` and `IN`: when it is `Some`, a key must equal one of the
/// values in addition to satisfying the bounds. An empty equality set matches
/// nothing. `gin_conditions` carries the GIN operators that have no ordered
/// range representation; a GIN provider turns them into key queries and the
/// executor still rechecks the exact predicates.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyRange {
    /// Lower bound.
    pub lower: Option<KeyBound>,
    /// Upper bound.
    pub upper: Option<KeyBound>,
    /// Allowed equality values, when the condition is an equality or `IN`.
    pub equal: Option<Vec<Datum>>,
    /// GIN predicates, combined with AND with the bounds and equality set.
    pub gin_conditions: Vec<GinCondition>,
}

impl KeyRange {
    /// Returns a range with no restrictions.
    #[must_use]
    pub fn unbounded() -> Self {
        Self::default()
    }

    /// Returns a range matching exactly `value`.
    #[must_use]
    pub fn equal(value: Datum) -> Self {
        Self {
            equal: Some(vec![value]),
            ..Self::default()
        }
    }

    /// Returns a range matching any of `values`.
    #[must_use]
    pub fn in_values(values: Vec<Datum>) -> Self {
        Self {
            equal: Some(values),
            ..Self::default()
        }
    }

    /// Sets the lower bound.
    #[must_use]
    pub fn with_lower(mut self, bound: KeyBound) -> Self {
        self.lower = Some(bound);
        self
    }

    /// Sets the upper bound.
    #[must_use]
    pub fn with_upper(mut self, bound: KeyBound) -> Self {
        self.upper = Some(bound);
        self
    }

    /// Returns `true` when the range has no restriction at all.
    #[must_use]
    pub fn is_unbounded(&self) -> bool {
        self.lower.is_none() && self.upper.is_none() && self.equal.is_none()
    }

    /// Returns `true` when the range cannot match any key.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.equal.as_ref().is_some_and(Vec::is_empty)
    }

    /// Tests one key against the range.
    ///
    /// NULL keys match only a fully unbounded range (an index stores them, and
    /// `IS NULL` rechecks them).
    pub(crate) fn matches(&self, key: &Datum, registry: &Registry) -> Result<bool, ExecError> {
        if key.is_null() {
            return Ok(self.is_unbounded());
        }
        if let Some(values) = &self.equal {
            let mut found = false;
            for value in values {
                if !value.is_null() && compare_values(registry, key, value)? == Ordering::Equal {
                    found = true;
                    break;
                }
            }
            if !found {
                return Ok(false);
            }
        }
        if let Some(lower) = &self.lower {
            let ordering = compare_values(registry, key, &lower.value)?;
            if ordering == Ordering::Less || (ordering == Ordering::Equal && !lower.inclusive) {
                return Ok(false);
            }
        }
        if let Some(upper) = &self.upper {
            let ordering = compare_values(registry, key, &upper.value)?;
            if ordering == Ordering::Greater || (ordering == Ordering::Equal && !upper.inclusive) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// A set of heap tuple locations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TidBitmap {
    tids: BTreeSet<Tid>,
}

impl TidBitmap {
    /// Creates an empty bitmap.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a tuple location.
    pub fn insert(&mut self, tid: Tid) {
        self.tids.insert(tid);
    }

    /// Returns whether the bitmap contains `tid`.
    #[must_use]
    pub fn contains(&self, tid: Tid) -> bool {
        self.tids.contains(&tid)
    }

    /// Returns the number of tuple locations.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tids.len()
    }

    /// Returns `true` when the bitmap is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tids.is_empty()
    }

    /// Iterates over tuple locations in physical order.
    pub fn iter(&self) -> impl Iterator<Item = Tid> + '_ {
        self.tids.iter().copied()
    }

    /// Returns the tuple locations in physical order.
    #[must_use]
    pub fn tids(&self) -> Vec<Tid> {
        self.tids.iter().copied().collect()
    }
}

/// A source of tuple locations and covered payloads for one index.
pub trait IndexProvider {
    /// Returns the heap tuple locations whose index key matches `range` and
    /// are visible to `snapshot`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the index cannot be read.
    fn index_scan(
        &mut self,
        index_id: u32,
        range: KeyRange,
        snapshot: &Snapshot,
    ) -> Result<Vec<Tid>, ExecError>;

    /// Returns the covered payload stored for `tid`, or `None` when the index
    /// does not cover it.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the payload cannot be decoded.
    fn index_only_fetch(&mut self, tid: Tid) -> Result<Option<Batch>, ExecError>;

    /// Returns the deduplicated tuple locations matching `range`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the index cannot be read.
    fn bitmap_scan(
        &mut self,
        index_id: u32,
        range: KeyRange,
        snapshot: &Snapshot,
    ) -> Result<TidBitmap, ExecError>;
}

/// One (key, tuple location) pair stored by [`InMemoryIndex`].
#[derive(Clone, Debug)]
struct IndexEntry {
    key: Datum,
    tid: Tid,
    xmin: TransactionId,
}

/// A sorted in-memory index with duplicate keys and optional covering payloads.
#[derive(Debug)]
pub struct InMemoryIndex {
    entries: Vec<IndexEntry>,
    covering: HashMap<Tid, Vec<Datum>>,
    schema: Vec<PlanColumn>,
    registry: Rc<Registry>,
}

impl InMemoryIndex {
    /// Creates an empty index whose covering payloads have `schema`.
    #[must_use]
    pub fn new(schema: Vec<PlanColumn>) -> Self {
        Self {
            entries: Vec::new(),
            covering: HashMap::new(),
            schema,
            registry: crate::exec::shared_registry(),
        }
    }

    /// Returns the schema of covered payload batches.
    #[must_use]
    pub fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    /// Inserts a visible (key, tid) pair.
    pub fn insert(&mut self, key: Datum, tid: Tid) {
        self.insert_with_xmin(key, tid, TransactionId::INVALID);
    }

    /// Inserts a (key, tid) pair created by transaction `xmin`.
    pub fn insert_with_xmin(&mut self, key: Datum, tid: Tid, xmin: TransactionId) {
        self.entries.push(IndexEntry { key, tid, xmin });
        self.sort_entries();
    }

    /// Inserts a (key, tid) pair with a covered payload.
    pub fn insert_covering(&mut self, key: Datum, tid: Tid, payload: Vec<Datum>) {
        self.covering.insert(tid, payload);
        self.insert(key, tid);
    }

    /// Returns the number of stored entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no entry is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Keeps entries sorted by key so scans return key order.
    fn sort_entries(&mut self) {
        let registry = self.registry.clone();
        self.entries.sort_by(|left, right| {
            compare_values(&registry, &left.key, &right.key).unwrap_or(Ordering::Equal)
        });
    }
}

impl IndexProvider for InMemoryIndex {
    fn index_scan(
        &mut self,
        _index_id: u32,
        range: KeyRange,
        snapshot: &Snapshot,
    ) -> Result<Vec<Tid>, ExecError> {
        let mut tids = Vec::new();
        for entry in &self.entries {
            if snapshot.xid_in_progress(entry.xmin) {
                continue;
            }
            if range.matches(&entry.key, &self.registry)? {
                tids.push(entry.tid);
            }
        }
        Ok(tids)
    }

    fn index_only_fetch(&mut self, tid: Tid) -> Result<Option<Batch>, ExecError> {
        let Some(payload) = self.covering.get(&tid) else {
            return Ok(None);
        };
        let types: Vec<u32> = self.schema.iter().map(|column| column.type_oid).collect();
        Ok(Some(Batch::from_rows(
            std::slice::from_ref(payload),
            &types,
        )?))
    }

    fn bitmap_scan(
        &mut self,
        index_id: u32,
        range: KeyRange,
        snapshot: &Snapshot,
    ) -> Result<TidBitmap, ExecError> {
        let mut bitmap = TidBitmap::new();
        for tid in self.index_scan(index_id, range, snapshot)? {
            bitmap.insert(tid);
        }
        Ok(bitmap)
    }
}

#[cfg(test)]
mod tests {
    use super::{InMemoryIndex, IndexProvider, KeyBound, KeyRange, Tid, TidBitmap};
    use rusty_mvcc::Snapshot;
    use rusty_types::datum::Datum;

    fn snapshot() -> Snapshot {
        Snapshot::new(
            rusty_mvcc::TransactionId::INVALID,
            rusty_mvcc::TransactionId::INVALID,
            Vec::new(),
            rusty_mvcc::CommandId::INVALID,
        )
    }

    #[test]
    fn index_scan_matches_equality_and_ranges_with_duplicates() {
        let mut index = InMemoryIndex::new(Vec::new());
        for (key, tid) in [(3, 10), (1, 11), (3, 12), (5, 13)] {
            index.insert(Datum::Int4(key), Tid::new(tid));
        }
        let tids = index
            .index_scan(0, KeyRange::equal(Datum::Int4(3)), &snapshot())
            .unwrap();
        assert_eq!(tids, vec![Tid::new(10), Tid::new(12)]);

        let range = KeyRange::unbounded()
            .with_lower(KeyBound::inclusive(Datum::Int4(3)))
            .with_upper(KeyBound::exclusive(Datum::Int4(5)));
        let tids = index.index_scan(0, range, &snapshot()).unwrap();
        assert_eq!(tids, vec![Tid::new(10), Tid::new(12)]);
    }

    #[test]
    fn index_scan_skips_in_progress_xmin() {
        let mut index = InMemoryIndex::new(Vec::new());
        index.insert(Datum::Int4(1), Tid::new(1));
        index.insert_with_xmin(
            Datum::Int4(1),
            Tid::new(2),
            rusty_mvcc::TransactionId::from_u32(10),
        );
        let snapshot = Snapshot::new(
            rusty_mvcc::TransactionId::from_u32(10),
            rusty_mvcc::TransactionId::from_u32(20),
            vec![rusty_mvcc::TransactionId::from_u32(10)],
            rusty_mvcc::CommandId::INVALID,
        );
        let tids = index
            .index_scan(0, KeyRange::equal(Datum::Int4(1)), &snapshot)
            .unwrap();
        assert_eq!(tids, vec![Tid::new(1)]);
    }

    #[test]
    fn covering_payloads_and_bitmaps() {
        let mut index = InMemoryIndex::new(vec![rusty_planner::plan::PlanColumn::new(
            "v",
            rusty_types::oid::OID_TEXT,
        )]);
        index.insert_covering(
            Datum::Int4(1),
            Tid::new(4),
            vec![Datum::Text("four".into())],
        );
        let batch = index.index_only_fetch(Tid::new(4)).unwrap().unwrap();
        assert_eq!(batch.rows(), vec![vec![Datum::Text("four".into())]]);
        assert!(index.index_only_fetch(Tid::new(9)).unwrap().is_none());

        let mut bitmap = TidBitmap::new();
        bitmap.insert(Tid::new(4));
        assert!(bitmap.contains(Tid::new(4)));
        assert_eq!(bitmap.len(), 1);
        assert_eq!(
            index
                .bitmap_scan(0, KeyRange::equal(Datum::Int4(1)), &snapshot())
                .unwrap(),
            bitmap
        );
    }
}
