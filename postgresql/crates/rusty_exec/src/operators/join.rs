//! Join operators: hash join and nested-loop join.
//!
//! Hash join builds a hash table from one side and streams the other. The
//! planner may put either side on the build side for cost reasons, while the
//! output schema keeps the syntactic left-then-right order; the node matches
//! the schema to recover that order. Inner, left, right and full outer joins
//! are supported (the planner only emits inner hash joins today, but manual
//! plans can request outer ones).
//!
//! Nested loop rescans its right input for every left row and evaluates the
//! join condition on the combined row. It supports every join type.

use std::collections::HashMap;

use rusty_planner::plan::{HashJoin, NestedLoopJoin, PlanColumn};
use rusty_planner::query::JoinType;
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, HashKey};
use crate::memory::{MemoryAccount, row_width};
use crate::vector::Batch;

/// Which syntactic side a join preserves for outer joins.
#[derive(Clone, Copy, Debug)]
struct Preservation {
    left: bool,
    right: bool,
}

impl Preservation {
    /// Computes preservation from the join type.
    fn new(join_type: JoinType) -> Self {
        match join_type {
            JoinType::Left => Self {
                left: true,
                right: false,
            },
            JoinType::Right => Self {
                left: false,
                right: true,
            },
            JoinType::Full => Self {
                left: true,
                right: true,
            },
            JoinType::Inner | JoinType::Cross | JoinType::Semi | JoinType::Anti => Self {
                left: false,
                right: false,
            },
        }
    }
}

/// Builds a row of `width` nulls.
fn null_row(width: usize) -> Vec<Datum> {
    vec![Datum::Null; width]
}

// ---------------------------------------------------------------------------
// Hash join
// ---------------------------------------------------------------------------

/// Builds a hash table from one input and probes it with the other.
struct HashJoinNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    build: Box<dyn ExecNode>,
    probe: Box<dyn ExecNode>,
    build_first: bool,
    join_type: JoinType,
    hash_pairs: Vec<(CompiledExpr, CompiledExpr)>,
    join_filter: Option<CompiledExpr>,
    build_rows: Vec<Vec<Datum>>,
    hash: HashMap<Vec<HashKey>, Vec<usize>>,
    matched_build: Vec<bool>,
    built: bool,
    finished_probe: bool,
    build_cursor: usize,
    output: Vec<Vec<Datum>>,
    memory: MemoryAccount,
    batch_size: usize,
    build_width: usize,
    probe_width: usize,
}

impl HashJoinNode {
    /// Returns `(probe_is_left, preservation)`.
    fn sides(&self) -> (bool, Preservation) {
        (!self.build_first, Preservation::new(self.join_type))
    }

    /// Drains the build side into the hash table.
    fn build_side(&mut self) -> Result<(), ExecError> {
        loop {
            let batch = match self.build.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let rows = batch.rows();
            let bytes: usize = rows.iter().map(|row| row_width(row)).sum();
            self.memory.reserve(bytes)?;
            let key_vectors = self
                .hash_pairs
                .iter()
                .map(|(_, build)| build.eval(&batch))
                .collect::<Result<Vec<_>, _>>()?;
            for (index, row) in rows.into_iter().enumerate() {
                let key: Vec<HashKey> = key_vectors
                    .iter()
                    .map(|vector| HashKey::from_datum(&vector.get(index).unwrap_or(Datum::Null)))
                    .collect();
                let position = self.build_rows.len();
                self.build_rows.push(row);
                self.hash.entry(key).or_default().push(position);
            }
        }
        self.matched_build = vec![false; self.build_rows.len()];
        self.built = true;
        Ok(())
    }

    /// Joins one probe batch, appending result rows to the output buffer.
    fn process_probe_batch(&mut self, batch: Batch) -> Result<(), ExecError> {
        let key_vectors = self
            .hash_pairs
            .iter()
            .map(|(probe, _)| probe.eval(&batch))
            .collect::<Result<Vec<_>, _>>()?;
        let (probe_is_left, preservation) = self.sides();

        let mut candidates: Vec<Vec<Datum>> = Vec::new();
        let mut owner: Vec<usize> = Vec::new();
        let mut build_index: Vec<usize> = Vec::new();
        for row in 0..batch.len() {
            let key: Vec<HashKey> = key_vectors
                .iter()
                .map(|vector| HashKey::from_datum(&vector.get(row).unwrap_or(Datum::Null)))
                .collect();
            if key.iter().any(|key| matches!(key, HashKey::Null)) {
                continue;
            }
            let Some(matches) = self.hash.get(&key) else {
                continue;
            };
            let probe_row = batch.row(row).unwrap_or_default();
            for &index in matches {
                let build_row = self.build_rows[index].clone();
                let combined = if self.build_first {
                    let mut combined = build_row;
                    combined.extend(probe_row.iter().cloned());
                    combined
                } else {
                    let mut combined = probe_row.clone();
                    combined.extend(build_row);
                    combined
                };
                candidates.push(combined);
                owner.push(row);
                build_index.push(index);
            }
        }

        let mask = if let Some(filter) = &self.join_filter {
            let candidate_batch = Batch::from_rows(&candidates, &self.types)?;
            let predicate = filter.eval(&candidate_batch)?;
            crate::operators::predicate_mask(&predicate)?
        } else {
            vec![true; candidates.len()]
        };

        let mut surviving: Vec<Vec<usize>> = vec![Vec::new(); batch.len()];
        let preserve_build = if probe_is_left {
            preservation.right
        } else {
            preservation.left
        };
        for (candidate, row) in owner.iter().enumerate() {
            if !mask[candidate] {
                continue;
            }
            surviving[*row].push(candidate);
            if preserve_build {
                self.matched_build[build_index[candidate]] = true;
            }
        }

        for (row, matches) in surviving.iter().enumerate() {
            let probe_row = batch.row(row).unwrap_or_default();
            if matches.is_empty() {
                let preserve = if probe_is_left {
                    preservation.left
                } else {
                    preservation.right
                };
                if preserve {
                    self.output.push(self.probe_only(probe_row));
                }
            } else {
                for &candidate in matches {
                    self.output.push(candidates[candidate].clone());
                }
            }
        }
        Ok(())
    }

    /// Builds a probe row with the build side null-extended.
    fn probe_only(&self, probe_row: Vec<Datum>) -> Vec<Datum> {
        if self.build_first {
            let mut row = null_row(self.build_width);
            row.extend(probe_row);
            row
        } else {
            let mut row = probe_row;
            row.extend(null_row(self.build_width));
            row
        }
    }

    /// Builds a build row with the probe side null-extended.
    fn build_only(&self, build_row: Vec<Datum>) -> Vec<Datum> {
        if self.build_first {
            let mut row = build_row;
            row.extend(null_row(self.probe_width));
            row
        } else {
            let mut row = null_row(self.probe_width);
            row.extend(build_row);
            row
        }
    }
}

impl ExecNode for HashJoinNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            if !self.output.is_empty() {
                let take = self.batch_size.min(self.output.len());
                let rows: Vec<Vec<Datum>> = self.output.drain(..take).collect();
                return Some(Batch::from_rows(&rows, &self.types));
            }
            if !self.built {
                if let Err(error) = self.build_side() {
                    return Some(Err(error));
                }
                continue;
            }
            if self.finished_probe {
                let (probe_is_left, preservation) = self.sides();
                let preserve_build = if probe_is_left {
                    preservation.right
                } else {
                    preservation.left
                };
                if preserve_build && self.build_cursor < self.build_rows.len() {
                    let index = self.build_cursor;
                    self.build_cursor += 1;
                    if !self.matched_build[index] {
                        let row = self.build_only(self.build_rows[index].clone());
                        self.output.push(row);
                    }
                    continue;
                }
                return None;
            }
            match self.probe.next_batch() {
                None => {
                    self.finished_probe = true;
                }
                Some(Err(error)) => {
                    self.finished_probe = true;
                    return Some(Err(error));
                }
                Some(Ok(batch)) => {
                    if let Err(error) = self.process_probe_batch(batch) {
                        return Some(Err(error));
                    }
                }
            }
        }
    }
}

/// Compiles a [`HashJoin`].
pub(crate) fn compile_hash(
    compiler: &Compiler,
    node: &HashJoin,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let build = compiler.compile_plan(&node.build)?;
    let probe = compiler.compile_plan(&node.probe)?;
    let build_layout = compiler.layout_of(&node.build)?;
    let probe_layout = compiler.layout_of(&node.probe)?;
    let (build_first, output_layout) = compiler.hash_join_order(node)?;
    let hash_pairs = node
        .hash_condition
        .iter()
        .map(|(probe, build)| {
            Ok((
                compiler.expr(&probe_layout, probe)?,
                compiler.expr(&build_layout, build)?,
            ))
        })
        .collect::<Result<Vec<_>, ExecError>>()?;
    let join_filter = node
        .join_filter
        .as_ref()
        .map(|filter| compiler.expr(&output_layout, filter))
        .transpose()?;
    let build_width = node.build.schema().len();
    let probe_width = node.probe.schema().len();
    Ok(Box::new(HashJoinNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        build,
        probe,
        build_first,
        join_type: node.join_type,
        hash_pairs,
        join_filter,
        build_rows: Vec::new(),
        hash: HashMap::new(),
        matched_build: Vec::new(),
        built: false,
        finished_probe: false,
        build_cursor: 0,
        output: Vec::new(),
        memory: compiler.memory_account("hash join", compiler.work_mem()),
        batch_size: compiler.batch_size(),
        build_width,
        probe_width,
    }))
}

// ---------------------------------------------------------------------------
// Nested loop join
// ---------------------------------------------------------------------------

/// Rescans the right input for every left row.
struct NestedLoopNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    left: Box<dyn ExecNode>,
    right: Box<dyn ExecNode>,
    join_type: JoinType,
    condition: Option<CompiledExpr>,
    right_rows: Option<Vec<Vec<Datum>>>,
    right_matched: Vec<bool>,
    left_batch: Option<Batch>,
    left_row: usize,
    output: Vec<Vec<Datum>>,
    finished_left: bool,
    right_cursor: usize,
    right_width: usize,
    batch_size: usize,
    memory: MemoryAccount,
}

impl NestedLoopNode {
    /// Loads the right input once so it can be rescanned.
    fn load_right(&mut self) -> Result<(), ExecError> {
        let mut rows = Vec::new();
        loop {
            let batch = match self.right.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let batch_rows = batch.rows();
            let bytes: usize = batch_rows.iter().map(|row| row_width(row)).sum();
            self.memory.reserve(bytes)?;
            rows.extend(batch_rows);
        }
        self.right_matched = vec![false; rows.len()];
        self.right_rows = Some(rows);
        Ok(())
    }

    /// Joins one left row against every buffered right row.
    fn process_left_row(&mut self, left_row: Vec<Datum>) -> Result<(), ExecError> {
        let right_rows = self.right_rows.as_deref().unwrap_or(&[]);
        let mut combined = Vec::with_capacity(right_rows.len());
        for right_row in right_rows {
            let mut row = left_row.clone();
            row.extend(right_row.iter().cloned());
            combined.push(row);
        }
        let mask = if let Some(condition) = &self.condition {
            let batch = Batch::from_rows(&combined, &self.types)?;
            let predicate = condition.eval(&batch)?;
            crate::operators::predicate_mask(&predicate)?
        } else {
            vec![true; combined.len()]
        };
        let mut matched = false;
        for (index, row) in combined.into_iter().enumerate() {
            if mask[index] {
                matched = true;
                self.right_matched[index] = true;
                self.output.push(row);
            }
        }
        if !matched && matches!(self.join_type, JoinType::Left | JoinType::Full) {
            let mut row = left_row;
            row.extend(null_row(self.right_width));
            self.output.push(row);
        }
        Ok(())
    }
}

impl ExecNode for NestedLoopNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            if !self.output.is_empty() {
                let take = self.batch_size.min(self.output.len());
                let rows: Vec<Vec<Datum>> = self.output.drain(..take).collect();
                return Some(Batch::from_rows(&rows, &self.types));
            }
            if self.right_rows.is_none() {
                if let Err(error) = self.load_right() {
                    return Some(Err(error));
                }
                continue;
            }
            if self.finished_left {
                let right_rows = self.right_rows.as_deref().unwrap_or(&[]);
                if matches!(self.join_type, JoinType::Right | JoinType::Full)
                    && self.right_cursor < right_rows.len()
                {
                    let index = self.right_cursor;
                    self.right_cursor += 1;
                    if !self.right_matched[index] {
                        let mut row = null_row(self.types.len() - self.right_width);
                        row.extend(right_rows[index].iter().cloned());
                        self.output.push(row);
                    }
                    continue;
                }
                return None;
            }
            if self.left_batch.is_none() {
                match self.left.next_batch() {
                    None => {
                        self.finished_left = true;
                    }
                    Some(Err(error)) => {
                        self.finished_left = true;
                        return Some(Err(error));
                    }
                    Some(Ok(batch)) => {
                        self.left_batch = Some(batch);
                        self.left_row = 0;
                    }
                }
                continue;
            }
            let batch = self.left_batch.as_ref()?;
            if self.left_row >= batch.len() {
                self.left_batch = None;
                continue;
            }
            let row = batch.row(self.left_row).unwrap_or_default();
            self.left_row += 1;
            if let Err(error) = self.process_left_row(row) {
                return Some(Err(error));
            }
        }
    }
}

/// Compiles a [`NestedLoopJoin`].
pub(crate) fn compile_nested_loop(
    compiler: &Compiler,
    node: &NestedLoopJoin,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let left = compiler.compile_plan(&node.left)?;
    let right = compiler.compile_plan(&node.right)?;
    let left_layout = compiler.layout_of(&node.left)?;
    let right_layout = compiler.layout_of(&node.right)?;
    let output_layout = crate::expr::Layout::concat(&left_layout, &right_layout);
    let condition = node
        .condition
        .as_ref()
        .map(|condition| compiler.expr(&output_layout, condition))
        .transpose()?;
    Ok(Box::new(NestedLoopNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        left,
        right,
        join_type: node.join_type,
        condition,
        right_rows: None,
        right_matched: Vec::new(),
        left_batch: None,
        left_row: 0,
        output: Vec::new(),
        finished_left: false,
        right_cursor: 0,
        right_width: node.right.schema().len(),
        batch_size: compiler.batch_size(),
        memory: compiler.memory_account("nested loop", compiler.work_mem()),
    }))
}
