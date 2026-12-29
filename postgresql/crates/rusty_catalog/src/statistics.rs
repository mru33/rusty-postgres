//! Planner-facing relation and column statistics produced by `ANALYZE`.
//!
//! These lightweight summaries are kept in [`crate::Catalog`] and persisted
//! alongside the engine DDL metadata. They mirror the subset of
//! `pg_statistic` the planner needs: relation cardinality, null fraction,
//! distinct count, value range and a most-common-value list with frequencies.

use std::collections::BTreeMap;

use rusty_types::Datum;

/// Maximum number of most-common values retained per column.
pub const MAX_COMMON_VALUES: usize = 10;

/// Statistics for one column of a relation.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnStatistics {
    /// Fraction of sampled rows where the column is `NULL`, in `0.0..=1.0`.
    pub null_fraction: f64,
    /// Number of distinct non-null values seen in the sample.
    pub distinct_count: f64,
    /// Smallest non-null value, rendered as text.
    pub min: Option<String>,
    /// Largest non-null value, rendered as text.
    pub max: Option<String>,
    /// Most common non-null values and their fractions of the sampled rows,
    /// ordered from most to least frequent.
    pub common_values: Vec<(String, f64)>,
    /// Explicit average stored width (`pg_stats.avg_width`) restored through
    /// `pg_restore_attribute_stats`, when supplied.
    pub avg_width: Option<i32>,
    /// Physical-to-logical ordering correlation (`pg_stats.correlation`)
    /// restored through `pg_restore_attribute_stats`, when supplied.
    pub correlation: Option<f64>,
}

impl Default for ColumnStatistics {
    fn default() -> Self {
        Self {
            null_fraction: 0.0,
            distinct_count: 0.0,
            min: None,
            max: None,
            common_values: Vec::new(),
            avg_width: None,
            correlation: None,
        }
    }
}

/// Statistics for one relation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RelationStatistics {
    /// Number of live rows in the relation when it was analyzed.
    pub row_count: u64,
    /// Per-column statistics keyed by attribute number (`pg_attribute.attnum`).
    pub columns: BTreeMap<i16, ColumnStatistics>,
}

impl RelationStatistics {
    /// Computes relation statistics from a sample of visible rows.
    ///
    /// `attnums` maps each position in a sample row to its attribute number.
    /// `row_count` is the total live row count of the relation, which may be
    /// larger than `sample.len()` when the sample was capped.
    #[must_use]
    pub fn from_sample(attnums: &[i16], sample: &[&[Datum]], row_count: u64) -> Self {
        let sample_len = sample.len();
        let mut columns = BTreeMap::new();
        for (position, attnum) in attnums.iter().enumerate() {
            let mut nulls = 0usize;
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            let mut min: Option<String> = None;
            let mut max: Option<String> = None;
            for row in sample {
                match row.get(position) {
                    Some(value) if !value.is_null() => {
                        let text = value.to_string();
                        *counts.entry(text.clone()).or_insert(0) += 1;
                        if min
                            .as_ref()
                            .is_none_or(|current| compare_values(&text, current).is_lt())
                        {
                            min = Some(text.clone());
                        }
                        if max
                            .as_ref()
                            .is_none_or(|current| compare_values(&text, current).is_gt())
                        {
                            max = Some(text);
                        }
                    }
                    _ => nulls += 1,
                }
            }
            let null_fraction = if sample_len == 0 {
                0.0
            } else {
                nulls as f64 / sample_len as f64
            };
            let distinct_count = counts.len() as f64;
            let mut common: Vec<(String, usize)> = counts.into_iter().collect();
            common.sort_by(|left, right| {
                right
                    .1
                    .cmp(&left.1)
                    .then_with(|| left.0.cmp(&right.0))
            });
            common.truncate(MAX_COMMON_VALUES);
            let common_values = common
                .into_iter()
                .map(|(value, count)| {
                    let frequency = if sample_len == 0 {
                        0.0
                    } else {
                        count as f64 / sample_len as f64
                    };
                    (value, frequency)
                })
                .collect();
            columns.insert(
                *attnum,
                ColumnStatistics {
                    null_fraction,
                    distinct_count,
                    min,
                    max,
                    common_values,
                    avg_width: None,
                    correlation: None,
                },
            );
        }
        Self {
            row_count,
            columns,
        }
    }

    /// Returns the statistics for one attribute number.
    #[must_use]
    pub fn column(&self, attnum: i16) -> Option<&ColumnStatistics> {
        self.columns.get(&attnum)
    }
}

/// Orders two rendered values, numerically when both parse as numbers and
/// lexicographically otherwise.
fn compare_values(left: &str, right: &str) -> std::cmp::Ordering {
    if let (Ok(left_number), Ok(right_number)) = (left.parse::<f64>(), right.parse::<f64>()) {
        return left_number.total_cmp(&right_number);
    }
    left.cmp(right)
}
