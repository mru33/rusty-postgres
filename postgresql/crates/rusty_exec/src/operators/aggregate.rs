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

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

use rusty_funcs::{AggregateKind, AggregateState, FuncError, Registry, cast};
use rusty_planner::plan::{HashAggregate, Plan, PlanColumn};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_INVALID, OID_NUMERIC,
};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledAggregate, CompiledExpr, HashKey};
use crate::memory::{MemoryAccount, datum_width, row_width};
use crate::operators::scan::WorkStealingQueue;
use crate::provider::ScanAggregate;
use crate::spill::{SpillDir, read_record, write_record};
use crate::vector::{Batch, Vector};

/// Number of hash partitions created per spill level.
const PARTITIONS: usize = 16;

/// Maximum repartition depth before a partition is processed as-is.
const MAX_REPARTITION_DEPTH: u32 = 6;

/// One row buffered for an aggregate with an ordering key.
struct OrderedEntry {
    key: Vec<Datum>,
    args: Vec<Datum>,
}

/// One aggregate's state inside a group.
struct AggregateSlot {
    state: AggregateState,
    seen: Option<HashSet<Vec<HashKey>>>,
    ordered: Option<Vec<OrderedEntry>>,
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
    pub registry: Rc<Registry>,
}

/// Index mapping group keys to group positions.
enum GroupIndex {
    Single(HashMap<HashKey, usize>),
    Multi(HashMap<Vec<HashKey>, usize>),
}

impl GroupIndex {
    fn new(group_width: usize) -> Self {
        if group_width == 1 {
            Self::Single(HashMap::new())
        } else {
            Self::Multi(HashMap::new())
        }
    }

    fn get_single(&self, key: &HashKey) -> Option<usize> {
        match self {
            Self::Single(index) => index.get(key).copied(),
            Self::Multi(_) => None,
        }
    }

    fn insert_single(&mut self, key: HashKey, group: usize) {
        if let Self::Single(index) = self {
            index.insert(key, group);
        }
    }

    fn get_multi(&self, key: &[HashKey]) -> Option<usize> {
        match self {
            Self::Multi(index) => index.get(key).copied(),
            Self::Single(_) => None,
        }
    }

    fn insert_multi(&mut self, key: Vec<HashKey>, group: usize) {
        if let Self::Multi(index) = self {
            index.insert(key, group);
        }
    }

    fn is_single(&self) -> bool {
        matches!(self, Self::Single(_))
    }
}

/// Reusable hash-aggregation core.
pub(crate) struct Aggregator {
    group_expressions: Vec<CompiledExpr>,
    aggregates: Vec<CompiledAggregate>,
    no_group: bool,
    groups: Vec<GroupState>,
    index: GroupIndex,
    memory: MemoryAccount,
    finished: bool,
    budget: Option<usize>,
    input_types: Vec<u32>,
    mode: AggregateMode,
    pending: Vec<Vec<Datum>>,
    batch_size: usize,
    row_width: usize,
    cancel: Option<Arc<AtomicBool>>,
    registry: Rc<Registry>,
}

/// Returns whether an aggregate's `FILTER` accepts row `row`.
///
/// This matches `filter.get(row).unwrap_or(Datum::Null) == Datum::Bool(true)`,
/// reading the common boolean vector directly without building a [`Datum`].
fn filter_passes(filter: &Vector, row: usize) -> bool {
    match filter {
        Vector::Bool(values) => matches!(values.get(row), Some(Some(true))),
        _ => matches!(filter.get(row), Some(Datum::Bool(true))),
    }
}

/// Collects one row of aggregate arguments into `target`, reusing its buffer.
fn collect_args(target: &mut Vec<Datum>, arg_vectors: &[Cow<'_, Vector>], row: usize) {
    target.clear();
    target.extend(
        arg_vectors
            .iter()
            .map(|vector| vector.get(row).unwrap_or(Datum::Null)),
    );
}

/// Builds the canonical DISTINCT key of one argument row into `target`,
/// reusing its buffer.
fn collect_distinct_key(target: &mut Vec<HashKey>, arg_vectors: &[Cow<'_, Vector>], row: usize) {
    target.clear();
    target.extend(
        arg_vectors
            .iter()
            .map(|vector| HashKey::from_vector(vector, row)),
    );
}

fn accumulate_slot(
    slot: &mut AggregateSlot,
    arg_vectors: &[Cow<'_, Vector>],
    order_vectors: &[Cow<'_, Vector>],
    row: usize,
    args_scratch: &mut Vec<Datum>,
    key_scratch: &mut Vec<HashKey>,
) -> Result<(), ExecError> {
    // Plain aggregate: no DISTINCT and no ORDER BY. Multi-argument calls use
    // the reusable scratch buffer; zero/one argument calls need no vector.
    if slot.seen.is_none() && slot.ordered.is_none() {
        return match arg_vectors.len() {
            0 => slot.state.accumulate(&[]).map_err(ExecError::Function),
            1 => {
                let arg = arg_vectors[0].get(row).unwrap_or(Datum::Null);
                slot.state
                    .accumulate(std::slice::from_ref(&arg))
                    .map_err(ExecError::Function)
            }
            _ => {
                collect_args(args_scratch, arg_vectors, row);
                slot.state
                    .accumulate(args_scratch)
                    .map_err(ExecError::Function)
            }
        };
    }

    // DISTINCT check. The scratch key is borrowed for the lookup; only a newly
    // seen key moves into the set, taking the scratch buffer with it. Rows that
    // duplicate an existing key keep the scratch allocation for the next row.
    if let Some(seen) = &mut slot.seen {
        collect_distinct_key(key_scratch, arg_vectors, row);
        if seen.contains(key_scratch.as_slice()) {
            return Ok(());
        }
        let owned_key = std::mem::take(key_scratch);
        seen.insert(owned_key);
    }

    // ORDER BY aggregates retain every row's arguments and ordering keys until
    // finalization, so those vectors must be owned and cannot use scratch.
    if let Some(ordered) = &mut slot.ordered {
        let args: Vec<Datum> = arg_vectors
            .iter()
            .map(|vector| vector.get(row).unwrap_or(Datum::Null))
            .collect();
        let key = order_vectors
            .iter()
            .map(|vector| vector.get(row).unwrap_or(Datum::Null))
            .collect();
        ordered.push(OrderedEntry { key, args });
        return Ok(());
    }

    // DISTINCT without ORDER BY: accumulate through the reusable args buffer.
    collect_args(args_scratch, arg_vectors, row);
    slot.state
        .accumulate(args_scratch)
        .map_err(ExecError::Function)?;
    Ok(())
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
        let index = GroupIndex::new(group_expressions.len());
        Self {
            group_expressions,
            aggregates,
            no_group: config.no_group,
            groups: Vec::new(),
            index,
            memory: config.memory,
            finished: false,
            budget: config.work_mem,
            input_types: config.input_types,
            mode,
            pending: Vec::new(),
            batch_size: config.batch_size.max(1),
            row_width,
            cancel: config.cancel,
            registry: config.registry,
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
        let rows = batch.rows();
        let bytes: usize = rows.iter().map(|row| row_width(row)).sum();
        match self.memory.reserve(bytes) {
            Ok(()) => {
                self.pending.extend(rows);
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
        // Plain column references borrow the batch columns instead of cloning
        // their whole vector; computed expressions still materialize a vector.
        let group_vectors = self
            .group_expressions
            .iter()
            .map(|expression| expression.eval_ref(batch))
            .collect::<Result<Vec<_>, _>>()?;
        let argument_vectors = self
            .aggregates
            .iter()
            .map(|aggregate| {
                aggregate
                    .args
                    .iter()
                    .map(|arg| arg.eval_ref(batch))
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
                    .map(|filter| filter.eval_ref(batch))
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let order_vectors = self
            .aggregates
            .iter()
            .map(|aggregate| {
                aggregate
                    .order_by
                    .iter()
                    .map(|key| key.expr.eval_ref(batch))
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Reused across every row of this batch. The group key buffer moves
        // into the group index only when a new group is created.
        let mut key_scratch: Vec<HashKey> = Vec::new();
        let mut args_scratch: Vec<Datum> = Vec::new();

        // Scalar aggregate fast path: one group, no key hashing.
        if self.group_expressions.is_empty() {
            if self.groups.is_empty() {
                let aggregates = self
                    .aggregates
                    .iter()
                    .map(|aggregate| AggregateSlot {
                        state: if aggregate.order_by.is_empty() {
                            AggregateState::init(aggregate.kind)
                                .with_order_descending(aggregate.order_descending)
                        } else {
                            AggregateState::init_ordered(aggregate.kind)
                                .with_order_descending(aggregate.order_descending)
                        },
                        seen: aggregate.distinct.then(HashSet::new),
                        ordered: (!aggregate.order_by.is_empty()).then(Vec::new),
                    })
                    .collect();
                self.groups.push(GroupState {
                    values: Vec::new(),
                    aggregates,
                });
                // Keep the empty-key entry pointing at the single scalar group.
                self.index.insert_multi(Vec::new(), 0);
            }
            let group = 0usize;
            for row in 0..batch.len() {
                for aggregate_index in 0..self.aggregates.len() {
                    if let Some(filter) = &filter_vectors[aggregate_index] {
                        if !filter_passes(filter, row) {
                            continue;
                        }
                    }
                    let slot = &mut self.groups[group].aggregates[aggregate_index];
                    accumulate_slot(
                        slot,
                        &argument_vectors[aggregate_index],
                        &order_vectors[aggregate_index],
                        row,
                        &mut args_scratch,
                        &mut key_scratch,
                    )?;
                }
            }
            return Ok(());
        }

        if self.index.is_single() {
            for row in 0..batch.len() {
                let key = HashKey::from_vector(&group_vectors[0], row);
                let group = match self.index.get_single(&key) {
                    Some(group) => group,
                    None => {
                        let values = vec![group_vectors[0].get(row).unwrap_or(Datum::Null)];
                        let bytes: usize = values.iter().map(datum_width).sum::<usize>() + 64;
                        self.memory.reserve(bytes)?;
                        let aggregates = self
                            .aggregates
                            .iter()
                            .map(|aggregate| AggregateSlot {
                                state: if aggregate.order_by.is_empty() {
                                    AggregateState::init(aggregate.kind)
                                        .with_order_descending(aggregate.order_descending)
                                } else {
                                    AggregateState::init_ordered(aggregate.kind)
                                        .with_order_descending(aggregate.order_descending)
                                },
                                seen: aggregate.distinct.then(HashSet::new),
                                ordered: (!aggregate.order_by.is_empty()).then(Vec::new),
                            })
                            .collect();
                        self.groups.push(GroupState { values, aggregates });
                        let group = self.groups.len() - 1;
                        self.index.insert_single(key, group);
                        group
                    }
                };

                for aggregate_index in 0..self.aggregates.len() {
                    if let Some(filter) = &filter_vectors[aggregate_index] {
                        if !filter_passes(filter, row) {
                            continue;
                        }
                    }
                    let slot = &mut self.groups[group].aggregates[aggregate_index];
                    accumulate_slot(
                        slot,
                        &argument_vectors[aggregate_index],
                        &order_vectors[aggregate_index],
                        row,
                        &mut args_scratch,
                        &mut key_scratch,
                    )?;
                }
            }
        } else {
            for row in 0..batch.len() {
                key_scratch.clear();
                key_scratch.extend(
                    group_vectors
                        .iter()
                        .map(|vector| HashKey::from_vector(vector, row)),
                );
                let group = match self.index.get_multi(key_scratch.as_slice()) {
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
                                state: if aggregate.order_by.is_empty() {
                                    AggregateState::init(aggregate.kind)
                                        .with_order_descending(aggregate.order_descending)
                                } else {
                                    AggregateState::init_ordered(aggregate.kind)
                                        .with_order_descending(aggregate.order_descending)
                                },
                                seen: aggregate.distinct.then(HashSet::new),
                                ordered: (!aggregate.order_by.is_empty()).then(Vec::new),
                            })
                            .collect();
                        self.groups.push(GroupState { values, aggregates });
                        let group = self.groups.len() - 1;
                        // The new group owns the key buffer; leave a fresh scratch
                        // for subsequent rows.
                        let owned_key = std::mem::take(&mut key_scratch);
                        self.index.insert_multi(owned_key, group);
                        group
                    }
                };

                for aggregate_index in 0..self.aggregates.len() {
                    if let Some(filter) = &filter_vectors[aggregate_index] {
                        if !filter_passes(filter, row) {
                            continue;
                        }
                    }
                    let slot = &mut self.groups[group].aggregates[aggregate_index];
                    accumulate_slot(
                        slot,
                        &argument_vectors[aggregate_index],
                        &order_vectors[aggregate_index],
                        row,
                        &mut args_scratch,
                        &mut key_scratch,
                    )?;
                }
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
    fn eval_group_keys<'a>(&'a self, batch: &'a Batch) -> Result<Vec<Cow<'a, Vector>>, ExecError> {
        self.group_expressions
            .iter()
            .map(|expression| expression.eval_ref(batch))
            .collect()
    }

    /// Distributes rows over `paths` by hashed group key.
    fn write_rows(
        &self,
        rows: &[Vec<Datum>],
        key_vectors: &[Cow<'_, Vector>],
        paths: &[PathBuf],
        salt: u32,
    ) -> Result<(), ExecError> {
        let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); paths.len()];
        if key_vectors.len() == 1 {
            for row in 0..rows.len() {
                let key = HashKey::from_vector(&key_vectors[0], row);
                let partition = partition_of(std::slice::from_ref(&key), paths.len(), salt);
                buckets[partition].push(row);
            }
        } else {
            let mut key_scratch: Vec<HashKey> = Vec::new();
            for row in 0..rows.len() {
                key_scratch.clear();
                key_scratch.extend(
                    key_vectors
                        .iter()
                        .map(|vector| HashKey::from_vector(vector, row)),
                );
                let partition = partition_of(&key_scratch, paths.len(), salt);
                buckets[partition].push(row);
            }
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
                    state: if aggregate.order_by.is_empty() {
                        AggregateState::init(aggregate.kind)
                            .with_order_descending(aggregate.order_descending)
                    } else {
                        AggregateState::init_ordered(aggregate.kind)
                            .with_order_descending(aggregate.order_descending)
                    },
                    seen: None,
                    ordered: (!aggregate.order_by.is_empty()).then(Vec::new),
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
            for (mut slot, aggregate) in group.aggregates.into_iter().zip(&self.aggregates) {
                if let Some(mut ordered) = slot.ordered.take() {
                    sort_ordered(&self.registry, &aggregate.order_by, &mut ordered)?;
                    for entry in ordered {
                        slot.state
                            .accumulate(&entry.args)
                            .map_err(ExecError::Function)?;
                    }
                }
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
                registry: Rc::clone(&self.registry),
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

/// Builds the next output batch by moving up to `batch_size` rows out of the
/// prefix starting at `position`, advancing `position`.
///
/// Each row is moved with [`std::mem::take`] rather than cloned, so
/// text/bytea/numeric values are not copied on the way out of an aggregate,
/// and the row slice is never shifted. Consumed positions keep an empty row
/// shell until the output vector is dropped. Returns `Ok(None)` once
/// `position` reaches the end.
pub(crate) fn take_output_batch(
    rows: &mut [Vec<Datum>],
    position: &mut usize,
    batch_size: usize,
    types: &[u32],
) -> Result<Option<Batch>, ExecError> {
    if *position >= rows.len() {
        return Ok(None);
    }
    let end = position.saturating_add(batch_size.max(1)).min(rows.len());
    let chunk: Vec<Vec<Datum>> = rows[*position..end]
        .iter_mut()
        .map(std::mem::take)
        .collect();
    *position = end;
    Batch::from_owned_rows(chunk, types).map(Some)
}

/// Hashes a group key into a partition.
fn partition_of(key: &[HashKey], partitions: usize, salt: u32) -> usize {
    let mut hasher = DefaultHasher::new();
    salt.hash(&mut hasher);
    key.hash(&mut hasher);
    (hasher.finish() as usize) % partitions
}

/// The parts of an aggregate a parallel worker needs.
#[derive(Clone, Copy)]
struct AggregateDescriptor {
    kind: AggregateKind,
    argument_type: Option<u32>,
    result_type: u32,
}

impl AggregateDescriptor {
    /// Returns whether the aggregate can be accumulated without its compiled
    /// expressions (no `DISTINCT`, at most one argument).
    fn supports(aggregate: &CompiledAggregate) -> bool {
        !aggregate.distinct
            && aggregate.order_by.is_empty()
            && aggregate.args.len() <= 1
            && matches!(
                aggregate.kind,
                AggregateKind::CountStar
                    | AggregateKind::Count
                    | AggregateKind::Sum
                    | AggregateKind::Min
                    | AggregateKind::Max
            )
    }

    /// Extracts the descriptor of a compiled aggregate.
    fn from_compiled(aggregate: &CompiledAggregate) -> Self {
        Self {
            kind: aggregate.kind,
            argument_type: aggregate.args.first().map(CompiledExpr::type_oid),
            result_type: aggregate.result_type,
        }
    }
}

/// A worker-local accumulator for one aggregate.
#[derive(Clone)]
enum LocalAccumulator {
    Count(i64),
    SumInteger { sum: i128, count: i64 },
    SumNumeric { sum: Numeric, count: i64 },
    SumFloat { sum: f64, single: bool, count: i64 },
    AvgInteger { sum: i128, count: i64 },
    AvgNumeric { sum: Numeric, count: i64 },
    AvgFloat { sum: f64, count: i64 },
    Min(Option<Datum>),
    Max(Option<Datum>),
}

impl LocalAccumulator {
    /// Creates the accumulator for a descriptor.
    fn new(descriptor: &AggregateDescriptor) -> Option<Self> {
        Some(match descriptor.kind {
            AggregateKind::CountStar | AggregateKind::Count => Self::Count(0),
            AggregateKind::Sum => match descriptor.argument_type {
                Some(OID_INT2 | OID_INT4) => Self::SumInteger { sum: 0, count: 0 },
                Some(OID_INT8 | OID_NUMERIC) => Self::SumNumeric {
                    sum: Numeric::zero(),
                    count: 0,
                },
                Some(OID_FLOAT4) => Self::SumFloat {
                    sum: 0.0,
                    single: true,
                    count: 0,
                },
                Some(OID_FLOAT8) => Self::SumFloat {
                    sum: 0.0,
                    single: false,
                    count: 0,
                },
                _ => return None,
            },
            AggregateKind::Avg => match descriptor.argument_type {
                Some(OID_INT2 | OID_INT4 | OID_INT8) => Self::AvgInteger { sum: 0, count: 0 },
                Some(OID_NUMERIC) => Self::AvgNumeric {
                    sum: Numeric::zero(),
                    count: 0,
                },
                Some(OID_FLOAT4 | OID_FLOAT8) => Self::AvgFloat { sum: 0.0, count: 0 },
                _ => return None,
            },
            AggregateKind::Min => Self::Min(None),
            AggregateKind::Max => Self::Max(None),
            _ => return None,
        })
    }

    /// Folds one value in.
    fn add(
        &mut self,
        descriptor: &AggregateDescriptor,
        value: Option<&Datum>,
        registry: &Registry,
    ) -> Result<(), ExecError> {
        if descriptor.kind == AggregateKind::CountStar {
            if let Self::Count(count) = self {
                *count = count.saturating_add(1);
            }
            return Ok(());
        }
        let Some(value) = value else {
            return Ok(());
        };
        if value.is_null() {
            return Ok(());
        }
        match self {
            Self::Count(count) => *count = count.saturating_add(1),
            Self::SumInteger { sum, count } => {
                if let Some(value) = integer_of(value) {
                    *sum = sum.saturating_add(value);
                    *count = count.saturating_add(1);
                }
            }
            Self::SumNumeric { sum, count } => {
                if let Some(value) = numeric_of(value) {
                    *sum = sum
                        .checked_add(&value)
                        .map_err(|_| ExecError::Function(FuncError::Overflow))?;
                    *count = count.saturating_add(1);
                }
            }
            Self::SumFloat { sum, count, .. } => {
                if let Some(value) = float_of(value) {
                    *sum += value;
                    *count = count.saturating_add(1);
                }
            }
            Self::AvgInteger { sum, count } => {
                if let Some(value) = integer_of(value) {
                    *sum = sum.saturating_add(value);
                    *count = count.saturating_add(1);
                }
            }
            Self::AvgNumeric { sum, count } => {
                if let Some(value) = numeric_of(value) {
                    *sum = sum
                        .checked_add(&value)
                        .map_err(|_| ExecError::Function(FuncError::Overflow))?;
                    *count = count.saturating_add(1);
                }
            }
            Self::AvgFloat { sum, count } => {
                if let Some(value) = float_of(value) {
                    *sum += value;
                    *count = count.saturating_add(1);
                }
            }
            Self::Min(current) => {
                let replace = match current {
                    None => true,
                    Some(existing) => compare_datums(registry, value, existing)? == Ordering::Less,
                };
                if replace {
                    *current = Some(value.clone());
                }
            }
            Self::Max(current) => {
                let replace = match current {
                    None => true,
                    Some(existing) => {
                        compare_datums(registry, value, existing)? == Ordering::Greater
                    }
                };
                if replace {
                    *current = Some(value.clone());
                }
            }
        }
        Ok(())
    }

    /// Produces the aggregate result.
    fn finalize(
        self,
        descriptor: &AggregateDescriptor,
        registry: &Registry,
    ) -> Result<Datum, ExecError> {
        let value = match self {
            Self::Count(count) => Datum::Int8(count),
            Self::SumInteger { sum, count } => {
                if count == 0 {
                    Datum::Null
                } else {
                    Datum::Int8(
                        i64::try_from(sum).map_err(|_| ExecError::Function(FuncError::Overflow))?,
                    )
                }
            }
            Self::SumNumeric { sum, count } => {
                if count == 0 {
                    Datum::Null
                } else {
                    Datum::Numeric(sum)
                }
            }
            Self::SumFloat { sum, single, count } => {
                if count == 0 {
                    Datum::Null
                } else if single {
                    Datum::Float4(sum as f32)
                } else {
                    Datum::Float8(sum)
                }
            }
            Self::AvgInteger { sum, count } => {
                if count == 0 {
                    Datum::Null
                } else {
                    let sum = Numeric::parse(&sum.to_string())
                        .map_err(|_| ExecError::Function(FuncError::Overflow))?;
                    registry
                        .call("numeric_div", &[Datum::Numeric(sum), Datum::Int8(count)])
                        .map_err(ExecError::Function)?
                }
            }
            Self::AvgNumeric { sum, count } => {
                if count == 0 {
                    Datum::Null
                } else {
                    registry
                        .call("numeric_div", &[Datum::Numeric(sum), Datum::Int8(count)])
                        .map_err(ExecError::Function)?
                }
            }
            Self::AvgFloat { sum, count } => {
                if count == 0 {
                    Datum::Null
                } else {
                    Datum::Float8(sum / count as f64)
                }
            }
            Self::Min(value) | Self::Max(value) => value.unwrap_or(Datum::Null),
        };
        let mut value = value;
        if !value.is_null()
            && descriptor.result_type != OID_INVALID
            && value.type_oid() != descriptor.result_type
        {
            value = cast(&value, descriptor.result_type).map_err(ExecError::Function)?;
        }
        Ok(value)
    }
}

/// Compares two datums through the registry.
fn compare_datums(registry: &Registry, left: &Datum, right: &Datum) -> Result<Ordering, ExecError> {
    let less = registry
        .call("lt", &[left.clone(), right.clone()])
        .map_err(ExecError::Function)?;
    if matches!(less, Datum::Bool(true)) {
        return Ok(Ordering::Less);
    }
    let greater = registry
        .call("gt", &[left.clone(), right.clone()])
        .map_err(ExecError::Function)?;
    if matches!(greater, Datum::Bool(true)) {
        return Ok(Ordering::Greater);
    }
    Ok(Ordering::Equal)
}

/// Sorts buffered aggregate rows by their `WITHIN GROUP` / `ORDER BY` keys.
fn sort_ordered(
    registry: &Registry,
    keys: &[crate::expr::CompiledOrderKey],
    entries: &mut [OrderedEntry],
) -> Result<(), ExecError> {
    let mut failure = None;
    entries.sort_by(|left, right| {
        if failure.is_some() {
            return Ordering::Equal;
        }
        for (index, key) in keys.iter().enumerate() {
            let left_value = left.key.get(index).unwrap_or(&Datum::Null);
            let right_value = right.key.get(index).unwrap_or(&Datum::Null);
            let ordering = match (left_value.is_null(), right_value.is_null()) {
                (true, true) => Ordering::Equal,
                (true, false) => {
                    if key.nulls_first {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    }
                }
                (false, true) => {
                    if key.nulls_first {
                        Ordering::Greater
                    } else {
                        Ordering::Less
                    }
                }
                (false, false) => match compare_datums(registry, left_value, right_value) {
                    Ok(ordering) => {
                        if key.ascending {
                            ordering
                        } else {
                            ordering.reverse()
                        }
                    }
                    Err(error) => {
                        failure = Some(error);
                        return Ordering::Equal;
                    }
                },
            };
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        Ordering::Equal
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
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

/// A worker's finalized group, or an error raised while aggregating.
type WorkerMessage = Result<(usize, Vec<Datum>), ExecError>;

/// One row pre-evaluated for parallel aggregation.
///
/// Parallel aggregates accept at most one argument per call, so `args` stores
/// one optional datum per aggregate rather than a nested vector.
struct PreparedRow {
    group: Vec<HashKey>,
    group_values: Vec<Datum>,
    args: Vec<Option<Datum>>,
    passes: Vec<bool>,
    index: usize,
}

/// One group inside a worker.
struct LocalGroup {
    values: Vec<Datum>,
    accumulators: Vec<LocalAccumulator>,
    sequence: usize,
}

/// Parallel grouped aggregation: workers own disjoint hash partitions and the
/// combine step orders groups by their first input row.
struct ParallelAggregateNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    group_expressions: Vec<CompiledExpr>,
    aggregates: Vec<CompiledAggregate>,
    input_types: Vec<u32>,
    workers: usize,
    batch_size: usize,
    output: Option<Vec<Vec<Datum>>>,
    position: usize,
    memory: MemoryAccount,
    cancel: Option<Arc<AtomicBool>>,
    work_mem: Option<usize>,
    registry: Registry,
}

impl ParallelAggregateNode {
    /// Drains the input and runs either the parallel or the serial fallback.
    fn fill(&mut self) -> Result<(), ExecError> {
        let mut rows = Vec::new();
        let mut fallback = false;
        loop {
            crate::exec::check_cancelled(&self.cancel)?;
            let batch = match self.input.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let batch_rows = batch.rows();
            if !fallback {
                let bytes: usize = batch_rows.iter().map(|row| row_width(row)).sum();
                match self.memory.reserve(bytes) {
                    Ok(()) => {}
                    Err(ExecError::OutOfMemory { .. }) => fallback = true,
                    Err(error) => return Err(error),
                }
            }
            rows.extend(batch_rows);
        }
        if fallback {
            return self.finish_serial(rows);
        }
        let prepared = self.prepare(&rows)?;
        self.memory.reset();
        self.output = Some(self.finish_parallel(prepared)?);
        Ok(())
    }

    /// Evaluates grouping keys, arguments and filters for every row.
    fn prepare(&self, rows: &[Vec<Datum>]) -> Result<Vec<PreparedRow>, ExecError> {
        let batch = Batch::from_rows(rows, &self.input_types)?;
        let group_vectors = self
            .group_expressions
            .iter()
            .map(|expression| expression.eval_ref(&batch))
            .collect::<Result<Vec<_>, _>>()?;
        let argument_vectors = self
            .aggregates
            .iter()
            .map(|aggregate| {
                aggregate
                    .args
                    .iter()
                    .map(|arg| arg.eval_ref(&batch))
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
                    .map(|filter| filter.eval_ref(&batch))
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut prepared = Vec::with_capacity(rows.len());
        for row in 0..rows.len() {
            let group: Vec<HashKey> = group_vectors
                .iter()
                .map(|vector| HashKey::from_vector(vector, row))
                .collect();
            let group_values: Vec<Datum> = group_vectors
                .iter()
                .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                .collect();
            // Parallel-supported aggregates have at most one argument.
            let args: Vec<Option<Datum>> = argument_vectors
                .iter()
                .map(|vectors| {
                    vectors
                        .first()
                        .map(|vector| vector.get(row).unwrap_or(Datum::Null))
                })
                .collect();
            let passes: Vec<bool> = filter_vectors
                .iter()
                .map(|filter| match filter {
                    None => true,
                    Some(vector) => filter_passes(vector, row),
                })
                .collect();
            prepared.push(PreparedRow {
                group,
                group_values,
                args,
                passes,
                index: row,
            });
        }
        Ok(prepared)
    }

    /// Runs workers over hash partitions and combines their disjoint groups.
    fn finish_parallel(&self, prepared: Vec<PreparedRow>) -> Result<Vec<Vec<Datum>>, ExecError> {
        let workers = self.workers.max(1);
        let partition_count = (workers * 4).max(4);
        let mut partitions: Vec<Vec<usize>> = vec![Vec::new(); partition_count];
        for (index, row) in prepared.iter().enumerate() {
            partitions[partition_of(&row.group, partition_count, 0)].push(index);
        }
        let prepared = Arc::new(prepared);
        let partitions = Arc::new(partitions);
        let queue = Arc::new(WorkStealingQueue::new(workers));
        for partition in 0..partition_count {
            queue.push(partition);
        }
        let descriptors = Arc::new(
            self.aggregates
                .iter()
                .map(AggregateDescriptor::from_compiled)
                .collect::<Vec<_>>(),
        );
        let registry = self.registry.clone();
        let (sender, receiver) = mpsc::channel::<WorkerMessage>();
        std::thread::scope(|scope| {
            for worker in 0..workers {
                let queue = Arc::clone(&queue);
                let prepared = Arc::clone(&prepared);
                let partitions = Arc::clone(&partitions);
                let descriptors = Arc::clone(&descriptors);
                let registry = registry.clone();
                let sender = sender.clone();
                scope.spawn(move || {
                    // Keys map to positions in `groups`; lookups borrow the
                    // prepared key slice so existing groups do not clone it.
                    let mut group_index: HashMap<Vec<HashKey>, usize> = HashMap::new();
                    let mut groups: Vec<LocalGroup> = Vec::new();
                    while let Some(partition) = queue.take(worker) {
                        for &index in &partitions[partition] {
                            let row = &prepared[index];
                            let group_position =
                                match group_index.get(row.group.as_slice()).copied() {
                                    Some(position) => position,
                                    None => {
                                        let position = groups.len();
                                        groups.push(LocalGroup {
                                            values: row.group_values.clone(),
                                            accumulators: descriptors
                                                .iter()
                                                .map(LocalAccumulator::new)
                                                .collect::<Option<Vec<_>>>()
                                                .expect("supported aggregate"),
                                            sequence: row.index,
                                        });
                                        group_index.insert(row.group.clone(), position);
                                        position
                                    }
                                };
                            let group = &mut groups[group_position];
                            group.sequence = group.sequence.min(row.index);
                            for (aggregate_index, descriptor) in descriptors.iter().enumerate() {
                                if !row.passes.get(aggregate_index).copied().unwrap_or(true) {
                                    continue;
                                }
                                let value = row
                                    .args
                                    .get(aggregate_index)
                                    .and_then(|value| value.as_ref());
                                if let Err(error) = group.accumulators[aggregate_index]
                                    .add(descriptor, value, &registry)
                                {
                                    let _ = sender.send(Err(error));
                                    return;
                                }
                            }
                        }
                    }
                    for group in groups {
                        let mut row = group.values;
                        for (accumulator, descriptor) in
                            group.accumulators.into_iter().zip(descriptors.iter())
                        {
                            match accumulator.finalize(descriptor, &registry) {
                                Ok(value) => row.push(value),
                                Err(error) => {
                                    let _ = sender.send(Err(error));
                                    return;
                                }
                            }
                        }
                        if sender.send(Ok((group.sequence, row))).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(sender);
        });
        let mut rows = Vec::new();
        for result in receiver {
            let (sequence, row) = result?;
            rows.push((sequence, row));
        }
        rows.sort_by_key(|(sequence, _)| *sequence);
        Ok(rows.into_iter().map(|(_, row)| row).collect())
    }

    /// Runs the serial spilling aggregator when the input exceeds `work_mem` or
    /// an aggregate is not parallelizable.
    fn finish_serial(&mut self, rows: Vec<Vec<Datum>>) -> Result<(), ExecError> {
        let mut aggregator = Aggregator::new(
            self.group_expressions.clone(),
            self.aggregates.clone(),
            AggregatorConfig {
                no_group: false,
                input_types: self.input_types.clone(),
                work_mem: self.work_mem,
                batch_size: self.batch_size,
                memory: MemoryAccount::new("parallel aggregate fallback", self.work_mem),
                cancel: self.cancel.clone(),
                registry: Rc::new(self.registry.clone()),
            },
        );
        for chunk in rows.chunks(self.batch_size.max(1)) {
            let batch = Batch::from_rows(chunk, &self.input_types)?;
            aggregator.push_batch(&batch)?;
        }
        self.output = Some(aggregator.finish()?);
        Ok(())
    }
}

impl ExecNode for ParallelAggregateNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.output.is_none() {
            if let Err(error) = self.fill() {
                return Some(Err(error));
            }
        }
        let rows = self.output.as_mut()?;
        match take_output_batch(rows, &mut self.position, self.batch_size, &self.types) {
            Ok(Some(batch)) => Some(Ok(batch)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    }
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
        let rows = self.output.as_mut()?;
        match take_output_batch(rows, &mut self.position, self.batch_size, &self.types) {
            Ok(Some(batch)) => Some(Ok(batch)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    }
}

/// A one-row node emitting the result of a direct provider aggregate scan.
struct DirectAggregateNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    row: Option<Vec<Datum>>,
    emitted: bool,
}

impl ExecNode for DirectAggregateNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if self.emitted {
            return None;
        }
        self.emitted = true;
        let row = self.row.take().unwrap_or_default();
        let columns = self
            .types
            .iter()
            .enumerate()
            .map(|(column, type_oid)| {
                let value = row.get(column).cloned().unwrap_or(Datum::Null);
                Vector::try_from_datums(std::slice::from_ref(&value), *type_oid)
            })
            .collect::<Result<Vec<_>, _>>();
        match columns.and_then(|columns| Batch::try_new_with_len(columns, 1)) {
            Ok(batch) => Some(Ok(batch)),
            Err(error) => Some(Err(error)),
        }
    }
}

/// Returns whether a compiled aggregate is a plain `count(*)` with no
/// modifiers.
fn is_plain_count_star(aggregate: &CompiledAggregate) -> bool {
    aggregate.kind == AggregateKind::CountStar
        && !aggregate.distinct
        && aggregate.filter.is_none()
        && aggregate.order_by.is_empty()
}

/// Returns the scanned column for a plain, unmodified `count(col)` or
/// `sum(col)` whose argument is a bare column reference.
fn direct_column_arg(aggregate: &CompiledAggregate) -> Option<usize> {
    if aggregate.distinct
        || aggregate.filter.is_some()
        || !aggregate.order_by.is_empty()
        || aggregate.args.len() != 1
    {
        return None;
    }
    aggregate.args[0].column_index()
}

/// Whether a sum argument's type is one the direct scanner accumulates.
fn is_direct_sum_type(type_oid: u32) -> bool {
    matches!(
        type_oid,
        OID_INT2 | OID_INT4 | OID_INT8 | OID_FLOAT4 | OID_FLOAT8 | OID_NUMERIC
    )
}

/// Tries to compile a scalar aggregate as one direct provider scan.
///
/// The fast path covers only `count(*)`, `count(col)` and numeric `sum(col)`
/// over an unfiltered sequential scan, with no `GROUP BY`, `DISTINCT`,
/// `FILTER` or `ORDER BY` on the aggregate. Every other shape returns `None`
/// and compiles through the normal vectorized path.
fn try_compile_direct_scan_aggregate(
    compiler: &Compiler,
    node: &HashAggregate,
) -> Result<Option<Box<dyn ExecNode>>, ExecError> {
    if !node.group_by.is_empty() || node.aggregates.is_empty() {
        return Ok(None);
    }
    // The aggregate must sit directly on a sequential scan with no scan
    // filter: a filter is evaluated by the scan node after the cursor returns
    // and the direct provider call would bypass it.
    let scan = match &*node.input {
        Plan::SeqScan(scan) if scan.filter.is_none() => scan,
        _ => return Ok(None),
    };

    let layout = compiler.layout_of(&node.input)?;
    let aggregates = compiler.aggregates(&node.aggregates, &layout)?;

    let mut requests = Vec::with_capacity(aggregates.len());
    for aggregate in &aggregates {
        if is_plain_count_star(aggregate) {
            requests.push(ScanAggregate::CountStar);
            continue;
        }
        let Some(column) = direct_column_arg(aggregate) else {
            return Ok(None);
        };
        match aggregate.kind {
            AggregateKind::Count => requests.push(ScanAggregate::CountColumn(column)),
            AggregateKind::Sum => {
                if !is_direct_sum_type(aggregate.args[0].type_oid()) {
                    return Ok(None);
                }
                requests.push(ScanAggregate::Sum(column));
            }
            _ => return Ok(None),
        }
    }

    crate::exec::check_cancelled(&compiler.cancel)?;
    let provider = compiler.provider(scan.relation_oid)?;
    let values = provider.scan_aggregate(&requests, compiler.batch_size())?;

    // Apply the same result-type coercion as the normal finalization path.
    let mut row = Vec::with_capacity(values.len());
    for (mut value, aggregate) in values.into_iter().zip(aggregates.iter()) {
        if !value.is_null()
            && aggregate.result_type != OID_INVALID
            && value.type_oid() != aggregate.result_type
        {
            value = cast(&value, aggregate.result_type).map_err(ExecError::Function)?;
        }
        row.push(value);
    }

    Ok(Some(Box::new(DirectAggregateNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        row: Some(row),
        emitted: false,
    })))
}

/// Compiles a [`HashAggregate`] into a pull node.
pub(crate) fn compile(
    compiler: &Compiler,
    node: &HashAggregate,
) -> Result<Box<dyn ExecNode>, ExecError> {
    if let Some(node) = try_compile_direct_scan_aggregate(compiler, node)? {
        return Ok(node);
    }
    // Under a memory budget, keep the scan under this aggregate serial: a
    // parallel scan materializes its batches and would exhaust the same budget
    // before the aggregate can spill.
    let input = match compiler.work_mem() {
        Some(_) => {
            let config = crate::exec::ExecConfig {
                parallel_workers: 0,
                ..compiler.config.clone()
            };
            let child = Compiler {
                providers: compiler.providers,
                sinks: compiler.sinks,
                indexes: compiler.indexes,
                registry: Rc::clone(&compiler.registry),
                user_functions: compiler.user_functions.clone(),
                config: &config,
                params: compiler.params,
                subqueries: None,
                outer_bindings: compiler.outer_bindings,
                cancel: compiler.cancel.clone(),
                metrics: compiler.metrics.clone(),
                cte_cache: Rc::clone(&compiler.cte_cache),
                working_table: compiler.working_table.clone(),
            };
            child.compile_plan(&node.input)?
        }
        None => compiler.compile_plan(&node.input)?,
    };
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
    if compiler.parallel_workers() > 1
        && !node.group_by.is_empty()
        && aggregates.iter().all(AggregateDescriptor::supports)
    {
        return Ok(Box::new(ParallelAggregateNode {
            schema: node.schema.clone(),
            types: node.schema.iter().map(|column| column.type_oid).collect(),
            input,
            group_expressions,
            aggregates,
            input_types,
            workers: compiler.parallel_workers(),
            batch_size: compiler.batch_size(),
            output: None,
            position: 0,
            memory: compiler.memory_account("parallel aggregate", work_mem),
            cancel: compiler.cancel_flag(),
            work_mem,
            registry: (*compiler.registry()).clone(),
        }));
    }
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
                registry: compiler.registry(),
            },
        ),
        output: None,
        position: 0,
        batch_size: compiler.batch_size(),
    }))
}

#[cfg(test)]
mod direct_scan_tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use rusty_catalog::Oid;
    use rusty_planner::cost::Cost;
    use rusty_planner::plan::{HashAggregate, NodeStats, Plan, PlanColumn, SeqScan};
    use rusty_planner::query::{AggregateExpr, Const, ConstValue, Expr, OpKind, Var};
    use rusty_types::datum::Datum;
    use rusty_types::oid::{OID_BOOL, OID_INT4, OID_INT8, OID_TEXT};

    use crate::{
        Batch, ExecError, Executor, InMemoryTable, ScanAggregate, TableCursor, TableProvider,
    };

    fn relation_oid() -> Oid {
        Oid::new(16_384)
    }

    fn stats() -> NodeStats {
        NodeStats::new(Cost::new(0.0, 1.0), 1.0, 8)
    }

    fn column(name: &str, type_oid: u32) -> PlanColumn {
        PlanColumn::new(name, type_oid)
    }

    fn schema() -> Vec<PlanColumn> {
        vec![
            column("id", OID_INT4),
            column("grp", OID_TEXT),
            column("value", OID_INT4),
        ]
    }

    fn rows() -> Vec<Vec<Datum>> {
        vec![
            vec![Datum::Int4(1), Datum::Text("a".into()), Datum::Int4(10)],
            vec![Datum::Int4(2), Datum::Text("b".into()), Datum::Int4(20)],
            vec![Datum::Int4(3), Datum::Text("a".into()), Datum::Int4(30)],
            vec![Datum::Int4(4), Datum::Null, Datum::Null],
            vec![Datum::Int4(5), Datum::Text("b".into()), Datum::Int4(50)],
        ]
    }

    fn var(attno: i16, name: &str, type_oid: u32) -> Expr {
        Expr::Var(Var {
            varno: 1,
            varattno: attno,
            relation: "r1".into(),
            name: name.into(),
            var_type: type_oid,
            varlevelsup: 0,
        })
    }

    fn int_const(value: i32) -> Expr {
        Expr::Const(Const {
            value: ConstValue::Number(value.to_string()),
            const_type: OID_INT4,
        })
    }

    fn value_gt_20() -> Expr {
        Expr::Op {
            op: OpKind::Gt,
            left: Box::new(var(3, "value", OID_INT4)),
            right: Box::new(int_const(20)),
            result_type: OID_BOOL,
        }
    }

    fn seq_scan(filter: Option<Expr>) -> Plan {
        Plan::SeqScan(SeqScan {
            rte_index: 1,
            alias: "t".into(),
            relation_name: "t".into(),
            relation_oid: relation_oid(),
            filter,
            parallel_aware: false,
            schema: schema(),
            stats: stats(),
        })
    }

    fn aggregate_expr(
        name: &str,
        args: Vec<Expr>,
        filter: Option<Expr>,
        star: bool,
        result_type: u32,
    ) -> Expr {
        Expr::Aggregate(AggregateExpr {
            name: name.into(),
            args,
            distinct: false,
            filter: filter.map(Box::new),
            order_by: Vec::new(),
            star,
            within_group: Vec::new(),
            result_type,
        })
    }

    fn hash_aggregate(
        input: Plan,
        group_by: Vec<Expr>,
        aggregates: Vec<Expr>,
        output: Vec<PlanColumn>,
    ) -> Plan {
        Plan::HashAggregate(HashAggregate {
            input: Box::new(input),
            group_by,
            aggregates,
            schema: output,
            stats: stats(),
        })
    }

    /// Records direct aggregate scan calls while serving in-memory rows.
    struct CountingProvider {
        inner: InMemoryTable,
        calls: Rc<Cell<usize>>,
    }

    impl TableProvider for CountingProvider {
        fn schema(&self) -> Vec<PlanColumn> {
            self.inner.schema()
        }

        fn scan(&self, batch_size: usize) -> Result<Box<dyn TableCursor>, ExecError> {
            self.inner.scan(batch_size)
        }

        fn scan_aggregate(
            &self,
            aggregates: &[ScanAggregate],
            batch_size: usize,
        ) -> Result<Vec<Datum>, ExecError> {
            self.calls.set(self.calls.get() + 1);
            self.inner.scan_aggregate(aggregates, batch_size)
        }
    }

    fn executor(calls: Rc<Cell<usize>>) -> Executor {
        let table = InMemoryTable::from_rows(schema(), rows()).unwrap();
        let mut executor = Executor::new();
        executor.register_provider(
            relation_oid(),
            CountingProvider {
                inner: table,
                calls,
            },
        );
        executor
    }

    fn run(executor: &Executor, plan: &Plan) -> Vec<Vec<Datum>> {
        let batches = executor.execute(plan).unwrap();
        batches.iter().flat_map(Batch::rows).collect()
    }

    #[test]
    fn scalar_count_sum_uses_one_direct_scan() {
        let calls = Rc::new(Cell::new(0));
        let executor = executor(Rc::clone(&calls));
        let plan = hash_aggregate(
            seq_scan(None),
            Vec::new(),
            vec![
                aggregate_expr("count", Vec::new(), None, true, OID_INT8),
                aggregate_expr(
                    "sum",
                    vec![var(3, "value", OID_INT4)],
                    None,
                    false,
                    OID_INT8,
                ),
            ],
            vec![column("count", OID_INT8), column("sum", OID_INT8)],
        );
        let rows = run(&executor, &plan);
        assert_eq!(rows, vec![vec![Datum::Int8(5), Datum::Int8(110)]]);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn scalar_count_column_skips_nulls() {
        let calls = Rc::new(Cell::new(0));
        let executor = executor(Rc::clone(&calls));
        let plan = hash_aggregate(
            seq_scan(None),
            Vec::new(),
            vec![aggregate_expr(
                "count",
                vec![var(3, "value", OID_INT4)],
                None,
                false,
                OID_INT8,
            )],
            vec![column("count", OID_INT8)],
        );
        let rows = run(&executor, &plan);
        assert_eq!(rows, vec![vec![Datum::Int8(4)]]);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn grouped_aggregate_uses_hash_path() {
        let calls = Rc::new(Cell::new(0));
        let executor = executor(Rc::clone(&calls));
        let plan = hash_aggregate(
            seq_scan(None),
            vec![var(2, "grp", OID_TEXT)],
            vec![aggregate_expr("count", Vec::new(), None, true, OID_INT8)],
            vec![column("grp", OID_TEXT), column("count", OID_INT8)],
        );
        let rows = run(&executor, &plan);
        assert_eq!(rows.len(), 3);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn aggregate_filter_falls_back() {
        let calls = Rc::new(Cell::new(0));
        let executor = executor(Rc::clone(&calls));
        let plan = hash_aggregate(
            seq_scan(None),
            Vec::new(),
            vec![aggregate_expr(
                "sum",
                vec![var(3, "value", OID_INT4)],
                Some(value_gt_20()),
                false,
                OID_INT8,
            )],
            vec![column("sum", OID_INT8)],
        );
        let rows = run(&executor, &plan);
        assert_eq!(rows, vec![vec![Datum::Int8(80)]]);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn filtered_scan_falls_back() {
        let calls = Rc::new(Cell::new(0));
        let executor = executor(Rc::clone(&calls));
        let plan = hash_aggregate(
            seq_scan(Some(value_gt_20())),
            Vec::new(),
            vec![aggregate_expr("count", Vec::new(), None, true, OID_INT8)],
            vec![column("count", OID_INT8)],
        );
        let rows = run(&executor, &plan);
        assert_eq!(rows, vec![vec![Datum::Int8(2)]]);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn output_batch_helper_moves_rows_in_order() {
        let mut rows = vec![
            vec![Datum::Int4(1), Datum::Text("a".into())],
            vec![Datum::Int4(2), Datum::Text("b".into())],
            vec![Datum::Int4(3), Datum::Text("c".into())],
        ];
        let types = vec![OID_INT4, OID_TEXT];
        let mut position = 0;

        let first = super::take_output_batch(&mut rows, &mut position, 2, &types)
            .unwrap()
            .expect("first batch");
        assert_eq!(first.len(), 2);
        assert_eq!(
            first.rows(),
            vec![
                vec![Datum::Int4(1), Datum::Text("a".into())],
                vec![Datum::Int4(2), Datum::Text("b".into())],
            ]
        );
        assert_eq!(position, 2);
        assert!(rows[0].is_empty() && rows[1].is_empty());

        let second = super::take_output_batch(&mut rows, &mut position, 2, &types)
            .unwrap()
            .expect("second batch");
        assert_eq!(second.len(), 1);
        assert_eq!(
            second.rows(),
            vec![vec![Datum::Int4(3), Datum::Text("c".into())]]
        );
        assert_eq!(position, 3);
        assert!(rows[2].is_empty());

        let done = super::take_output_batch(&mut rows, &mut position, 2, &types).unwrap();
        assert!(done.is_none());
    }
}
