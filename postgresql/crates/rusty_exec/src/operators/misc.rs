//! Miscellaneous plan nodes: subquery scans, deduplication, set operations,
//! append, gather and row locking.

use std::cmp::Ordering;
use std::fs::{File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rusty_funcs::Registry;
use rusty_planner::plan::{
    AppendPlan, CreateTablePlan, Plan, PlanColumn, SetOpPlan, SubqueryScan, Unique, WindowAggPlan,
};
use rusty_planner::query::SetOperationKind;
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, HashKey, compare_values};
use crate::memory::{MemoryAccount, row_width};
use crate::spill::{SpillDir, read_record, write_record};
use crate::vector::Batch;

/// Number of hash partitions per spill level.
pub(crate) const SPILL_PARTITIONS: usize = 16;
/// Maximum repartition depth before a partition is processed as-is.
pub(crate) const MAX_SPILL_DEPTH: u32 = 6;

/// Compares two rows for set operations: NULLs are equal and sort last.
fn setop_compare(
    registry: &Registry,
    left: &[Datum],
    right: &[Datum],
) -> Result<Ordering, ExecError> {
    for (left, right) in left.iter().zip(right) {
        let ordering = match (left.is_null(), right.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => compare_values(registry, left, right)?,
        };
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    Ok(Ordering::Equal)
}

/// Sorts rows with the set-operation ordering, surfacing comparison errors.
fn sort_rows(registry: &Registry, rows: &mut [Vec<Datum>]) -> Result<(), ExecError> {
    let mut sort_error: Option<ExecError> = None;
    rows.sort_by(|left, right| {
        if sort_error.is_some() {
            return Ordering::Equal;
        }
        match setop_compare(registry, left, right) {
            Ok(ordering) => ordering,
            Err(error) => {
                sort_error = Some(error);
                Ordering::Equal
            }
        }
    });
    match sort_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Counts the run of equal rows starting at `start`.
fn run_count(
    registry: &Registry,
    rows: &[Vec<Datum>],
    start: usize,
) -> Result<(usize, usize), ExecError> {
    let mut end = start + 1;
    while end < rows.len() && setop_compare(registry, &rows[start], &rows[end])? == Ordering::Equal
    {
        end += 1;
    }
    Ok((end - start, end))
}

// ---------------------------------------------------------------------------
// SubqueryScan
// ---------------------------------------------------------------------------

/// Re-maps and filters a subplan's output.
struct SubqueryScanNode {
    schema: Vec<PlanColumn>,
    input: Box<dyn ExecNode>,
    filter: Option<CompiledExpr>,
    mapping: Option<Vec<usize>>,
}

impl ExecNode for SubqueryScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        let batch = match self.input.next_batch()? {
            Ok(batch) => batch,
            Err(error) => return Some(Err(error)),
        };
        let batch = match &self.filter {
            None => batch,
            Some(filter) => {
                let predicate = match filter.eval(&batch) {
                    Ok(predicate) => predicate,
                    Err(error) => return Some(Err(error)),
                };
                match crate::operators::predicate_mask(&predicate) {
                    Ok(mask) => batch.filter(&mask),
                    Err(error) => return Some(Err(error)),
                }
            }
        };
        match &self.mapping {
            None => Some(Ok(batch)),
            Some(mapping) => {
                let columns = mapping
                    .iter()
                    .map(|index| {
                        batch.column(*index).cloned().ok_or_else(|| {
                            ExecError::InvalidBatch(format!("subquery scan expects column {index}"))
                        })
                    })
                    .collect::<Result<Vec<_>, _>>();
                match columns.and_then(|columns| Batch::try_new_with_len(columns, batch.len())) {
                    Ok(batch) => Some(Ok(batch)),
                    Err(error) => Some(Err(error)),
                }
            }
        }
    }
}

/// Computes how to map a subplan's columns onto the node's output schema.
fn column_mapping(
    input: &[PlanColumn],
    output: &[PlanColumn],
) -> Result<Option<Vec<usize>>, ExecError> {
    if input.len() == output.len()
        && input
            .iter()
            .zip(output)
            .all(|(left, right)| left.name == right.name)
    {
        return Ok(None);
    }
    output
        .iter()
        .map(|column| {
            input
                .iter()
                .position(|candidate| candidate.name == column.name)
                .ok_or_else(|| {
                    ExecError::Plan(format!(
                        "subquery scan output column {} is not produced by the subplan",
                        column.name
                    ))
                })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Compiles a [`SubqueryScan`].
pub(crate) fn compile_subquery_scan(
    compiler: &Compiler,
    node: &SubqueryScan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.subplan)?;
    let mapping = column_mapping(node.subplan.schema(), &node.schema)?;
    let layout = compiler.layout_of(&node.subplan)?;
    let filter = node
        .filter
        .as_ref()
        .map(|filter| compiler.expr(&layout, filter))
        .transpose()?;
    Ok(Box::new(SubqueryScanNode {
        schema: node.schema.clone(),
        input,
        filter,
        mapping,
    }))
}

// ---------------------------------------------------------------------------
// Unique
// ---------------------------------------------------------------------------

/// Drops adjacent duplicate rows, comparing the configured keys (or every
/// column when `keys` is empty, which is plain `DISTINCT`).
struct UniqueNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    keys: Vec<CompiledExpr>,
    registry: Rc<Registry>,
    last: Option<Vec<Datum>>,
}

/// Null-safe row equality.
fn rows_equal(registry: &Registry, left: &[Datum], right: &[Datum]) -> Result<bool, ExecError> {
    if left.len() != right.len() {
        return Ok(false);
    }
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

impl ExecNode for UniqueNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            let batch = match self.input.next_batch()? {
                Ok(batch) => batch,
                Err(error) => return Some(Err(error)),
            };
            let key_vectors = match self
                .keys
                .iter()
                .map(|key| key.eval(&batch))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(vectors) => vectors,
                Err(error) => return Some(Err(error)),
            };
            let mut kept = Vec::new();
            for row in 0..batch.len() {
                let key: Vec<Datum> = if self.keys.is_empty() {
                    batch.row(row).unwrap_or_default()
                } else {
                    key_vectors
                        .iter()
                        .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                        .collect()
                };
                let duplicate = match &self.last {
                    Some(last) => match rows_equal(&self.registry, last, &key) {
                        Ok(duplicate) => duplicate,
                        Err(error) => return Some(Err(error)),
                    },
                    None => false,
                };
                if !duplicate {
                    self.last = Some(key);
                    kept.push(batch.row(row).unwrap_or_default());
                }
            }
            if !kept.is_empty() {
                return Some(Batch::from_rows(&kept, &self.types));
            }
        }
    }
}

/// Compiles a [`Unique`].
pub(crate) fn compile_unique(
    compiler: &Compiler,
    node: &Unique,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let layout = compiler.layout_of(&node.input)?;
    let keys = node
        .keys
        .iter()
        .map(|key| compiler.expr(&layout, &key.expr))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(UniqueNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        input,
        keys,
        registry: compiler.registry(),
        last: None,
    }))
}

// ---------------------------------------------------------------------------
// SetOp
// ---------------------------------------------------------------------------

/// Spilled state of a set operation: one file per hash partition for each side.
struct SetOpSpill {
    dir: Rc<SpillDir>,
    left: Vec<PathBuf>,
    right: Vec<PathBuf>,
}

/// Hashes a row into a partition.
fn partition_of_row(row: &[Datum], partitions: usize, salt: u32) -> usize {
    let mut hasher = DefaultHasher::new();
    salt.hash(&mut hasher);
    HashKey::from_row(row).hash(&mut hasher);
    (hasher.finish() as usize) % partitions
}

/// Appends rows to partition files by row hash.
pub(crate) fn append_partitioned(
    paths: &[PathBuf],
    rows: &[Vec<Datum>],
    salt: u32,
) -> Result<(), ExecError> {
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); paths.len()];
    for (index, row) in rows.iter().enumerate() {
        buckets[partition_of_row(row, paths.len(), salt)].push(index);
    }
    for (partition, indices) in buckets.iter().enumerate() {
        if indices.is_empty() {
            continue;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths[partition])?;
        let mut writer = BufWriter::new(file);
        for &index in indices {
            write_record(&mut writer, 0, &[], &rows[index])?;
        }
        writer.flush()?;
    }
    Ok(())
}

/// Reads every row of a run file.
pub(crate) fn read_all_rows(path: &Path, width: usize) -> Result<Vec<Vec<Datum>>, ExecError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut reader = BufReader::new(File::open(path)?);
    let mut rows = Vec::new();
    while let Some((_, _, row)) = read_record(&mut reader, 0, width)? {
        rows.push(row);
    }
    Ok(rows)
}

/// Returns the size of a run file, or zero when it does not exist.
pub(crate) fn run_len(path: &Path) -> Result<u64, ExecError> {
    if !path.exists() {
        return Ok(0);
    }
    Ok(std::fs::metadata(path)?.len())
}

/// Reads a run file and re-partitions it with a new hash salt.
pub(crate) fn repartition_file(
    path: &Path,
    paths: &[PathBuf],
    salt: u32,
    width: usize,
) -> Result<(), ExecError> {
    if !path.exists() {
        return Ok(());
    }
    let mut reader = BufReader::new(File::open(path)?);
    loop {
        let mut rows = Vec::with_capacity(1024);
        while rows.len() < 1024 {
            match read_record(&mut reader, 0, width)? {
                Some((_, _, row)) => rows.push(row),
                None => break,
            }
        }
        if rows.is_empty() {
            break;
        }
        append_partitioned(paths, &rows, salt)?;
    }
    Ok(())
}

/// Merges two sorted sides with set-operation semantics.
fn merge_setop(
    registry: &Registry,
    op: SetOperationKind,
    all: bool,
    left: &[Vec<Datum>],
    right: &[Vec<Datum>],
    cancel: &Option<Arc<AtomicBool>>,
) -> Result<Vec<Vec<Datum>>, ExecError> {
    let mut output = Vec::new();
    let mut i = 0;
    let mut j = 0;
    while i < left.len() || j < right.len() {
        crate::exec::check_cancelled(cancel)?;
        let ordering = if i >= left.len() {
            Ordering::Greater
        } else if j >= right.len() {
            Ordering::Less
        } else {
            setop_compare(registry, &left[i], &right[j])?
        };
        match ordering {
            Ordering::Less => {
                let row = left[i].clone();
                let (count, next) = run_count(registry, left, i)?;
                i = next;
                match (op, all) {
                    (SetOperationKind::Union, false) => output.push(row),
                    (SetOperationKind::Union, true) => {
                        for _ in 0..count {
                            output.push(row.clone());
                        }
                    }
                    (SetOperationKind::Except, false) => output.push(row),
                    (SetOperationKind::Except, true) => {
                        for _ in 0..count {
                            output.push(row.clone());
                        }
                    }
                    (SetOperationKind::Intersect, _) => {}
                }
            }
            Ordering::Greater => {
                let row = right[j].clone();
                let (count, next) = run_count(registry, right, j)?;
                j = next;
                match (op, all) {
                    (SetOperationKind::Union, false) => output.push(row),
                    (SetOperationKind::Union, true) => {
                        for _ in 0..count {
                            output.push(row.clone());
                        }
                    }
                    (SetOperationKind::Intersect, _) | (SetOperationKind::Except, _) => {}
                }
            }
            Ordering::Equal => {
                let row = left[i].clone();
                let (left_count, next_left) = run_count(registry, left, i)?;
                let (right_count, next_right) = run_count(registry, right, j)?;
                i = next_left;
                j = next_right;
                match (op, all) {
                    (SetOperationKind::Union, false) => output.push(row),
                    (SetOperationKind::Union, true) => {
                        for _ in 0..left_count + right_count {
                            output.push(row.clone());
                        }
                    }
                    (SetOperationKind::Intersect, false) => output.push(row),
                    (SetOperationKind::Intersect, true) => {
                        for _ in 0..left_count.min(right_count) {
                            output.push(row.clone());
                        }
                    }
                    (SetOperationKind::Except, false) => {}
                    (SetOperationKind::Except, true) => {
                        for _ in 0..left_count.saturating_sub(right_count) {
                            output.push(row.clone());
                        }
                    }
                }
            }
        }
    }
    Ok(output)
}

/// Which input of a set operation a row belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SetOpSide {
    Left,
    Right,
}

/// Buffers both inputs, sorts them and emits the set-operation result.
struct SetOpNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    left: Box<dyn ExecNode>,
    right: Box<dyn ExecNode>,
    op: SetOperationKind,
    all: bool,
    registry: Rc<Registry>,
    rows: Option<Vec<Vec<Datum>>>,
    position: usize,
    batch_size: usize,
    memory: MemoryAccount,
    cancel: Option<Arc<AtomicBool>>,
    budget: Option<usize>,
    left_buffer: Vec<Vec<Datum>>,
    right_buffer: Vec<Vec<Datum>>,
    spill: Option<SetOpSpill>,
}

impl SetOpNode {
    /// Drains both inputs and computes the result, spilling when needed.
    fn fill(&mut self) -> Result<(), ExecError> {
        loop {
            let batch = match self.left.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            self.accept(SetOpSide::Left, batch)?;
        }
        loop {
            let batch = match self.right.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            self.accept(SetOpSide::Right, batch)?;
        }
        let Some(spill) = self.spill.take() else {
            return self.fill_in_memory();
        };
        let mut output = Vec::new();
        for partition in 0..spill.left.len() {
            self.process_pair(&spill, partition, 0, &mut output)?;
        }
        self.rows = Some(output);
        Ok(())
    }

    /// Buffers one batch, spilling both buffers when the budget is exceeded.
    fn accept(&mut self, side: SetOpSide, batch: Batch) -> Result<(), ExecError> {
        let rows = batch.rows();
        if let Some(spill) = self.spill.as_ref() {
            let paths = if side == SetOpSide::Left {
                spill.left.clone()
            } else {
                spill.right.clone()
            };
            return append_partitioned(&paths, &rows, 0);
        }
        let bytes: usize = rows.iter().map(|row| row_width(row)).sum();
        match self.memory.reserve(bytes) {
            Ok(()) => {
                if side == SetOpSide::Left {
                    self.left_buffer.extend(rows);
                } else {
                    self.right_buffer.extend(rows);
                }
                Ok(())
            }
            Err(ExecError::OutOfMemory { .. }) => {
                self.start_spill()?;
                let paths = {
                    let spill = self.spill.as_ref().expect("spill exists");
                    if side == SetOpSide::Left {
                        spill.left.clone()
                    } else {
                        spill.right.clone()
                    }
                };
                append_partitioned(&paths, &rows, 0)
            }
            Err(error) => Err(error),
        }
    }

    /// Starts spilling both buffered sides into hash partitions.
    fn start_spill(&mut self) -> Result<(), ExecError> {
        let dir = Rc::new(SpillDir::create("rusty_exec_setop")?);
        let left: Vec<PathBuf> = (0..SPILL_PARTITIONS).map(|_| dir.next_run_path()).collect();
        let right: Vec<PathBuf> = (0..SPILL_PARTITIONS).map(|_| dir.next_run_path()).collect();
        let left_rows = std::mem::take(&mut self.left_buffer);
        let right_rows = std::mem::take(&mut self.right_buffer);
        if !left_rows.is_empty() {
            append_partitioned(&left, &left_rows, 0)?;
        }
        if !right_rows.is_empty() {
            append_partitioned(&right, &right_rows, 0)?;
        }
        self.memory.reset();
        self.spill = Some(SetOpSpill { dir, left, right });
        Ok(())
    }

    /// Processes one partition pair, repartitioning when it is too large.
    fn process_pair(
        &self,
        spill: &SetOpSpill,
        partition: usize,
        depth: u32,
        output: &mut Vec<Vec<Datum>>,
    ) -> Result<(), ExecError> {
        let left_path = &spill.left[partition];
        let right_path = &spill.right[partition];
        let size = run_len(left_path)?.saturating_add(run_len(right_path)?);
        let budget = self.budget.unwrap_or(usize::MAX) as u64;
        if size > budget && depth < MAX_SPILL_DEPTH {
            let left_paths: Vec<PathBuf> = (0..SPILL_PARTITIONS)
                .map(|_| spill.dir.next_run_path())
                .collect();
            let right_paths: Vec<PathBuf> = (0..SPILL_PARTITIONS)
                .map(|_| spill.dir.next_run_path())
                .collect();
            let salt = depth + 1;
            repartition_file(left_path, &left_paths, salt, self.schema.len())?;
            repartition_file(right_path, &right_paths, salt, self.schema.len())?;
            let _ = std::fs::remove_file(left_path);
            let _ = std::fs::remove_file(right_path);
            let nested = SetOpSpill {
                dir: Rc::clone(&spill.dir),
                left: left_paths,
                right: right_paths,
            };
            for next in 0..SPILL_PARTITIONS {
                self.process_pair(&nested, next, depth + 1, output)?;
            }
            return Ok(());
        }
        let mut left = read_all_rows(left_path, self.schema.len())?;
        let mut right = read_all_rows(right_path, self.schema.len())?;
        sort_rows(&self.registry, &mut left)?;
        sort_rows(&self.registry, &mut right)?;
        output.extend(merge_setop(
            &self.registry,
            self.op,
            self.all,
            &left,
            &right,
            &self.cancel,
        )?);
        Ok(())
    }

    /// Merges the in-memory buffers.
    fn fill_in_memory(&mut self) -> Result<(), ExecError> {
        let mut left = std::mem::take(&mut self.left_buffer);
        let mut right = std::mem::take(&mut self.right_buffer);
        sort_rows(&self.registry, &mut left)?;
        sort_rows(&self.registry, &mut right)?;

        let mut output = Vec::new();
        let mut i = 0;
        let mut j = 0;
        while i < left.len() || j < right.len() {
            crate::exec::check_cancelled(&self.cancel)?;
            let ordering = if i >= left.len() {
                Ordering::Greater
            } else if j >= right.len() {
                Ordering::Less
            } else {
                setop_compare(&self.registry, &left[i], &right[j])?
            };
            match ordering {
                Ordering::Less => {
                    let row = left[i].clone();
                    let (count, next) = run_count(&self.registry, &left, i)?;
                    i = next;
                    match (self.op, self.all) {
                        (SetOperationKind::Union, false) => output.push(row),
                        (SetOperationKind::Union, true) => {
                            for _ in 0..count {
                                output.push(row.clone());
                            }
                        }
                        (SetOperationKind::Except, false) => output.push(row),
                        (SetOperationKind::Except, true) => {
                            for _ in 0..count {
                                output.push(row.clone());
                            }
                        }
                        (SetOperationKind::Intersect, _) => {}
                    }
                }
                Ordering::Greater => {
                    let row = right[j].clone();
                    let (count, next) = run_count(&self.registry, &right, j)?;
                    j = next;
                    match (self.op, self.all) {
                        (SetOperationKind::Union, false) => output.push(row),
                        (SetOperationKind::Union, true) => {
                            for _ in 0..count {
                                output.push(row.clone());
                            }
                        }
                        (SetOperationKind::Intersect, _) | (SetOperationKind::Except, _) => {}
                    }
                }
                Ordering::Equal => {
                    let row = left[i].clone();
                    let (left_count, next_left) = run_count(&self.registry, &left, i)?;
                    let (right_count, next_right) = run_count(&self.registry, &right, j)?;
                    i = next_left;
                    j = next_right;
                    match (self.op, self.all) {
                        (SetOperationKind::Union, false) => output.push(row),
                        (SetOperationKind::Union, true) => {
                            for _ in 0..left_count + right_count {
                                output.push(row.clone());
                            }
                        }
                        (SetOperationKind::Intersect, false) => output.push(row),
                        (SetOperationKind::Intersect, true) => {
                            for _ in 0..left_count.min(right_count) {
                                output.push(row.clone());
                            }
                        }
                        (SetOperationKind::Except, false) => {}
                        (SetOperationKind::Except, true) => {
                            for _ in 0..left_count.saturating_sub(right_count) {
                                output.push(row.clone());
                            }
                        }
                    }
                }
            }
        }
        self.rows = Some(output);
        Ok(())
    }
}

impl ExecNode for SetOpNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.rows.is_none() {
            if let Err(error) = self.fill() {
                return Some(Err(error));
            }
        }
        let rows = self.rows.as_ref()?;
        if self.position >= rows.len() {
            return None;
        }
        let end = self
            .position
            .saturating_add(self.batch_size)
            .min(rows.len());
        let chunk = &rows[self.position..end];
        self.position = end;
        Some(Batch::from_rows(chunk, &self.types))
    }
}

/// Compiles a [`SetOpPlan`].
pub(crate) fn compile_setop(
    compiler: &Compiler,
    node: &SetOpPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let left = compiler.compile_plan(&node.left)?;
    let right = compiler.compile_plan(&node.right)?;
    Ok(Box::new(SetOpNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        left,
        right,
        op: node.op,
        all: node.all,
        registry: compiler.registry(),
        rows: None,
        position: 0,
        batch_size: compiler.batch_size(),
        memory: compiler.memory_account("set operation", compiler.work_mem()),
        cancel: compiler.cancel_flag(),
        budget: compiler.work_mem(),
        left_buffer: Vec::new(),
        right_buffer: Vec::new(),
        spill: None,
    }))
}

// ---------------------------------------------------------------------------
// Append and Gather
// ---------------------------------------------------------------------------

/// Concatenates child outputs, taking one batch from each child in turn.
struct AppendNode {
    schema: Vec<PlanColumn>,
    inputs: Vec<Box<dyn ExecNode>>,
    cursor: usize,
}

impl ExecNode for AppendNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            if self.inputs.is_empty() {
                return None;
            }
            let index = self.cursor % self.inputs.len();
            self.cursor = self.cursor.wrapping_add(1);
            match self.inputs[index].next_batch() {
                Some(Ok(batch)) => return Some(Ok(batch)),
                Some(Err(error)) => return Some(Err(error)),
                None => {
                    self.inputs.remove(index);
                    if self.inputs.is_empty() {
                        return None;
                    }
                    self.cursor %= self.inputs.len();
                }
            }
        }
    }
}

/// Compiles an [`AppendPlan`].
pub(crate) fn compile_append(
    compiler: &Compiler,
    node: &AppendPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let inputs = node
        .inputs
        .iter()
        .map(|input| compiler.compile_plan(input))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Box::new(AppendNode {
        schema: node.schema.clone(),
        inputs,
        cursor: 0,
    }))
}

/// Runs children one after another.
///
/// Executor nodes own `Rc` state and are not `Send`, so gather schedules
/// children on the calling thread: the sequential behavior is the
/// single-worker execution model.
pub(crate) struct GatherNode {
    schema: Vec<PlanColumn>,
    inputs: Vec<Box<dyn ExecNode>>,
    position: usize,
}

impl ExecNode for GatherNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        while self.position < self.inputs.len() {
            match self.inputs[self.position].next_batch() {
                Some(Ok(batch)) => return Some(Ok(batch)),
                Some(Err(error)) => return Some(Err(error)),
                None => self.position += 1,
            }
        }
        None
    }
}

/// Builds a sequential gather over compiled children.
pub(crate) fn gather(schema: Vec<PlanColumn>, inputs: Vec<Box<dyn ExecNode>>) -> Box<dyn ExecNode> {
    Box::new(GatherNode {
        schema,
        inputs,
        position: 0,
    })
}

// ---------------------------------------------------------------------------
// LockRows
// ---------------------------------------------------------------------------

/// Row-locking stub.
///
/// `SELECT ... FOR UPDATE` needs to lock heap tuples through the storage layer,
/// which the executor does not do. The node fails with SQLSTATE `0A000`
/// (`feature_not_supported`) instead of silently returning unlocked rows.
pub(crate) struct LockRowsNode;

impl ExecNode for LockRowsNode {
    fn schema(&self) -> &[PlanColumn] {
        &[]
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        Some(Err(ExecError::Unsupported(
            "row locking (FOR UPDATE) requires heap integration".into(),
        )))
    }
}

/// Returns the row-locking stub after validating the input plan.
pub(crate) fn lock_rows(compiler: &Compiler, input: &Plan) -> Result<Box<dyn ExecNode>, ExecError> {
    let compiled = compiler.compile_plan(input)?;
    drop(compiled);
    Ok(Box::new(LockRowsNode))
}

// ---------------------------------------------------------------------------
// WindowAgg stub and CREATE TABLE
// ---------------------------------------------------------------------------

/// Passes its input through while reporting a declared schema.
struct PassThroughNode {
    schema: Vec<PlanColumn>,
    input: Box<dyn ExecNode>,
}

impl ExecNode for PassThroughNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        self.input.next_batch()
    }
}

/// Compiles the planner's [`WindowAggPlan`] into the window operator.
///
/// Each planner function becomes a [`crate::WindowExpr`] over the node's
/// partition keys and order keys, with its own frame. Functions sharing a
/// specification reuse the operator's sorted input.
pub(crate) fn compile_window_agg(
    compiler: &Compiler,
    node: &WindowAggPlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    if node.functions.is_empty() {
        let input = compiler.compile_plan(&node.input)?;
        return Ok(Box::new(PassThroughNode {
            schema: node.schema.clone(),
            input,
        }));
    }
    let input_width = node.input.schema().len();
    let mut windows = Vec::with_capacity(node.functions.len());
    for (index, function) in node.functions.iter().enumerate() {
        let frame = super::window::from_planner_frame(compiler, &function.frame)?;
        let spec = super::window::WindowSpec::new(node.partition_by.clone(), node.order_by.clone())
            .with_frame(frame);
        let name = node
            .schema
            .get(input_width + index)
            .map_or_else(|| function.name.clone(), |column| column.name.clone());
        windows.push(super::window::from_planner_function(function, name, spec)?);
    }
    super::window::compile(compiler, &node.input, &windows)
}

/// Rejects `CREATE TABLE` at execution time: it is a catalog and storage
/// operation, not a query-executor operation.
pub(crate) fn compile_create_table(
    _compiler: &Compiler,
    _node: &CreateTablePlan,
) -> Result<Box<dyn ExecNode>, ExecError> {
    Err(ExecError::Unsupported(
        "CREATE TABLE is handled by the catalog and storage layer".into(),
    ))
}
