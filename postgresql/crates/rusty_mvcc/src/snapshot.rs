//! Snapshots and the transaction-table view used to build them.
//!
//! A [`Snapshot`] is an immutable picture of which transactions were running
//! when it was taken. It stores the `xmin`/`xmax` bounds and the sorted list of
//! in-progress ids (`xip`), following PostgreSQL's `SnapshotData`:
//!
//! * ids below `xmin` had already finished,
//! * ids at or above `xmax` had not started yet,
//! * ids in between are running exactly when they appear in `xip`.
//!
//! When a snapshot holds more than [`MAX_SUBXIDS`] ids, subtransactions are
//! compressed to their top-level parents and [`Snapshot::suboverflowed`] is
//! set. [`Snapshot::xid_in_progress`] then resolves subxids transitively
//! through the [`SubtransStore`].

use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use crate::error::MvccError;
use crate::subtrans::{SubtransStore, SubxidCache};
use crate::xid::{CommandId, TransactionId};

/// Number of subtransaction ids a snapshot keeps before compressing them to
/// their top-level parents.
pub const MAX_SUBXIDS: usize = 64;

/// Hard cap on `xip` entries when no subtransaction store is available to
/// compress them.
pub const MAX_SNAPSHOT_XIP: usize = 1_000_000;

/// Read-only view of a transaction table, used to build snapshots.
pub trait TransactionTable {
    /// The oldest transaction id that is still relevant (the `xmin` bound).
    fn snapshot_xmin(&self) -> TransactionId;
    /// The next transaction id that will be assigned (the `xmax` bound).
    fn snapshot_xmax(&self) -> TransactionId;
    /// Every in-progress transaction id, in any order.
    fn in_progress_xids(&self) -> Vec<TransactionId>;
    /// The command id of the currently running transaction.
    fn current_command_id(&self) -> CommandId;
    /// The subtransaction parent store, when one is available.
    fn subtrans(&self) -> Option<Arc<Mutex<SubtransStore>>> {
        None
    }
}

/// An immutable MVCC snapshot.
#[derive(Debug, Clone)]
pub struct Snapshot {
    xmin: TransactionId,
    xmax: TransactionId,
    xip: Vec<TransactionId>,
    curcid: CommandId,
    suboverflowed: bool,
    subtrans: Option<Arc<Mutex<SubtransStore>>>,
    subxid_cache: SubxidCache,
}

impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.xmin == other.xmin
            && self.xmax == other.xmax
            && self.xip == other.xip
            && self.curcid == other.curcid
            && self.suboverflowed == other.suboverflowed
    }
}

impl Eq for Snapshot {}

impl Snapshot {
    /// Builds a snapshot, sorting and deduplicating `xip` numerically.
    ///
    /// Entries outside `[xmin, xmax)` are kept but never consulted, matching
    /// PostgreSQL's boundary rules.
    #[must_use]
    pub fn new(
        xmin: TransactionId,
        xmax: TransactionId,
        mut xip: Vec<TransactionId>,
        curcid: CommandId,
    ) -> Self {
        xip.sort_unstable_by_key(|xid| xid.as_u32());
        xip.dedup();
        Self {
            xmin,
            xmax,
            xip,
            curcid,
            suboverflowed: false,
            subtrans: None,
            subxid_cache: SubxidCache::new(),
        }
    }

    fn assemble(
        xmin: TransactionId,
        xmax: TransactionId,
        mut xip: Vec<TransactionId>,
        curcid: CommandId,
        suboverflowed: bool,
        subtrans: Option<Arc<Mutex<SubtransStore>>>,
        subxid_cache: SubxidCache,
    ) -> Self {
        xip.sort_unstable_by_key(|xid| xid.as_u32());
        xip.dedup();
        Self {
            xmin,
            xmax,
            xip,
            curcid,
            suboverflowed,
            subtrans,
            subxid_cache,
        }
    }

    /// The lower bound: transactions older than this are finished.
    #[must_use]
    pub fn xmin(&self) -> TransactionId {
        self.xmin
    }

    /// The upper bound: transactions at or above this are not visible.
    #[must_use]
    pub fn xmax(&self) -> TransactionId {
        self.xmax
    }

    /// The sorted in-progress transaction ids.
    #[must_use]
    pub fn xip(&self) -> &[TransactionId] {
        &self.xip
    }

    /// The command id of the transaction that took the snapshot.
    #[must_use]
    pub fn curcid(&self) -> CommandId {
        self.curcid
    }

    /// Returns `true` when subtransactions were compressed to their parents.
    #[must_use]
    pub fn suboverflowed(&self) -> bool {
        self.suboverflowed
    }

    /// Returns the subtransaction store used to resolve compressed ids.
    #[must_use]
    pub fn subtrans(&self) -> Option<&Arc<Mutex<SubtransStore>>> {
        self.subtrans.as_ref()
    }

    /// Returns the snapshot's recent subxid parent cache.
    #[must_use]
    pub fn subxid_cache(&self) -> &SubxidCache {
        &self.subxid_cache
    }

    /// Returns `true` when both snapshots have identical contents and refer to
    /// the same subtransaction store, so the registry can share one entry.
    #[must_use]
    pub fn is_shared_with(&self, other: &Self) -> bool {
        self == other
            && match (&self.subtrans, &other.subtrans) {
                (None, None) => true,
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                _ => false,
            }
    }

    /// Replaces the current command id.
    pub fn set_curcid(&mut self, curcid: CommandId) {
        self.curcid = curcid;
    }

    /// Returns `true` when `xid` was still running when the snapshot was taken.
    ///
    /// Special ids are never in progress. Normal ids follow PostgreSQL's
    /// `XidInMVCCSnapshot` rule. For a suboverflowed snapshot, a subxid that is
    /// not listed directly is resolved to its top-level parent first.
    #[must_use]
    pub fn xid_in_progress(&self, xid: TransactionId) -> bool {
        if !xid.is_normal() {
            return false;
        }
        if xid.is_older_than(self.xmin) {
            return false;
        }
        if !xid.is_older_than(self.xmax) {
            return true;
        }
        if self.contains(xid) {
            return true;
        }
        if self.suboverflowed {
            return self.subxid_in_progress(xid);
        }
        false
    }

    fn subxid_in_progress(&self, xid: TransactionId) -> bool {
        let mut current = xid;
        for _ in 0..=self.subxid_cache.len() {
            if self.contains(current) {
                return true;
            }
            match self.subxid_cache.get(current) {
                Some(parent) => current = parent,
                None => {
                    if !self.subxid_cache.overflowed() {
                        return false;
                    }
                    if let Some(store) = &self.subtrans {
                        let top = crate::lock(store).top_parent(current);
                        return self.contains(top);
                    }
                    return false;
                }
            }
        }
        false
    }

    fn contains(&self, xid: TransactionId) -> bool {
        self.xip
            .binary_search_by_key(&xid.as_u32(), |entry| entry.as_u32())
            .is_ok()
    }

    /// Returns `true` when the snapshot can already see the outcome of `xid`,
    /// i.e. the transaction is not in progress according to this snapshot.
    #[must_use]
    pub fn xid_visible(&self, xid: TransactionId) -> bool {
        !self.xid_in_progress(xid)
    }

    /// Returns `true` when a command with id `cid` takes effect only after this
    /// snapshot, i.e. `cid >= curcid`.
    #[must_use]
    pub fn takes_effect_after(&self, cid: CommandId) -> bool {
        cid >= self.curcid
    }

    /// Returns the `pg_snapshot` text form `xmin:xmax:xip1,xip2,...`.
    #[must_use]
    pub fn to_pg_snapshot(&self) -> String {
        PgSnapshot::from(self).to_string()
    }

    /// Parses a `pg_snapshot` text form.
    ///
    /// The command id is reset to [`CommandId::FIRST`] because it is not part
    /// of the text format.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError`] when the text is malformed or the xip list is not
    /// strictly ascending inside `[xmin, xmax)`.
    pub fn from_pg_snapshot(text: &str) -> Result<Self, MvccError> {
        Ok(PgSnapshot::parse(text)?.to_snapshot(CommandId::FIRST))
    }
}

/// The text representation of a snapshot (`pg_snapshot`).
///
/// The format is `xmin:xmax:xip1,xip2,...`; the xip list may be empty, and its
/// entries must be strictly ascending and lie inside `[xmin, xmax)` using
/// wraparound-aware comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgSnapshot {
    xmin: TransactionId,
    xmax: TransactionId,
    xip: Vec<TransactionId>,
}

impl PgSnapshot {
    /// Validates and creates a text snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] when the bounds or xip ordering are
    /// invalid and [`MvccError::InvalidXid`] for a special xip entry.
    pub fn new(
        xmin: TransactionId,
        xmax: TransactionId,
        xip: Vec<TransactionId>,
    ) -> Result<Self, MvccError> {
        if xmax.is_older_than(xmin) {
            return Err(MvccError::Corrupt("pg_snapshot xmax precedes xmin".into()));
        }
        let mut previous: Option<TransactionId> = None;
        for &entry in &xip {
            if !entry.is_normal() {
                return Err(MvccError::InvalidXid(entry));
            }
            if entry.is_older_than(xmin) || !entry.is_older_than(xmax) {
                return Err(MvccError::Corrupt(format!(
                    "pg_snapshot xip entry {entry} is outside [xmin={xmin}, xmax={xmax})"
                )));
            }
            if let Some(prev) = previous
                && !prev.is_older_than(entry)
            {
                return Err(MvccError::Corrupt(
                    "pg_snapshot xip entries are not strictly ascending".into(),
                ));
            }
            previous = Some(entry);
        }
        Ok(Self { xmin, xmax, xip })
    }

    /// Parses the text form.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::Corrupt`] for malformed text and the validation
    /// errors of [`PgSnapshot::new`].
    pub fn parse(text: &str) -> Result<Self, MvccError> {
        let text = text.trim();
        let mut parts = text.split(':');
        let xmin = parts
            .next()
            .ok_or_else(|| MvccError::Corrupt("pg_snapshot is missing xmin".into()))?;
        let xmax = parts
            .next()
            .ok_or_else(|| MvccError::Corrupt("pg_snapshot is missing xmax".into()))?;
        let xip = parts
            .next()
            .ok_or_else(|| MvccError::Corrupt("pg_snapshot is missing the xip list".into()))?;
        if parts.next().is_some() {
            return Err(MvccError::Corrupt(
                "pg_snapshot has too many colon-separated fields".into(),
            ));
        }
        let xmin = parse_component(xmin, "xmin")?;
        let xmax = parse_component(xmax, "xmax")?;
        let xip = if xip.trim().is_empty() {
            Vec::new()
        } else {
            xip.split(',')
                .map(|entry| parse_component(entry, "xip entry"))
                .collect::<Result<Vec<_>, _>>()?
        };
        Self::new(xmin, xmax, xip)
    }

    /// Returns the lower bound.
    #[must_use]
    pub fn xmin(&self) -> TransactionId {
        self.xmin
    }

    /// Returns the upper bound.
    #[must_use]
    pub fn xmax(&self) -> TransactionId {
        self.xmax
    }

    /// Returns the in-progress ids.
    #[must_use]
    pub fn xip(&self) -> &[TransactionId] {
        &self.xip
    }

    /// Converts to a [`Snapshot`] with the given command id.
    #[must_use]
    pub fn to_snapshot(&self, curcid: CommandId) -> Snapshot {
        Snapshot::new(self.xmin, self.xmax, self.xip.clone(), curcid)
    }
}

fn parse_component(text: &str, name: &str) -> Result<TransactionId, MvccError> {
    text.trim()
        .parse::<u32>()
        .map(TransactionId::from_u32)
        .map_err(|_| MvccError::Corrupt(format!("invalid {name} in pg_snapshot")))
}

impl FromStr for PgSnapshot {
    type Err = MvccError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl fmt::Display for PgSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:", self.xmin, self.xmax)?;
        for (index, xid) in self.xip.iter().enumerate() {
            if index > 0 {
                f.write_str(",")?;
            }
            write!(f, "{xid}")?;
        }
        Ok(())
    }
}

impl From<&Snapshot> for PgSnapshot {
    fn from(snapshot: &Snapshot) -> Self {
        Self {
            xmin: snapshot.xmin,
            xmax: snapshot.xmax,
            xip: snapshot.xip.clone(),
        }
    }
}

/// Builder for [`Snapshot`]s.
///
/// # Examples
///
/// ```
/// use rusty_mvcc::{CommandId, SnapshotBuilder, TransactionId};
///
/// let mut builder = SnapshotBuilder::new()
///     .with_bounds(TransactionId::from_u32(10), TransactionId::from_u32(20))
///     .with_curcid(CommandId::from_u32(1));
/// builder.add_xip(TransactionId::from_u32(12)).unwrap();
/// let snapshot = builder.build();
/// assert!(snapshot.xid_in_progress(TransactionId::from_u32(12)));
/// ```
#[derive(Debug, Clone)]
pub struct SnapshotBuilder {
    xmin: TransactionId,
    xmax: TransactionId,
    xip: Vec<TransactionId>,
    curcid: CommandId,
    max_subxids: usize,
    suboverflowed: bool,
    subtrans: Option<Arc<Mutex<SubtransStore>>>,
    subxid_cache: SubxidCache,
}

impl SnapshotBuilder {
    /// Creates an empty builder that compresses after [`MAX_SUBXIDS`] entries.
    #[must_use]
    pub fn new() -> Self {
        Self {
            xmin: TransactionId::INVALID,
            xmax: TransactionId::FIRST_NORMAL,
            xip: Vec::new(),
            curcid: CommandId::FIRST,
            max_subxids: MAX_SUBXIDS,
            suboverflowed: false,
            subtrans: None,
            subxid_cache: SubxidCache::new(),
        }
    }

    /// Sets the `xmin` and `xmax` bounds.
    #[must_use]
    pub fn with_bounds(mut self, xmin: TransactionId, xmax: TransactionId) -> Self {
        self.xmin = xmin;
        self.xmax = xmax;
        self
    }

    /// Sets the current command id.
    #[must_use]
    pub fn with_curcid(mut self, curcid: CommandId) -> Self {
        self.curcid = curcid;
        self
    }

    /// Sets the number of in-progress ids kept before compression.
    #[must_use]
    pub fn with_max_subxids(mut self, max_subxids: usize) -> Self {
        self.max_subxids = max_subxids;
        self
    }

    /// Provides the subtransaction store used for compression and resolution.
    #[must_use]
    pub fn with_subtrans(mut self, subtrans: Arc<Mutex<SubtransStore>>) -> Self {
        self.subtrans = Some(subtrans);
        self
    }

    /// Adds one in-progress id.
    ///
    /// Once the soft limit is crossed, ids are compressed to their top-level
    /// parents if a subtransaction store is available.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::SubXidOverflow`] only when the hard cap
    /// [`MAX_SNAPSHOT_XIP`] is reached and compression is impossible.
    pub fn add_xip(&mut self, xid: TransactionId) -> Result<(), MvccError> {
        self.cache_parent(xid);
        if self.suboverflowed {
            let top = self.resolve_top(xid);
            if !self.xip.contains(&top) {
                self.xip.push(top);
            }
            return Ok(());
        }
        if self.subtrans.is_none() && self.xip.len() >= MAX_SNAPSHOT_XIP {
            return Err(MvccError::SubXidOverflow);
        }
        self.xip.push(xid);
        if self.xip.len() > self.max_subxids {
            self.compress();
        }
        Ok(())
    }

    /// Adds several in-progress ids.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::SubXidOverflow`] under the same conditions as
    /// [`SnapshotBuilder::add_xip`].
    pub fn add_xips(
        &mut self,
        xids: impl IntoIterator<Item = TransactionId>,
    ) -> Result<(), MvccError> {
        for xid in xids {
            self.add_xip(xid)?;
        }
        Ok(())
    }

    fn resolve_top(&self, xid: TransactionId) -> TransactionId {
        match &self.subtrans {
            Some(store) => crate::lock(store).top_parent(xid),
            None => xid,
        }
    }

    fn cache_parent(&mut self, xid: TransactionId) {
        if self.subxid_cache.overflowed() {
            return;
        }
        if let Some(store) = &self.subtrans
            && let Some(parent) = crate::lock(store).parent(xid)
        {
            self.subxid_cache.insert(xid, parent);
        }
    }

    fn compress(&mut self) {
        if self.subtrans.is_none() {
            return;
        }
        let mut tops: Vec<TransactionId> =
            self.xip.iter().map(|&xid| self.resolve_top(xid)).collect();
        tops.sort_unstable_by_key(|xid| xid.as_u32());
        tops.dedup();
        self.xip = tops;
        self.suboverflowed = true;
    }

    /// Builds a builder from a transaction table.
    ///
    /// # Errors
    ///
    /// Returns [`MvccError::SubXidOverflow`] only when the hard cap is reached
    /// and compression is impossible.
    pub fn from_table(table: &impl TransactionTable) -> Result<Self, MvccError> {
        let mut builder = Self::new()
            .with_bounds(table.snapshot_xmin(), table.snapshot_xmax())
            .with_curcid(table.current_command_id());
        if let Some(subtrans) = table.subtrans() {
            builder = builder.with_subtrans(subtrans);
        }
        builder.add_xips(table.in_progress_xids())?;
        Ok(builder)
    }

    /// Finishes the snapshot.
    #[must_use]
    pub fn build(self) -> Snapshot {
        Snapshot::assemble(
            self.xmin,
            self.xmax,
            self.xip,
            self.curcid,
            self.suboverflowed,
            self.subtrans,
            self.subxid_cache,
        )
    }
}

impl Default for SnapshotBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_SUBXIDS, PgSnapshot, Snapshot, SnapshotBuilder, TransactionTable};
    use crate::error::MvccError;
    use crate::subtrans::SubtransStore;
    use crate::xid::{CommandId, TransactionId};
    use std::sync::{Arc, Mutex};

    fn xid(raw: u32) -> TransactionId {
        TransactionId::from_u32(raw)
    }

    fn snapshot(xmin: u32, xmax: u32, xip: &[u32], curcid: u32) -> Snapshot {
        Snapshot::new(
            xid(xmin),
            xid(xmax),
            xip.iter().copied().map(xid).collect(),
            CommandId::from_u32(curcid),
        )
    }

    #[test]
    fn xid_below_xmin_is_not_in_progress() {
        let snap = snapshot(10, 20, &[15], 0);
        assert!(!snap.xid_in_progress(xid(9)));
        assert!(snap.xid_visible(xid(9)));
    }

    #[test]
    fn xid_at_or_above_xmax_is_in_progress() {
        let snap = snapshot(10, 20, &[], 0);
        assert!(snap.xid_in_progress(xid(20)));
        assert!(snap.xid_in_progress(xid(21)));
        assert!(snap.xid_in_progress(xid(1000)));
        assert!(!snap.xid_visible(xid(20)));
    }

    #[test]
    fn xid_in_xip_is_in_progress() {
        let snap = snapshot(10, 20, &[12, 15, 18], 0);
        assert!(snap.xid_in_progress(xid(12)));
        assert!(snap.xid_in_progress(xid(15)));
        assert!(snap.xid_in_progress(xid(18)));
    }

    #[test]
    fn xid_between_bounds_but_not_in_xip_is_not_in_progress() {
        let snap = snapshot(10, 20, &[12, 15], 0);
        assert!(!snap.xid_in_progress(xid(13)));
        assert!(!snap.xid_in_progress(xid(19)));
        assert!(snap.xid_visible(xid(13)));
    }

    #[test]
    fn special_xids_are_never_in_progress() {
        let snap = snapshot(10, 20, &[], 0);
        for special in [
            TransactionId::INVALID,
            TransactionId::BOOTSTRAP,
            TransactionId::FROZEN,
        ] {
            assert!(!snap.xid_in_progress(special));
        }
    }

    #[test]
    fn xip_boundaries_follow_postgresql_rules() {
        let snap = snapshot(10, 20, &[5, 15, 25], 0);
        assert!(!snap.xid_in_progress(xid(5)));
        assert!(snap.xid_in_progress(xid(15)));
        assert!(snap.xid_in_progress(xid(25)));
    }

    #[test]
    fn takes_effect_after_uses_curcid() {
        let snap = snapshot(10, 20, &[], 3);
        assert!(!snap.takes_effect_after(CommandId::from_u32(2)));
        assert!(snap.takes_effect_after(CommandId::from_u32(3)));
        assert!(snap.takes_effect_after(CommandId::from_u32(4)));
    }

    #[test]
    fn identical_snapshots_are_shareable() {
        let a = snapshot(10, 20, &[12], 1);
        let b = snapshot(10, 20, &[12], 1);
        let c = snapshot(10, 20, &[13], 1);
        let d = snapshot(10, 21, &[12], 1);
        assert!(a.is_shared_with(&b));
        assert!(!a.is_shared_with(&c));
        assert!(!a.is_shared_with(&d));
    }

    #[test]
    fn pg_snapshot_roundtrips() {
        let snap = snapshot(10, 20, &[12, 15], 3);
        let text = snap.to_pg_snapshot();
        assert_eq!(text, "10:20:12,15");
        let parsed = Snapshot::from_pg_snapshot(&text).unwrap();
        assert_eq!(parsed.xmin(), snap.xmin());
        assert_eq!(parsed.xmax(), snap.xmax());
        assert_eq!(parsed.xip(), snap.xip());
        assert_eq!(parsed.curcid(), CommandId::FIRST);
    }

    #[test]
    fn pg_snapshot_accepts_empty_xip() {
        let parsed = PgSnapshot::parse("10:20:").unwrap();
        assert_eq!(parsed.to_string(), "10:20:");
        assert!(parsed.xip().is_empty());
        assert_eq!(parsed.xmin(), xid(10));
        assert_eq!(parsed.xmax(), xid(20));
        assert_eq!(
            parsed.to_snapshot(CommandId::from_u32(2)).curcid(),
            CommandId::from_u32(2)
        );
    }

    #[test]
    fn pg_snapshot_rejects_descending_or_duplicate_xip() {
        for text in ["10:20:15,12", "10:20:12,12", "10:20:18,12,15"] {
            assert!(
                matches!(PgSnapshot::parse(text), Err(MvccError::Corrupt(_))),
                "{text}"
            );
        }
    }

    #[test]
    fn pg_snapshot_rejects_out_of_bounds() {
        for text in ["10:20:9", "10:20:20", "20:10:"] {
            assert!(PgSnapshot::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn pg_snapshot_rejects_malformed_text() {
        for text in [
            "",
            "10",
            "10:20",
            "a:20:",
            "10:b:",
            "10:20:1,,2",
            "10:20:1:2",
            "10:20:x",
        ] {
            assert!(PgSnapshot::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn pg_snapshot_is_wraparound_safe() {
        let xmin = TransactionId::from_u32(u32::MAX - 2);
        let xmax = TransactionId::from_u32(5);
        let xip = vec![
            TransactionId::from_u32(u32::MAX),
            TransactionId::from_u32(4),
        ];
        let parsed = PgSnapshot::new(xmin, xmax, xip).unwrap();
        assert_eq!(PgSnapshot::parse(&parsed.to_string()).unwrap(), parsed);
    }

    #[test]
    fn pg_snapshot_rejects_special_xip() {
        assert!(matches!(
            PgSnapshot::parse("10:20:2"),
            Err(MvccError::InvalidXid(_))
        ));
    }

    #[test]
    fn builder_sorts_and_deduplicates_xip() {
        let mut builder = SnapshotBuilder::new()
            .with_bounds(xid(10), xid(20))
            .with_curcid(CommandId::from_u32(1));
        for raw in [18, 12, 15, 12] {
            builder.add_xip(xid(raw)).unwrap();
        }
        let snap = builder.build();
        assert_eq!(snap.xip(), &[xid(12), xid(15), xid(18)]);
    }

    #[test]
    fn builder_keeps_xip_without_a_subtrans_store() {
        let mut builder = SnapshotBuilder::new().with_max_subxids(2);
        builder.add_xip(xid(10)).unwrap();
        builder.add_xip(xid(11)).unwrap();
        builder.add_xip(xid(12)).unwrap();
        let snap = builder.build();
        assert_eq!(snap.xip(), &[xid(10), xid(11), xid(12)]);
        assert!(!snap.suboverflowed());
    }

    #[test]
    fn builder_compresses_to_top_level_parents() {
        let store = SubtransStore::in_memory();
        for child in 10..200 {
            store.set_parent(xid(child), xid(5)).unwrap();
        }
        let store = Arc::new(Mutex::new(store));
        let mut builder = SnapshotBuilder::new()
            .with_bounds(xid(3), xid(1000))
            .with_max_subxids(4)
            .with_subtrans(Arc::clone(&store));
        for child in 10..200 {
            builder.add_xip(xid(child)).unwrap();
        }
        let snap = builder.build();
        assert!(snap.suboverflowed());
        assert_eq!(snap.xip(), &[xid(5)]);
        assert!(snap.xid_in_progress(xid(5)));
        assert!(snap.xid_in_progress(xid(50)));
        assert!(snap.xid_in_progress(xid(199)));
        assert!(!snap.xid_in_progress(xid(500)));
        assert!(snap.subxid_cache().overflowed());
    }

    #[test]
    fn snapshot_resolves_recent_subxids_from_the_cache() {
        let store = SubtransStore::in_memory();
        store.set_parent(xid(10), xid(5)).unwrap();
        store.set_parent(xid(11), xid(5)).unwrap();
        let store = Arc::new(Mutex::new(store));
        let mut builder = SnapshotBuilder::new()
            .with_bounds(xid(3), xid(100))
            .with_max_subxids(1)
            .with_subtrans(store);
        builder.add_xip(xid(10)).unwrap();
        builder.add_xip(xid(11)).unwrap();
        let snap = builder.build();
        assert!(snap.suboverflowed());
        assert_eq!(snap.xip(), &[xid(5)]);
        assert_eq!(snap.subxid_cache().get(xid(10)), Some(xid(5)));
        assert_eq!(snap.subxid_cache().get(xid(11)), Some(xid(5)));
        assert!(!snap.subxid_cache().overflowed());
        assert!(snap.xid_in_progress(xid(10)));
        assert!(snap.xid_in_progress(xid(11)));
    }

    struct FakeTable {
        xmin: TransactionId,
        xmax: TransactionId,
        in_progress: Vec<TransactionId>,
        curcid: CommandId,
    }

    impl TransactionTable for FakeTable {
        fn snapshot_xmin(&self) -> TransactionId {
            self.xmin
        }
        fn snapshot_xmax(&self) -> TransactionId {
            self.xmax
        }
        fn in_progress_xids(&self) -> Vec<TransactionId> {
            self.in_progress.clone()
        }
        fn current_command_id(&self) -> CommandId {
            self.curcid
        }
    }

    #[test]
    fn builder_from_table_copies_the_table_view() {
        let table = FakeTable {
            xmin: xid(7),
            xmax: xid(9),
            in_progress: vec![xid(8)],
            curcid: CommandId::from_u32(2),
        };
        let snap = SnapshotBuilder::from_table(&table).unwrap().build();
        assert_eq!(snap.xmin(), xid(7));
        assert_eq!(snap.xmax(), xid(9));
        assert_eq!(snap.xip(), &[xid(8)]);
        assert_eq!(snap.curcid(), CommandId::from_u32(2));
        assert!(snap.xid_in_progress(xid(8)));
    }

    #[test]
    fn builder_from_table_accepts_many_subxids() {
        let table = FakeTable {
            xmin: xid(3),
            xmax: xid(1000),
            in_progress: (3..(3 + MAX_SUBXIDS as u32 + 1)).map(xid).collect(),
            curcid: CommandId::FIRST,
        };
        let snap = SnapshotBuilder::from_table(&table).unwrap().build();
        assert_eq!(snap.xip().len(), MAX_SUBXIDS + 1);
    }
}
