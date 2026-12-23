//! PostgreSQL-style `VERBOSE` output for vacuum.
//!
//! [`VerboseReport`] collects the `INFO:` and `DETAIL:` lines a `VACUUM
//! VERBOSE` command prints. The methods append lines in call order, so a
//! caller that follows PostgreSQL's order reproduces its format exactly.

use rusty_mvcc::TransactionId;

use crate::stats::VacuumStats;

/// Collected verbose output of one vacuum run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerboseReport {
    lines: Vec<String>,
    relation: String,
}

impl VerboseReport {
    /// Starts a report for `relation`, which should be schema-qualified.
    #[must_use]
    pub fn new(relation: impl Into<String>) -> Self {
        let relation = relation.into();
        let lines = vec![format!("INFO: vacuuming \"{relation}\"")];
        Self { lines, relation }
    }

    /// Returns the relation name the report was built for.
    #[must_use]
    pub fn relation(&self) -> &str {
        &self.relation
    }

    /// Appends the heap scan summary.
    pub fn record_heap_scan(&mut self, removable: u64, nonremovable: u64, pages: u32) {
        self.lines.push(format!(
            "INFO: \"{}\": found {removable} removable, {nonremovable} nonremovable row versions in {pages} pages",
            self.short_name()
        ));
    }

    /// Appends the `DETAIL` line about dead versions that are still protected.
    pub fn record_nonremovable(&mut self, nonremovable: u64) {
        if nonremovable == 0 {
            return;
        }
        self.lines.push(format!(
            "DETAIL: {nonremovable} dead row versions cannot be removed yet."
        ));
    }

    /// Appends the oldest-xmin line.
    pub fn record_oldest_xmin(&mut self, oldest_xmin: TransactionId) {
        self.lines
            .push(format!("INFO: oldest xmin: {}", oldest_xmin.as_u32()));
    }

    /// Appends one index summary line.
    pub fn record_index(&mut self, name: &str, row_versions: u64, pages: u32) {
        self.lines.push(format!(
            "INFO: index \"{name}\" now contains {row_versions} row versions in {pages} pages"
        ));
    }

    /// Appends the newly usable page count.
    pub fn record_pages_newly_usable(&mut self, pages: u32) {
        self.lines
            .push(format!("INFO: {pages} pages are newly usable"));
    }

    /// Appends the truncation line.
    pub fn record_truncate(&mut self, from: u32, to: u32) {
        self.lines.push(format!(
            "INFO: \"{}\": truncated {from} to {to} pages",
            self.short_name()
        ));
    }

    /// Appends the driver counters as a heap summary.
    pub fn record_stats(&mut self, stats: &VacuumStats, nonremovable: u64, pages: u32) {
        self.record_heap_scan(stats.tuples_removed, nonremovable, pages);
        self.record_nonremovable(nonremovable);
    }

    /// Appends a free-form line.
    pub fn push(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }

    /// Returns every line in order.
    #[must_use]
    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// Renders the report as newline-separated text.
    #[must_use]
    pub fn render(&self) -> String {
        self.lines.join("\n")
    }

    fn short_name(&self) -> &str {
        self.relation.rsplit('.').next().unwrap_or(&self.relation)
    }
}

#[cfg(test)]
mod tests {
    use super::VerboseReport;
    use rusty_mvcc::TransactionId;

    #[test]
    fn golden_verbose_output() {
        let mut report = VerboseReport::new("public.t");
        report.record_heap_scan(3, 2, 4);
        report.record_nonremovable(2);
        report.record_oldest_xmin(TransactionId::from_u32(100));
        report.record_index("t_pkey", 10, 2);
        report.record_pages_newly_usable(5);
        report.record_truncate(4, 2);
        assert_eq!(
            report.render(),
            "\
INFO: vacuuming \"public.t\"
INFO: \"t\": found 3 removable, 2 nonremovable row versions in 4 pages
DETAIL: 2 dead row versions cannot be removed yet.
INFO: oldest xmin: 100
INFO: index \"t_pkey\" now contains 10 row versions in 2 pages
INFO: 5 pages are newly usable
INFO: \"t\": truncated 4 to 2 pages"
        );
        assert_eq!(report.lines().len(), 7);
        assert_eq!(report.relation(), "public.t");
        assert_eq!(report.short_name(), "t");
    }

    #[test]
    fn zero_nonremovable_is_not_reported() {
        let mut report = VerboseReport::new("t");
        report.record_nonremovable(0);
        assert_eq!(report.lines().len(), 1);
        report.push("INFO: custom");
        assert_eq!(report.lines().last().unwrap(), "INFO: custom");
    }
}
