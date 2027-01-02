//! Aggregation kernels over decoded value batches.

use rusty_types::Datum;

use crate::ColumnKind;
use crate::error::TableError;

/// Aggregates supported by the kernels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregate {
    /// Wrapping sum.
    Sum,
    /// Smallest value.
    Min,
    /// Largest value.
    Max,
    /// Number of non-null values.
    Count,
}

/// A null bitmap over a value batch (bit set means null).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NullMask {
    len: usize,
    bits: Vec<u8>,
}

impl NullMask {
    /// Creates a mask with no nulls.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            len,
            bits: vec![0; len.div_ceil(8)],
        }
    }

    /// Builds a mask from packed bytes.
    pub fn from_bytes(len: usize, bytes: &[u8]) -> Result<Self, TableError> {
        if bytes.len() != len.div_ceil(8) {
            return Err(TableError::corrupt("null mask length mismatch"));
        }
        Ok(Self {
            len,
            bits: bytes.to_vec(),
        })
    }

    /// Number of values covered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no value is covered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Marks a position as null or not null.
    pub fn set(&mut self, index: usize, null: bool) {
        if index >= self.len {
            return;
        }
        if null {
            self.bits[index / 8] |= 1 << (index % 8);
        } else {
            self.bits[index / 8] &= !(1 << (index % 8));
        }
    }

    /// Returns `true` when the position is null.
    #[must_use]
    pub fn is_null(&self, index: usize) -> bool {
        index < self.len && self.bits[index / 8] & (1 << (index % 8)) != 0
    }

    /// Packed bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bits
    }

    /// Number of null positions, counted with the byte popcount kernel.
    #[must_use]
    pub fn count_nulls(&self) -> u64 {
        rusty_sys::simd::popcount(&self.bits)
    }
}

fn sum_non_null(values: &[u64], nulls: Option<&NullMask>) -> u64 {
    let Some(nulls) = nulls else {
        return rusty_sys::simd::sum_u64(values);
    };
    let len = values.len();
    let mut total = 0u64;
    // Start of the current run of non-null values. Runs are discovered at
    // byte granularity (one mask byte covers eight values), so a nullable
    // column without actual nulls costs one mask-byte pass plus a single
    // SIMD sum instead of a per-value mask check.
    let mut run_start: Option<usize> = None;
    let mut index = 0usize;
    while index < len {
        // A zero mask byte means all covered values are non-null; only
        // partially-null groups need per-value `is_null` checks. `get`
        // treats bytes past the mask as non-null, matching `is_null`.
        if nulls.bits.get(index / 8).copied().unwrap_or(0) == 0 {
            run_start.get_or_insert(index);
            index += 8;
            continue;
        }
        if let Some(start) = run_start.take() {
            total = total.wrapping_add(rusty_sys::simd::sum_u64(&values[start..index]));
        }
        for offset in 0..8 {
            let position = index + offset;
            if position >= len {
                break;
            }
            if !nulls.is_null(position) {
                total = total.wrapping_add(values[position]);
            }
        }
        index += 8;
    }
    if let Some(start) = run_start {
        total = total.wrapping_add(rusty_sys::simd::sum_u64(&values[start..]));
    }
    total
}

/// Evaluates one aggregate, skipping null positions.
///
/// `Sum` and `Count` return `Some` even for an empty or all-null input;
/// `Min` and `Max` return `None` when no non-null value exists.
#[must_use]
pub fn aggregate(values: &[u64], nulls: Option<&NullMask>, kind: Aggregate) -> Option<u64> {
    match kind {
        Aggregate::Count => Some(values.len() as u64 - nulls.map_or(0, NullMask::count_nulls)),
        Aggregate::Sum => Some(sum_non_null(values, nulls)),
        Aggregate::Min | Aggregate::Max => {
            let mut result: Option<u64> = None;
            let Some(nulls) = nulls else {
                for &value in values {
                    result = Some(match (result, kind) {
                        (None, _) => value,
                        (Some(current), Aggregate::Min) => current.min(value),
                        (Some(current), Aggregate::Max) => current.max(value),
                        (Some(current), _) => current,
                    });
                }
                return result;
            };
            // Fold eight values at a time: a zero mask byte skips all mask
            // checks for the group, a fully-set byte (fully covered by the
            // mask) skips the whole group, and mixed bytes fall back to
            // per-value `is_null` checks.
            let mut index = 0usize;
            while index < values.len() {
                let byte = nulls.bits.get(index / 8).copied().unwrap_or(0);
                if byte == 0 {
                    for &value in &values[index..(index + 8).min(values.len())] {
                        result = Some(match (result, kind) {
                            (None, _) => value,
                            (Some(current), Aggregate::Min) => current.min(value),
                            (Some(current), Aggregate::Max) => current.max(value),
                            (Some(current), _) => current,
                        });
                    }
                    index += 8;
                    continue;
                }
                if byte == 0xFF && index + 8 <= nulls.len {
                    // All eight covered values are null.
                    index += 8;
                    continue;
                }
                for offset in 0..8 {
                    let position = index + offset;
                    if position >= values.len() {
                        break;
                    }
                    if nulls.is_null(position) {
                        continue;
                    }
                    let value = values[position];
                    result = Some(match (result, kind) {
                        (None, _) => value,
                        (Some(current), Aggregate::Min) => current.min(value),
                        (Some(current), Aggregate::Max) => current.max(value),
                        (Some(current), _) => current,
                    });
                }
                index += 8;
            }
            result
        }
    }
}

/// Scalar result of folding one or more column chunks.
///
/// Unlike [`aggregate`], this kernel preserves the logical column type and
/// understands signed integers, floating point, booleans and text.
#[derive(Debug, Clone, PartialEq)]
pub enum ChunkAggregate {
    /// Number of non-null values.
    Count(u64),
    /// Sum, minimum or maximum over an integer column.
    Integer(i64),
    /// Sum, minimum or maximum over a floating-point column.
    Float(f64),
    /// Minimum or maximum over a boolean column.
    Boolean(bool),
    /// Minimum or maximum over a text column.
    Text(String),
    /// No non-null value contributed to a sum, minimum or maximum.
    Empty,
}

impl ChunkAggregate {
    /// Converts the folded result to its SQL datum.
    ///
    /// [`ChunkAggregate::Empty`] becomes [`Datum::Null`], matching SQL
    /// semantics for `SUM`/`MIN`/`MAX` over no rows.
    #[must_use]
    pub fn to_datum(&self) -> Datum {
        match self {
            Self::Count(value) => Datum::Int8(*value as i64),
            Self::Integer(value) => Datum::Int8(*value),
            Self::Float(value) => Datum::Float8(*value),
            Self::Boolean(value) => Datum::Bool(*value),
            Self::Text(value) => Datum::Text(value.clone()),
            Self::Empty => Datum::Null,
        }
    }

    fn empty(op: Aggregate) -> Self {
        match op {
            Aggregate::Count => Self::Count(0),
            Aggregate::Sum | Aggregate::Min | Aggregate::Max => Self::Empty,
        }
    }

    fn fold(&mut self, op: Aggregate, value: &Datum) -> Result<(), TableError> {
        match op {
            Aggregate::Count => {
                let Self::Count(count) = self else {
                    return Err(TableError::corrupt("count aggregate has wrong state"));
                };
                *count += 1;
                Ok(())
            }
            Aggregate::Sum => fold_sum(self, value),
            Aggregate::Min | Aggregate::Max => fold_extreme(self, op, value),
        }
    }

    /// Combines a result produced for another chunk into this one.
    pub(crate) fn merge(&mut self, op: Aggregate, other: ChunkAggregate) -> Result<(), TableError> {
        if matches!(other, Self::Empty) {
            return Ok(());
        }
        if matches!(self, Self::Empty) {
            *self = other;
            return Ok(());
        }
        match (&mut *self, other) {
            (Self::Count(left), Self::Count(right)) => *left += right,
            (Self::Integer(left), Self::Integer(right)) => match op {
                Aggregate::Sum => *left = left.wrapping_add(right),
                Aggregate::Min => *left = (*left).min(right),
                Aggregate::Max => *left = (*left).max(right),
                Aggregate::Count => {}
            },
            (Self::Float(left), Self::Float(right)) => match op {
                Aggregate::Sum => *left += right,
                Aggregate::Min => *left = left.min(right),
                Aggregate::Max => *left = left.max(right),
                Aggregate::Count => {}
            },
            (Self::Boolean(left), Self::Boolean(right)) => match op {
                Aggregate::Min => *left &= right,
                Aggregate::Max => *left |= right,
                Aggregate::Sum | Aggregate::Count => {}
            },
            (Self::Text(left), Self::Text(right)) => match op {
                Aggregate::Min if right < *left => *left = right,
                Aggregate::Max if right > *left => *left = right,
                _ => {}
            },
            _ => {
                return Err(TableError::invalid_row(
                    "cannot merge aggregates over incompatible value types",
                ));
            }
        }
        Ok(())
    }
}

fn fold_sum(state: &mut ChunkAggregate, value: &Datum) -> Result<(), TableError> {
    match value {
        Datum::Int2(value) => add_integer(state, i64::from(*value)),
        Datum::Int4(value) => add_integer(state, i64::from(*value)),
        Datum::Int8(value) => add_integer(state, *value),
        Datum::Float4(value) => add_float(state, f64::from(*value)),
        Datum::Float8(value) => add_float(state, *value),
        _ => Err(TableError::invalid_row(
            "sum is only defined for numeric columns",
        )),
    }
}

fn add_integer(state: &mut ChunkAggregate, value: i64) -> Result<(), TableError> {
    match state {
        ChunkAggregate::Empty => *state = ChunkAggregate::Integer(value),
        ChunkAggregate::Integer(total) => *total = total.wrapping_add(value),
        ChunkAggregate::Float(_) => {
            return Err(TableError::invalid_row(
                "integer value mixed with floating-point aggregate",
            ));
        }
        _ => return Err(TableError::corrupt("sum aggregate has wrong state")),
    }
    Ok(())
}

fn add_float(state: &mut ChunkAggregate, value: f64) -> Result<(), TableError> {
    match state {
        ChunkAggregate::Empty => *state = ChunkAggregate::Float(value),
        ChunkAggregate::Float(total) => *total += value,
        ChunkAggregate::Integer(_) => {
            return Err(TableError::invalid_row(
                "floating-point value mixed with integer aggregate",
            ));
        }
        _ => return Err(TableError::corrupt("sum aggregate has wrong state")),
    }
    Ok(())
}

fn fold_extreme(
    state: &mut ChunkAggregate,
    op: Aggregate,
    value: &Datum,
) -> Result<(), TableError> {
    if matches!(state, ChunkAggregate::Empty) {
        *state = ChunkAggregate::from_datum(value)?;
        return Ok(());
    }
    match (state, value) {
        (ChunkAggregate::Boolean(current), Datum::Bool(candidate)) => match op {
            Aggregate::Min => *current &= *candidate,
            Aggregate::Max => *current |= *candidate,
            Aggregate::Sum | Aggregate::Count => {}
        },
        (ChunkAggregate::Integer(current), Datum::Int2(candidate)) => {
            let candidate = i64::from(*candidate);
            if (op == Aggregate::Min && candidate < *current)
                || (op == Aggregate::Max && candidate > *current)
            {
                *current = candidate;
            }
        }
        (ChunkAggregate::Integer(current), Datum::Int4(candidate)) => {
            let candidate = i64::from(*candidate);
            if (op == Aggregate::Min && candidate < *current)
                || (op == Aggregate::Max && candidate > *current)
            {
                *current = candidate;
            }
        }
        (ChunkAggregate::Integer(current), Datum::Int8(candidate)) => {
            if (op == Aggregate::Min && *candidate < *current)
                || (op == Aggregate::Max && *candidate > *current)
            {
                *current = *candidate;
            }
        }
        (ChunkAggregate::Float(current), Datum::Float4(candidate)) => {
            let candidate = f64::from(*candidate);
            *current = extreme_f64(*current, candidate, op);
        }
        (ChunkAggregate::Float(current), Datum::Float8(candidate)) => {
            *current = extreme_f64(*current, *candidate, op);
        }
        (
            ChunkAggregate::Text(current),
            Datum::Text(candidate) | Datum::Json(candidate) | Datum::Jsonb(candidate),
        ) => {
            if (op == Aggregate::Min && candidate.as_str() < current.as_str())
                || (op == Aggregate::Max && candidate.as_str() > current.as_str())
            {
                current.clone_from(candidate);
            }
        }
        _ => {
            return Err(TableError::invalid_row(format!(
                "{} has no aggregate ordering for this column",
                value.type_name()
            )));
        }
    }
    Ok(())
}

fn extreme_f64(current: f64, candidate: f64, op: Aggregate) -> f64 {
    match op {
        Aggregate::Min => current.min(candidate),
        Aggregate::Max => current.max(candidate),
        Aggregate::Sum | Aggregate::Count => current,
    }
}

impl ChunkAggregate {
    fn from_datum(value: &Datum) -> Result<Self, TableError> {
        match value {
            Datum::Bool(value) => Ok(Self::Boolean(*value)),
            Datum::Int2(value) => Ok(Self::Integer(i64::from(*value))),
            Datum::Int4(value) => Ok(Self::Integer(i64::from(*value))),
            Datum::Int8(value) => Ok(Self::Integer(*value)),
            Datum::Float4(value) => Ok(Self::Float(f64::from(*value))),
            Datum::Float8(value) => Ok(Self::Float(*value)),
            Datum::Text(value) | Datum::Json(value) | Datum::Jsonb(value) => {
                Ok(Self::Text(value.clone()))
            }
            other => Err(TableError::invalid_row(format!(
                "{} has no aggregate ordering",
                other.type_name()
            ))),
        }
    }
}

/// Aggregates one decoded column chunk by borrowing its cells.
///
/// `None` cells are SQL NULLs and are skipped. The chunk is folded in place;
/// no row vector is built and no cell is cloned except the single winning
/// text bound for `MIN`/`MAX`.
///
/// # Errors
///
/// Returns an error when the operation is undefined for the column type
/// (for example `SUM` over text).
pub fn aggregate_chunk(
    chunk: &[Option<Datum>],
    op: Aggregate,
) -> Result<ChunkAggregate, TableError> {
    let mut state = ChunkAggregate::empty(op);
    for cell in chunk {
        match cell {
            // Decoded chunks represent SQL NULL as either `None` (filtered
            // out) or `Some(Datum::Null)` (a kept null); both are skipped.
            None | Some(Datum::Null) => {}
            Some(value) => state.fold(op, value)?,
        }
    }
    Ok(state)
}

/// Accumulates one aggregate over several column chunks.
///
/// This is the scan-level counterpart of [`aggregate_chunk`]: a table scan
/// decodes one column chunk per row group, folds it here, and never builds a
/// row per value.
#[derive(Debug, Clone)]
pub struct ChunkAggregator {
    op: Aggregate,
    state: ChunkAggregate,
}

impl ChunkAggregator {
    /// Creates an aggregator for `op`.
    #[must_use]
    pub fn new(op: Aggregate) -> Self {
        Self {
            op,
            state: ChunkAggregate::empty(op),
        }
    }

    /// Folds one decoded column chunk.
    ///
    /// # Errors
    ///
    /// Propagates a type mismatch from the aggregate kernel.
    pub fn add_chunk(&mut self, chunk: &[Option<Datum>]) -> Result<(), TableError> {
        for cell in chunk {
            match cell {
                None | Some(Datum::Null) => {}
                Some(value) => self.state.fold(self.op, value)?,
            }
        }
        Ok(())
    }

    /// Folds one borrowed value.
    ///
    /// SQL NULL values are ignored by every aggregate.
    ///
    /// # Errors
    ///
    /// Propagates a type mismatch from the aggregate kernel.
    pub fn add_value(&mut self, value: &Datum) -> Result<(), TableError> {
        if matches!(value, Datum::Null) {
            return Ok(());
        }
        self.state.fold(self.op, value)
    }

    /// Merges a result computed for a whole encoded chunk.
    ///
    /// # Errors
    ///
    /// Returns an error when the two results have incompatible types.
    pub fn merge(&mut self, result: ChunkAggregate) -> Result<(), TableError> {
        self.state.merge(self.op, result)
    }

    /// Returns the accumulated result.
    #[must_use]
    pub fn finish(self) -> ChunkAggregate {
        self.state
    }
}

/// Folds the non-null value codes of an encoded numeric chunk.
///
/// Integer sums use the SIMD `u64` kernel: two's-complement wrapping addition
/// is representation independent, so summing the encoded codes and casting
/// back yields the wrapping signed sum. Signed `MIN`/`MAX` decode the codes
/// once. Float codes are their IEEE-754 bit patterns.
///
/// # Errors
///
/// Returns an error for a non-numeric kind or an operation the kind does not
/// support.
pub(crate) fn aggregate_codes(
    kind: ColumnKind,
    codes: &[u64],
    op: Aggregate,
) -> Result<ChunkAggregate, TableError> {
    if op == Aggregate::Count {
        return Ok(ChunkAggregate::Count(codes.len() as u64));
    }
    if codes.is_empty() {
        return Ok(ChunkAggregate::Empty);
    }
    match op {
        Aggregate::Sum => match kind {
            ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => Ok(ChunkAggregate::Integer(
                rusty_sys::simd::sum_u64(codes) as i64,
            )),
            ColumnKind::Float4 => Ok(ChunkAggregate::Float(
                codes
                    .iter()
                    .map(|code| f32::from_bits(*code as u32) as f64)
                    .sum(),
            )),
            ColumnKind::Float8 => Ok(ChunkAggregate::Float(
                codes.iter().map(|code| f64::from_bits(*code)).sum(),
            )),
            _ => Err(TableError::invalid_row(
                "sum is only defined for numeric columns",
            )),
        },
        Aggregate::Min | Aggregate::Max => match kind {
            ColumnKind::Bool => {
                let active = if op == Aggregate::Min {
                    codes.iter().all(|code| *code != 0)
                } else {
                    codes.iter().any(|code| *code != 0)
                };
                Ok(ChunkAggregate::Boolean(active))
            }
            ColumnKind::Int2 | ColumnKind::Int4 | ColumnKind::Int8 => {
                let mut best = codes[0] as i64;
                for code in &codes[1..] {
                    let value = *code as i64;
                    best = if op == Aggregate::Min {
                        best.min(value)
                    } else {
                        best.max(value)
                    };
                }
                Ok(ChunkAggregate::Integer(best))
            }
            ColumnKind::Float4 => {
                let mut best = f32::from_bits(codes[0] as u32) as f64;
                for code in &codes[1..] {
                    let value = f32::from_bits(*code as u32) as f64;
                    best = extreme_f64(best, value, op);
                }
                Ok(ChunkAggregate::Float(best))
            }
            ColumnKind::Float8 => {
                let mut best = f64::from_bits(codes[0]);
                for code in &codes[1..] {
                    let value = f64::from_bits(*code);
                    best = extreme_f64(best, value, op);
                }
                Ok(ChunkAggregate::Float(best))
            }
            _ => Err(TableError::invalid_row(
                "min/max is not defined for this column kind",
            )),
        },
        Aggregate::Count => unreachable!("count handled above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask(len: usize, nulls: &[usize]) -> NullMask {
        let mut mask = NullMask::new(len);
        for &index in nulls {
            mask.set(index, true);
        }
        mask
    }

    #[test]
    fn sum_skips_nulls() {
        let values = [1, 2, 3, 4, 5];
        let nulls = mask(5, &[1, 4]);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Sum), Some(8));
        assert_eq!(aggregate(&values, None, Aggregate::Sum), Some(15));
    }

    #[test]
    fn min_and_max_skip_nulls() {
        let values = [9, 2, 7, 4];
        let nulls = mask(4, &[0, 3]);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Min), Some(2));
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Max), Some(7));
    }

    #[test]
    fn count_uses_the_null_bitmap() {
        let values = [1, 2, 3, 4];
        let nulls = mask(4, &[0, 2]);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Count), Some(2));
        assert_eq!(aggregate(&values, None, Aggregate::Count), Some(4));
    }

    #[test]
    fn all_null_batch() {
        let values = [1, 2, 3];
        let nulls = mask(3, &[0, 1, 2]);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Sum), Some(0));
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Count), Some(0));
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Min), None);
        assert_eq!(aggregate(&values, Some(&nulls), Aggregate::Max), None);
    }

    #[test]
    fn masked_aggregates_span_multiple_mask_bytes() {
        let values: Vec<u64> = (1..=24).collect();

        // No nulls: exercises the clean-run path across four mask bytes.
        let clean = mask(24, &[]);
        assert_eq!(aggregate(&values, Some(&clean), Aggregate::Sum), Some(300));
        assert_eq!(aggregate(&values, Some(&clean), Aggregate::Min), Some(1));
        assert_eq!(aggregate(&values, Some(&clean), Aggregate::Max), Some(24));
        assert_eq!(aggregate(&values, None, Aggregate::Min), Some(1));
        assert_eq!(aggregate(&values, None, Aggregate::Max), Some(24));

        // Byte [8..16) fully null (skip path), bytes [0..8) and [16..24)
        // mixed (per-value path). Nulls: 1, 9..=16, 17, 24.
        let sparse = mask(24, &[0, 8, 9, 10, 11, 12, 13, 14, 15, 16, 23]);
        // Non-null: values 2..=8 and 18..=23 → 35 + 123.
        assert_eq!(aggregate(&values, Some(&sparse), Aggregate::Sum), Some(158));
        assert_eq!(aggregate(&values, Some(&sparse), Aggregate::Min), Some(2));
        assert_eq!(aggregate(&values, Some(&sparse), Aggregate::Max), Some(23));
        assert_eq!(aggregate(&values, Some(&sparse), Aggregate::Count), Some(13));

        // All values null across full mask bytes.
        let all_null = mask(24, &(0..24).collect::<Vec<_>>());
        assert_eq!(aggregate(&values, Some(&all_null), Aggregate::Sum), Some(0));
        assert_eq!(aggregate(&values, Some(&all_null), Aggregate::Min), None);
        assert_eq!(aggregate(&values, Some(&all_null), Aggregate::Max), None);

        // Length not a multiple of eight with a clean mask: the final run is
        // clipped to the value slice.
        let odd: Vec<u64> = (1..=21).collect();
        let clean_odd = mask(21, &[]);
        assert_eq!(aggregate(&odd, Some(&clean_odd), Aggregate::Sum), Some(231));
        assert_eq!(aggregate(&odd, Some(&clean_odd), Aggregate::Max), Some(21));

        // Partial final mask byte with one null: mixed path with a group that
        // runs past the end of the values.
        let odd_mixed = mask(21, &[20]);
        assert_eq!(aggregate(&odd, Some(&odd_mixed), Aggregate::Sum), Some(210));
        assert_eq!(aggregate(&odd, Some(&odd_mixed), Aggregate::Max), Some(20));
        assert_eq!(aggregate(&odd, Some(&odd_mixed), Aggregate::Min), Some(1));
    }

    #[test]
    fn empty_batch_aggregates() {
        assert_eq!(aggregate(&[], None, Aggregate::Sum), Some(0));
        assert_eq!(aggregate(&[], None, Aggregate::Count), Some(0));
        assert_eq!(aggregate(&[], None, Aggregate::Min), None);
        assert_eq!(aggregate(&[], None, Aggregate::Max), None);
    }

    #[test]
    fn null_mask_roundtrip() {
        let mut nulls = NullMask::new(10);
        nulls.set(3, true);
        nulls.set(9, true);
        let restored = NullMask::from_bytes(10, nulls.as_bytes()).expect("mask");
        assert_eq!(restored, nulls);
        assert_eq!(nulls.count_nulls(), 2);
        assert!(NullMask::from_bytes(10, &[0]).is_err());
    }

    fn chunk(values: &[Datum]) -> Vec<Option<Datum>> {
        values
            .iter()
            .map(|value| {
                if *value == Datum::Null {
                    None
                } else {
                    Some(value.clone())
                }
            })
            .collect()
    }

    #[test]
    fn chunk_count_skips_nulls() {
        let data = chunk(&[Datum::Int8(1), Datum::Null, Datum::Int8(3), Datum::Null]);
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Count).expect("count"),
            ChunkAggregate::Count(2)
        );
        let empty: Vec<Option<Datum>> = Vec::new();
        assert_eq!(
            aggregate_chunk(&empty, Aggregate::Count).expect("count"),
            ChunkAggregate::Count(0)
        );
    }

    #[test]
    fn chunk_integer_sum_min_max() {
        let data = chunk(&[Datum::Int4(9), Datum::Null, Datum::Int4(-4), Datum::Int4(2)]);
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Sum).expect("sum"),
            ChunkAggregate::Integer(7)
        );
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Min).expect("min"),
            ChunkAggregate::Integer(-4)
        );
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Max).expect("max"),
            ChunkAggregate::Integer(9)
        );
    }

    #[test]
    fn chunk_small_integer_variants_fold_as_i64() {
        let data = chunk(&[Datum::Int2(300), Datum::Int2(-100), Datum::Int2(7)]);
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Sum).expect("sum"),
            ChunkAggregate::Integer(207)
        );
        let data = chunk(&[Datum::Int8(i64::MIN), Datum::Int8(1)]);
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Min).expect("min"),
            ChunkAggregate::Integer(i64::MIN)
        );
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Max).expect("max"),
            ChunkAggregate::Integer(1)
        );
    }

    #[test]
    fn chunk_float_sum_min_max() {
        let data = chunk(&[
            Datum::Float8(1.5),
            Datum::Null,
            Datum::Float8(-2.25),
            Datum::Float8(4.0),
        ]);
        let ChunkAggregate::Float(sum) = aggregate_chunk(&data, Aggregate::Sum).expect("sum")
        else {
            panic!("float sum");
        };
        assert!((sum - 3.25).abs() < 1e-12, "{sum}");
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Min).expect("min"),
            ChunkAggregate::Float(-2.25)
        );
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Max).expect("max"),
            ChunkAggregate::Float(4.0)
        );
        let data = chunk(&[Datum::Float4(0.5), Datum::Float4(2.5)]);
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Sum).expect("sum"),
            ChunkAggregate::Float(3.0)
        );
    }

    #[test]
    fn chunk_bool_and_text_extremes() {
        let data = chunk(&[Datum::Bool(true), Datum::Bool(false), Datum::Null]);
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Min).expect("min"),
            ChunkAggregate::Boolean(false)
        );
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Max).expect("max"),
            ChunkAggregate::Boolean(true)
        );
        let data = chunk(&[
            Datum::Text("beta".into()),
            Datum::Text("alpha".into()),
            Datum::Null,
            Datum::Text("gamma".into()),
        ]);
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Min).expect("min"),
            ChunkAggregate::Text("alpha".into())
        );
        assert_eq!(
            aggregate_chunk(&data, Aggregate::Max).expect("max"),
            ChunkAggregate::Text("gamma".into())
        );
    }

    #[test]
    fn chunk_empty_and_all_null_return_empty_for_value_aggs() {
        for op in [Aggregate::Sum, Aggregate::Min, Aggregate::Max] {
            let empty: Vec<Option<Datum>> = Vec::new();
            assert_eq!(
                aggregate_chunk(&empty, op).expect("aggregate"),
                ChunkAggregate::Empty,
                "{op:?} empty"
            );
            let all_null = chunk(&[Datum::Null, Datum::Null]);
            assert_eq!(
                aggregate_chunk(&all_null, op).expect("aggregate"),
                ChunkAggregate::Empty,
                "{op:?} all null"
            );
        }
    }

    #[test]
    fn sum_rejects_text() {
        let data = chunk(&[Datum::Text("a".into())]);
        assert!(aggregate_chunk(&data, Aggregate::Sum).is_err());
    }

    #[test]
    fn aggregator_folds_several_chunks_and_merges() {
        let first = chunk(&[Datum::Int8(1), Datum::Int8(2), Datum::Null]);
        let second = chunk(&[Datum::Int8(10), Datum::Int8(20)]);
        let mut aggregator = ChunkAggregator::new(Aggregate::Sum);
        aggregator.add_chunk(&first).expect("first");
        aggregator.add_chunk(&second).expect("second");
        assert_eq!(aggregator.finish(), ChunkAggregate::Integer(33));

        let mut min = ChunkAggregator::new(Aggregate::Min);
        min.add_chunk(&first).expect("first");
        min.add_chunk(&second).expect("second");
        assert_eq!(min.finish(), ChunkAggregate::Integer(1));

        let mut count = ChunkAggregator::new(Aggregate::Count);
        count.add_chunk(&first).expect("first");
        count.add_chunk(&second).expect("second");
        assert_eq!(count.finish(), ChunkAggregate::Count(4));

        let mut merged = ChunkAggregator::new(Aggregate::Max);
        merged
            .merge(aggregate_chunk(&first, Aggregate::Max).expect("max"))
            .expect("merge");
        merged
            .merge(aggregate_chunk(&second, Aggregate::Max).expect("max"))
            .expect("merge");
        assert_eq!(merged.finish(), ChunkAggregate::Integer(20));
    }

    #[test]
    fn code_kernel_matches_datum_kernel() {
        let values: Vec<Datum> = [-5i64, 12, 0, i64::MAX, -1]
            .into_iter()
            .map(Datum::Int8)
            .collect();
        let codes: Vec<u64> = values
            .iter()
            .map(|value| match value {
                Datum::Int8(number) => *number as u64,
                _ => unreachable!(),
            })
            .collect();
        for op in [
            Aggregate::Count,
            Aggregate::Sum,
            Aggregate::Min,
            Aggregate::Max,
        ] {
            let via_codes = aggregate_codes(ColumnKind::Int8, &codes, op).expect("codes");
            let via_datums =
                aggregate_chunk(&values.iter().cloned().map(Some).collect::<Vec<_>>(), op)
                    .expect("datums");
            assert_eq!(via_codes, via_datums, "{op:?}");
        }

        let floats = [1.5f64, -2.0, 4.25];
        let codes: Vec<u64> = floats.iter().map(|value| value.to_bits()).collect();
        let via_codes = aggregate_codes(ColumnKind::Float8, &codes, Aggregate::Sum).expect("sum");
        let ChunkAggregate::Float(sum) = via_codes else {
            panic!("float");
        };
        assert!((sum - 3.75).abs() < 1e-12);
        assert_eq!(
            aggregate_codes(ColumnKind::Float8, &codes, Aggregate::Min).expect("min"),
            ChunkAggregate::Float(-2.0)
        );
        assert_eq!(
            aggregate_codes(ColumnKind::Float8, &codes, Aggregate::Max).expect("max"),
            ChunkAggregate::Float(4.25)
        );

        let bools = [0u64, 1, 1];
        assert_eq!(
            aggregate_codes(ColumnKind::Bool, &bools, Aggregate::Min).expect("min"),
            ChunkAggregate::Boolean(false)
        );
        assert_eq!(
            aggregate_codes(ColumnKind::Bool, &bools, Aggregate::Max).expect("max"),
            ChunkAggregate::Boolean(true)
        );
        assert_eq!(
            aggregate_codes(ColumnKind::Int8, &[], Aggregate::Sum).expect("empty"),
            ChunkAggregate::Empty
        );
    }

    #[test]
    fn encoded_chunk_aggregate_matches_decoded() {
        use crate::column::{self, ChunkMeta};

        let values: Vec<Datum> = (0..37)
            .map(|index| {
                if index % 7 == 0 {
                    Datum::Null
                } else {
                    Datum::Int8(index * 3 - 50)
                }
            })
            .collect();
        let encoded = column::encode_chunk(&values).expect("encode");
        for op in [
            Aggregate::Count,
            Aggregate::Sum,
            Aggregate::Min,
            Aggregate::Max,
        ] {
            let meta = ChunkMeta {
                column: 0,
                kind: encoded.kind,
                recipe: encoded.recipe,
                block_lz4: encoded.lz4,
                null_count: encoded.null_count as usize,
                row_count: values.len(),
                payload: &encoded.payload,
            };
            let encoded_result = column::aggregate_encoded_chunk(meta, op).expect("encoded");
            let decoded = column::decode_chunk(
                ChunkMeta {
                    column: 0,
                    kind: encoded.kind,
                    recipe: encoded.recipe,
                    block_lz4: encoded.lz4,
                    null_count: encoded.null_count as usize,
                    row_count: values.len(),
                    payload: &encoded.payload,
                },
                None,
                &[],
            )
            .expect("decode");
            let decoded_result = aggregate_chunk(&decoded, op).expect("decoded");
            assert_eq!(encoded_result, decoded_result, "{op:?}");
        }
    }
}
