//! BRIN operator-class summaries.
//!
//! These summaries are usable independently of the page format. [`MinMax`] is
//! the classic single interval, [`MinMaxMulti`] keeps several disjoint
//! intervals so clustered text does not collapse into one huge range, and
//! [`Inclusion`] keeps the same interval set for range-like keys.

use std::fmt::Debug;

/// A BRIN summary builder and query predicate.
pub trait BrinOpClass {
    /// The summary representation.
    type Summary: Clone + PartialEq + Eq + Debug;

    /// Returns the operator-class name.
    fn name(&self) -> &'static str;

    /// Builds a summary from values; `None` is a null.
    fn summarize(&self, values: &[Option<&[u8]>]) -> Self::Summary;

    /// Returns `true` when `query` may be present in `summary`.
    fn consistent(&self, summary: &Self::Summary, query: &[u8]) -> bool;
}

/// A single minimum/maximum interval plus a null count.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MinMaxSummary {
    min: Option<Vec<u8>>,
    max: Option<Vec<u8>>,
    nulls: u64,
}

impl MinMaxSummary {
    /// Returns the minimum key.
    #[must_use]
    pub fn min(&self) -> Option<&[u8]> {
        self.min.as_deref()
    }

    /// Returns the maximum key.
    #[must_use]
    pub fn max(&self) -> Option<&[u8]> {
        self.max.as_deref()
    }

    /// Returns the number of null values.
    #[must_use]
    pub fn nulls(&self) -> u64 {
        self.nulls
    }

    fn add(&mut self, value: Option<&[u8]>) {
        match value {
            Some(value) => {
                if self.min.as_deref().is_none_or(|min| value < min) {
                    self.min = Some(value.to_vec());
                }
                if self.max.as_deref().is_none_or(|max| value > max) {
                    self.max = Some(value.to_vec());
                }
            }
            None => self.nulls += 1,
        }
    }
}

/// The default single-interval BRIN opclass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MinMax;

impl BrinOpClass for MinMax {
    type Summary = MinMaxSummary;

    fn name(&self) -> &'static str {
        "minmax"
    }

    fn summarize(&self, values: &[Option<&[u8]>]) -> Self::Summary {
        let mut summary = MinMaxSummary::default();
        for value in values {
            summary.add(*value);
        }
        summary
    }

    fn consistent(&self, summary: &Self::Summary, query: &[u8]) -> bool {
        match (&summary.min, &summary.max) {
            (Some(min), Some(max)) => min.as_slice() <= query && query <= max.as_slice(),
            _ => false,
        }
    }
}

/// The range-oriented BRIN opclass.
///
/// It keeps the same bounding intervals as [`MinMax`]; callers supply the
/// already-encoded range bounds as keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Inclusion;

impl BrinOpClass for Inclusion {
    type Summary = MinMaxSummary;

    fn name(&self) -> &'static str {
        "inclusion"
    }

    fn summarize(&self, values: &[Option<&[u8]>]) -> Self::Summary {
        MinMax.summarize(values)
    }

    fn consistent(&self, summary: &Self::Summary, query: &[u8]) -> bool {
        MinMax.consistent(summary, query)
    }
}

/// Several disjoint minimum/maximum intervals plus a null count.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MinMaxMultiSummary {
    ranges: Vec<(Vec<u8>, Vec<u8>)>,
    nulls: u64,
}

impl MinMaxMultiSummary {
    /// Maximum number of intervals kept; further values merge the closest
    /// intervals.
    pub const MAX_RANGES: usize = 16;

    /// Intervals this close are coalesced into one.
    const MERGE_DISTANCE: usize = 2;

    /// Returns the disjoint intervals in ascending order.
    #[must_use]
    pub fn ranges(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.ranges
    }

    /// Returns the number of null values.
    #[must_use]
    pub fn nulls(&self) -> u64 {
        self.nulls
    }

    fn add(&mut self, value: Option<&[u8]>) {
        let Some(value) = value else {
            self.nulls += 1;
            return;
        };
        let value = value.to_vec();
        let mut lower = value.clone();
        let mut upper = value;
        self.ranges.retain(|(min, max)| {
            if *max < lower || *min > upper {
                true
            } else {
                lower = lower.clone().min(min.clone());
                upper = upper.clone().max(max.clone());
                false
            }
        });
        self.ranges.push((lower, upper));
        self.ranges.sort();
        let mut merged: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for (lower, upper) in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut()
                && distance(&last.1, &lower) <= Self::MERGE_DISTANCE
            {
                last.1 = last.1.clone().max(upper);
            } else {
                merged.push((lower, upper));
            }
        }
        self.ranges = merged;
        while self.ranges.len() > Self::MAX_RANGES {
            let mut best: Option<(usize, usize)> = None;
            for position in 0..self.ranges.len() - 1 {
                let gap = distance(&self.ranges[position].1, &self.ranges[position + 1].0);
                if best.is_none_or(|(best_gap, _)| gap < best_gap) {
                    best = Some((gap, position));
                }
            }
            if let Some((_, position)) = best {
                let right = self.ranges.remove(position + 1);
                let left = &mut self.ranges[position];
                left.1 = left.1.clone().max(right.1);
            }
        }
    }
}

fn distance(left: &[u8], right: &[u8]) -> usize {
    let shared = left.iter().zip(right).take_while(|(a, b)| a == b).count();
    left.len().saturating_sub(shared) + right.len().saturating_sub(shared)
}

/// A multi-interval BRIN opclass for text and other clustered byte keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MinMaxMulti;

impl BrinOpClass for MinMaxMulti {
    type Summary = MinMaxMultiSummary;

    fn name(&self) -> &'static str {
        "minmax-multi"
    }

    fn summarize(&self, values: &[Option<&[u8]>]) -> Self::Summary {
        let mut summary = MinMaxMultiSummary::default();
        for value in values {
            summary.add(*value);
        }
        summary
    }

    fn consistent(&self, summary: &Self::Summary, query: &[u8]) -> bool {
        summary
            .ranges
            .iter()
            .any(|(min, max)| min.as_slice() <= query && query <= max.as_slice())
    }
}
