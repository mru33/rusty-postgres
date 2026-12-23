//! Window aggregation.
//!
//! A [`WindowExpr`] pairs a window function with a [`WindowSpec`]:
//! `PARTITION BY` expressions, `ORDER BY` keys and an optional [`WindowFrame`].
//! The operator buffers its input, sorts each window's rows by partition then
//! order keys, and evaluates the function over the frame of every row.
//!
//! Ranking functions (`row_number`, `rank`, `dense_rank`, `percent_rank`,
//! `cume_dist`, `ntile`) use peer groups rather than the frame, as PostgreSQL
//! does. Aggregate and value functions (`sum`, `count`, `avg`, `min`, `max`,
//! `first_value`, `last_value`, `nth_value`) use the frame. `lag` and `lead`
//! address rows by offset within the partition and ignore the frame.
//!
//! `ROWS` frames support every bound. `RANGE` supports the unbounded and
//! current-row bounds, which cover PostgreSQL's default frame.

use std::cmp::Ordering;
use std::rc::Rc;

use rusty_funcs::{AggregateState, OID_ANY, Registry, cast};
use rusty_planner::plan::PlanColumn;
use rusty_planner::query::{AggregateExpr, Expr, SortGroupClause};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_FLOAT8, OID_INT4, OID_INT8, OID_INVALID, OID_TEXT};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledAggregate, CompiledExpr, HashKey, compare_values};
use crate::memory::{MemoryAccount, row_width};
use crate::vector::{Batch, Vector};

/// `any` pseudo-type OID, used by polymorphic aggregates such as `min`.
const OID_ANY_VALUE: u32 = OID_ANY;

/// How frame offsets are counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameMode {
    /// `ROWS`: offsets count physical rows.
    Rows,
    /// `RANGE`: offsets count peer groups; only unbounded and current-row
    /// bounds are supported.
    Range,
}

/// One end of a window frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameBound {
    /// `UNBOUNDED PRECEDING`.
    UnboundedPreceding,
    /// `n PRECEDING`.
    Preceding(i64),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `n FOLLOWING`.
    Following(i64),
    /// `UNBOUNDED FOLLOWING`.
    UnboundedFollowing,
}

impl FrameBound {
    /// Returns an `n PRECEDING` bound.
    #[must_use]
    pub const fn preceding(rows: i64) -> Self {
        Self::Preceding(rows)
    }

    /// Returns an `n FOLLOWING` bound.
    #[must_use]
    pub const fn following(rows: i64) -> Self {
        Self::Following(rows)
    }
}

/// A window frame: a mode and an inclusive start and end bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowFrame {
    /// How offsets are counted.
    pub mode: FrameMode,
    /// Frame start bound.
    pub start: FrameBound,
    /// Frame end bound.
    pub end: FrameBound,
}

impl WindowFrame {
    /// Builds a `ROWS BETWEEN start AND end` frame.
    #[must_use]
    pub const fn rows(start: FrameBound, end: FrameBound) -> Self {
        Self {
            mode: FrameMode::Rows,
            start,
            end,
        }
    }

    /// Builds a `RANGE BETWEEN start AND end` frame.
    #[must_use]
    pub const fn range(start: FrameBound, end: FrameBound) -> Self {
        Self {
            mode: FrameMode::Range,
            start,
            end,
        }
    }
}

/// The window a function runs over.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowSpec {
    /// `PARTITION BY` expressions.
    pub partition_by: Vec<Expr>,
    /// `ORDER BY` keys, including direction and NULL placement.
    pub order_by: Vec<SortGroupClause>,
    /// Explicit frame, or `None` for the SQL default.
    pub frame: Option<WindowFrame>,
}

impl WindowSpec {
    /// Builds a spec without an explicit frame.
    #[must_use]
    pub fn new(partition_by: Vec<Expr>, order_by: Vec<SortGroupClause>) -> Self {
        Self {
            partition_by,
            order_by,
            frame: None,
        }
    }

    /// Adds an explicit frame.
    #[must_use]
    pub fn with_frame(mut self, frame: WindowFrame) -> Self {
        self.frame = Some(frame);
        self
    }
}

/// A window function call.
#[derive(Clone, Debug, PartialEq)]
pub enum WindowFunction {
    /// `row_number()`.
    RowNumber,
    /// `rank()`.
    Rank,
    /// `dense_rank()`.
    DenseRank,
    /// `percent_rank()`.
    PercentRank,
    /// `cume_dist()`.
    CumeDist,
    /// `ntile(buckets)`.
    Ntile(Expr),
    /// `lag(value [, offset [, default]])`.
    Lag {
        /// Value expression.
        expr: Expr,
        /// Row offset; defaults to 1.
        offset: Option<Expr>,
        /// Value when the offset leaves the partition.
        default: Option<Expr>,
    },
    /// `lead(value [, offset [, default]])`.
    Lead {
        /// Value expression.
        expr: Expr,
        /// Row offset; defaults to 1.
        offset: Option<Expr>,
        /// Value when the offset leaves the partition.
        default: Option<Expr>,
    },
    /// `first_value(value)`.
    FirstValue(Expr),
    /// `last_value(value)`.
    LastValue(Expr),
    /// `nth_value(value, n)`.
    NthValue {
        /// Value expression.
        expr: Expr,
        /// 1-based position within the frame.
        n: Expr,
    },
    /// An aggregate used as a window function (`sum`, `count`, `avg`, `min`,
    /// `max`, ...).
    Aggregate(AggregateExpr),
}

impl WindowFunction {
    /// Returns the PostgreSQL result type OID of the function.
    #[must_use]
    pub fn result_type(&self) -> u32 {
        match self {
            Self::RowNumber | Self::Rank | Self::DenseRank => OID_INT8,
            Self::PercentRank | Self::CumeDist => OID_FLOAT8,
            Self::Ntile(_) => OID_INT4,
            Self::Lag { expr, .. }
            | Self::Lead { expr, .. }
            | Self::FirstValue(expr)
            | Self::LastValue(expr) => expr.expr_type(),
            Self::NthValue { expr, .. } => expr.expr_type(),
            Self::Aggregate(aggregate) => {
                if aggregate.result_type == OID_INVALID || aggregate.result_type == OID_ANY_VALUE {
                    aggregate
                        .args
                        .first()
                        .map_or(OID_TEXT, rusty_planner::query::Expr::expr_type)
                } else {
                    aggregate.result_type
                }
            }
        }
    }
}

/// One window function and the window it runs over.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowExpr {
    /// Output column name.
    pub name: String,
    /// The function.
    pub function: WindowFunction,
    /// The window definition.
    pub spec: WindowSpec,
}

impl WindowExpr {
    /// Builds a window expression.
    #[must_use]
    pub fn new(name: impl Into<String>, function: WindowFunction, spec: WindowSpec) -> Self {
        Self {
            name: name.into(),
            function,
            spec,
        }
    }

    /// Returns the result type OID.
    #[must_use]
    pub fn result_type(&self) -> u32 {
        self.function.result_type()
    }
}

/// One input row with the precomputed partition and order keys of a window.
struct WindowRow {
    row: Vec<Datum>,
    partition: Vec<HashKey>,
    order: Vec<Datum>,
}

/// Per-row peer and partition metadata in sorted order.
#[derive(Clone, Copy, Debug, Default)]
struct RowMeta {
    partition_start: usize,
    partition_end: usize,
    peer_start: usize,
    peer_end: usize,
    rank: i64,
    dense_rank: i64,
}

/// One compiled order key.
struct CompiledOrderKey {
    expr: CompiledExpr,
    ascending: bool,
    nulls_first: bool,
}

/// A compiled window specification.
struct CompiledSpec {
    partition_by: Vec<CompiledExpr>,
    order_by: Vec<CompiledOrderKey>,
    frame: Option<WindowFrame>,
}

/// A compiled window function.
enum CompiledFunction {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile(CompiledExpr),
    Lag {
        expr: CompiledExpr,
        offset: Option<CompiledExpr>,
        default: Option<CompiledExpr>,
    },
    Lead {
        expr: CompiledExpr,
        offset: Option<CompiledExpr>,
        default: Option<CompiledExpr>,
    },
    FirstValue(CompiledExpr),
    LastValue(CompiledExpr),
    NthValue {
        expr: CompiledExpr,
        n: CompiledExpr,
    },
    Aggregate(CompiledAggregate),
}

/// A compiled window expression.
struct CompiledWindow {
    function: CompiledFunction,
    spec: CompiledSpec,
    result_type: u32,
}

/// Buffers its input, then evaluates every window expression.
struct WindowAggNode {
    input: Box<dyn ExecNode>,
    input_types: Vec<u32>,
    schema: Vec<PlanColumn>,
    windows: Vec<CompiledWindow>,
    registry: Rc<Registry>,
    output: Option<Vec<Vec<Datum>>>,
    position: usize,
    batch_size: usize,
    memory: MemoryAccount,
}

impl WindowAggNode {
    /// Drains the input and evaluates all windows.
    fn fill(&mut self) -> Result<(), ExecError> {
        let mut rows = Vec::new();
        loop {
            let batch = match self.input.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let batch_rows = batch.rows();
            let bytes: usize = batch_rows.iter().map(|row| row_width(row)).sum();
            self.memory.reserve(bytes)?;
            rows.extend(batch_rows);
        }
        if rows.is_empty() {
            self.output = Some(Vec::new());
            return Ok(());
        }
        let input_batch = Batch::from_rows(&rows, &self.input_types)?;
        let mut columns = Vec::with_capacity(self.windows.len());
        for window in &self.windows {
            columns.push(evaluate_window(
                window,
                &rows,
                &input_batch,
                &self.input_types,
                &self.registry,
            )?);
        }
        let mut output = Vec::with_capacity(rows.len());
        for (index, row) in rows.into_iter().enumerate() {
            let mut out = row;
            for column in &columns {
                out.push(column[index].clone());
            }
            output.push(out);
        }
        self.output = Some(output);
        Ok(())
    }
}

impl ExecNode for WindowAggNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.output.is_none() {
            if let Err(error) = self.fill() {
                return Some(Err(error));
            }
        }
        let rows = self.output.as_ref()?;
        if self.position >= rows.len() {
            return None;
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(rows.len());
        let chunk = &rows[self.position..end];
        self.position = end;
        let types: Vec<u32> = self.schema.iter().map(|column| column.type_oid).collect();
        Some(Batch::from_rows(chunk, &types))
    }
}

/// Evaluates one window expression into a column aligned with the input rows.
fn evaluate_window(
    window: &CompiledWindow,
    rows: &[Vec<Datum>],
    input_batch: &Batch,
    input_types: &[u32],
    registry: &Registry,
) -> Result<Vec<Datum>, ExecError> {
    let partition_vectors = window
        .spec
        .partition_by
        .iter()
        .map(|expression| expression.eval(input_batch))
        .collect::<Result<Vec<_>, _>>()?;
    let order_vectors = window
        .spec
        .order_by
        .iter()
        .map(|key| key.expr.eval(input_batch))
        .collect::<Result<Vec<_>, _>>()?;
    let buffered: Vec<WindowRow> = (0..rows.len())
        .map(|index| WindowRow {
            row: rows[index].clone(),
            partition: partition_vectors
                .iter()
                .map(|vector| HashKey::from_datum(&vector.get(index).unwrap_or(Datum::Null)))
                .collect(),
            order: order_vectors
                .iter()
                .map(|vector| vector.get(index).unwrap_or(Datum::Null))
                .collect(),
        })
        .collect();

    let mut order: Vec<usize> = (0..buffered.len()).collect();
    let mut sort_error: Option<ExecError> = None;
    order.sort_by(|&left, &right| {
        if sort_error.is_some() {
            return Ordering::Equal;
        }
        let result = compare_partition(
            registry,
            &buffered[left].partition,
            &buffered[right].partition,
        )
        .and_then(|ordering| {
            if ordering != Ordering::Equal {
                return Ok(ordering);
            }
            let keys = &window.spec.order_by;
            for (index, key) in keys.iter().enumerate() {
                let ordering = compare_order_key(
                    registry,
                    key.ascending,
                    key.nulls_first,
                    buffered[left].order.get(index).unwrap_or(&Datum::Null),
                    buffered[right].order.get(index).unwrap_or(&Datum::Null),
                )?;
                if ordering != Ordering::Equal {
                    return Ok(ordering);
                }
            }
            Ok(Ordering::Equal)
        });
        match result {
            Ok(ordering) => ordering,
            Err(error) => {
                sort_error = Some(error);
                Ordering::Equal
            }
        }
    });
    if let Some(error) = sort_error {
        return Err(error);
    }

    let sorted_rows: Vec<Vec<Datum>> = order
        .iter()
        .map(|&index| buffered[index].row.clone())
        .collect();
    let sorted_batch = Batch::from_rows(&sorted_rows, input_types)?;
    let meta = build_meta(&order, &buffered, registry)?;
    let values = evaluate_function(window, &sorted_batch, &meta)?;
    let mut result = vec![Datum::Null; rows.len()];
    for (position, &original) in order.iter().enumerate() {
        result[original] = values[position].clone();
    }
    Ok(result)
}

/// Compares two partition key tuples; NULLs sort last and are equal to each
/// other.
fn compare_partition(
    registry: &Registry,
    left: &[HashKey],
    right: &[HashKey],
) -> Result<Ordering, ExecError> {
    for (left, right) in left.iter().zip(right) {
        let ordering = match (left, right) {
            (HashKey::Null, HashKey::Null) => Ordering::Equal,
            (HashKey::Null, _) => Ordering::Greater,
            (_, HashKey::Null) => Ordering::Less,
            _ => {
                if left == right {
                    Ordering::Equal
                } else {
                    compare_hash_keys(registry, left, right)?
                }
            }
        };
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    Ok(Ordering::Equal)
}

/// Compares two non-null hash keys through their datums.
fn compare_hash_keys(
    registry: &Registry,
    left: &HashKey,
    right: &HashKey,
) -> Result<Ordering, ExecError> {
    compare_values(registry, &hash_key_datum(left), &hash_key_datum(right))
}

/// Renders a hash key back to a comparable datum.
fn hash_key_datum(key: &HashKey) -> Datum {
    match key {
        HashKey::Null => Datum::Null,
        HashKey::Bool(value) => Datum::Bool(*value),
        HashKey::Int(value) => Datum::Int8(i64::try_from(*value).unwrap_or(i64::MAX)),
        HashKey::Float(bits) => Datum::Float8(f64::from_bits(*bits)),
        HashKey::Text(value) => Datum::Text(value.clone()),
        HashKey::Bytes(value) => Datum::Bytea(value.clone()),
        HashKey::Other(_, text) => Datum::Text(text.clone()),
    }
}

/// Compares two order-key datums honoring direction and NULL placement.
fn compare_order_key(
    registry: &Registry,
    ascending: bool,
    nulls_first: bool,
    left: &Datum,
    right: &Datum,
) -> Result<Ordering, ExecError> {
    let ordering = match (left.is_null(), right.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => {
            if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (false, true) => {
            if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (false, false) => {
            let ordering = compare_values(registry, left, right)?;
            if ascending {
                ordering
            } else {
                ordering.reverse()
            }
        }
    };
    Ok(ordering)
}

/// Returns whether two rows are peers: equal on every order key, with NULLs
/// equal.
fn peers(registry: &Registry, left: &[Datum], right: &[Datum]) -> Result<bool, ExecError> {
    for (left, right) in left.iter().zip(right) {
        match (left.is_null(), right.is_null()) {
            (true, true) => {}
            (false, false) => {
                if compare_values(registry, left, right)? != Ordering::Equal {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Computes partition, peer and rank metadata for the sorted rows.
fn build_meta(
    order: &[usize],
    rows: &[WindowRow],
    registry: &Registry,
) -> Result<Vec<RowMeta>, ExecError> {
    let mut meta = vec![RowMeta::default(); order.len()];
    let mut start = 0;
    while start < order.len() {
        let mut end = start + 1;
        while end < order.len() && rows[order[end]].partition == rows[order[start]].partition {
            end += 1;
        }
        let mut group_start = start;
        let mut dense_rank = 1i64;
        while group_start < end {
            let mut group_end = group_start + 1;
            while group_end < end
                && peers(
                    registry,
                    &rows[order[group_start]].order,
                    &rows[order[group_end]].order,
                )?
            {
                group_end += 1;
            }
            let rank = i64::try_from(group_start - start + 1).unwrap_or(i64::MAX);
            for entry in &mut meta[group_start..group_end] {
                *entry = RowMeta {
                    partition_start: start,
                    partition_end: end,
                    peer_start: group_start,
                    peer_end: group_end,
                    rank,
                    dense_rank,
                };
            }
            group_start = group_end;
            dense_rank += 1;
        }
        start = end;
    }
    Ok(meta)
}

/// Returns the effective frame, applying SQL's defaults.
fn effective_frame(spec: &CompiledSpec) -> WindowFrame {
    if let Some(frame) = &spec.frame {
        return *frame;
    }
    if spec.order_by.is_empty() {
        WindowFrame::range(
            FrameBound::UnboundedPreceding,
            FrameBound::UnboundedFollowing,
        )
    } else {
        WindowFrame::range(FrameBound::UnboundedPreceding, FrameBound::CurrentRow)
    }
}

/// Normalizes a bound, rejecting negative offsets.
fn normalize_bound(bound: FrameBound) -> Result<FrameBound, ExecError> {
    match bound {
        FrameBound::Preceding(rows) if rows < 0 => Err(ExecError::Plan(format!(
            "frame starting offset must not be negative: {rows}"
        ))),
        FrameBound::Following(rows) if rows < 0 => Err(ExecError::Plan(format!(
            "frame starting offset must not be negative: {rows}"
        ))),
        FrameBound::Preceding(0) | FrameBound::Following(0) => Ok(FrameBound::CurrentRow),
        other => Ok(other),
    }
}

/// Computes the half-open frame `[start, end)` for one sorted position.
fn frame_bounds(
    spec: &CompiledSpec,
    meta: &RowMeta,
    position: usize,
) -> Result<(usize, usize), ExecError> {
    let frame = effective_frame(spec);
    let start_bound = normalize_bound(frame.start)?;
    let end_bound = normalize_bound(frame.end)?;
    let partition_start = meta.partition_start;
    let partition_end = meta.partition_end;
    match frame.mode {
        FrameMode::Rows => {
            let start = match start_bound {
                FrameBound::UnboundedPreceding => partition_start,
                FrameBound::Preceding(rows) => position
                    .saturating_sub(usize::try_from(rows).unwrap_or(usize::MAX))
                    .max(partition_start),
                FrameBound::CurrentRow => position,
                FrameBound::Following(rows) => position
                    .saturating_add(usize::try_from(rows).unwrap_or(usize::MAX))
                    .min(partition_end),
                FrameBound::UnboundedFollowing => partition_end,
            };
            let end = match end_bound {
                FrameBound::UnboundedPreceding => partition_start,
                FrameBound::Preceding(rows) => position
                    .saturating_sub(usize::try_from(rows).unwrap_or(usize::MAX))
                    .saturating_add(1)
                    .min(partition_end)
                    .max(partition_start),
                FrameBound::CurrentRow => (position + 1).min(partition_end),
                FrameBound::Following(rows) => position
                    .saturating_add(usize::try_from(rows).unwrap_or(usize::MAX))
                    .saturating_add(1)
                    .min(partition_end),
                FrameBound::UnboundedFollowing => partition_end,
            };
            Ok((start, end.max(start)))
        }
        FrameMode::Range => {
            let start = match start_bound {
                FrameBound::UnboundedPreceding => partition_start,
                FrameBound::CurrentRow => meta.peer_start,
                FrameBound::UnboundedFollowing => partition_end,
                FrameBound::Preceding(rows) | FrameBound::Following(rows) => {
                    return Err(ExecError::Unsupported(format!(
                        "RANGE frame offset {rows} is not supported"
                    )));
                }
            };
            let end = match end_bound {
                FrameBound::UnboundedPreceding => partition_start,
                FrameBound::CurrentRow => meta.peer_end,
                FrameBound::UnboundedFollowing => partition_end,
                FrameBound::Preceding(rows) | FrameBound::Following(rows) => {
                    return Err(ExecError::Unsupported(format!(
                        "RANGE frame offset {rows} is not supported"
                    )));
                }
            };
            Ok((start, end.max(start)))
        }
    }
}

/// Evaluates one compiled window function for every sorted position.
fn evaluate_function(
    window: &CompiledWindow,
    sorted: &Batch,
    meta: &[RowMeta],
) -> Result<Vec<Datum>, ExecError> {
    let count = sorted.len();
    let mut out = Vec::with_capacity(count);
    match &window.function {
        CompiledFunction::RowNumber => {
            for (position, entry) in meta.iter().enumerate() {
                out.push(Datum::Int8(
                    i64::try_from(position - entry.partition_start + 1).unwrap_or(i64::MAX),
                ));
            }
        }
        CompiledFunction::Rank => {
            for entry in meta {
                out.push(Datum::Int8(entry.rank));
            }
        }
        CompiledFunction::DenseRank => {
            for entry in meta {
                out.push(Datum::Int8(entry.dense_rank));
            }
        }
        CompiledFunction::PercentRank => {
            for entry in meta {
                let size = entry.partition_end - entry.partition_start;
                let value = if size <= 1 {
                    0.0
                } else {
                    (entry.rank - 1) as f64 / (size - 1) as f64
                };
                out.push(Datum::Float8(value));
            }
        }
        CompiledFunction::CumeDist => {
            for entry in meta {
                let size = entry.partition_end - entry.partition_start;
                out.push(Datum::Float8(
                    (entry.peer_end - entry.partition_start) as f64 / size as f64,
                ));
            }
        }
        CompiledFunction::Ntile(buckets) => {
            let buckets = buckets.eval(sorted)?;
            for (position, entry) in meta.iter().enumerate() {
                let requested = int_at(&buckets, position)?;
                if requested <= 0 {
                    return Err(ExecError::Function(
                        rusty_funcs::FuncError::InvalidArgument(
                            "argument of ntile must be greater than zero".into(),
                        ),
                    ));
                }
                let size =
                    i64::try_from(entry.partition_end - entry.partition_start).unwrap_or(i64::MAX);
                let index = i64::try_from(position - entry.partition_start).unwrap_or(0);
                // PostgreSQL fills the first `size % requested` buckets with
                // one extra row before the rest.
                let base = size / requested;
                let remainder = size % requested;
                let large = remainder.saturating_mul(base + 1);
                let bucket = if index < large {
                    index / (base + 1) + 1
                } else {
                    remainder + (index - large) / base.max(1) + 1
                };
                out.push(Datum::Int4(i32::try_from(bucket).unwrap_or(i32::MAX)));
            }
        }
        CompiledFunction::Lag {
            expr,
            offset,
            default,
        }
        | CompiledFunction::Lead {
            expr,
            offset,
            default,
        } => {
            let lead = matches!(window.function, CompiledFunction::Lead { .. });
            let values = expr.eval(sorted)?;
            let offsets = offset
                .as_ref()
                .map(|offset| offset.eval(sorted))
                .transpose()?;
            let defaults = default
                .as_ref()
                .map(|default| default.eval(sorted))
                .transpose()?;
            for (position, entry) in meta.iter().enumerate() {
                let step = match &offsets {
                    Some(vector) => int_at(vector, position)?,
                    None => 1,
                };
                let target = if lead {
                    i64::try_from(position).unwrap_or(0).saturating_add(step)
                } else {
                    i64::try_from(position).unwrap_or(0).saturating_sub(step)
                };
                let partition_start = i64::try_from(entry.partition_start).unwrap_or(0);
                let partition_end = i64::try_from(entry.partition_end).unwrap_or(0);
                if target >= partition_start && target < partition_end {
                    out.push(
                        values
                            .get(usize::try_from(target).unwrap_or(0))
                            .unwrap_or(Datum::Null),
                    );
                } else {
                    out.push(match &defaults {
                        Some(vector) => vector.get(position).unwrap_or(Datum::Null),
                        None => Datum::Null,
                    });
                }
            }
        }
        CompiledFunction::FirstValue(expr) => {
            let values = expr.eval(sorted)?;
            for (position, _) in meta.iter().enumerate() {
                let (start, end) = frame_bounds(&window.spec, &meta[position], position)?;
                out.push(if start < end {
                    values.get(start).unwrap_or(Datum::Null)
                } else {
                    Datum::Null
                });
            }
        }
        CompiledFunction::LastValue(expr) => {
            let values = expr.eval(sorted)?;
            for (position, _) in meta.iter().enumerate() {
                let (start, end) = frame_bounds(&window.spec, &meta[position], position)?;
                out.push(if start < end {
                    values.get(end - 1).unwrap_or(Datum::Null)
                } else {
                    Datum::Null
                });
            }
        }
        CompiledFunction::NthValue { expr, n } => {
            let values = expr.eval(sorted)?;
            let positions = n.eval(sorted)?;
            for (position, _) in meta.iter().enumerate() {
                let wanted = int_at(&positions, position)?;
                if wanted <= 0 {
                    return Err(ExecError::Function(
                        rusty_funcs::FuncError::InvalidArgument(
                            "argument of nth_value must be greater than zero".into(),
                        ),
                    ));
                }
                let (start, end) = frame_bounds(&window.spec, &meta[position], position)?;
                let target =
                    start.saturating_add(usize::try_from(wanted - 1).unwrap_or(usize::MAX));
                out.push(if target < end {
                    values.get(target).unwrap_or(Datum::Null)
                } else {
                    Datum::Null
                });
            }
        }
        CompiledFunction::Aggregate(aggregate) => {
            let argument_vectors = aggregate
                .args
                .iter()
                .map(|argument| argument.eval(sorted))
                .collect::<Result<Vec<_>, _>>()?;
            let filter_vector = aggregate
                .filter
                .as_ref()
                .map(|filter| filter.eval(sorted))
                .transpose()?;
            for (position, _) in meta.iter().enumerate() {
                let (start, end) = frame_bounds(&window.spec, &meta[position], position)?;
                let mut state = AggregateState::init(aggregate.kind);
                let mut seen = aggregate.distinct.then(std::collections::HashSet::new);
                for row in start..end {
                    if let Some(filter) = &filter_vector {
                        match filter.get(row).unwrap_or(Datum::Null) {
                            Datum::Bool(true) => {}
                            _ => continue,
                        }
                    }
                    let args: Vec<Datum> = argument_vectors
                        .iter()
                        .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                        .collect();
                    if let Some(seen) = &mut seen {
                        if !seen.insert(HashKey::from_row(&args)) {
                            continue;
                        }
                    }
                    state.accumulate(&args).map_err(ExecError::Function)?;
                }
                let mut value = state.finalize().map_err(ExecError::Function)?;
                if !value.is_null()
                    && aggregate.result_type != OID_INVALID
                    && aggregate.result_type != OID_ANY_VALUE
                    && value.type_oid() != aggregate.result_type
                {
                    value = cast(&value, aggregate.result_type).map_err(ExecError::Function)?;
                }
                out.push(value);
            }
        }
    }
    Ok(out)
}

/// Extracts an integer from a vector row.
fn int_at(vector: &Vector, row: usize) -> Result<i64, ExecError> {
    match vector.get(row).unwrap_or(Datum::Null) {
        Datum::Null => Ok(0),
        Datum::Int2(value) => Ok(i64::from(value)),
        Datum::Int4(value) => Ok(i64::from(value)),
        Datum::Int8(value) => Ok(value),
        other => Err(ExecError::Type(format!(
            "expected integer, got {}",
            other.type_name()
        ))),
    }
}

/// Compiles a window specification against an input layout.
fn compile_spec(
    compiler: &Compiler,
    layout: &crate::expr::Layout,
    spec: &WindowSpec,
) -> Result<CompiledSpec, ExecError> {
    Ok(CompiledSpec {
        partition_by: spec
            .partition_by
            .iter()
            .map(|expression| compiler.expr(layout, expression))
            .collect::<Result<Vec<_>, _>>()?,
        order_by: spec
            .order_by
            .iter()
            .map(|key| {
                Ok(CompiledOrderKey {
                    expr: compiler.expr(layout, &key.expr)?,
                    ascending: key.ascending,
                    nulls_first: key.nulls_first,
                })
            })
            .collect::<Result<Vec<_>, ExecError>>()?,
        frame: spec.frame,
    })
}

/// Compiles one window expression.
fn compile_window(
    compiler: &Compiler,
    layout: &crate::expr::Layout,
    window: &WindowExpr,
) -> Result<CompiledWindow, ExecError> {
    let spec = compile_spec(compiler, layout, &window.spec)?;
    let function = match &window.function {
        WindowFunction::RowNumber => CompiledFunction::RowNumber,
        WindowFunction::Rank => CompiledFunction::Rank,
        WindowFunction::DenseRank => CompiledFunction::DenseRank,
        WindowFunction::PercentRank => CompiledFunction::PercentRank,
        WindowFunction::CumeDist => CompiledFunction::CumeDist,
        WindowFunction::Ntile(buckets) => CompiledFunction::Ntile(compiler.expr(layout, buckets)?),
        WindowFunction::Lag {
            expr,
            offset,
            default,
        } => CompiledFunction::Lag {
            expr: compiler.expr(layout, expr)?,
            offset: offset
                .as_ref()
                .map(|offset| compiler.expr(layout, offset))
                .transpose()?,
            default: default
                .as_ref()
                .map(|default| compiler.expr(layout, default))
                .transpose()?,
        },
        WindowFunction::Lead {
            expr,
            offset,
            default,
        } => CompiledFunction::Lead {
            expr: compiler.expr(layout, expr)?,
            offset: offset
                .as_ref()
                .map(|offset| compiler.expr(layout, offset))
                .transpose()?,
            default: default
                .as_ref()
                .map(|default| compiler.expr(layout, default))
                .transpose()?,
        },
        WindowFunction::FirstValue(expr) => {
            CompiledFunction::FirstValue(compiler.expr(layout, expr)?)
        }
        WindowFunction::LastValue(expr) => {
            CompiledFunction::LastValue(compiler.expr(layout, expr)?)
        }
        WindowFunction::NthValue { expr, n } => CompiledFunction::NthValue {
            expr: compiler.expr(layout, expr)?,
            n: compiler.expr(layout, n)?,
        },
        WindowFunction::Aggregate(aggregate) => {
            CompiledFunction::Aggregate(compiler.aggregate(layout, aggregate)?)
        }
    };
    Ok(CompiledWindow {
        function,
        spec,
        result_type: window.result_type(),
    })
}

/// Compiles a window aggregate over `input`.
pub(crate) fn compile(
    compiler: &Compiler,
    input: &rusty_planner::plan::Plan,
    windows: &[WindowExpr],
) -> Result<Box<dyn ExecNode>, ExecError> {
    let input_node = compiler.compile_plan(input)?;
    let layout = compiler.layout_of(input)?;
    let compiled = windows
        .iter()
        .map(|window| compile_window(compiler, &layout, window))
        .collect::<Result<Vec<_>, _>>()?;
    let mut schema = layout.as_plan_columns();
    for (index, window) in compiled.iter().enumerate() {
        let name = if windows[index].name.is_empty() {
            format!("window{}", index + 1)
        } else {
            windows[index].name.clone()
        };
        schema.push(PlanColumn::new(name, window.result_type));
    }
    let input_types = input
        .schema()
        .iter()
        .map(|column| column.type_oid)
        .collect();
    Ok(Box::new(WindowAggNode {
        input: input_node,
        input_types,
        schema,
        windows: compiled,
        registry: compiler.registry(),
        output: None,
        position: 0,
        batch_size: compiler.batch_size(),
        memory: compiler.memory_account("window aggregate", compiler.work_mem()),
    }))
}
