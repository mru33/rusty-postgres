//! Hash aggregation, including `GROUP BY`, `DISTINCT` and scalar aggregates.
//!
//! Groups are keyed by the canonical [`HashKey`] of every grouping expression.
//! Each group owns one [`AggregateState`] per aggregate call, initialized,
//! accumulated and finalized through [`rusty_funcs`]. `DISTINCT` aggregates
//! additionally remember the argument keys they have already seen.
//!
//! A scalar aggregate over an empty input still produces one row
//! (`count(*) = 0`, `sum = NULL`), matching PostgreSQL. Grouped aggregation
//! over empty input produces no rows.
//!
//! [`Aggregator`] is the reusable core: the pull [`AggregateNode`] feeds it from
//! an [`ExecNode`], and the push [`crate::push::AggregateSink`] feeds it from a
//! pipeline. Both paths share the same accumulation and finalization code.
//!
//! # Spilling
//!
//! Grouped aggregation with a `work_mem` budget buffers input rows. When the
//! budget is exceeded the buffered rows are partitioned by group-key hash and
//! written to temporary run files; subsequent rows go straight to their partition.
//! After the input ends each partition is aggregated independently, and a
//! partition that is still too large is repartitioned with a new hash salt
//! before being retried. Because equal group keys always land in the same
//! partition, the multiset of result rows equals the in-memory result; output
//! order across partitions is unspecified. Scalar aggregates keep a single
//! group and never spill.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rusty_funcs::{AggregateState, cast};
use rusty_planner::plan::{HashAggregate, PlanColumn};
use rusty_types::datum::Datum;
use rusty_types::oid::OID_INVALID;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledAggregate, CompiledExpr, HashKey};
use crate::memory::{MemoryAccount, datum_width, row_width};
use crate::spill::{SpillDir, read_record, write_record};
use crate::vector::{Batch, Vector};

/// Number of hash partitions created per spill level.
const PARTITIONS: usize = 16;

/// Maximum repartition depth before a partition is processed as-is.
const MAX_REPARTITION_DEPTH: u32 = 6;

/// One aggregate's state inside a group.
struct AggregateSlot {
    state: AggregateState,
    seen: Option<HashSet<Vec<HashKey>>>,
}

/// The accumulated state of one group.
struct GroupState {
    values: Vec<Datum>,
    aggregates: Vec<AggregateSlot>,
}

/// How an aggregator is consuming rows.
enum AggregateMode {
    /// Aggregate rows immediately (no budget, a scalar aggregate, or a
    /// partition being processed).
    Direct,
    /// Buffer rows until the budget is exceeded.
    Buffered,
    /// Rows are being written to hash partitions.
    Spilled {
        dir: Rc<SpillDir>,
        paths: Vec<PathBuf>,
        salt: u32,
    },
}

/// Construction parameters for an [`Aggregator`].
pub(crate) struct AggregatorConfig {
    pub no_group: bool,
    pub input_types: Vec<u32>,
    pub work_mem: Option<usize>,
    pub batch_size: usize,
    pub memory: MemoryAccount,
    pub cancel: Option<Arc<AtomicBool>>,
}

/// Reusable hash-aggregation core.
pub(crate) struct Aggregator {
    group_expressions: Vec<CompiledExpr>,
    aggregates: Vec<CompiledAggregate>,
    no_group: bool,
    groups: Vec<GroupState>,
    index: HashMap<Vec<HashKey>, usize>,
    memory: MemoryAccount,
    finished: bool,
    budget: Option<usize>,
    input_types: Vec<u32>,
    mode: AggregateMode,
    pending: Vec<Vec<Datum>>,
    batch_size: usize,
    row_width: usize,
    cancel: Option<Arc<AtomicBool>>,
}

impl Aggregator {
    /// Creates an aggregator over compiled grouping and aggregate expressions.
    pub fn new(
        group_expressions: Vec<CompiledExpr>,
        aggregates: Vec<CompiledAggregate>,
        config: AggregatorConfig,
    ) -> Self {
        let mode = if config.no_group || config.work_mem.is_none() {
            AggregateMode::Direct
        } else {
            AggregateMode::Buffered
        };
        let row_width = config.input_types.len();
        Self {
            group_expressions,
            aggregates,
            no_group: config.no_group,
            groups: Vec::new(),
            index: HashMap::new(),
            memory: config.memory,
            finished: false,
            budget: config.work_mem,
            input_types: config.input_types,
            mode,
            pending: Vec::new(),
            batch_size: config.batch_size.max(1),
            row_width,
            cancel: config.cancel,
        }
    }

    /// Folds one batch into the aggregation.
    pub fn push_batch(&mut self, batch: &Batch) -> Result<(), ExecError> {
        crate::exec::check_cancelled(&self.cancel)?;
        if self.finished {
            return Err(ExecError::Plan(
                "aggregate received a batch after finishing".into(),
            ));
        }
        if matches!(self.mode, AggregateMode::Direct) {
            return self.aggregate_batch(batch);
        }
        if matches!(self.mode, AggregateMode::Spilled { .. }) {
            return self.spill_batch(batch);
        }
        let bytes: usize = batch.rows().iter().map(|row| row_width(row)).sum();
        match self.memory.reserve(bytes) {
            Ok(()) => {
                self.pending.extend(batch.rows());
                Ok(())
            }
            Err(ExecError::OutOfMemory { .. }) => self.start_spill(batch),
            Err(error) => Err(error),
        }
    }

    /// Finalizes the aggregation and returns its rows.
    pub fn finish(&mut self) -> Result<Vec<Vec<Datum>>, ExecError> {
        if self.finished {
            return Ok(Vec::new());
        }
        self.finished = true;
        match std::mem::replace(&mut self.mode, AggregateMode::Direct) {
            AggregateMode::Direct => self.finalize_groups(),
            AggregateMode::Buffered => {
                let pending = std::mem::take(&mut self.pending);
                self.memory.reset();
                for chunk in pending.chunks(self.batch_size) {
                    let batch = Batch::from_rows(chunk, &self.input_types)?;
                    self.aggregate_batch(&batch)?;
                }
                self.finalize_groups()
            }
            AggregateMode::Spilled { dir, paths, salt } => {
                let mut output = Vec::new();
                for path in paths {
                    if path.exists() && file_len(&path)? > 0 {
                        self.process_partition(&dir, &path, salt, 0, &mut output)?;
                    }
                }
                Ok(output)
            }
        }
    }

    /// Aggregates one batch into the group table.
    fn aggregate_batch(&mut self, batch: &Batch) -> Result<(), ExecError> {
        let group_vectors = self
            .group_expressions
            .iter()
            .map(|expression| expression.eval(batch))
            .collect::<Result<Vec<_>, _>>()?;
        let argument_vectors = self
            .aggregates
            .iter()
            .map(|aggregate| {
                aggregate
                    .args
                    .iter()
                    .map(|arg| arg.eval(batch))
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let filter_vectors = self
            .aggregates
            .iter()
            .map(|aggregate| {
                aggregate
                    .filter
                    .as_ref()
                    .map(|filter| filter.eval(batch))
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;

        for row in 0..batch.len() {
            let key: Vec<HashKey> = group_vectors
                .iter()
                .map(|vector| HashKey::from_datum(&vector.get(row).unwrap_or(Datum::Null)))
                .collect();
            let existing = self.index.get(&key).copied();
            let group = match existing {
                Some(group) => group,
                None => {
                    let values: Vec<Datum> = group_vectors
                        .iter()
                        .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                        .collect();
                    let bytes: usize = values.iter().map(datum_width).sum::<usize>() + 64;
                    self.memory.reserve(bytes)?;
                    let aggregates = self
                        .aggregates
                        .iter()
                        .map(|aggregate| AggregateSlot {
                            state: AggregateState::init(aggregate.kind),
                            seen: aggregate.distinct.then(HashSet::new),
                        })
                        .collect();
                    self.groups.push(GroupState { values, aggregates });
                    let group = self.groups.len() - 1;
                    self.index.insert(key, group);
                    group
                }
            };

            for aggregate_index in 0..self.aggregates.len() {
                if let Some(filter) = &filter_vectors[aggregate_index] {
                    match filter.get(row).unwrap_or(Datum::Null) {
                        Datum::Bool(true) => {}
                        _ => continue,
                    }
                }
                let args: Vec<Datum> = argument_vectors[aggregate_index]
                    .iter()
                    .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                    .collect();
                let slot = &mut self.groups[group].aggregates[aggregate_index];
                if let Some(seen) = &mut slot.seen {
                    if !seen.insert(HashKey::from_row(&args)) {
                        continue;
                    }
                }
                slot.state.accumulate(&args).map_err(ExecError::Function)?;
            }
        }
        Ok(())
    }

    /// Begins spilling: partitions the buffered rows and the current batch.
    fn start_spill(&mut self, batch: &Batch) -> Result<(), ExecError> {
        let dir = Rc::new(SpillDir::create("rusty_exec_agg")?);
        let paths: Vec<PathBuf> = (0..PARTITIONS).map(|_| dir.next_run_path()).collect();

        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            let pending_batch = Batch::from_rows(&pending, &self.input_types)?;
            let key_vectors = self.eval_group_keys(&pending_batch)?;
            self.write_rows(&pending, &key_vectors, &paths, 0)?;
        }
        let rows = batch.rows();
        let key_vectors = self.eval_group_keys(batch)?;
        self.write_rows(&rows, &key_vectors, &paths, 0)?;
        self.memory.reset();
        self.mode = AggregateMode::Spilled {
            dir,
            paths,
            salt: 0,
        };
        Ok(())
    }

    /// Writes one batch's rows into the existing partitions.
    fn spill_batch(&mut self, batch: &Batch) -> Result<(), ExecError> {
        let (paths, salt) = match &self.mode {
            AggregateMode::Spilled { paths, salt, .. } => (paths.clone(), *salt),
            _ => return Ok(()),
        };
        let rows = batch.rows();
        let key_vectors = self.eval_group_keys(batch)?;
        self.write_rows(&rows, &key_vectors, &paths, salt)
    }

    /// Evaluates the grouping expressions of a batch.
    fn eval_group_keys(&self, batch: &Batch) -> Result<Vec<Vector>, ExecError> {
        self.group_expressions
            .iter()
            .map(|expression| expression.eval(batch))
            .collect()
    }

    /// Distributes rows over `paths` by hashed group key.
    fn write_rows(
        &self,
        rows: &[Vec<Datum>],
        key_vectors: &[Vector],
        paths: &[PathBuf],
        salt: u32,
    ) -> Result<(), ExecError> {
        let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); paths.len()];
        for row in 0..rows.len() {
            let key: Vec<HashKey> = key_vectors
                .iter()
                .map(|vector| HashKey::from_datum(&vector.get(row).unwrap_or(Datum::Null)))
                .collect();
            buckets[partition_of(&key, paths.len(), salt)].push(row);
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
            for &row in indices {
                write_record(&mut writer, 0, &[], &rows[row])?;
            }
            writer.flush()?;
        }
        Ok(())
    }

    /// Aggregates the groups in memory into the final row list.
    fn finalize_groups(&mut self) -> Result<Vec<Vec<Datum>>, ExecError> {
        if self.no_group && self.groups.is_empty() {
            let aggregates = self
                .aggregates
                .iter()
                .map(|aggregate| AggregateSlot {
                    state: AggregateState::init(aggregate.kind),
                    seen: None,
                })
                .collect();
            self.groups.push(GroupState {
                values: Vec::new(),
                aggregates,
            });
        }
        let mut output = Vec::with_capacity(self.groups.len());
        for group in std::mem::take(&mut self.groups) {
            let mut row = group.values;
            for (slot, aggregate) in group.aggregates.into_iter().zip(&self.aggregates) {
                let mut value = slot.state.finalize().map_err(ExecError::Function)?;
                if !value.is_null()
                    && aggregate.result_type != OID_INVALID
                    && value.type_oid() != aggregate.result_type
                {
                    value = cast(&value, aggregate.result_type).map_err(ExecError::Function)?;
                }
                row.push(value);
            }
            output.push(row);
        }
        Ok(output)
    }

    /// Processes one spilled partition, repartitioning it when it is still too
    /// large.
    fn process_partition(
        &self,
        dir: &Rc<SpillDir>,
        path: &Path,
        salt: u32,
        depth: u32,
        output: &mut Vec<Vec<Datum>>,
    ) -> Result<(), ExecError> {
        let budget = self.budget.unwrap_or(usize::MAX);
        if file_len(path)? > budget as u64 && depth < MAX_REPARTITION_DEPTH {
            let subpaths: Vec<PathBuf> = (0..PARTITIONS).map(|_| dir.next_run_path()).collect();
            let mut reader = BufReader::new(File::open(path)?);
            loop {
                crate::exec::check_cancelled(&self.cancel)?;
                let mut rows = Vec::with_capacity(self.batch_size);
                while rows.len() < self.batch_size {
                    match read_record(&mut reader, 0, self.row_width)? {
                        Some((_, _, row)) => rows.push(row),
                        None => break,
                    }
                }
                if rows.is_empty() {
                    break;
                }
                let batch = Batch::from_rows(&rows, &self.input_types)?;
                let key_vectors = self.eval_group_keys(&batch)?;
                self.write_rows(&rows, &key_vectors, &subpaths, salt + 1)?;
            }
            let _ = std::fs::remove_file(path);
            for subpath in subpaths {
                if subpath.exists() && file_len(&subpath)? > 0 {
                    self.process_partition(dir, &subpath, salt + 1, depth + 1, output)?;
                }
            }
            return Ok(());
        }

        let mut aggregator = Aggregator::new(
            self.group_expressions.clone(),
            self.aggregates.clone(),
            AggregatorConfig {
                no_group: self.no_group,
                input_types: self.input_types.clone(),
                work_mem: None,
                batch_size: self.batch_size,
                memory: MemoryAccount::new("aggregate partition", self.budget),
                cancel: self.cancel.clone(),
            },
        );
        let mut reader = BufReader::new(File::open(path)?);
        loop {
            crate::exec::check_cancelled(&self.cancel)?;
            let mut rows = Vec::with_capacity(self.batch_size);
            while rows.len() < self.batch_size {
                match read_record(&mut reader, 0, self.row_width)? {
                    Some((_, _, row)) => rows.push(row),
                    None => break,
                }
            }
            if rows.is_empty() {
                break;
            }
            let batch = Batch::from_rows(&rows, &self.input_types)?;
            aggregator.push_batch(&batch)?;
        }
        output.extend(aggregator.finish()?);
        Ok(())
    }
}

/// Returns the length of a file in bytes.
fn file_len(path: &Path) -> Result<u64, ExecError> {
    Ok(std::fs::metadata(path)?.len())
}

/// Hashes a group key into a partition.
fn partition_of(key: &[HashKey], partitions: usize, salt: u32) -> usize {
    let mut hasher = DefaultHasher::new();
    salt.hash(&mut hasher);
    key.hash(&mut hasher);
    (hasher.finish() as usize) % partitions
}

/// Consumes its input into groups, then emits one row per group.
struct AggregateNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    aggregator: Aggregator,
    output: Option<Vec<Vec<Datum>>>,
    position: usize,
    batch_size: usize,
}

impl ExecNode for AggregateNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.output.is_none() {
            loop {
                match self.input.next_batch() {
                    Some(Ok(batch)) => {
                        if let Err(error) = self.aggregator.push_batch(&batch) {
                            return Some(Err(error));
                        }
                    }
                    Some(Err(error)) => return Some(Err(error)),
                    None => break,
                }
            }
            match self.aggregator.finish() {
                Ok(rows) => self.output = Some(rows),
                Err(error) => return Some(Err(error)),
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
        let columns = self
            .types
            .iter()
            .enumerate()
            .map(|(column, type_oid)| {
                let values: Vec<Datum> = chunk.iter().map(|row| row[column].clone()).collect();
                Vector::try_from_datums(&values, *type_oid)
            })
            .collect::<Result<Vec<_>, _>>();
        match columns.and_then(|columns| Batch::try_new_with_len(columns, chunk.len())) {
            Ok(batch) => Some(Ok(batch)),
            Err(error) => Some(Err(error)),
        }
    }
}

/// Compiles a [`HashAggregate`] into a pull node.
pub(crate) fn compile(
    compiler: &Compiler,
    node: &HashAggregate,
) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let layout = compiler.layout_of(&node.input)?;
    let group_expressions = node
        .group_by
        .iter()
        .map(|expression| compiler.expr(&layout, expression))
        .collect::<Result<Vec<_>, _>>()?;
    let aggregates = compiler.aggregates(&node.aggregates, &layout)?;
    let input_types = node
        .input
        .schema()
        .iter()
        .map(|column| column.type_oid)
        .collect();
    let work_mem = compiler.work_mem();
    Ok(Box::new(AggregateNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        input,
        aggregator: Aggregator::new(
            group_expressions,
            aggregates,
            AggregatorConfig {
                no_group: node.group_by.is_empty(),
                input_types,
                work_mem,
                batch_size: compiler.batch_size(),
                memory: compiler.memory_account("hash aggregate", work_mem),
                cancel: compiler.cancel_flag(),
            },
        ),
        output: None,
        position: 0,
        batch_size: compiler.batch_size(),
    }))
}
