//! Space accounting and maintenance timestamps for a relation.
//!
//! [`estimate_bloat`] walks a heap relation and reports how many bytes belong
//! to live tuples, dead tuples and free space, in the style of PostgreSQL's
//! `pgstattuple`. [`VacuumRecord`] keeps the `last_vacuum` /
//! `last_autovacuum` style timestamps a catalog row would expose.

use std::path::Path;
use std::time::SystemTime;

use rusty_heap::PageStore;
use rusty_mvcc::{Clog, Snapshot, TransactionId};
use rusty_storage::{LP_NORMAL, LP_UNUSED, PAGE_SIZE};

use crate::error::VacuumError;
use crate::liveness::{tuple_dead, xmin_status};

/// Byte and tuple counts of one relation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BloatStats {
    /// Heap blocks in the relation.
    pub relation_blocks: u32,
    /// Total size of the relation in bytes.
    pub total_bytes: u64,
    /// Tuples no snapshot can see any more.
    pub dead_tuples: u64,
    /// Tuples still visible to some snapshot.
    pub live_tuples: u64,
    /// Payload bytes of dead tuples.
    pub dead_bytes: u64,
    /// Payload bytes of live tuples.
    pub live_bytes: u64,
    /// Free bytes inside pages.
    pub free_bytes: u64,
}

impl BloatStats {
    /// Fraction of the relation occupied by dead tuple payloads, in percent.
    #[must_use]
    pub fn dead_tuple_percent(&self) -> f64 {
        percent(self.dead_bytes, self.total_bytes)
    }

    /// Fraction of the relation occupied by live tuple payloads, in percent.
    #[must_use]
    pub fn live_tuple_percent(&self) -> f64 {
        percent(self.live_bytes, self.total_bytes)
    }

    /// Fraction of the relation that is free space, in percent.
    #[must_use]
    pub fn free_percent(&self) -> f64 {
        percent(self.free_bytes, self.total_bytes)
    }

    /// Fraction of the relation that is reclaimable (dead payload plus free
    /// space), in percent.
    #[must_use]
    pub fn bloat_percent(&self) -> f64 {
        percent(
            self.dead_bytes.saturating_add(self.free_bytes),
            self.total_bytes,
        )
    }

    /// Dead tuples as a fraction of every tuple seen.
    #[must_use]
    pub fn dead_tuple_ratio(&self) -> f64 {
        let total = self.live_tuples.saturating_add(self.dead_tuples);
        if total == 0 {
            0.0
        } else {
            self.dead_tuples as f64 / total as f64
        }
    }
}

fn percent(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 / total as f64 * 100.0
    }
}

/// Estimates live, dead and free space in the heap relation at `path`.
///
/// `oldest_xmin` is the horizon used to decide whether a deleted tuple is
/// really dead; pass the oldest xmin of any live snapshot.
///
/// # Errors
///
/// Returns [`VacuumError`] when the relation cannot be read or a page or tuple
/// is corrupt.
pub fn estimate_bloat(
    path: impl AsRef<Path>,
    snapshot: &Snapshot,
    clog: &Clog,
    current_xid: TransactionId,
    oldest_xmin: TransactionId,
) -> Result<BloatStats, VacuumError> {
    let store = PageStore::open(path)?;
    let blocks = u32::try_from(store.nblocks()?)
        .map_err(|_| VacuumError::Config("relation has more than u32::MAX blocks".into()))?;
    let mut stats = BloatStats {
        relation_blocks: blocks,
        total_bytes: u64::from(blocks) * u64::try_from(PAGE_SIZE).unwrap_or(u64::MAX),
        ..BloatStats::default()
    };
    for block in 0..blocks {
        let page = store.read(block)?;
        page.validate()?;
        stats.free_bytes += page.free_space() as u64;
        for index in 0..page.item_count() {
            let id = page.item_id(index)?;
            match id.flags() {
                LP_UNUSED => continue,
                LP_NORMAL => {
                    let header = rusty_heap::tuple::decode_header(page.get_item(index)?)?;
                    let status = xmin_status(&header, clog);
                    if tuple_dead(&header, status, clog, snapshot, current_xid, oldest_xmin) {
                        stats.dead_tuples += 1;
                        stats.dead_bytes += u64::from(id.length());
                    } else {
                        stats.live_tuples += 1;
                        stats.live_bytes += u64::from(id.length());
                    }
                }
                _ => {
                    // Dead line pointers and redirect stubs carry no live
                    // payload; a redirect's target is counted at its own slot.
                    stats.dead_bytes += u64::from(id.length());
                }
            }
        }
    }
    Ok(stats)
}

/// Maintenance timestamps of one relation, as a catalog row would keep them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VacuumRecord {
    /// End of the last manual vacuum.
    pub last_vacuum: Option<SystemTime>,
    /// End of the last autovacuum run.
    pub last_autovacuum: Option<SystemTime>,
    /// End of the last manual analyze.
    pub last_analyze: Option<SystemTime>,
    /// End of the last autoanalyze.
    pub last_autoanalyze: Option<SystemTime>,
}

impl VacuumRecord {
    /// Creates an empty record.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the end of a manual vacuum.
    pub fn record_vacuum(&mut self, at: SystemTime) {
        self.last_vacuum = Some(at);
    }

    /// Records the end of an autovacuum run.
    pub fn record_autovacuum(&mut self, at: SystemTime) {
        self.last_autovacuum = Some(at);
    }

    /// Records the end of a manual analyze.
    pub fn record_analyze(&mut self, at: SystemTime) {
        self.last_analyze = Some(at);
    }

    /// Records the end of an autoanalyze.
    pub fn record_autoanalyze(&mut self, at: SystemTime) {
        self.last_autoanalyze = Some(at);
    }

    /// Returns the most recent maintenance timestamp of any kind.
    #[must_use]
    pub fn last_maintenance(&self) -> Option<SystemTime> {
        [
            self.last_vacuum,
            self.last_autovacuum,
            self.last_analyze,
            self.last_autoanalyze,
        ]
        .into_iter()
        .flatten()
        .max()
    }

    /// Returns the most recent vacuum timestamp, manual or automatic.
    #[must_use]
    pub fn last_vacuum_any(&self) -> Option<SystemTime> {
        [self.last_vacuum, self.last_autovacuum]
            .into_iter()
            .flatten()
            .max()
    }
}

#[cfg(test)]
mod tests {
    use super::{BloatStats, VacuumRecord};
    use std::time::{Duration, SystemTime};

    #[test]
    fn percentages_are_zero_for_an_empty_relation() {
        let stats = BloatStats::default();
        assert_eq!(stats.dead_tuple_percent(), 0.0);
        assert_eq!(stats.live_tuple_percent(), 0.0);
        assert_eq!(stats.free_percent(), 0.0);
        assert_eq!(stats.bloat_percent(), 0.0);
        assert_eq!(stats.dead_tuple_ratio(), 0.0);
    }

    #[test]
    fn percentages_split_the_relation() {
        let stats = BloatStats {
            relation_blocks: 1,
            total_bytes: 1000,
            live_tuples: 3,
            dead_tuples: 1,
            live_bytes: 400,
            dead_bytes: 100,
            free_bytes: 500,
        };
        assert_eq!(stats.dead_tuple_percent(), 10.0);
        assert_eq!(stats.live_tuple_percent(), 40.0);
        assert_eq!(stats.free_percent(), 50.0);
        assert_eq!(stats.bloat_percent(), 60.0);
        assert_eq!(stats.dead_tuple_ratio(), 0.25);
    }

    #[test]
    fn record_keeps_the_latest_timestamp() {
        let base = SystemTime::UNIX_EPOCH;
        let later = base + Duration::from_secs(60);
        let mut record = VacuumRecord::new();
        assert_eq!(record.last_maintenance(), None);
        record.record_vacuum(base);
        record.record_autovacuum(later);
        record.record_analyze(base + Duration::from_secs(30));
        assert_eq!(record.last_vacuum, Some(base));
        assert_eq!(record.last_autovacuum, Some(later));
        assert_eq!(record.last_maintenance(), Some(later));
        assert_eq!(record.last_vacuum_any(), Some(later));
    }
}
