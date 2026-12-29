//! Index-based scan operators.
//!
//! [`IndexScanNode`] turns index conditions into tuple locations, fetches the
//! heap rows through [`TableProvider`] and rechecks every indexable and
//! residual qualifier. [`IndexOnlyScanNode`] reads covered payloads from the
//! index and only touches the heap for visibility when the visibility map does
//! not mark the relation all-visible. [`BitmapIndexScanNode`] produces a
//! deduplicated bitmap that [`BitmapHeapScanNode`] fetches in physical tuple
//! order with recheck.
//!
//! Index conditions are analyzed into a [`KeyRange`] for the single leading
//! index column: equality and `IN` become an equality set, `< <= > >=` become
//! bounds, and anything else leaves the range unbounded (the recheck still
//! enforces it).

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::rc::Rc;

use rusty_funcs::Registry;
use rusty_mvcc::Snapshot;
use rusty_planner::plan::{BitmapHeapScan, BitmapIndexScan, IndexOnlyScan, IndexScan, PlanColumn};
use rusty_planner::query::{Expr, OpKind};
use rusty_types::datum::Datum;
use rusty_types::oid::OID_BYTEA;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout, compare_values};
use crate::index::{GinCondition, GinOperator, IndexProvider, KeyBound, KeyRange, Tid};
use crate::memory::MemoryAccount;
use crate::operators::predicate_mask;
use crate::provider::TableProvider;
use crate::vector::{Batch, Vector};

/// Returns the range-table index referenced by the first column in `exprs`.
fn infer_rte_index(exprs: &[&Expr]) -> usize {
    for expr in exprs {
        let mut vars = Vec::new();
        expr.collect_vars(&mut vars);
        if let Some(var) = vars.first() {
            return var.varno;
        }
    }
    1
}

/// Returns whether an expression is a plain column reference.
fn is_var(expr: &Expr) -> bool {
    matches!(expr, Expr::Var(_))
}

/// Returns whether an expression references no range-table columns.
fn is_constant(expr: &Expr) -> bool {
    expr.referenced_rtes().is_empty()
}

/// Reverses a comparison when the column is on the right-hand side.
fn flip(op: OpKind) -> OpKind {
    match op {
        OpKind::Lt => OpKind::Gt,
        OpKind::LtEq => OpKind::GtEq,
        OpKind::Gt => OpKind::Lt,
        OpKind::GtEq => OpKind::LtEq,
        other => other,
    }
}

/// Evaluates a column-free expression to one datum.
fn eval_constant(compiler: &Compiler, expr: &Expr) -> Result<Datum, ExecError> {
    let compiled = compiler.expr(&Layout::empty(), expr)?;
    let batch = Batch::try_new_with_len(Vec::new(), 1)?;
    let vector = compiled.eval(&batch)?;
    Ok(vector.get(0).unwrap_or(Datum::Null))
}

/// Intersects the equality set with `values`.
fn add_equal(
    range: &mut KeyRange,
    values: Vec<Datum>,
    registry: &Registry,
) -> Result<(), ExecError> {
    match &range.equal {
        None => range.equal = Some(values),
        Some(existing) => {
            let mut intersection = Vec::new();
            for left in existing {
                for right in &values {
                    if compare_values(registry, left, right)? == Ordering::Equal
                        && !intersection.contains(left)
                    {
                        intersection.push(left.clone());
                        break;
                    }
                }
            }
            range.equal = Some(intersection);
        }
    }
    Ok(())
}

/// Tightens the lower bound.
fn tighten_lower(
    range: &mut KeyRange,
    bound: KeyBound,
    registry: &Registry,
) -> Result<(), ExecError> {
    let replace = match &range.lower {
        None => true,
        Some(existing) => match compare_values(registry, &bound.value, &existing.value)? {
            Ordering::Greater => true,
            Ordering::Equal => !bound.inclusive && existing.inclusive,
            Ordering::Less => false,
        },
    };
    if replace {
        range.lower = Some(bound);
    }
    Ok(())
}

/// Tightens the upper bound.
fn tighten_upper(
    range: &mut KeyRange,
    bound: KeyBound,
    registry: &Registry,
) -> Result<(), ExecError> {
    let replace = match &range.upper {
        None => true,
        Some(existing) => match compare_values(registry, &bound.value, &existing.value)? {
            Ordering::Less => true,
            Ordering::Equal => !bound.inclusive && existing.inclusive,
            Ordering::Greater => false,
        },
    };
    if replace {
        range.upper = Some(bound);
    }
    Ok(())
}

/// Returns the indexed column side of a condition, if it has one.
fn condition_column(condition: &Expr) -> Option<&Expr> {
    match condition {
        Expr::Op { left, right, .. } => {
            if is_constant(right) && !is_constant(left) {
                Some(left)
            } else if is_constant(left) && !is_constant(right) {
                Some(right)
            } else {
                None
            }
        }
        Expr::Between { expr, .. } => Some(expr),
        Expr::InList { expr, .. } => Some(expr),
        _ => None,
    }
}

/// Translates index conditions into a key range.
///
/// Conditions arrive in index column order, but a [`KeyRange`] describes only
/// the leading column: conditions on later columns are left to the recheck.
/// Applying them here would intersect unrelated values into the equality set
/// (or impose one column's bounds on another).
fn key_range(compiler: &Compiler, conditions: &[Expr]) -> Result<KeyRange, ExecError> {
    let registry = compiler.registry();
    let mut range = KeyRange::unbounded();
    let mut leading: Option<Expr> = None;
    for condition in conditions {
        if let Some(column) = condition_column(condition) {
            match &leading {
                None => leading = Some(column.clone()),
                Some(first) if first == column => {}
                Some(_) => break,
            }
        }
        match condition {
            Expr::Op {
                op, left, right, ..
            } => {
                let (value_expr, op) = if is_var(left) && is_constant(right) {
                    (right.as_ref(), *op)
                } else if is_var(right) && is_constant(left) {
                    (left.as_ref(), flip(*op))
                } else {
                    continue;
                };
                let value = eval_constant(compiler, value_expr)?;
                if value.is_null() {
                    range.equal = Some(Vec::new());
                    continue;
                }
                match op {
                    OpKind::Eq => add_equal(&mut range, vec![value], &registry)?,
                    OpKind::Lt => {
                        tighten_upper(&mut range, KeyBound::exclusive(value), &registry)?;
                    }
                    OpKind::LtEq => {
                        tighten_upper(&mut range, KeyBound::inclusive(value), &registry)?;
                    }
                    OpKind::Gt => {
                        tighten_lower(&mut range, KeyBound::exclusive(value), &registry)?;
                    }
                    OpKind::GtEq => {
                        tighten_lower(&mut range, KeyBound::inclusive(value), &registry)?;
                    }
                    _ => {}
                }
            }
            Expr::Between {
                expr,
                low,
                high,
                negated: false,
                symmetric,
            } if is_var(expr) && is_constant(low) && is_constant(high) => {
                let low_value = eval_constant(compiler, low)?;
                let high_value = eval_constant(compiler, high)?;
                if low_value.is_null() || high_value.is_null() {
                    range.equal = Some(Vec::new());
                    continue;
                }
                let (low_value, high_value) = if *symmetric
                    && compare_values(&registry, &low_value, &high_value)? == Ordering::Greater
                {
                    (high_value, low_value)
                } else {
                    (low_value, high_value)
                };
                tighten_lower(&mut range, KeyBound::inclusive(low_value), &registry)?;
                tighten_upper(&mut range, KeyBound::inclusive(high_value), &registry)?;
            }
            Expr::InList {
                expr,
                list,
                negated: false,
            } if is_var(expr) => {
                let mut values = Vec::new();
                let mut usable = true;
                for item in list {
                    if !is_constant(item) {
                        usable = false;
                        break;
                    }
                    let value = eval_constant(compiler, item)?;
                    if !value.is_null() {
                        values.push(value);
                    }
                }
                if usable {
                    if values.is_empty() {
                        range.equal = Some(Vec::new());
                    } else {
                        add_equal(&mut range, values, &registry)?;
                    }
                }
            }
            Expr::Func { name, args, .. }
                if matches!(
                    name.as_str(),
                    "@>" | "<@" | "&&" | "?" | "?|" | "?&"
                ) && args.len() == 2 =>
            {
                if let Some((operator, value_expr, column)) = gin_condition_parts(name, args) {
                    let value = eval_constant(compiler, value_expr)?;
                    if value.is_null() {
                        range.equal = Some(Vec::new());
                        continue;
                    }
                    range.gin_conditions.push(GinCondition {
                        column,
                        operator,
                        value,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(range)
}

/// Extracts a plain column attribute number from an expression.
fn column_attnum(expr: &Expr) -> Option<i16> {
    match expr {
        Expr::Var(var) if var.varlevelsup == 0 => Some(var.varattno),
        _ => None,
    }
}

/// Turns a GIN operator call into its operator, constant operand and column.
///
/// The constant is oriented to the right side of the operator: `const @> col`
/// becomes `col <@ const` and `const <@ col` becomes `col @> const`.
fn gin_condition_parts<'a>(
    name: &str,
    args: &'a [Expr],
) -> Option<(GinOperator, &'a Expr, i16)> {
    let left = &args[0];
    let right = &args[1];
    match name {
        "@>" => {
            if let Some(column) = column_attnum(left)
                && is_constant(right)
            {
                Some((GinOperator::Contains, right, column))
            } else if let Some(column) = column_attnum(right)
                && is_constant(left)
            {
                Some((GinOperator::ContainedBy, left, column))
            } else {
                None
            }
        }
        "<@" => {
            if let Some(column) = column_attnum(left)
                && is_constant(right)
            {
                Some((GinOperator::ContainedBy, right, column))
            } else if let Some(column) = column_attnum(right)
                && is_constant(left)
            {
                Some((GinOperator::Contains, left, column))
            } else {
                None
            }
        }
        "&&" => {
            if let Some(column) = column_attnum(left)
                && is_constant(right)
            {
                Some((GinOperator::Overlaps, right, column))
            } else if let Some(column) = column_attnum(right)
                && is_constant(left)
            {
                Some((GinOperator::Overlaps, left, column))
            } else {
                None
            }
        }
        "?" => column_attnum(left)
            .filter(|_| is_constant(right))
            .map(|column| (GinOperator::Exists, right, column)),
        "?|" => column_attnum(left)
            .filter(|_| is_constant(right))
            .map(|column| (GinOperator::ExistsAny, right, column)),
        "?&" => column_attnum(left)
            .filter(|_| is_constant(right))
            .map(|column| (GinOperator::ExistsAll, right, column)),
        _ => None,
    }
}

/// Applies every compiled predicate in turn.
fn apply_rechecks(batch: Batch, rechecks: &[CompiledExpr]) -> Result<Batch, ExecError> {
    let mut batch = batch;
    for recheck in rechecks {
        let predicate = recheck.eval(&batch)?;
        let mask = predicate_mask(&predicate)?;
        batch = batch.filter(&mask);
        if batch.is_empty() {
            break;
        }
    }
    Ok(batch)
}

/// A heap-fetching index scan.
struct IndexScanNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    provider: Rc<dyn TableProvider>,
    index: Rc<RefCell<dyn IndexProvider>>,
    index_id: u32,
    range: KeyRange,
    snapshot: Snapshot,
    rechecks: Vec<CompiledExpr>,
    tids: Option<Vec<Tid>>,
    position: usize,
    batch_size: usize,
    memory: MemoryAccount,
}

impl IndexScanNode {
    /// Reads the tuple locations once.
    fn fetch_tids(&mut self) -> Result<(), ExecError> {
        let tids = self.index.borrow_mut().index_scan(
            self.index_id,
            self.range.clone(),
            &self.snapshot,
        )?;
        self.memory
            .reserve(tids.len().saturating_mul(std::mem::size_of::<Tid>()))?;
        self.tids = Some(tids);
        Ok(())
    }
}

impl ExecNode for IndexScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.tids.is_none() {
            if let Err(error) = self.fetch_tids() {
                return Some(Err(error));
            }
        }
        loop {
            let tids = self.tids.as_ref()?;
            if self.position >= tids.len() {
                return None;
            }
            let end = self
                .position
                .saturating_add(self.batch_size)
                .min(tids.len());
            let chunk = &tids[self.position..end];
            self.position = end;
            let fetched = match self.provider.fetch(chunk) {
                Ok(fetched) => fetched,
                Err(error) => return Some(Err(error)),
            };
            let rows: Vec<Vec<Datum>> = fetched.into_iter().flatten().collect();
            let batch = match Batch::from_owned_rows(rows, &self.types) {
                Ok(batch) => batch,
                Err(error) => return Some(Err(error)),
            };
            match apply_rechecks(batch, &self.rechecks) {
                Ok(batch) if batch.is_empty() => continue,
                Ok(batch) => return Some(Ok(batch)),
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

/// Compiles an [`IndexScan`].
pub(crate) fn compile_index_scan(
    compiler: &Compiler,
    node: &IndexScan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let provider = compiler.provider(node.relation_oid)?;
    let index = compiler.index(node.index_oid)?;
    let layout = Layout::from_scan(node.rte_index, &node.schema);
    let range = key_range(compiler, &node.index_cond)?;
    let rechecks = node
        .index_cond
        .iter()
        .chain(node.filter.iter())
        .map(|expr| compiler.expr(&layout, expr))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(IndexScanNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        provider,
        index,
        index_id: node.index_oid.value(),
        range,
        snapshot: compiler.snapshot().clone(),
        rechecks,
        tids: None,
        position: 0,
        batch_size: compiler.batch_size(),
        memory: compiler.memory_account("index scan", compiler.work_mem()),
    }))
}

/// An index-only scan over covered payloads.
struct IndexOnlyScanNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    provider: Rc<dyn TableProvider>,
    index: Rc<RefCell<dyn IndexProvider>>,
    index_id: u32,
    range: KeyRange,
    snapshot: Snapshot,
    rechecks: Vec<CompiledExpr>,
    tids: Option<Vec<Tid>>,
    position: usize,
    batch_size: usize,
    memory: MemoryAccount,
}

impl IndexOnlyScanNode {
    /// Reads the tuple locations once.
    fn fetch_tids(&mut self) -> Result<(), ExecError> {
        let tids = self.index.borrow_mut().index_scan(
            self.index_id,
            self.range.clone(),
            &self.snapshot,
        )?;
        self.memory
            .reserve(tids.len().saturating_mul(std::mem::size_of::<Tid>()))?;
        self.tids = Some(tids);
        Ok(())
    }
}

impl ExecNode for IndexOnlyScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.tids.is_none() {
            if let Err(error) = self.fetch_tids() {
                return Some(Err(error));
            }
        }
        let all_visible = self.provider.visibility_map_all_visible();
        loop {
            let tids = self.tids.as_ref()?;
            if self.position >= tids.len() {
                return None;
            }
            let end = self
                .position
                .saturating_add(self.batch_size)
                .min(tids.len());
            let chunk = &tids[self.position..end];
            self.position = end;
            let mut rows = Vec::new();
            for tid in chunk {
                if !all_visible {
                    match self.provider.fetch(&[*tid]) {
                        Ok(fetched) if fetched.first().is_some_and(Option::is_some) => {}
                        Ok(_) => continue,
                        Err(error) => return Some(Err(error)),
                    }
                }
                match self.index.borrow_mut().index_only_fetch(*tid) {
                    Ok(Some(batch)) => rows.extend(batch.rows()),
                    Ok(None) => {}
                    Err(error) => return Some(Err(error)),
                }
            }
            let batch = match Batch::from_owned_rows(rows, &self.types) {
                Ok(batch) => batch,
                Err(error) => return Some(Err(error)),
            };
            let batch = match apply_rechecks(batch, &self.rechecks) {
                Ok(batch) => batch,
                Err(error) => return Some(Err(error)),
            };
            if !batch.is_empty() {
                return Some(Ok(batch));
            }
        }
    }
}

/// Compiles an [`IndexOnlyScan`].
pub(crate) fn compile_index_only_scan(
    compiler: &Compiler,
    node: &IndexOnlyScan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let provider = compiler.provider(node.relation_oid)?;
    let index = compiler.index(node.index_oid)?;
    let layout = Layout::from_scan(node.rte_index, &node.schema);
    let range = key_range(compiler, &node.index_cond)?;
    let rechecks = node
        .index_cond
        .iter()
        .chain(node.filter.iter())
        .map(|expr| compiler.expr(&layout, expr))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(IndexOnlyScanNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        provider,
        index,
        index_id: node.index_oid.value(),
        range,
        snapshot: compiler.snapshot().clone(),
        rechecks,
        tids: None,
        position: 0,
        batch_size: compiler.batch_size(),
        memory: compiler.memory_account("index only scan", compiler.work_mem()),
    }))
}

/// Produces an encoded tuple bitmap as one `bytea` column.
struct BitmapIndexScanNode {
    schema: Vec<PlanColumn>,
    index: Rc<RefCell<dyn IndexProvider>>,
    index_id: u32,
    range: KeyRange,
    snapshot: Snapshot,
    emitted: bool,
    memory: MemoryAccount,
}

impl ExecNode for BitmapIndexScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.emitted {
            return None;
        }
        self.emitted = true;
        let bitmap = match self.index.borrow_mut().bitmap_scan(
            self.index_id,
            self.range.clone(),
            &self.snapshot,
        ) {
            Ok(bitmap) => bitmap,
            Err(error) => return Some(Err(error)),
        };
        if bitmap.is_empty() {
            return None;
        }
        let mut bytes = Vec::with_capacity(bitmap.len() * 8);
        for tid in bitmap.tids() {
            bytes.extend_from_slice(&tid.raw().to_le_bytes());
        }
        if let Err(error) = self.memory.reserve(bytes.len()) {
            return Some(Err(error));
        }
        match Batch::try_new(vec![Vector::Bytes(vec![Some(bytes)])]) {
            Ok(batch) => Some(Ok(batch)),
            Err(error) => Some(Err(error)),
        }
    }
}

/// Compiles a [`BitmapIndexScan`].
pub(crate) fn compile_bitmap_index_scan(
    compiler: &Compiler,
    node: &BitmapIndexScan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let index = compiler.index(node.index_oid)?;
    let range = key_range(compiler, &node.index_cond)?;
    Ok(Box::new(BitmapIndexScanNode {
        schema: vec![PlanColumn::new("bitmap", OID_BYTEA)],
        index,
        index_id: node.index_oid.value(),
        range,
        snapshot: compiler.snapshot().clone(),
        emitted: false,
        memory: compiler.memory_account("bitmap index scan", compiler.work_mem()),
    }))
}

/// Fetches a heap bitmap in physical order with recheck.
struct BitmapHeapScanNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    provider: Rc<dyn TableProvider>,
    rechecks: Vec<CompiledExpr>,
    tids: Option<Vec<Tid>>,
    position: usize,
    batch_size: usize,
    memory: MemoryAccount,
}

impl BitmapHeapScanNode {
    /// Drains the bitmap input into sorted tuple locations.
    fn collect_tids(&mut self) -> Result<(), ExecError> {
        let mut set = BTreeSet::new();
        loop {
            let batch = match self.input.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let Some(column) = batch.column(0) else {
                continue;
            };
            for row in 0..column.len() {
                let Some(Datum::Bytea(bytes)) = column.get(row) else {
                    continue;
                };
                if bytes.len() % 8 != 0 {
                    return Err(ExecError::InvalidBatch(
                        "bitmap payload is not a sequence of 64-bit tids".into(),
                    ));
                }
                for chunk in bytes.chunks_exact(8) {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(chunk);
                    set.insert(Tid::new(u64::from_le_bytes(raw)));
                }
            }
        }
        self.memory
            .reserve(set.len().saturating_mul(std::mem::size_of::<Tid>()))?;
        self.tids = Some(set.into_iter().collect());
        Ok(())
    }
}

impl ExecNode for BitmapHeapScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.tids.is_none() {
            if let Err(error) = self.collect_tids() {
                return Some(Err(error));
            }
        }
        loop {
            let tids = self.tids.as_ref()?;
            if self.position >= tids.len() {
                return None;
            }
            let end = self
                .position
                .saturating_add(self.batch_size)
                .min(tids.len());
            let chunk = &tids[self.position..end];
            self.position = end;
            let fetched = match self.provider.fetch(chunk) {
                Ok(fetched) => fetched,
                Err(error) => return Some(Err(error)),
            };
            let rows: Vec<Vec<Datum>> = fetched.into_iter().flatten().collect();
            let batch = match Batch::from_owned_rows(rows, &self.types) {
                Ok(batch) => batch,
                Err(error) => return Some(Err(error)),
            };
            match apply_rechecks(batch, &self.rechecks) {
                Ok(batch) if batch.is_empty() => continue,
                Ok(batch) => return Some(Ok(batch)),
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

/// Compiles a [`BitmapHeapScan`].
pub(crate) fn compile_bitmap_heap_scan(
    compiler: &Compiler,
    node: &BitmapHeapScan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let provider = compiler.provider(node.relation_oid)?;
    let hints: Vec<&Expr> = node.recheck_cond.iter().chain(node.filter.iter()).collect();
    let rte_index = infer_rte_index(&hints);
    let layout = Layout::from_scan(rte_index, &node.schema);
    let rechecks = node
        .recheck_cond
        .iter()
        .chain(node.filter.iter())
        .map(|expr| compiler.expr(&layout, expr))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(BitmapHeapScanNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        input,
        provider,
        rechecks,
        tids: None,
        position: 0,
        batch_size: compiler.batch_size(),
        memory: compiler.memory_account("bitmap heap scan", compiler.work_mem()),
    }))
}
