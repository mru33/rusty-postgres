//! Statistics, bloat estimation and index reports.
//!
//! Each access method exposes a typed statistics struct from its `stats`
//! method. [`IndexStatistics`] gives those structs a uniform bloat estimator,
//! and [`render_index_report`] formats a list of reports as a text table.

use crate::am::IndexKind;

/// B-tree statistics.
#[derive(Debug, Clone, PartialEq)]
pub struct BTreeStats {
    /// Tree level; a leaf root is level zero.
    pub level: u32,
    /// Total blocks including the metapage.
    pub pages: u64,
    /// Leaf pages.
    pub leaf_pages: u64,
    /// Internal pages.
    pub internal_pages: u64,
    /// Pages on the free list.
    pub free_pages: u64,
    /// Tuple identifiers stored in leaves.
    pub entries: u64,
    /// Mean encoded posting size in bytes.
    pub average_item_size: u64,
    /// Mean fraction of each leaf page used by items.
    pub average_leaf_density: f64,
    /// `average_leaf_density` as a percentage.
    pub fill_factor_percent: u8,
    /// Leaf posting records (one per key per page).
    pub deduplicated_keys: u64,
    /// Tuple identifiers covered by those posting records.
    pub posting_entries: u64,
}

/// Hash index statistics.
#[derive(Debug, Clone, PartialEq)]
pub struct HashStats {
    /// Live buckets.
    pub buckets: u32,
    /// Buckets with at least one entry.
    pub used_buckets: u32,
    /// Overflow pages.
    pub overflow_pages: u64,
    /// Stored entries.
    pub entries: u64,
    /// Mean entries per bucket.
    pub average_chain: f64,
    /// Mean fraction of bucket and overflow page space used.
    pub fill_factor: f64,
}

/// BRIN statistics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrinStats {
    /// Ranges tracked by the revmap.
    pub ranges: u32,
    /// Heap blocks per range.
    pub pages_per_range: u32,
    /// Summary pages.
    pub summary_pages: u64,
    /// Revmap pages.
    pub revmap_pages: u64,
    /// Values indexed, including nulls.
    pub values_indexed: u64,
}

/// GIN statistics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GinStats {
    /// Distinct keys in the entry tree.
    pub entry_keys: u64,
    /// Posting pages in the main relation.
    pub posting_pages: u64,
    /// Entries in the pending list.
    pub pending_entries: u64,
    /// Pending-list pages.
    pub pending_pages: u64,
}

/// GiST statistics.
#[derive(Debug, Clone, PartialEq)]
pub struct GistStats {
    /// Total blocks including the metapage.
    pub pages: u64,
    /// Stored entries.
    pub entries: u64,
    /// Mean number of children on an internal page.
    pub average_fanout: f64,
    /// Tree depth; a leaf root is zero.
    pub depth: u32,
}

/// SP-GiST statistics.
#[derive(Debug, Clone, PartialEq)]
pub struct SpGistStats {
    /// Total blocks including the metapage.
    pub pages: u64,
    /// Stored entries.
    pub entries: u64,
    /// Mean number of children on an inner page.
    pub average_fanout: f64,
    /// Maximum tree depth.
    pub depth: u32,
}

/// Bloom index statistics.
#[derive(Debug, Clone, PartialEq)]
pub struct BloomStats {
    /// Total blocks including the metapage.
    pub pages: u64,
    /// Data pages.
    pub data_pages: u64,
    /// Free pages.
    pub free_pages: u64,
    /// Stored signatures.
    pub entries: u64,
    /// Signature length in bits.
    pub signature_bits: u32,
    /// Number of indexed columns.
    pub columns: u32,
    /// Mean fraction of signature bits set across stored entries.
    pub average_signature_fill: f64,
}

/// Estimated live and dead space in an index.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BloatEstimate {
    /// Bytes owned by live entries.
    pub live_bytes: u64,
    /// Bytes owned by dead entries.
    pub dead_bytes: u64,
    /// Dead bytes as a percentage of live plus dead bytes.
    pub bloat_percent: f64,
    /// Total pages the estimate covers.
    pub pages: u64,
}

impl BloatEstimate {
    /// Builds an estimate from page, entry and mean-item-size figures.
    ///
    /// `dead_fraction` is clamped to `0.0..=1.0`. When no item size is known
    /// the page capacity is used as the byte total.
    #[must_use]
    pub fn new(pages: u64, entries: u64, average_item_size: u64, dead_fraction: f64) -> Self {
        let fraction = dead_fraction.clamp(0.0, 1.0);
        let item_total = entries.saturating_mul(average_item_size);
        let total = if item_total == 0 {
            pages.saturating_mul(rusty_storage::page::PAGE_SIZE as u64)
        } else {
            item_total
        };
        let dead_bytes = (total as f64 * fraction).round() as u64;
        let live_bytes = total.saturating_sub(dead_bytes);
        Self {
            live_bytes,
            dead_bytes,
            bloat_percent: fraction * 100.0,
            pages,
        }
    }
}

/// Uniform access to an access method's statistics.
pub trait IndexStatistics {
    /// Total pages covered by the statistics.
    fn pages(&self) -> u64;

    /// Entries covered by the statistics.
    fn entries(&self) -> u64;

    /// Estimates bloat for a caller-supplied dead-entry fraction.
    fn bloat(&self, dead_fraction: f64) -> BloatEstimate;
}

impl IndexStatistics for BTreeStats {
    fn pages(&self) -> u64 {
        self.pages
    }

    fn entries(&self) -> u64 {
        self.entries
    }

    fn bloat(&self, dead_fraction: f64) -> BloatEstimate {
        BloatEstimate::new(
            self.pages,
            self.entries,
            self.average_item_size,
            dead_fraction,
        )
    }
}

impl IndexStatistics for HashStats {
    fn pages(&self) -> u64 {
        u64::from(self.buckets) + self.overflow_pages + 1
    }

    fn entries(&self) -> u64 {
        self.entries
    }

    fn bloat(&self, dead_fraction: f64) -> BloatEstimate {
        BloatEstimate::new(self.pages(), self.entries, 16, dead_fraction)
    }
}

impl IndexStatistics for BrinStats {
    fn pages(&self) -> u64 {
        self.summary_pages + self.revmap_pages + 1
    }

    fn entries(&self) -> u64 {
        self.values_indexed
    }

    fn bloat(&self, dead_fraction: f64) -> BloatEstimate {
        BloatEstimate::new(self.pages(), self.values_indexed, 24, dead_fraction)
    }
}

impl IndexStatistics for GinStats {
    fn pages(&self) -> u64 {
        self.posting_pages + self.pending_pages + 1
    }

    fn entries(&self) -> u64 {
        self.pending_entries
    }

    fn bloat(&self, dead_fraction: f64) -> BloatEstimate {
        BloatEstimate::new(self.pages(), self.pending_entries, 8, dead_fraction)
    }
}

impl IndexStatistics for GistStats {
    fn pages(&self) -> u64 {
        self.pages
    }

    fn entries(&self) -> u64 {
        self.entries
    }

    fn bloat(&self, dead_fraction: f64) -> BloatEstimate {
        BloatEstimate::new(self.pages, self.entries, 0, dead_fraction)
    }
}

impl IndexStatistics for SpGistStats {
    fn pages(&self) -> u64 {
        self.pages
    }

    fn entries(&self) -> u64 {
        self.entries
    }

    fn bloat(&self, dead_fraction: f64) -> BloatEstimate {
        BloatEstimate::new(self.pages, self.entries, 0, dead_fraction)
    }
}

impl IndexStatistics for BloomStats {
    fn pages(&self) -> u64 {
        self.pages
    }

    fn entries(&self) -> u64 {
        self.entries
    }

    fn bloat(&self, dead_fraction: f64) -> BloatEstimate {
        BloatEstimate::new(
            self.pages,
            self.entries,
            u64::from(self.signature_bits).div_ceil(8) + 8,
            dead_fraction,
        )
    }
}

/// One row of an index report.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexReport {
    /// Index name.
    pub name: String,
    /// Access method.
    pub kind: IndexKind,
    /// Total pages.
    pub pages: u64,
    /// Stored entries.
    pub entries: u64,
    /// Estimated bloat.
    pub bloat: BloatEstimate,
}

impl IndexReport {
    /// Builds a report row from a statistics value.
    pub fn from_stats<S: IndexStatistics>(
        name: impl Into<String>,
        kind: IndexKind,
        stats: &S,
        dead_fraction: f64,
    ) -> Self {
        Self {
            name: name.into(),
            kind,
            pages: stats.pages(),
            entries: stats.entries(),
            bloat: stats.bloat(dead_fraction),
        }
    }
}

/// Renders reports as a fixed-width text table.
#[must_use]
pub fn render_index_report(reports: &[IndexReport]) -> String {
    let headers = [
        "name",
        "kind",
        "pages",
        "entries",
        "live_bytes",
        "dead_bytes",
        "bloat%",
    ];
    let mut rows: Vec<[String; 7]> = Vec::with_capacity(reports.len());
    for report in reports {
        rows.push([
            report.name.clone(),
            report.kind.as_str().to_string(),
            report.pages.to_string(),
            report.entries.to_string(),
            report.bloat.live_bytes.to_string(),
            report.bloat.dead_bytes.to_string(),
            format!("{:.1}", report.bloat.bloat_percent),
        ]);
    }
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let mut output = String::new();
    for (position, header) in headers.iter().enumerate() {
        if position > 0 {
            output.push_str("  ");
        }
        output.push_str(&format!("{header:<width$}", width = widths[position]));
    }
    output.push('\n');
    for (position, width) in widths.iter().enumerate() {
        if position > 0 {
            output.push_str("  ");
        }
        output.push_str(&"-".repeat(*width));
    }
    output.push('\n');
    for row in rows {
        for (position, cell) in row.iter().enumerate() {
            if position > 0 {
                output.push_str("  ");
            }
            output.push_str(&format!("{cell:<width$}", width = widths[position]));
        }
        output.push('\n');
    }
    output
}
