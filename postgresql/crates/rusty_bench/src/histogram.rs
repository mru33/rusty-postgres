//! A bounded latency histogram.
//!
//! Values are counted into a fixed set of buckets, so memory use is bounded
//! no matter how many samples are recorded. Percentiles are reported as the
//! upper bound of the bucket that contains the requested rank; the final
//! overflow bucket reports the observed maximum.

use crate::BenchError;

/// Builds the default bucket bounds, in microseconds.
///
/// Values up to one millisecond are exact (one bucket per microsecond), then
/// the buckets grow geometrically up to ten seconds. This keeps the histogram
/// small while staying precise for fast transactions.
pub fn default_bounds() -> Vec<u64> {
    let mut bounds: Vec<u64> = (1..=1000).collect();
    let mut value = 1000u64;
    while value < 10_000_000 {
        let step = (value / 20).max(1);
        value = value.saturating_add(step);
        bounds.push(value);
    }
    bounds
}

/// A fixed-bucket histogram of `u64` samples (latencies in microseconds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Histogram {
    bounds: Vec<u64>,
    counts: Vec<u64>,
    total: u64,
    min: u64,
    max: u64,
    sum: u128,
}

impl Histogram {
    /// Creates a histogram whose bucket `i` (for `i < bounds.len()`) covers
    /// values up to and including `bounds[i]`. Values above the last bound go
    /// into one overflow bucket.
    ///
    /// Bounds must be non-empty and strictly increasing.
    pub fn new(bounds: Vec<u64>) -> Result<Self, BenchError> {
        if bounds.is_empty() {
            return Err(BenchError::Config(
                "histogram bounds must not be empty".to_owned(),
            ));
        }
        if bounds.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(BenchError::Config(
                "histogram bounds must be strictly increasing".to_owned(),
            ));
        }
        let counts = vec![0; bounds.len() + 1];
        Ok(Self {
            bounds,
            counts,
            total: 0,
            min: u64::MAX,
            max: 0,
            sum: 0,
        })
    }

    /// Creates a histogram with [`default_bounds`].
    pub fn with_default_bounds() -> Self {
        Self::new(default_bounds()).expect("default bounds are valid")
    }

    /// The bucket upper bounds.
    pub fn bounds(&self) -> &[u64] {
        &self.bounds
    }

    /// Records one sample.
    pub fn record(&mut self, value: u64) {
        let bucket = self.bounds.partition_point(|&bound| bound < value);
        self.counts[bucket] += 1;
        self.total += 1;
        self.sum += u128::from(value);
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }

    /// The number of samples recorded.
    pub fn count(&self) -> u64 {
        self.total
    }

    /// The smallest sample, if any.
    pub fn min(&self) -> Option<u64> {
        (self.total > 0).then_some(self.min)
    }

    /// The largest sample, if any.
    pub fn max(&self) -> Option<u64> {
        (self.total > 0).then_some(self.max)
    }

    /// The arithmetic mean, if any samples were recorded.
    pub fn mean(&self) -> Option<f64> {
        (self.total > 0).then(|| self.sum as f64 / self.total as f64)
    }

    /// The sum of all samples.
    pub fn sum(&self) -> u128 {
        self.sum
    }

    /// The nearest-rank percentile `p` (clamped to `0..=100`).
    ///
    /// Returns `None` for an empty histogram. Results are bounded by the
    /// bucket resolution described in [`Self::new`].
    pub fn percentile(&self, p: f64) -> Option<u64> {
        if self.total == 0 {
            return None;
        }
        let p = p.clamp(0.0, 100.0);
        if p <= 0.0 {
            return Some(self.min);
        }
        if p >= 100.0 {
            return Some(self.max);
        }
        let rank = ((p / 100.0) * self.total as f64).ceil() as u64;
        let rank = rank.clamp(1, self.total);

        let mut cumulative = 0u64;
        for (index, &count) in self.counts.iter().enumerate() {
            cumulative += count;
            if cumulative >= rank {
                return Some(if index < self.bounds.len() {
                    self.bounds[index]
                } else {
                    self.max
                });
            }
        }
        Some(self.max)
    }

    /// Merges another histogram with identical bounds into this one.
    pub fn merge(&mut self, other: &Self) -> Result<(), BenchError> {
        if self.bounds != other.bounds {
            return Err(BenchError::Config(
                "cannot merge histograms with different bounds".to_owned(),
            ));
        }
        for (left, right) in self.counts.iter_mut().zip(&other.counts) {
            *left += right;
        }
        self.total += other.total;
        self.sum += other.sum;
        if other.total > 0 {
            self.min = self.min.min(other.min);
            self.max = self.max.max(other.max);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_has_no_summary() {
        let histogram = Histogram::with_default_bounds();
        assert_eq!(histogram.count(), 0);
        assert_eq!(histogram.min(), None);
        assert_eq!(histogram.max(), None);
        assert_eq!(histogram.mean(), None);
        assert_eq!(histogram.percentile(50.0), None);
        assert_eq!(histogram.percentile(100.0), None);
    }

    #[test]
    fn single_value_is_exact() {
        let mut histogram = Histogram::with_default_bounds();
        histogram.record(42);
        assert_eq!(histogram.count(), 1);
        assert_eq!(histogram.min(), Some(42));
        assert_eq!(histogram.max(), Some(42));
        assert_eq!(histogram.mean(), Some(42.0));
        for p in [0.0, 50.0, 95.0, 99.0, 99.9, 100.0] {
            assert_eq!(histogram.percentile(p), Some(42), "p={p}");
        }
    }

    #[test]
    fn known_distribution_percentiles() {
        let mut histogram = Histogram::with_default_bounds();
        for value in 1..=100 {
            histogram.record(value);
        }
        assert_eq!(histogram.percentile(0.0), Some(1));
        assert_eq!(histogram.percentile(50.0), Some(50));
        assert_eq!(histogram.percentile(90.0), Some(90));
        assert_eq!(histogram.percentile(95.0), Some(95));
        assert_eq!(histogram.percentile(99.0), Some(99));
        assert_eq!(histogram.percentile(99.9), Some(100));
        assert_eq!(histogram.percentile(100.0), Some(100));
        assert_eq!(histogram.mean(), Some(50.5));
        assert_eq!(histogram.sum(), (1..=100u128).sum());
    }

    #[test]
    fn percentile_is_monotonic() {
        let mut histogram = Histogram::new(vec![10, 20, 30, 40]).unwrap();
        for value in [3, 7, 15, 19, 25, 33, 100] {
            histogram.record(value);
        }
        let mut previous = 0;
        for p in [0, 10, 25, 50, 75, 90, 99, 100] {
            let value = histogram.percentile(f64::from(p)).unwrap();
            assert!(value >= previous, "p={p} value={value} previous={previous}");
            previous = value;
        }
    }

    #[test]
    fn bounds_route_values_into_buckets() {
        let mut histogram = Histogram::new(vec![10, 20]).unwrap();
        histogram.record(5);
        histogram.record(10);
        histogram.record(11);
        histogram.record(20);
        histogram.record(21);

        assert_eq!(histogram.counts, vec![2, 2, 1]);
        assert_eq!(histogram.percentile(20.0), Some(10));
        assert_eq!(histogram.percentile(60.0), Some(20));
        assert_eq!(histogram.percentile(100.0), Some(21));
    }

    #[test]
    fn overflow_bucket_reports_max() {
        let mut histogram = Histogram::new(vec![10]).unwrap();
        histogram.record(1_000);
        assert_eq!(histogram.counts, vec![0, 1]);
        assert_eq!(histogram.percentile(50.0), Some(1_000));
        assert_eq!(histogram.percentile(100.0), Some(1_000));
    }

    #[test]
    fn rejects_invalid_bounds() {
        assert!(matches!(
            Histogram::new(Vec::new()),
            Err(BenchError::Config(_))
        ));
        assert!(matches!(
            Histogram::new(vec![10, 10]),
            Err(BenchError::Config(_))
        ));
        assert!(matches!(
            Histogram::new(vec![20, 10]),
            Err(BenchError::Config(_))
        ));
    }

    #[test]
    fn merge_sums_counts() {
        let mut left = Histogram::new(vec![10, 20]).unwrap();
        let mut right = Histogram::new(vec![10, 20]).unwrap();
        left.record(5);
        right.record(15);
        right.record(25);
        left.merge(&right).unwrap();

        assert_eq!(left.count(), 3);
        assert_eq!(left.min(), Some(5));
        assert_eq!(left.max(), Some(25));
        assert_eq!(left.sum(), 45);
    }

    #[test]
    fn merge_rejects_different_bounds() {
        let mut left = Histogram::new(vec![10]).unwrap();
        let right = Histogram::new(vec![10, 20]).unwrap();
        assert!(matches!(left.merge(&right), Err(BenchError::Config(_))));
    }

    #[test]
    fn default_bounds_are_strictly_increasing_and_exact_at_low_values() {
        let bounds = default_bounds();
        assert!(bounds.len() > 1000);
        assert!(bounds.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(bounds[0], 1);
        assert!(bounds.contains(&1_000));
        assert!(*bounds.last().unwrap() >= 10_000_000);
    }
}
