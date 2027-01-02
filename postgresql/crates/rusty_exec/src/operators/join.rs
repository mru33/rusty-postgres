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
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

use rusty_planner::plan::{HashJoin, NestedLoopJoin, Plan, PlanColumn};
use rusty_planner::query::{JoinType, Var};
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, HashKey};
use crate::index::Tid;
use crate::memory::{MemoryAccount, row_width};
use crate::operators::scan::WorkStealingQueue;
use crate::subquery::Runtime;
use crate::vector::{Batch, Vector};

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

enum JoinIndex {
    Single(HashMap<HashKey, Vec<usize>>),
    Multi(HashMap<Vec<HashKey>, Vec<usize>>),
}

enum ProbeKey {
    Column(usize),
    Computed(Vector),
}

struct PendingProbe {
    batch: Batch,
    keys: Vec<ProbeKey>,
    row: usize,
    match_offset: usize,
}

impl PendingProbe {
    fn new(batch: Batch, pairs: &[(CompiledExpr, CompiledExpr)]) -> Result<Self, ExecError> {
        let keys = pairs
            .iter()
            .map(|(probe, _)| {
                if let Some(index) = probe.column_index() {
                    if batch.column(index).is_none() {
                        return Err(ExecError::InvalidBatch(format!(
                            "expression references column {index} but the batch has {} columns",
                            batch.width()
                        )));
                    }
                    Ok(ProbeKey::Column(index))
                } else {
                    probe.eval(&batch).map(ProbeKey::Computed)
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            batch,
            keys,
            row: 0,
            match_offset: 0,
        })
    }

    fn key(&self, index: usize) -> &Vector {
        match &self.keys[index] {
            ProbeKey::Column(column) => self.batch.column(*column).expect("validated column"),
            ProbeKey::Computed(vector) => vector,
        }
    }
}

impl JoinIndex {
    fn new(width: usize) -> Self {
        if width == 1 {
            Self::Single(HashMap::new())
        } else {
            Self::Multi(HashMap::new())
        }
    }

    fn is_single(&self) -> bool {
        matches!(self, Self::Single(_))
    }
}

/// Builds a hash table from one input and probes it with the other.
struct HashJoinNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    combined_types: Vec<u32>,
    build: Box<dyn ExecNode>,
    probe: Box<dyn ExecNode>,
    build_first: bool,
    join_type: JoinType,
    null_aware: bool,
    hash_pairs: Vec<(CompiledExpr, CompiledExpr)>,
    join_filter: Option<CompiledExpr>,
    build_rows: Vec<Vec<Datum>>,
    build_tids: Vec<Tid>,
    hash: JoinIndex,
    matched_build: Vec<bool>,
    build_has_null_key: bool,
    built: bool,
    finished_probe: bool,
    build_cursor: usize,
    output: Vec<Vec<Datum>>,
    output_tids: Vec<Tid>,
    /// Consumed rows remain empty until the buffered output has been drained.
    output_position: usize,
    pending_probe: Option<PendingProbe>,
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
        let mut key_scratch: Vec<HashKey> = Vec::new();
        loop {
            let batch = match self.build.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let rows = batch.rows();
            let bytes: usize = rows.iter().map(|row| row_width(row)).sum();
            self.memory.reserve(bytes)?;
            let row_count = rows.len();
            self.build_rows.reserve(row_count);
            self.build_tids.reserve(row_count);
            let key_vectors = self
                .hash_pairs
                .iter()
                .map(|(_, build)| build.eval_ref(&batch))
                .collect::<Result<Vec<_>, _>>()?;
            if key_scratch.capacity() < key_vectors.len() {
                key_scratch.reserve(key_vectors.len() - key_scratch.capacity());
            }
            let single = matches!(self.hash, JoinIndex::Single(_));
            for (index, row) in rows.into_iter().enumerate() {
                let position = self.build_rows.len();
                self.build_rows.push(row);
                self.build_tids
                    .push(batch.tid(index).unwrap_or(Tid::INVALID));
                if single {
                    let key = HashKey::from_vector(&key_vectors[0], index);
                    if matches!(key, HashKey::Null) {
                        self.build_has_null_key = true;
                    }
                    if let JoinIndex::Single(map) = &mut self.hash {
                        map.entry(key).or_default().push(position);
                    }
                } else {
                    key_scratch.clear();
                    key_scratch.extend(
                        key_vectors
                            .iter()
                            .map(|vector| HashKey::from_vector(vector, index)),
                    );
                    if key_scratch.iter().any(|key| matches!(key, HashKey::Null)) {
                        self.build_has_null_key = true;
                    }
                    if let JoinIndex::Multi(map) = &mut self.hash {
                        if let Some(bucket) = map.get_mut(key_scratch.as_slice()) {
                            bucket.push(position);
                        } else {
                            map.insert(key_scratch.clone(), vec![position]);
                        }
                    }
                }
            }
        }
        self.matched_build = vec![false; self.build_rows.len()];
        self.built = true;
        Ok(())
    }

    /// Joins one probe batch, appending result rows to the output buffer.
    fn process_probe_batch(&mut self, batch: Batch) -> Result<(), ExecError> {
        if self.join_filter.is_none() {
            self.pending_probe = Some(PendingProbe::new(batch, &self.hash_pairs)?);
            return Ok(());
        }
        let key_vectors = self
            .hash_pairs
            .iter()
            .map(|(probe, _)| probe.eval_ref(&batch))
            .collect::<Result<Vec<_>, _>>()?;
        let (probe_is_left, preservation) = self.sides();
        let preserve_build = if probe_is_left {
            preservation.right
        } else {
            preservation.left
        };
        let preserve_probe = if probe_is_left {
            preservation.left
        } else {
            preservation.right
        };
        let mut key_scratch: Vec<HashKey> = Vec::with_capacity(key_vectors.len());
        let single_key = key_vectors.len() == 1;

        let mut candidates: Vec<Vec<Datum>> = Vec::new();
        let mut candidate_tids: Vec<Tid> = Vec::new();
        let mut owner: Vec<usize> = Vec::new();
        let mut build_index: Vec<usize> = Vec::new();
        let mut probe_has_null_key = vec![false; batch.len()];
        for row in 0..batch.len() {
            let matches_slice: Option<&[usize]> = if single_key {
                let key = HashKey::from_vector(&key_vectors[0], row);
                if matches!(key, HashKey::Null) {
                    probe_has_null_key[row] = true;
                    None
                } else {
                    match &self.hash {
                        JoinIndex::Single(map) => map.get(&key).map(Vec::as_slice),
                        JoinIndex::Multi(map) => {
                            map.get(std::slice::from_ref(&key)).map(Vec::as_slice)
                        }
                    }
                }
            } else {
                key_scratch.clear();
                key_scratch.extend(
                    key_vectors
                        .iter()
                        .map(|vector| HashKey::from_vector(vector, row)),
                );
                if key_scratch.iter().any(|key| matches!(key, HashKey::Null)) {
                    probe_has_null_key[row] = true;
                    None
                } else {
                    match &self.hash {
                        JoinIndex::Multi(map) => map.get(key_scratch.as_slice()).map(Vec::as_slice),
                        JoinIndex::Single(_) => None,
                    }
                }
            };
            let Some(matches) = matches_slice else {
                continue;
            };
            let probe_row = batch.row(row).unwrap_or_default();
            let probe_tid = batch.tid(row).unwrap_or(Tid::INVALID);
            for &index in matches {
                let build_row = self.build_rows[index].clone();
                let build_tid = self.build_tids.get(index).copied().unwrap_or(Tid::INVALID);
                let (combined, tid) = if self.build_first {
                    let mut combined = build_row;
                    combined.extend(probe_row.iter().cloned());
                    (
                        combined,
                        if build_tid != Tid::INVALID {
                            build_tid
                        } else {
                            probe_tid
                        },
                    )
                } else {
                    let mut combined = probe_row.clone();
                    combined.extend(build_row);
                    (
                        combined,
                        if probe_tid != Tid::INVALID {
                            probe_tid
                        } else {
                            build_tid
                        },
                    )
                };
                candidates.push(combined);
                candidate_tids.push(tid);
                owner.push(row);
                build_index.push(index);
            }
        }

        let mask = if let Some(filter) = &self.join_filter {
            let candidate_batch = Batch::from_rows(&candidates, &self.combined_types)?;
            let predicate = filter.eval(&candidate_batch)?;
            crate::operators::predicate_mask(&predicate)?
        } else {
            vec![true; candidates.len()]
        };

        let mut surviving: Vec<Vec<usize>> = vec![Vec::new(); batch.len()];
        for (candidate, row) in owner.iter().enumerate() {
            if !mask[candidate] {
                continue;
            }
            surviving[*row].push(candidate);
            if preserve_build {
                self.matched_build[build_index[candidate]] = true;
            }
        }

        if matches!(self.join_type, JoinType::Semi | JoinType::Anti) {
            let anti = self.join_type == JoinType::Anti;
            if anti && self.null_aware && self.build_has_null_key {
                return Ok(());
            }
            for (row, matches) in surviving.iter().enumerate() {
                if probe_has_null_key[row] {
                    continue;
                }
                let keep = if anti {
                    matches.is_empty()
                } else {
                    !matches.is_empty()
                };
                if keep {
                    self.output.push(batch.row(row).unwrap_or_default());
                    self.output_tids
                        .push(batch.tid(row).unwrap_or(Tid::INVALID));
                }
            }
            return Ok(());
        }

        for (row, matches) in surviving.iter().enumerate() {
            if matches.is_empty() {
                if preserve_probe {
                    let probe_row = batch.row(row).unwrap_or_default();
                    let probe_tid = batch.tid(row).unwrap_or(Tid::INVALID);
                    self.output.push(self.probe_only(probe_row));
                    self.output_tids.push(probe_tid);
                }
            } else {
                for &candidate in matches {
                    self.output.push(candidates[candidate].clone());
                    self.output_tids.push(candidate_tids[candidate]);
                }
            }
        }
        Ok(())
    }

    fn fill_probe_output(&mut self, pending: &mut PendingProbe) {
        let (probe_is_left, preservation) = self.sides();
        let preserve_build = if probe_is_left {
            preservation.right
        } else {
            preservation.left
        };
        let preserve_probe = if probe_is_left {
            preservation.left
        } else {
            preservation.right
        };
        let semi_or_anti = matches!(self.join_type, JoinType::Semi | JoinType::Anti);
        let anti = self.join_type == JoinType::Anti;
        if anti && self.null_aware && self.build_has_null_key {
            pending.row = pending.batch.len();
            return;
        }
        let mut key_scratch = Vec::with_capacity(pending.keys.len());
        while pending.row < pending.batch.len() && self.output.len() < self.batch_size {
            let row = pending.row;
            let (is_null, matches) = if pending.keys.len() == 1 {
                let key = HashKey::from_vector(pending.key(0), row);
                if matches!(key, HashKey::Null) {
                    (true, None)
                } else {
                    let matches = match &self.hash {
                        JoinIndex::Single(map) => map.get(&key).map(Vec::as_slice),
                        JoinIndex::Multi(map) => {
                            map.get(std::slice::from_ref(&key)).map(Vec::as_slice)
                        }
                    };
                    (false, matches)
                }
            } else {
                key_scratch.clear();
                key_scratch.extend(
                    (0..pending.keys.len())
                        .map(|index| HashKey::from_vector(pending.key(index), row)),
                );
                if key_scratch.iter().any(|key| matches!(key, HashKey::Null)) {
                    (true, None)
                } else {
                    let matches = match &self.hash {
                        JoinIndex::Multi(map) => map.get(key_scratch.as_slice()).map(Vec::as_slice),
                        JoinIndex::Single(_) => None,
                    };
                    (false, matches)
                }
            };
            if semi_or_anti {
                let has_match = matches.is_some_and(|matches| !matches.is_empty());
                if !is_null && (if anti { !has_match } else { has_match }) {
                    self.output.push(pending.batch.row(row).unwrap_or_default());
                    self.output_tids
                        .push(pending.batch.tid(row).unwrap_or(Tid::INVALID));
                }
                pending.row += 1;
                continue;
            }
            let Some(matches) = matches.filter(|matches| !matches.is_empty()) else {
                if preserve_probe {
                    let probe_row = pending.batch.row(row).unwrap_or_default();
                    self.output.push(self.probe_only(probe_row));
                    self.output_tids
                        .push(pending.batch.tid(row).unwrap_or(Tid::INVALID));
                }
                pending.row += 1;
                continue;
            };
            let probe_row = pending.batch.row(row).unwrap_or_default();
            let probe_tid = pending.batch.tid(row).unwrap_or(Tid::INVALID);
            let end = pending
                .match_offset
                .saturating_add(self.batch_size - self.output.len())
                .min(matches.len());
            for &index in &matches[pending.match_offset..end] {
                if preserve_build {
                    self.matched_build[index] = true;
                }
                let build_tid = self.build_tids.get(index).copied().unwrap_or(Tid::INVALID);
                let combined = if self.build_first {
                    let mut combined = self.build_rows[index].clone();
                    combined.extend(probe_row.iter().cloned());
                    combined
                } else {
                    let mut combined = probe_row.clone();
                    combined.extend(self.build_rows[index].iter().cloned());
                    combined
                };
                let tid = if self.build_first {
                    if build_tid != Tid::INVALID {
                        build_tid
                    } else {
                        probe_tid
                    }
                } else if probe_tid != Tid::INVALID {
                    probe_tid
                } else {
                    build_tid
                };
                self.output.push(combined);
                self.output_tids.push(tid);
            }
            pending.match_offset = end;
            if end == matches.len() {
                pending.row += 1;
                pending.match_offset = 0;
            }
        }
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
                let end = self
                    .output_position
                    .saturating_add(self.batch_size)
                    .min(self.output.len());
                let rows = self.output[self.output_position..end]
                    .iter_mut()
                    .map(std::mem::take)
                    .collect();
                let tids = self.output_tids[self.output_position..end].to_vec();
                if end == self.output.len() {
                    self.output.clear();
                    self.output_tids.clear();
                    self.output_position = 0;
                } else {
                    self.output_position = end;
                }
                return Some(Batch::from_owned_rows(rows, &self.types).map(|b| b.with_tids(tids)));
            }
            if !self.built {
                if let Err(error) = self.build_side() {
                    return Some(Err(error));
                }
                continue;
            }
            if let Some(mut pending) = self.pending_probe.take() {
                self.fill_probe_output(&mut pending);
                if pending.row < pending.batch.len() {
                    self.pending_probe = Some(pending);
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
                        self.output_tids
                            .push(self.build_tids.get(index).copied().unwrap_or(Tid::INVALID));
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

/// Hashes a join key into a partition.
fn partition_of_key(key: &[HashKey], partitions: usize) -> usize {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() as usize) % partitions
}

/// A hash join whose build and probe entries are partitioned across worker
/// threads. Workers only build hash tables and emit matching index pairs; the
/// main thread assembles rows, evaluates the join filter and preserves outer
/// rows, so the result order is deterministic.
struct ParallelHashJoinNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    build: Box<dyn ExecNode>,
    probe: Box<dyn ExecNode>,
    build_first: bool,
    join_type: JoinType,
    hash_pairs: Vec<(CompiledExpr, CompiledExpr)>,
    join_filter: Option<CompiledExpr>,
    build_types: Vec<u32>,
    probe_types: Vec<u32>,
    workers: usize,
    batch_size: usize,
    output: Option<Vec<Vec<Datum>>>,
    position: usize,
    memory: MemoryAccount,
    cancel: Option<Arc<AtomicBool>>,
}

impl ParallelHashJoinNode {
    /// Drains both inputs, runs the parallel hash step and assembles output.
    fn fill(&mut self) -> Result<(), ExecError> {
        let mut build_rows = Vec::new();
        let mut build_keys = Vec::new();
        loop {
            crate::exec::check_cancelled(&self.cancel)?;
            let batch = match self.build.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let key_vectors = self
                .hash_pairs
                .iter()
                .map(|(_, build)| build.eval_ref(&batch))
                .collect::<Result<Vec<_>, _>>()?;
            for index in 0..batch.len() {
                let row = batch.row(index).unwrap_or_default();
                self.memory.reserve(row_width(&row))?;
                let key = key_vectors
                    .iter()
                    .map(|vector| HashKey::from_vector(vector, index))
                    .collect();
                build_rows.push(row);
                build_keys.push(key);
            }
        }

        let mut probe_rows = Vec::new();
        let mut probe_keys = Vec::new();
        loop {
            crate::exec::check_cancelled(&self.cancel)?;
            let batch = match self.probe.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let key_vectors = self
                .hash_pairs
                .iter()
                .map(|(probe, _)| probe.eval_ref(&batch))
                .collect::<Result<Vec<_>, _>>()?;
            for index in 0..batch.len() {
                let row = batch.row(index).unwrap_or_default();
                self.memory.reserve(row_width(&row))?;
                let key = key_vectors
                    .iter()
                    .map(|vector| HashKey::from_vector(vector, index))
                    .collect();
                probe_rows.push(row);
                probe_keys.push(key);
            }
        }

        let rows = self.join(&build_rows, build_keys, &probe_rows, probe_keys)?;
        self.output = Some(rows);
        Ok(())
    }

    /// Runs the partitioned hash step and assembles the ordered result.
    fn join(
        &self,
        build_rows: &[Vec<Datum>],
        build_keys: Vec<Vec<HashKey>>,
        probe_rows: &[Vec<Datum>],
        probe_keys: Vec<Vec<HashKey>>,
    ) -> Result<Vec<Vec<Datum>>, ExecError> {
        let workers = self.workers.max(1);
        let partitions = (workers * 4).max(4);
        let mut build_parts: Vec<Vec<usize>> = vec![Vec::new(); partitions];
        for (index, key) in build_keys.iter().enumerate() {
            build_parts[partition_of_key(key, partitions)].push(index);
        }
        let mut probe_parts: Vec<Vec<usize>> = vec![Vec::new(); partitions];
        for (index, key) in probe_keys.iter().enumerate() {
            probe_parts[partition_of_key(key, partitions)].push(index);
        }

        let build_keys = Arc::new(build_keys);
        let probe_keys = Arc::new(probe_keys);
        let build_parts = Arc::new(build_parts);
        let probe_parts = Arc::new(probe_parts);
        let queue = Arc::new(WorkStealingQueue::new(workers));
        for partition in 0..partitions {
            queue.push(partition);
        }

        let (sender, receiver) = mpsc::channel::<(usize, usize)>();
        std::thread::scope(|scope| {
            for worker in 0..workers {
                let queue = Arc::clone(&queue);
                let build_keys = Arc::clone(&build_keys);
                let probe_keys = Arc::clone(&probe_keys);
                let build_parts = Arc::clone(&build_parts);
                let probe_parts = Arc::clone(&probe_parts);
                let sender = sender.clone();
                scope.spawn(move || {
                    while let Some(partition) = queue.take(worker) {
                        let mut table: HashMap<Vec<HashKey>, Vec<usize>> = HashMap::new();
                        for &index in &build_parts[partition] {
                            table
                                .entry(build_keys[index].clone())
                                .or_default()
                                .push(index);
                        }
                        for &index in &probe_parts[partition] {
                            let key = &probe_keys[index];
                            if key.iter().any(|key| matches!(key, HashKey::Null)) {
                                continue;
                            }
                            if let Some(matches) = table.get(key) {
                                for &build in matches {
                                    if sender.send((index, build)).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                });
            }
            drop(sender);
        });

        let mut pairs: Vec<(usize, usize)> = receiver.into_iter().collect();
        pairs.sort_unstable();

        let mut candidates = Vec::with_capacity(pairs.len());
        let mut owner = Vec::with_capacity(pairs.len());
        let mut build_index = Vec::with_capacity(pairs.len());
        for (probe, build) in pairs {
            let mut combined = if self.build_first {
                build_rows[build].clone()
            } else {
                probe_rows[probe].clone()
            };
            if self.build_first {
                combined.extend(probe_rows[probe].iter().cloned());
            } else {
                combined.extend(build_rows[build].iter().cloned());
            }
            candidates.push(combined);
            owner.push(probe);
            build_index.push(build);
        }

        let mask = if let Some(filter) = &self.join_filter {
            if candidates.is_empty() {
                Vec::new()
            } else {
                let batch = Batch::from_rows(&candidates, &self.types)?;
                let predicate = filter.eval(&batch)?;
                crate::operators::predicate_mask(&predicate)?
            }
        } else {
            vec![true; candidates.len()]
        };

        let (probe_is_left, preservation) = (!self.build_first, Preservation::new(self.join_type));
        let preserve_build = if probe_is_left {
            preservation.right
        } else {
            preservation.left
        };
        let mut surviving: Vec<Vec<usize>> = vec![Vec::new(); probe_rows.len()];
        let mut build_matched = vec![false; build_rows.len()];
        for (candidate, probe) in owner.iter().enumerate() {
            if mask[candidate] {
                surviving[*probe].push(candidate);
                if preserve_build {
                    build_matched[build_index[candidate]] = true;
                }
            }
        }

        let mut output = Vec::new();
        for (probe, matches) in surviving.iter().enumerate() {
            if matches.is_empty() {
                let preserve_probe = if probe_is_left {
                    preservation.left
                } else {
                    preservation.right
                };
                if preserve_probe {
                    output.push(self.probe_only(probe_rows[probe].clone()));
                }
            } else {
                for &candidate in matches {
                    output.push(candidates[candidate].clone());
                }
            }
        }
        if preserve_build {
            for (index, row) in build_rows.iter().enumerate() {
                if !build_matched[index] {
                    output.push(self.build_only(row.clone()));
                }
            }
        }
        Ok(output)
    }

    /// Null-extends a probe row.
    fn probe_only(&self, probe: Vec<Datum>) -> Vec<Datum> {
        if self.build_first {
            let mut row = null_row(self.build_types.len());
            row.extend(probe);
            row
        } else {
            let mut row = probe;
            row.extend(null_row(self.build_types.len()));
            row
        }
    }

    /// Null-extends a build row.
    fn build_only(&self, build: Vec<Datum>) -> Vec<Datum> {
        if self.build_first {
            let mut row = build;
            row.extend(null_row(self.probe_types.len()));
            row
        } else {
            let mut row = null_row(self.probe_types.len());
            row.extend(build);
            row
        }
    }
}

impl ExecNode for ParallelHashJoinNode {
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
        Some(Batch::from_rows(chunk, &self.types))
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
    if compiler.parallel_workers() > 1 && !matches!(node.join_type, JoinType::Semi | JoinType::Anti)
    {
        let build_types = node
            .build
            .schema()
            .iter()
            .map(|column| column.type_oid)
            .collect();
        let probe_types = node
            .probe
            .schema()
            .iter()
            .map(|column| column.type_oid)
            .collect();
        return Ok(Box::new(ParallelHashJoinNode {
            schema: node.schema.clone(),
            types: node.schema.iter().map(|column| column.type_oid).collect(),
            build,
            probe,
            build_first,
            join_type: node.join_type,
            hash_pairs,
            join_filter,
            build_types,
            probe_types,
            workers: compiler.parallel_workers(),
            batch_size: compiler.batch_size(),
            output: None,
            position: 0,
            memory: compiler.memory_account("parallel hash join", compiler.work_mem()),
            cancel: compiler.cancel_flag(),
        }));
    }
    let build_width = node.build.schema().len();
    let probe_width = node.probe.schema().len();
    let combined_types: Vec<u32> = if build_first {
        build_layout
            .as_plan_columns()
            .iter()
            .chain(probe_layout.as_plan_columns().iter())
            .map(|column| column.type_oid)
            .collect()
    } else {
        probe_layout
            .as_plan_columns()
            .iter()
            .chain(build_layout.as_plan_columns().iter())
            .map(|column| column.type_oid)
            .collect()
    };
    let hash = JoinIndex::new(hash_pairs.len());
    Ok(Box::new(HashJoinNode {
        schema: node.schema.clone(),
        types: node.schema.iter().map(|column| column.type_oid).collect(),
        combined_types,
        build,
        probe,
        build_first,
        join_type: node.join_type,
        null_aware: node.null_aware,
        hash_pairs,
        join_filter,
        build_rows: Vec::new(),
        build_tids: Vec::new(),
        hash,
        matched_build: Vec::new(),
        build_has_null_key: false,
        built: false,
        finished_probe: false,
        build_cursor: 0,
        output: Vec::new(),
        output_tids: Vec::new(),
        output_position: 0,
        pending_probe: None,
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
    right_tids: Vec<Tid>,
    right_matched: Vec<bool>,
    left_batch: Option<Batch>,
    left_row: usize,
    output: Vec<Vec<Datum>>,
    output_tids: Vec<Tid>,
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
        let mut tids = Vec::new();
        loop {
            let batch = match self.right.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let batch_rows = batch.rows();
            let bytes: usize = batch_rows.iter().map(|row| row_width(row)).sum();
            self.memory.reserve(bytes)?;
            for (index, row) in batch_rows.into_iter().enumerate() {
                rows.push(row);
                tids.push(batch.tid(index).unwrap_or(Tid::INVALID));
            }
        }
        self.right_matched = vec![false; rows.len()];
        self.right_tids = tids;
        self.right_rows = Some(rows);
        Ok(())
    }

    /// Joins one left row against every buffered right row.
    fn process_left_row(&mut self, left_row: Vec<Datum>, left_tid: Tid) -> Result<(), ExecError> {
        let right_rows = self.right_rows.as_deref().unwrap_or(&[]);
        let mut combined = Vec::with_capacity(right_rows.len());
        let mut candidate_tids = Vec::with_capacity(right_rows.len());
        for (index, right_row) in right_rows.iter().enumerate() {
            let mut row = left_row.clone();
            row.extend(right_row.iter().cloned());
            combined.push(row);
            let right_tid = self.right_tids.get(index).copied().unwrap_or(Tid::INVALID);
            candidate_tids.push(if left_tid != Tid::INVALID {
                left_tid
            } else {
                right_tid
            });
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
                self.output_tids.push(candidate_tids[index]);
            }
        }
        if !matched && matches!(self.join_type, JoinType::Left | JoinType::Full) {
            let mut row = left_row;
            row.extend(null_row(self.right_width));
            self.output.push(row);
            self.output_tids.push(left_tid);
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
                let tids: Vec<Tid> = self.output_tids.drain(..take).collect();
                return Some(Batch::from_owned_rows(rows, &self.types).map(|b| b.with_tids(tids)));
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
                        self.output_tids
                            .push(self.right_tids.get(index).copied().unwrap_or(Tid::INVALID));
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
            let tid = batch.tid(self.left_row).unwrap_or(Tid::INVALID);
            self.left_row += 1;
            if let Err(error) = self.process_left_row(row, tid) {
                return Some(Err(error));
            }
        }
    }
}

/// Collects the outer parameters a correlated subquery scan needs.
fn collect_lateral_params(plan: &Plan, out: &mut Vec<Var>) {
    match plan {
        Plan::SubqueryScan(node) if node.correlated => {
            for param in &node.params {
                if !out.contains(param) {
                    out.push(param.clone());
                }
            }
            return;
        }
        Plan::FunctionScan(node) => {
            for param in &node.params {
                if !out.contains(param) {
                    out.push(param.clone());
                }
            }
            return;
        }
        _ => {}
    }
    for child in plan.children() {
        collect_lateral_params(child, out);
    }
}

/// Nested loop whose right input is a correlated (LATERAL) subquery
/// re-executed for every left row with the outer columns bound.
struct LateralNestedLoopNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    left: Box<dyn ExecNode>,
    right_plan: Plan,
    runtime: Runtime,
    params: Vec<Var>,
    param_indices: Vec<Option<usize>>,
    join_type: JoinType,
    condition: Option<CompiledExpr>,
    left_batch: Option<Batch>,
    left_row: usize,
    output: Vec<Vec<Datum>>,
    finished_left: bool,
    right_width: usize,
    batch_size: usize,
}

impl LateralNestedLoopNode {
    /// Joins one left row against the right input evaluated with its bindings.
    fn process_left_row(&mut self, left_row: Vec<Datum>) -> Result<(), ExecError> {
        let bindings: Vec<(Var, Datum)> = self
            .params
            .iter()
            .zip(&self.param_indices)
            .map(|(param, index)| {
                let value = index
                    .and_then(|index| left_row.get(index).cloned())
                    .unwrap_or(Datum::Null);
                (param.clone(), value)
            })
            .collect();
        let right_rows = self.runtime.execute(&self.right_plan, &bindings)?;
        let mut combined = Vec::with_capacity(right_rows.len());
        for right_row in &right_rows {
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

impl ExecNode for LateralNestedLoopNode {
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
            if self.finished_left {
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
                self.finished_left = true;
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
    let mut lateral_params = Vec::new();
    collect_lateral_params(&node.right, &mut lateral_params);
    if !lateral_params.is_empty() {
        if !matches!(
            node.join_type,
            JoinType::Inner | JoinType::Cross | JoinType::Left
        ) {
            return Err(ExecError::Unsupported(
                "correlated LATERAL with RIGHT/FULL join".into(),
            ));
        }
        let left = compiler.compile_plan(&node.left)?;
        let left_layout = compiler.layout_of(&node.left)?;
        let right_layout = compiler.layout_of(&node.right)?;
        let output_layout = crate::expr::Layout::concat(&left_layout, &right_layout);
        let condition = node
            .condition
            .as_ref()
            .map(|condition| compiler.expr(&output_layout, condition))
            .transpose()?;
        let param_indices = lateral_params
            .iter()
            .map(|param| left_layout.index_for(param.varno, param.varattno, &param.name))
            .collect();
        return Ok(Box::new(LateralNestedLoopNode {
            schema: node.schema.clone(),
            types: node.schema.iter().map(|column| column.type_oid).collect(),
            left,
            right_plan: (*node.right).clone(),
            runtime: compiler.runtime(),
            params: lateral_params,
            param_indices,
            join_type: node.join_type,
            condition,
            left_batch: None,
            left_row: 0,
            output: Vec::new(),
            finished_left: false,
            right_width: node.right.schema().len(),
            batch_size: compiler.batch_size(),
        }));
    }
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
        right_tids: Vec::new(),
        right_matched: Vec::new(),
        left_batch: None,
        left_row: 0,
        output: Vec::new(),
        output_tids: Vec::new(),
        finished_left: false,
        right_cursor: 0,
        right_width: node.right.schema().len(),
        batch_size: compiler.batch_size(),
        memory: compiler.memory_account("nested loop", compiler.work_mem()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::{ExprCompiler, Layout};
    use rusty_funcs::Registry;
    use rusty_planner::query::Expr;
    use rusty_types::oid::OID_INT4;
    use std::rc::Rc;

    struct EmptyNode;

    impl ExecNode for EmptyNode {
        fn schema(&self) -> &[PlanColumn] {
            &[]
        }

        fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
            None
        }
    }

    #[test]
    fn hash_join_buffers_only_one_output_batch_for_high_fanout() {
        let rows = vec![vec![Datum::Int4(1)]; 200];
        let probe = Batch::from_rows(&vec![vec![Datum::Int4(1)]; 10], &[OID_INT4]).unwrap();
        let mut map = HashMap::new();
        map.insert(HashKey::Int(1), (0..rows.len()).collect());
        let layout = Layout::from_scan(1, &[PlanColumn::new("probe", OID_INT4)]);
        let key = ExprCompiler::new(&layout, Rc::new(Registry::bootstrap()), &[])
            .compile(&Expr::Var(Var {
                varno: 1,
                varattno: 1,
                relation: "t".into(),
                name: "probe".into(),
                var_type: OID_INT4,
                varlevelsup: 0,
            }))
            .unwrap();
        let mut join = HashJoinNode {
            schema: vec![
                PlanColumn::new("build", OID_INT4),
                PlanColumn::new("probe", OID_INT4),
            ],
            types: vec![OID_INT4, OID_INT4],
            combined_types: vec![OID_INT4, OID_INT4],
            build: Box::new(EmptyNode),
            probe: Box::new(EmptyNode),
            build_first: true,
            join_type: JoinType::Inner,
            null_aware: false,
            hash_pairs: vec![(key.clone(), key)],
            join_filter: None,
            build_tids: vec![Tid::INVALID; rows.len()],
            matched_build: vec![false; rows.len()],
            build_rows: rows,
            hash: JoinIndex::Single(map),
            build_has_null_key: false,
            built: true,
            finished_probe: false,
            build_cursor: 0,
            output: Vec::new(),
            output_tids: Vec::new(),
            output_position: 0,
            pending_probe: None,
            memory: MemoryAccount::new("test join", None),
            batch_size: 4,
            build_width: 1,
            probe_width: 1,
        };
        join.process_probe_batch(probe).unwrap();
        assert!(join.output.is_empty());
        for offset in [4, 8] {
            let batch = join.next_batch().unwrap().unwrap();
            assert_eq!(batch.len(), 4);
            assert!(join.output.is_empty());
            let pending = join.pending_probe.as_ref().unwrap();
            assert_eq!(pending.row, 0);
            assert_eq!(pending.match_offset, offset);
        }
    }
}
