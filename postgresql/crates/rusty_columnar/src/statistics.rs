//! Planner statistics: null fractions, distinct counts, MCVs and equi-depth
//! histograms.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use rusty_types::Datum;

use crate::column::Reader;
use crate::error::TableError;
use crate::predicate::Key;
use crate::varint::write_u64;

/// Maximum number of distinct values tracked exactly per column.
pub const DISTINCT_CAP: usize = 4096;
/// Maximum number of most-common values kept per column.
pub const MCV_LIMIT: usize = 10;
/// Target number of equi-depth histogram buckets.
pub const HISTOGRAM_BUCKETS: usize = 10;

/// Statistics for a whole table.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TableStatistics {
    /// Rows described by these statistics.
    pub row_count: u64,
    /// Per-column statistics.
    pub columns: Vec<ColumnStatistics>,
}

/// Statistics for one column.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnStatistics {
    /// Column index.
    pub column: usize,
    /// Fraction of values that are null, in `[0, 1]`.
    pub null_fraction: f64,
    /// Average byte length of non-null text, JSON or JSONB values.
    pub average_length: f64,
    /// Number of distinct non-null values (exact up to [`DISTINCT_CAP`]).
    pub distinct_count: u64,
    /// Whether `distinct_count` is exact rather than capped.
    pub distinct_is_exact: bool,
    /// Most common values, highest frequency first.
    pub mcv: Vec<McvEntry>,
    /// Smallest non-null value, rendered as text.
    pub min: Option<String>,
    /// Largest non-null value, rendered as text.
    pub max: Option<String>,
    /// Equi-depth histogram over non-null values.
    pub histogram: Vec<HistogramBucket>,
}

/// One most-common-value entry.
#[derive(Debug, Clone, PartialEq)]
pub struct McvEntry {
    /// Value rendered as text.
    pub value: String,
    /// Number of occurrences.
    pub frequency: u64,
}

/// One equi-depth histogram bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct HistogramBucket {
    /// Largest value in the bucket, rendered as text.
    pub upper_bound: String,
    /// Number of values in the bucket.
    pub count: u64,
}

fn compare_text(left: &(Key, String), right: &(Key, String)) -> Ordering {
    match left.0.compare(&right.0) {
        Ok(Some(ordering)) => ordering,
        _ => left.1.cmp(&right.1),
    }
}

impl ColumnStatistics {
    /// Computes statistics for one column from its values.
    #[must_use]
    pub fn from_values(column: usize, values: &[Datum]) -> Self {
        let total = values.len();
        let null_count = values.iter().filter(|value| value.is_null()).count();
        let null_fraction = if total == 0 {
            0.0
        } else {
            null_count as f64 / total as f64
        };

        let mut counts: BTreeMap<String, u64> = BTreeMap::new();
        let mut distinct_is_exact = true;
        let mut min: Option<(Key, String)> = None;
        let mut max: Option<(Key, String)> = None;
        let mut ordered: Vec<(Key, String)> = Vec::new();
        let mut text_bytes = 0u64;
        let mut text_count = 0u64;
        for value in values {
            if value.is_null() {
                continue;
            }
            if let Datum::Text(text) | Datum::Json(text) | Datum::Jsonb(text) = value {
                text_bytes += text.len() as u64;
                text_count += 1;
            }
            let text = value.to_string();
            if let Some(count) = counts.get_mut(&text) {
                *count += 1;
            } else if counts.len() < DISTINCT_CAP {
                counts.insert(text.clone(), 1);
            } else {
                distinct_is_exact = false;
            }
            if let Some(key) = Key::of_datum(value) {
                match &min {
                    None => min = Some((key.clone(), text.clone())),
                    Some((bound, _)) => {
                        if matches!(key.compare(bound), Ok(Some(Ordering::Less))) {
                            min = Some((key.clone(), text.clone()));
                        }
                    }
                }
                match &max {
                    None => max = Some((key.clone(), text.clone())),
                    Some((bound, _)) => {
                        if matches!(key.compare(bound), Ok(Some(Ordering::Greater))) {
                            max = Some((key.clone(), text.clone()));
                        }
                    }
                }
                ordered.push((key, text));
            }
        }
        ordered.sort_by(compare_text);
        let mut histogram = Vec::new();
        if !ordered.is_empty() {
            let buckets = HISTOGRAM_BUCKETS.min(ordered.len()).max(1);
            let mut start = 0;
            for bucket in 0..buckets {
                let end = (bucket + 1) * ordered.len() / buckets;
                if end > start {
                    histogram.push(HistogramBucket {
                        upper_bound: ordered[end - 1].1.clone(),
                        count: (end - start) as u64,
                    });
                    start = end;
                }
            }
        }

        let distinct_count = counts.len() as u64;
        let mut mcv: Vec<McvEntry> = counts
            .into_iter()
            .map(|(value, frequency)| McvEntry { value, frequency })
            .collect();
        mcv.sort_by(|left, right| {
            right
                .frequency
                .cmp(&left.frequency)
                .then_with(|| left.value.cmp(&right.value))
        });
        mcv.truncate(MCV_LIMIT);

        Self {
            column,
            null_fraction,
            average_length: if text_count > 0 {
                text_bytes as f64 / text_count as f64
            } else {
                0.0
            },
            distinct_count,
            distinct_is_exact,
            mcv,
            min: min.map(|(_, text)| text),
            max: max.map(|(_, text)| text),
            histogram,
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        write_u64(out, self.column as u64);
        out.extend_from_slice(&self.null_fraction.to_bits().to_le_bytes());
        out.extend_from_slice(&self.average_length.to_bits().to_le_bytes());
        write_u64(out, self.distinct_count);
        out.push(u8::from(self.distinct_is_exact));
        write_u64(out, self.mcv.len() as u64);
        for entry in &self.mcv {
            encode_text(out, &entry.value);
            write_u64(out, entry.frequency);
        }
        encode_optional_text(out, self.min.as_deref());
        encode_optional_text(out, self.max.as_deref());
        write_u64(out, self.histogram.len() as u64);
        for bucket in &self.histogram {
            encode_text(out, &bucket.upper_bound);
            write_u64(out, bucket.count);
        }
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, TableError> {
        let column = reader.varint_usize()?;
        let null_fraction = f64::from_bits(reader.u64()?);
        if !null_fraction.is_finite() || !(0.0..=1.0).contains(&null_fraction) {
            return Err(TableError::corrupt("invalid null fraction"));
        }
        let average_length = f64::from_bits(reader.u64()?);
        if !average_length.is_finite() || average_length < 0.0 {
            return Err(TableError::corrupt("invalid average length"));
        }
        let distinct_count = reader.varint()?;
        let distinct_is_exact = match reader.u8()? {
            0 => false,
            1 => true,
            _ => return Err(TableError::corrupt("invalid distinct flag")),
        };
        let mcv_len = reader.varint_usize()?;
        if mcv_len > 1024 {
            return Err(TableError::corrupt("MCV list is too long"));
        }
        let mut mcv = Vec::with_capacity(mcv_len);
        for _ in 0..mcv_len {
            mcv.push(McvEntry {
                value: decode_text(reader)?,
                frequency: reader.varint()?,
            });
        }
        let min = decode_optional_text(reader)?;
        let max = decode_optional_text(reader)?;
        let histogram_len = reader.varint_usize()?;
        if histogram_len > 1024 {
            return Err(TableError::corrupt("histogram is too long"));
        }
        let mut histogram = Vec::with_capacity(histogram_len);
        for _ in 0..histogram_len {
            histogram.push(HistogramBucket {
                upper_bound: decode_text(reader)?,
                count: reader.varint()?,
            });
        }
        Ok(Self {
            column,
            null_fraction,
            average_length,
            distinct_count,
            distinct_is_exact,
            mcv,
            min,
            max,
            histogram,
        })
    }
}

fn encode_text(out: &mut Vec<u8>, text: &str) {
    write_u64(out, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

fn encode_optional_text(out: &mut Vec<u8>, text: Option<&str>) {
    match text {
        Some(text) => {
            out.push(1);
            encode_text(out, text);
        }
        None => out.push(0),
    }
}

fn decode_text(reader: &mut Reader<'_>) -> Result<String, TableError> {
    let len = reader.varint_usize()?;
    if len > crate::MAX_BYTES {
        return Err(TableError::corrupt("statistics text is too long"));
    }
    let bytes = reader.bytes(len)?;
    String::from_utf8(bytes.to_vec())
        .map_err(|_| TableError::corrupt("statistics text is not UTF-8"))
}

fn decode_optional_text(reader: &mut Reader<'_>) -> Result<Option<String>, TableError> {
    match reader.u8()? {
        0 => Ok(None),
        1 => Ok(Some(decode_text(reader)?)),
        _ => Err(TableError::corrupt("invalid optional statistics text")),
    }
}

impl TableStatistics {
    /// Computes statistics from per-column value vectors.
    #[must_use]
    pub fn from_columns(columns: &[Vec<Datum>]) -> Self {
        let row_count = columns.first().map_or(0, Vec::len) as u64;
        Self {
            row_count,
            columns: columns
                .iter()
                .enumerate()
                .map(|(column, values)| ColumnStatistics::from_values(column, values))
                .collect(),
        }
    }

    /// Appends the serialized statistics to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        write_u64(out, self.row_count);
        write_u64(out, self.columns.len() as u64);
        for column in &self.columns {
            column.encode(out);
        }
    }

    /// Parses statistics produced by [`TableStatistics::encode`].
    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, TableError> {
        let row_count = reader.varint()?;
        let column_count = reader.varint_usize()?;
        crate::column::check_count(column_count)?;
        let mut columns = Vec::with_capacity(column_count);
        for index in 0..column_count {
            let column = ColumnStatistics::decode(reader)?;
            if column.column != index {
                return Err(TableError::corrupt("statistics columns are out of order"));
            }
            columns.push(column);
        }
        Ok(Self { row_count, columns })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(value: i64) -> Datum {
        Datum::Int8(value)
    }

    #[test]
    fn null_fraction_and_distinct() {
        let values = vec![int(1), int(2), int(2), Datum::Null];
        let stats = ColumnStatistics::from_values(0, &values);
        assert!((stats.null_fraction - 0.25).abs() < f64::EPSILON);
        assert_eq!(stats.distinct_count, 2);
        assert!(stats.distinct_is_exact);
        assert_eq!(stats.min.as_deref(), Some("1"));
        assert_eq!(stats.max.as_deref(), Some("2"));
    }

    #[test]
    fn text_average_length_matches_bruteforce() {
        let values = vec![
            Datum::Text("abc".into()),
            Datum::Text("de".into()),
            Datum::Null,
            Datum::Text(String::new()),
        ];
        let stats = ColumnStatistics::from_values(0, &values);
        assert!((stats.average_length - 5.0 / 3.0).abs() < 1e-12);
        assert_eq!(stats.distinct_count, 3);
        assert_eq!(stats.min.as_deref(), Some(""));
        assert_eq!(stats.max.as_deref(), Some("de"));
    }

    #[test]
    fn mcv_is_sorted_by_frequency() {
        let values = vec![int(3), int(3), int(3), int(1), int(2), int(2)];
        let stats = ColumnStatistics::from_values(0, &values);
        assert_eq!(stats.mcv[0].value, "3");
        assert_eq!(stats.mcv[0].frequency, 3);
        assert_eq!(stats.mcv[1].value, "2");
    }

    #[test]
    fn histogram_is_equi_depth() {
        let values: Vec<Datum> = (0..100).map(int).collect();
        let stats = ColumnStatistics::from_values(0, &values);
        assert_eq!(stats.histogram.len(), HISTOGRAM_BUCKETS);
        assert_eq!(
            stats
                .histogram
                .iter()
                .map(|bucket| bucket.count)
                .sum::<u64>(),
            100
        );
        assert_eq!(
            stats.histogram.last().map(|b| b.upper_bound.as_str()),
            Some("99")
        );
    }

    #[test]
    fn serialization_roundtrip() {
        let columns = vec![
            vec![int(1), int(2), Datum::Null, int(2)],
            vec![Datum::Text("a".into()), Datum::Text("b".into())],
        ];
        let stats = TableStatistics::from_columns(&columns);
        let mut bytes = Vec::new();
        stats.encode(&mut bytes);
        let mut reader = Reader::new(&bytes);
        let restored = TableStatistics::decode(&mut reader).expect("decode");
        assert_eq!(restored, stats);
        assert!(reader.is_empty());
    }

    #[test]
    fn corrupt_statistics_are_rejected() {
        let columns = vec![vec![int(1)]];
        let stats = TableStatistics::from_columns(&columns);
        let mut bytes = Vec::new();
        stats.encode(&mut bytes);
        bytes.truncate(bytes.len() - 2);
        let mut reader = Reader::new(&bytes);
        assert!(TableStatistics::decode(&mut reader).is_err());
    }
}
