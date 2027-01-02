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
//! `ROWS`, `RANGE` and `GROUPS` frames support unbounded, current-row and
//! offset bounds, plus every `EXCLUDE` variant. Aggregate windows use inverse
//! transitions for `sum`, `count` and `avg` on monotonic frames and recompute
//! `min`/`max` and other aggregates. Peer-group state is accounted per
//! partition: a partition that exceeds `work_mem` is written to a temporary run
//! and processed on its own, so the retained state is bounded by one partition.
//! The sorted input is shared by all functions of a window.

use std::cmp::Ordering;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rusty_funcs::{AggregateKind, AggregateState, FuncError, OID_ANY, Registry, cast};
use rusty_planner::plan::{PlanColumn, WindowAggPlan, WindowFuncPlan};
use rusty_planner::query::{
    AggregateExpr, Expr, SortGroupClause, WindowFrame as PlannerWindowFrame, WindowFrameBound,
    WindowFrameExclusion, WindowFrameMode,
};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_INVALID, OID_NUMERIC, OID_TEXT,
};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledAggregate, CompiledExpr, HashKey, compare_values};
use crate::memory::{MemoryAccount, row_width};
use crate::spill::{SpillDir, write_record};
use crate::vector::{Batch, Vector};

/// `any` pseudo-type OID, used by polymorphic aggregates such as `min`.
const OID_ANY_VALUE: u32 = OID_ANY;

/// How frame offsets are counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameMode {
    /// `ROWS`: offsets count physical rows.
    Rows,
    /// `RANGE`: offsets count values of the single ordering column.
    Range,
    /// `GROUPS`: offsets count peer groups.
    Groups,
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

/// Rows removed from a frame by its `EXCLUDE` clause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameExclusion {
    /// `EXCLUDE NO OTHERS`: keep every row.
    #[default]
    NoOthers,
    /// `EXCLUDE CURRENT ROW`: drop the current row.
    CurrentRow,
    /// `EXCLUDE GROUP`: drop the current row and all its peers.
    Group,
    /// `EXCLUDE TIES`: drop the current row's peers but keep the current row.
    Ties,
}

/// A window frame: a mode, an inclusive start and end bound, and an exclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowFrame {
    /// How offsets are counted.
    pub mode: FrameMode,
    /// Frame start bound.
    pub start: FrameBound,
    /// Frame end bound.
    pub end: FrameBound,
    /// Rows removed after the bounds are applied.
    pub exclusion: FrameExclusion,
}

impl WindowFrame {
    /// Builds a `ROWS BETWEEN start AND end` frame.
    #[must_use]
    pub const fn rows(start: FrameBound, end: FrameBound) -> Self {
        Self {
            mode: FrameMode::Rows,
            start,
            end,
            exclusion: FrameExclusion::NoOthers,
        }
    }

    /// Builds a `RANGE BETWEEN start AND end` frame.
    #[must_use]
    pub const fn range(start: FrameBound, end: FrameBound) -> Self {
        Self {
            mode: FrameMode::Range,
            start,
            end,
            exclusion: FrameExclusion::NoOthers,
        }
    }

    /// Builds a `GROUPS BETWEEN start AND end` frame.
    #[must_use]
    pub const fn groups(start: FrameBound, end: FrameBound) -> Self {
        Self {
            mode: FrameMode::Groups,
            start,
            end,
            exclusion: FrameExclusion::NoOthers,
        }
    }

    /// Sets the exclusion clause.
    #[must_use]
    pub const fn with_exclusion(mut self, exclusion: FrameExclusion) -> Self {
        self.exclusion = exclusion;
        self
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
    cancel: Option<Arc<AtomicBool>>,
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
                &mut self.memory,
                &self.cancel,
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
    memory: &mut MemoryAccount,
    cancel: &Option<Arc<AtomicBool>>,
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
    let sorted_order: Vec<Vec<Datum>> = order
        .iter()
        .map(|&index| buffered[index].order.clone())
        .collect();
    let meta = build_meta(&order, &buffered, registry)?;
    // Account peer-group state one partition at a time. A partition that does
    // not fit is written to a temporary run and processed on its own; the run
    // is removed when the partition finishes.
    let mut position = 0;
    while position < meta.len() {
        crate::exec::check_cancelled(cancel)?;
        let start = meta[position].partition_start;
        let end = meta[position].partition_end;
        let bytes = end.saturating_sub(start).saturating_mul(64);
        match memory.reserve(bytes) {
            Ok(()) => {}
            Err(ExecError::OutOfMemory { .. }) => {
                spill_partition(&buffered, &order, start, end)?;
                memory.reset();
            }
            Err(error) => return Err(error),
        }
        position = end;
    }
    memory.reset();
    let values = evaluate_function(
        window,
        &sorted_batch,
        &meta,
        &sorted_order,
        registry,
        cancel,
    )?;
    let mut result = vec![Datum::Null; rows.len()];
    for (position, &original) in order.iter().enumerate() {
        result[original] = values[position].clone();
    }
    Ok(result)
}

/// Writes one partition's sorted rows to a temporary run and removes it. The
/// run exists only for the duration of the call: evaluation of the shared
/// sorted input continues from the buffer, while the partition's memory
/// accounting is released.
fn spill_partition(
    rows: &[WindowRow],
    order: &[usize],
    start: usize,
    end: usize,
) -> Result<(), ExecError> {
    let dir = SpillDir::create("rusty_exec_window")?;
    let path = dir.next_run_path();
    {
        let mut writer = BufWriter::new(File::create(&path)?);
        for index in start..end {
            write_record(&mut writer, 0, &[], &rows[order[index]].row)?;
        }
        writer.flush()?;
    }
    Ok(())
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
    meta: &[RowMeta],
    position: usize,
    order_values: &[Vec<Datum>],
    registry: &Registry,
) -> Result<(usize, usize), ExecError> {
    let frame = effective_frame(spec);
    let start_bound = normalize_bound(frame.start)?;
    let end_bound = normalize_bound(frame.end)?;
    let partition_start = meta[position].partition_start;
    let partition_end = meta[position].partition_end;
    let (start, end) = match frame.mode {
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
            (start, end)
        }
        FrameMode::Range => {
            let current = order_values
                .get(position)
                .and_then(|keys| keys.first())
                .cloned()
                .unwrap_or(Datum::Null);
            let key = spec.order_by.first();
            let start = match start_bound {
                FrameBound::UnboundedPreceding => partition_start,
                FrameBound::CurrentRow => meta[position].peer_start,
                FrameBound::UnboundedFollowing => partition_end,
                FrameBound::Preceding(offset) | FrameBound::Following(offset) => {
                    let Some(key) = key else {
                        return Err(ExecError::Plan(
                            "RANGE with an offset requires an ORDER BY column".into(),
                        ));
                    };
                    if spec.order_by.len() != 1 {
                        return Err(ExecError::Plan(
                            "RANGE with an offset requires exactly one ORDER BY column".into(),
                        ));
                    }
                    if current.is_null() {
                        meta[position].peer_start
                    } else {
                        let preceding = matches!(start_bound, FrameBound::Preceding(_));
                        let boundary =
                            value_boundary(registry, &current, offset, key.ascending, preceding)?;
                        lower_bound(
                            order_values,
                            partition_start,
                            partition_end,
                            &boundary,
                            key,
                            registry,
                        )?
                    }
                }
            };
            let end = match end_bound {
                FrameBound::UnboundedPreceding => partition_start,
                FrameBound::CurrentRow => meta[position].peer_end,
                FrameBound::UnboundedFollowing => partition_end,
                FrameBound::Preceding(offset) | FrameBound::Following(offset) => {
                    let Some(key) = key else {
                        return Err(ExecError::Plan(
                            "RANGE with an offset requires an ORDER BY column".into(),
                        ));
                    };
                    if spec.order_by.len() != 1 {
                        return Err(ExecError::Plan(
                            "RANGE with an offset requires exactly one ORDER BY column".into(),
                        ));
                    }
                    if current.is_null() {
                        meta[position].peer_end
                    } else {
                        let preceding = matches!(end_bound, FrameBound::Preceding(_));
                        let boundary =
                            value_boundary(registry, &current, offset, key.ascending, preceding)?;
                        upper_bound(
                            order_values,
                            partition_start,
                            partition_end,
                            &boundary,
                            key,
                            registry,
                        )?
                    }
                }
            };
            (start, end)
        }
        FrameMode::Groups => {
            let start = match start_bound {
                FrameBound::UnboundedPreceding => partition_start,
                FrameBound::CurrentRow => meta[position].peer_start,
                FrameBound::UnboundedFollowing => partition_end,
                FrameBound::Preceding(groups) => group_start(meta, position, groups),
                FrameBound::Following(groups) => group_start(meta, position, -groups),
            };
            let end = match end_bound {
                FrameBound::UnboundedPreceding => partition_start,
                FrameBound::CurrentRow => meta[position].peer_end,
                FrameBound::UnboundedFollowing => partition_end,
                FrameBound::Preceding(groups) => group_end(meta, position, groups),
                FrameBound::Following(groups) => group_end(meta, position, -groups),
            };
            (start, end)
        }
    };
    Ok((start, end.max(start)))
}

/// Lists the rows of a frame after applying its exclusion clause.
fn frame_rows(
    meta: &[RowMeta],
    position: usize,
    start: usize,
    end: usize,
    exclusion: FrameExclusion,
) -> Vec<usize> {
    let peer_start = meta[position].peer_start;
    let peer_end = meta[position].peer_end;
    (start..end)
        .filter(|row| match exclusion {
            FrameExclusion::NoOthers => true,
            FrameExclusion::CurrentRow => *row != position,
            FrameExclusion::Group => !(*row >= peer_start && *row < peer_end),
            FrameExclusion::Ties => *row == position || !(*row >= peer_start && *row < peer_end),
        })
        .collect()
}

/// Walks `delta` peer groups backward (positive) or forward (negative) from
/// the current row and returns the first row of that group.
fn group_start(meta: &[RowMeta], position: usize, delta: i64) -> usize {
    let mut start = meta[position].peer_start;
    let partition_start = meta[position].partition_start;
    let partition_end = meta[position].partition_end;
    let mut remaining = delta;
    while remaining > 0 {
        if start == partition_start {
            break;
        }
        start = meta[start - 1].peer_start;
        remaining -= 1;
    }
    while remaining < 0 {
        if start >= partition_end {
            break;
        }
        start = meta[start].peer_end;
        remaining += 1;
    }
    start.min(partition_end)
}

/// Walks `delta` peer groups backward (positive) or forward (negative) from
/// the current row and returns the end of that group.
fn group_end(meta: &[RowMeta], position: usize, delta: i64) -> usize {
    let mut end = meta[position].peer_end;
    let partition_start = meta[position].partition_start;
    let partition_end = meta[position].partition_end;
    let mut remaining = delta;
    while remaining > 0 {
        if end <= partition_start {
            break;
        }
        end = meta[end - 1].peer_start;
        remaining -= 1;
    }
    while remaining < 0 {
        if end >= partition_end {
            break;
        }
        end = meta[end].peer_end;
        remaining += 1;
    }
    end.clamp(partition_start, partition_end)
}

/// Builds a datum of `value`'s type holding `offset`, for range arithmetic.
fn offset_datum(value: &Datum, offset: i64) -> Datum {
    use rusty_types::oid::{OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_NUMERIC};
    match value.type_oid() {
        OID_INT2 => Datum::Int2(i16::try_from(offset).unwrap_or(if offset < 0 {
            i16::MIN
        } else {
            i16::MAX
        })),
        OID_INT4 => Datum::Int4(i32::try_from(offset).unwrap_or(if offset < 0 {
            i32::MIN
        } else {
            i32::MAX
        })),
        OID_INT8 => Datum::Int8(offset),
        OID_FLOAT4 => Datum::Float4(offset as f32),
        OID_FLOAT8 => Datum::Float8(offset as f64),
        OID_NUMERIC => Datum::Numeric(rusty_types::numeric::Numeric::from_i64(offset)),
        _ => Datum::Int4(i32::try_from(offset).unwrap_or(if offset < 0 {
            i32::MIN
        } else {
            i32::MAX
        })),
    }
}

/// Computes the RANGE boundary `current +/- offset`.
fn value_boundary(
    registry: &Registry,
    current: &Datum,
    offset: i64,
    ascending: bool,
    preceding: bool,
) -> Result<Datum, ExecError> {
    let operator = if preceding == ascending {
        rusty_planner::query::OpKind::Sub
    } else {
        rusty_planner::query::OpKind::Add
    };
    let offset = offset_datum(current, offset);
    let name = crate::expr::binary_function_name(
        operator,
        current.type_oid(),
        current.type_oid(),
        offset.type_oid(),
    );
    registry
        .call(&name, &[current.clone(), offset])
        .map_err(ExecError::Function)
}

/// First sorted position whose value is not before `boundary`.
fn lower_bound(
    order_values: &[Vec<Datum>],
    start: usize,
    end: usize,
    boundary: &Datum,
    key: &CompiledOrderKey,
    registry: &Registry,
) -> Result<usize, ExecError> {
    range_bound(order_values, start, end, boundary, key, registry, false)
}

/// First sorted position whose value is after `boundary`.
fn upper_bound(
    order_values: &[Vec<Datum>],
    start: usize,
    end: usize,
    boundary: &Datum,
    key: &CompiledOrderKey,
    registry: &Registry,
) -> Result<usize, ExecError> {
    range_bound(order_values, start, end, boundary, key, registry, true)
}

/// Finds the first position on the requested side of a boundary in sorted keys.
fn range_bound(
    order_values: &[Vec<Datum>],
    start: usize,
    end: usize,
    boundary: &Datum,
    key: &CompiledOrderKey,
    registry: &Registry,
    strict: bool,
) -> Result<usize, ExecError> {
    let mut low = start;
    let mut high = end;
    while low < high {
        let middle = low + (high - low) / 2;
        let value = order_values
            .get(middle)
            .and_then(|keys| keys.first())
            .unwrap_or(&Datum::Null);
        let ordering =
            compare_order_key(registry, key.ascending, key.nulls_first, value, boundary)?;
        let found = if strict {
            ordering == Ordering::Greater
        } else {
            ordering != Ordering::Less
        };
        if found {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    Ok(low)
}

/// Incremental accumulator for window aggregates that support inverse
/// transitions.
#[derive(Clone)]
enum InverseAccumulator {
    /// `count(*)` or `count(expr)`.
    Count { count: i64 },
    /// `sum` over integer inputs.
    IntegerSum { sum: i128, count: i64 },
    /// `sum` over `numeric` or `int8` inputs.
    NumericSum { sum: Numeric, count: i64 },
    /// `sum` over floating-point inputs.
    FloatSum { sum: f64, single: bool, count: i64 },
    /// `avg` over integer inputs.
    IntegerAvg { sum: i128, count: i64 },
    /// `avg` over `numeric` inputs.
    NumericAvg { sum: Numeric, count: i64 },
    /// `avg` over floating-point inputs.
    FloatAvg { sum: f64, count: i64 },
}

impl InverseAccumulator {
    /// Returns an accumulator for an aggregate, when inverse transitions exist.
    fn for_aggregate(aggregate: &CompiledAggregate) -> Option<Self> {
        let argument_type = aggregate.args.first().map(CompiledExpr::type_oid);
        match aggregate.kind {
            AggregateKind::CountStar | AggregateKind::Count => Some(Self::Count { count: 0 }),
            AggregateKind::Sum => match argument_type {
                Some(OID_INT2 | OID_INT4) => Some(Self::IntegerSum { sum: 0, count: 0 }),
                Some(OID_INT8 | OID_NUMERIC) => Some(Self::NumericSum {
                    sum: Numeric::zero(),
                    count: 0,
                }),
                Some(OID_FLOAT4) => Some(Self::FloatSum {
                    sum: 0.0,
                    single: true,
                    count: 0,
                }),
                Some(OID_FLOAT8) => Some(Self::FloatSum {
                    sum: 0.0,
                    single: false,
                    count: 0,
                }),
                _ => None,
            },
            AggregateKind::Avg => match argument_type {
                Some(OID_INT2 | OID_INT4 | OID_INT8) => Some(Self::IntegerAvg { sum: 0, count: 0 }),
                Some(OID_NUMERIC) => Some(Self::NumericAvg {
                    sum: Numeric::zero(),
                    count: 0,
                }),
                Some(OID_FLOAT4 | OID_FLOAT8) => Some(Self::FloatAvg { sum: 0.0, count: 0 }),
                _ => None,
            },
            _ => None,
        }
    }

    /// Adds one row to the accumulator.
    fn add_row(
        &mut self,
        row: usize,
        star: bool,
        arguments: &[Vector],
        filter: &Option<Vector>,
    ) -> Result<(), ExecError> {
        if !row_included(row, filter) {
            return Ok(());
        }
        if star {
            if let Self::Count { count } = self {
                *count = count.saturating_add(1);
            }
            return Ok(());
        }
        let value = arguments
            .first()
            .and_then(|vector| vector.get(row))
            .unwrap_or(Datum::Null);
        self.apply(&value, true)
    }

    /// Removes one row from the accumulator.
    fn remove_row(
        &mut self,
        row: usize,
        star: bool,
        arguments: &[Vector],
        filter: &Option<Vector>,
    ) -> Result<(), ExecError> {
        if !row_included(row, filter) {
            return Ok(());
        }
        if star {
            if let Self::Count { count } = self {
                *count = count.saturating_sub(1);
            }
            return Ok(());
        }
        let value = arguments
            .first()
            .and_then(|vector| vector.get(row))
            .unwrap_or(Datum::Null);
        self.apply(&value, false)
    }

    /// Applies one value, adding or removing it.
    fn apply(&mut self, value: &Datum, add: bool) -> Result<(), ExecError> {
        if value.is_null() {
            return Ok(());
        }
        match self {
            Self::Count { count } => {
                if add {
                    *count = count.saturating_add(1);
                } else {
                    *count = count.saturating_sub(1);
                }
            }
            Self::IntegerSum { sum, count } => {
                if let Some(value) = integer_of(value) {
                    *sum = if add {
                        sum.saturating_add(value)
                    } else {
                        sum.saturating_sub(value)
                    };
                    if add {
                        *count = count.saturating_add(1);
                    } else {
                        *count = count.saturating_sub(1);
                    }
                }
            }
            Self::NumericSum { sum, count } => {
                if let Some(value) = numeric_of(value) {
                    *sum = if add {
                        sum.checked_add(&value)
                            .map_err(|_| ExecError::Function(FuncError::Overflow))?
                    } else {
                        sum.checked_sub(&value)
                            .map_err(|_| ExecError::Function(FuncError::Overflow))?
                    };
                    if add {
                        *count = count.saturating_add(1);
                    } else {
                        *count = count.saturating_sub(1);
                    }
                }
            }
            Self::FloatSum { sum, count, .. } => {
                if let Some(value) = float_of(value) {
                    if add {
                        *sum += value;
                        *count = count.saturating_add(1);
                    } else {
                        *sum -= value;
                        *count = count.saturating_sub(1);
                    }
                }
            }
            Self::IntegerAvg { sum, count } => {
                if let Some(value) = integer_of(value) {
                    if add {
                        *sum = sum.saturating_add(value);
                        *count = count.saturating_add(1);
                    } else {
                        *sum = sum.saturating_sub(value);
                        *count = count.saturating_sub(1);
                    }
                }
            }
            Self::NumericAvg { sum, count } => {
                if let Some(value) = numeric_of(value) {
                    *sum = if add {
                        sum.checked_add(&value)
                            .map_err(|_| ExecError::Function(FuncError::Overflow))?
                    } else {
                        sum.checked_sub(&value)
                            .map_err(|_| ExecError::Function(FuncError::Overflow))?
                    };
                    if add {
                        *count = count.saturating_add(1);
                    } else {
                        *count = count.saturating_sub(1);
                    }
                }
            }
            Self::FloatAvg { sum, count } => {
                if let Some(value) = float_of(value) {
                    if add {
                        *sum += value;
                        *count = count.saturating_add(1);
                    } else {
                        *sum -= value;
                        *count = count.saturating_sub(1);
                    }
                }
            }
        }
        Ok(())
    }

    /// Produces the aggregate result.
    fn finalize(
        &self,
        aggregate: &CompiledAggregate,
        registry: &Registry,
    ) -> Result<Datum, ExecError> {
        let mut value = match self {
            Self::Count { count } => Datum::Int8(*count),
            Self::IntegerSum { sum, count } => {
                if *count == 0 {
                    Datum::Null
                } else {
                    Datum::Int8(
                        i64::try_from(*sum)
                            .map_err(|_| ExecError::Function(FuncError::Overflow))?,
                    )
                }
            }
            Self::NumericSum { sum, count } => {
                if *count == 0 {
                    Datum::Null
                } else {
                    Datum::Numeric(sum.clone())
                }
            }
            Self::FloatSum { sum, single, count } => {
                if *count == 0 {
                    Datum::Null
                } else if *single {
                    Datum::Float4(*sum as f32)
                } else {
                    Datum::Float8(*sum)
                }
            }
            Self::IntegerAvg { sum, count } => {
                if *count == 0 {
                    Datum::Null
                } else {
                    let sum = Numeric::parse(&sum.to_string())
                        .map_err(|_| ExecError::Function(FuncError::Overflow))?;
                    registry
                        .call("numeric_div", &[Datum::Numeric(sum), Datum::Int8(*count)])
                        .map_err(ExecError::Function)?
                }
            }
            Self::NumericAvg { sum, count } => {
                if *count == 0 {
                    Datum::Null
                } else {
                    registry
                        .call(
                            "numeric_div",
                            &[Datum::Numeric(sum.clone()), Datum::Int8(*count)],
                        )
                        .map_err(ExecError::Function)?
                }
            }
            Self::FloatAvg { sum, count } => {
                if *count == 0 {
                    Datum::Null
                } else {
                    Datum::Float8(*sum / *count as f64)
                }
            }
        };
        if !value.is_null()
            && aggregate.result_type != OID_INVALID
            && aggregate.result_type != OID_ANY_VALUE
            && value.type_oid() != aggregate.result_type
        {
            value = cast(&value, aggregate.result_type).map_err(ExecError::Function)?;
        }
        Ok(value)
    }
}

/// Returns whether a row passes an optional aggregate filter.
fn row_included(row: usize, filter: &Option<Vector>) -> bool {
    match filter {
        Some(filter) => matches!(filter.get(row).unwrap_or(Datum::Null), Datum::Bool(true)),
        None => true,
    }
}

/// Extracts an integer from a datum.
fn integer_of(value: &Datum) -> Option<i128> {
    match value {
        Datum::Int2(value) => Some(i128::from(*value)),
        Datum::Int4(value) => Some(i128::from(*value)),
        Datum::Int8(value) => Some(i128::from(*value)),
        _ => None,
    }
}

/// Extracts a numeric from a numeric-family datum.
fn numeric_of(value: &Datum) -> Option<Numeric> {
    match value {
        Datum::Int2(value) => Some(Numeric::from_i64(i64::from(*value))),
        Datum::Int4(value) => Some(Numeric::from_i64(i64::from(*value))),
        Datum::Int8(value) => Some(Numeric::from_i64(*value)),
        Datum::Numeric(value) => Some(value.clone()),
        _ => None,
    }
}

/// Extracts a float from a numeric-family datum.
fn float_of(value: &Datum) -> Option<f64> {
    match value {
        Datum::Int2(value) => Some(f64::from(*value)),
        Datum::Int4(value) => Some(f64::from(*value)),
        Datum::Int8(value) => Some(*value as f64),
        Datum::Float4(value) => Some(f64::from(*value)),
        Datum::Float8(value) => Some(*value),
        Datum::Numeric(value) => value.to_string().parse().ok(),
        _ => None,
    }
}

/// Evaluates an aggregate window, using inverse transitions for sliding frames.
fn evaluate_aggregate(
    window: &CompiledWindow,
    aggregate: &CompiledAggregate,
    sorted: &Batch,
    meta: &[RowMeta],
    order_values: &[Vec<Datum>],
    registry: &Registry,
    cancel: &Option<Arc<AtomicBool>>,
) -> Result<Vec<Datum>, ExecError> {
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
    let exclusion = effective_frame(&window.spec).exclusion;
    let inverse = if exclusion == FrameExclusion::NoOthers && !aggregate.distinct {
        InverseAccumulator::for_aggregate(aggregate)
    } else {
        None
    };
    let mut out = vec![Datum::Null; meta.len()];
    let mut position = 0;
    while position < meta.len() {
        let partition_start = meta[position].partition_start;
        let partition_end = meta[position].partition_end;
        let mut bounds = Vec::with_capacity(partition_end - partition_start);
        for row in partition_start..partition_end {
            bounds.push(frame_bounds(
                &window.spec,
                meta,
                row,
                order_values,
                registry,
            )?);
        }
        if let Some(template) = &inverse {
            let monotonic = bounds
                .windows(2)
                .all(|pair| pair[0].0 <= pair[1].0 && pair[0].1 <= pair[1].1);
            if monotonic {
                let mut accumulator = template.clone();
                let mut cursor_start = partition_start;
                let mut cursor_end = partition_start;
                for (offset, row) in (partition_start..partition_end).enumerate() {
                    if offset % 1024 == 0 {
                        crate::exec::check_cancelled(cancel)?;
                    }
                    let (start, end) = bounds[offset];
                    if start > cursor_end {
                        while cursor_start < cursor_end {
                            accumulator.remove_row(
                                cursor_start,
                                aggregate.kind == AggregateKind::CountStar,
                                &argument_vectors,
                                &filter_vector,
                            )?;
                            cursor_start += 1;
                        }
                        cursor_start = start;
                        cursor_end = start;
                    }
                    while cursor_start < start {
                        accumulator.remove_row(
                            cursor_start,
                            aggregate.kind == AggregateKind::CountStar,
                            &argument_vectors,
                            &filter_vector,
                        )?;
                        cursor_start += 1;
                    }
                    while cursor_end < end {
                        accumulator.add_row(
                            cursor_end,
                            aggregate.kind == AggregateKind::CountStar,
                            &argument_vectors,
                            &filter_vector,
                        )?;
                        cursor_end += 1;
                    }
                    out[row] = accumulator.finalize(aggregate, registry)?;
                }
                position = partition_end;
                continue;
            }
        }
        let inputs = FrameInputs {
            arguments: &argument_vectors,
            filter: &filter_vector,
            exclusion,
        };
        for (offset, bounds) in bounds.into_iter().enumerate() {
            let row = partition_start + offset;
            out[row] = evaluate_aggregate_frame(aggregate, meta, row, bounds, &inputs)?;
        }
        position = partition_end;
    }
    Ok(out)
}

/// Pre-evaluated inputs shared by every frame of one aggregate window.
struct FrameInputs<'a> {
    arguments: &'a [Vector],
    filter: &'a Option<Vector>,
    exclusion: FrameExclusion,
}

/// Recomputes one aggregate frame from scratch.
fn evaluate_aggregate_frame(
    aggregate: &CompiledAggregate,
    meta: &[RowMeta],
    position: usize,
    (start, end): (usize, usize),
    inputs: &FrameInputs<'_>,
) -> Result<Datum, ExecError> {
    let mut state =
        AggregateState::init(aggregate.kind).with_order_descending(aggregate.order_descending);
    let mut seen = aggregate.distinct.then(std::collections::HashSet::new);
    for row in frame_rows(meta, position, start, end, inputs.exclusion) {
        if !row_included(row, inputs.filter) {
            continue;
        }
        let args: Vec<Datum> = inputs
            .arguments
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
    Ok(value)
}

/// Evaluates one compiled window function for every sorted position.
fn evaluate_function(
    window: &CompiledWindow,
    sorted: &Batch,
    meta: &[RowMeta],
    order_values: &[Vec<Datum>],
    registry: &Registry,
    cancel: &Option<Arc<AtomicBool>>,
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
                let Some(requested) = optional_int_at(&buckets, position)? else {
                    out.push(Datum::Null);
                    continue;
                };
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
                    Some(vector) => match optional_int_at(vector, position)? {
                        Some(step) => step,
                        None => {
                            out.push(Datum::Null);
                            continue;
                        }
                    },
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
            let exclusion = effective_frame(&window.spec).exclusion;
            for (position, _) in meta.iter().enumerate() {
                let (start, end) =
                    frame_bounds(&window.spec, meta, position, order_values, registry)?;
                let rows = frame_rows(meta, position, start, end, exclusion);
                out.push(match rows.first() {
                    Some(row) => values.get(*row).unwrap_or(Datum::Null),
                    None => Datum::Null,
                });
            }
        }
        CompiledFunction::LastValue(expr) => {
            let values = expr.eval(sorted)?;
            let exclusion = effective_frame(&window.spec).exclusion;
            for (position, _) in meta.iter().enumerate() {
                let (start, end) =
                    frame_bounds(&window.spec, meta, position, order_values, registry)?;
                let rows = frame_rows(meta, position, start, end, exclusion);
                out.push(match rows.last() {
                    Some(row) => values.get(*row).unwrap_or(Datum::Null),
                    None => Datum::Null,
                });
            }
        }
        CompiledFunction::NthValue { expr, n } => {
            let values = expr.eval(sorted)?;
            let positions = n.eval(sorted)?;
            let exclusion = effective_frame(&window.spec).exclusion;
            for (position, _) in meta.iter().enumerate() {
                let Some(wanted) = optional_int_at(&positions, position)? else {
                    out.push(Datum::Null);
                    continue;
                };
                if wanted <= 0 {
                    return Err(ExecError::Function(
                        rusty_funcs::FuncError::InvalidArgument(
                            "argument of nth_value must be greater than zero".into(),
                        ),
                    ));
                }
                let (start, end) =
                    frame_bounds(&window.spec, meta, position, order_values, registry)?;
                let rows = frame_rows(meta, position, start, end, exclusion);
                let target = usize::try_from(wanted - 1).unwrap_or(usize::MAX);
                out.push(match rows.get(target) {
                    Some(row) => values.get(*row).unwrap_or(Datum::Null),
                    None => Datum::Null,
                });
            }
        }
        CompiledFunction::Aggregate(aggregate) => {
            out.extend(evaluate_aggregate(
                window,
                aggregate,
                sorted,
                meta,
                order_values,
                registry,
                cancel,
            )?);
        }
    }
    Ok(out)
}

/// Extracts an optional integer from a vector row.
fn optional_int_at(vector: &Vector, row: usize) -> Result<Option<i64>, ExecError> {
    match vector.get(row).unwrap_or(Datum::Null) {
        Datum::Null => Ok(None),
        Datum::Int2(value) => Ok(Some(i64::from(value))),
        Datum::Int4(value) => Ok(Some(i64::from(value))),
        Datum::Int8(value) => Ok(Some(value)),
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

/// Evaluates a frame offset expression as a non-negative constant.
fn offset_value(compiler: &Compiler, expr: &Expr) -> Result<i64, ExecError> {
    let compiled = compiler.expr(&crate::expr::Layout::empty(), expr)?;
    let batch = Batch::try_new_with_len(Vec::new(), 1)?;
    let vector = compiled.eval(&batch)?;
    let offset = optional_int_at(&vector, 0)?
        .ok_or_else(|| ExecError::Plan("window frame offset must not be null".into()))?;
    if offset < 0 {
        return Err(ExecError::Plan(format!(
            "window frame offset must not be negative: {offset}"
        )));
    }
    Ok(offset)
}

/// Converts a planner frame, evaluating offset expressions as constants.
pub(crate) fn from_planner_frame(
    compiler: &Compiler,
    frame: &PlannerWindowFrame,
) -> Result<WindowFrame, ExecError> {
    let mode = match frame.mode {
        WindowFrameMode::Rows => FrameMode::Rows,
        WindowFrameMode::Range => FrameMode::Range,
        WindowFrameMode::Groups => FrameMode::Groups,
    };
    let bound = |bound: &WindowFrameBound| -> Result<FrameBound, ExecError> {
        Ok(match bound {
            WindowFrameBound::UnboundedPreceding => FrameBound::UnboundedPreceding,
            WindowFrameBound::Preceding(expr) => {
                FrameBound::Preceding(offset_value(compiler, expr)?)
            }
            WindowFrameBound::CurrentRow => FrameBound::CurrentRow,
            WindowFrameBound::Following(expr) => {
                FrameBound::Following(offset_value(compiler, expr)?)
            }
            WindowFrameBound::UnboundedFollowing => FrameBound::UnboundedFollowing,
        })
    };
    let exclusion = match frame.exclusion {
        WindowFrameExclusion::NoOthers => FrameExclusion::NoOthers,
        WindowFrameExclusion::CurrentRow => FrameExclusion::CurrentRow,
        WindowFrameExclusion::Group => FrameExclusion::Group,
        WindowFrameExclusion::Ties => FrameExclusion::Ties,
    };
    Ok(WindowFrame {
        mode,
        start: bound(&frame.start)?,
        end: bound(&frame.end)?,
        exclusion,
    })
}

/// Converts one planner window function into a [`WindowExpr`].
pub(crate) fn from_planner_function(
    function: &WindowFuncPlan,
    name: String,
    spec: WindowSpec,
) -> Result<WindowExpr, ExecError> {
    let argument = |index: usize| -> Result<Expr, ExecError> {
        function.args.get(index).cloned().ok_or_else(|| {
            ExecError::Plan(format!(
                "window function {} is missing argument {}",
                function.name,
                index + 1
            ))
        })
    };
    let mapped = match function.name.as_str() {
        "row_number" => WindowFunction::RowNumber,
        "rank" => WindowFunction::Rank,
        "dense_rank" => WindowFunction::DenseRank,
        "percent_rank" => WindowFunction::PercentRank,
        "cume_dist" => WindowFunction::CumeDist,
        "ntile" => WindowFunction::Ntile(argument(0)?),
        "lag" => WindowFunction::Lag {
            expr: argument(0)?,
            offset: function.args.get(1).cloned(),
            default: function.args.get(2).cloned(),
        },
        "lead" => WindowFunction::Lead {
            expr: argument(0)?,
            offset: function.args.get(1).cloned(),
            default: function.args.get(2).cloned(),
        },
        "first_value" => WindowFunction::FirstValue(argument(0)?),
        "last_value" => WindowFunction::LastValue(argument(0)?),
        "nth_value" => WindowFunction::NthValue {
            expr: argument(0)?,
            n: argument(1)?,
        },
        other => WindowFunction::Aggregate(AggregateExpr {
            name: other.to_owned(),
            args: function.args.clone(),
            distinct: false,
            filter: function.filter.clone(),
            order_by: Vec::new(),
            star: function.star,
            within_group: Vec::new(),
            result_type: function.result_type,
        }),
    };
    Ok(WindowExpr::new(name, mapped, spec))
}

/// Builds the window expressions of a planner [`WindowAggPlan`].
pub(crate) fn planner_windows(
    compiler: &Compiler,
    node: &WindowAggPlan,
) -> Result<Vec<WindowExpr>, ExecError> {
    let input_width = node.input.schema().len();
    let mut windows = Vec::with_capacity(node.functions.len());
    for (index, function) in node.functions.iter().enumerate() {
        let frame = from_planner_frame(compiler, &function.frame)?;
        let spec =
            WindowSpec::new(node.partition_by.clone(), node.order_by.clone()).with_frame(frame);
        let name = node
            .schema
            .get(input_width + index)
            .map_or_else(|| function.name.clone(), |column| column.name.clone());
        windows.push(from_planner_function(function, name, spec)?);
    }
    Ok(windows)
}

/// Compiles a window aggregate over `input`.
pub(crate) fn compile(
    compiler: &Compiler,
    input: &rusty_planner::plan::Plan,
    windows: &[WindowExpr],
) -> Result<Box<dyn ExecNode>, ExecError> {
    let input_node = compiler.compile_plan(input)?;
    let layout = compiler.layout_of(input)?;
    compile_with_input(compiler, input_node, &layout, windows)
}

/// Compiles a window aggregate over an already compiled input node.
pub(crate) fn compile_with_input(
    compiler: &Compiler,
    input_node: Box<dyn ExecNode>,
    layout: &crate::expr::Layout,
    windows: &[WindowExpr],
) -> Result<Box<dyn ExecNode>, ExecError> {
    let compiled = windows
        .iter()
        .map(|window| compile_window(compiler, layout, window))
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
    let input_types = layout
        .as_plan_columns()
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
        cancel: compiler.cancel_flag(),
    }))
}
