//! Sort with deterministic, PostgreSQL-compatible NULL ordering.
//!
//! Rows are buffered and sorted stably. When the configured `work_mem` budget
//! would be exceeded, the buffered rows are sorted and written to a run file in
//! a [`SpillDir`]; at end of input the runs are merged with a bounded fan-in
//! (multi-pass when there are more runs than the fan-in). Sequence numbers
//! recorded with every row make the merged output identical to the in-memory
//! stable sort, independent of batch size.
//!
//! The temporary directory is removed when the operator is dropped, on success
//! and on error. Hash-table operators cannot spill; they report
//! [`ExecError::OutOfMemory`] when their budget is exhausted.

use std::cmp::Ordering;
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rusty_funcs::Registry;
use rusty_planner::plan::{PlanColumn, Sort};
use rusty_types::datum::Datum;

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, compare_values};
use crate::index::Tid;
use crate::memory::{MemoryAccount, row_width};
use crate::spill::{SpillDir, read_record, write_record};
use crate::vector::Batch;

/// Maximum number of runs merged at once.
const MERGE_FAN_IN: usize = 8;

/// One sort key.
#[derive(Clone)]
struct SortKey {
    expr: CompiledExpr,
    ascending: bool,
    nulls_first: bool,
}

/// A row plus its precomputed sort key and input sequence number.
struct BufferedRow {
    sequence: u64,
    key: Vec<Datum>,
    row: Vec<Datum>,
    tid: Tid,
}

/// One open run file with its next row buffered.
struct RunReader {
    reader: BufReader<File>,
    head: Option<BufferedRow>,
}

/// A k-way merge over sorted run files.
struct MergeCursor {
    readers: Vec<RunReader>,
    keys: Rc<Vec<SortKey>>,
    registry: Rc<Registry>,
    key_count: usize,
    row_width: usize,
}

impl MergeCursor {
    /// Opens run files and reads each one's first row.
    fn open(
        paths: &[PathBuf],
        keys: &Rc<Vec<SortKey>>,
        registry: &Rc<Registry>,
        key_count: usize,
        row_width: usize,
    ) -> Result<Self, ExecError> {
        let mut readers = Vec::with_capacity(paths.len());
        for path in paths {
            let mut reader = BufReader::new(File::open(path)?);
            let head = read_head(&mut reader, key_count, row_width)?;
            readers.push(RunReader { reader, head });
        }
        Ok(Self {
            readers,
            keys: Rc::clone(keys),
            registry: Rc::clone(registry),
            key_count,
            row_width,
        })
    }

    /// Returns the next row in global sort order.
    fn next_row(&mut self) -> Result<Option<BufferedRow>, ExecError> {
        let mut best: Option<usize> = None;
        for index in 0..self.readers.len() {
            let Some(head) = &self.readers[index].head else {
                continue;
            };
            match best {
                None => best = Some(index),
                Some(current) => {
                    let other = self.readers[current]
                        .head
                        .as_ref()
                        .expect("selected run has a head");
                    let ordering = compare_keys(&self.registry, &self.keys, &head.key, &other.key)?;
                    if ordering == Ordering::Less
                        || (ordering == Ordering::Equal && head.sequence < other.sequence)
                    {
                        best = Some(index);
                    }
                }
            }
        }
        let Some(index) = best else {
            return Ok(None);
        };
        let row = self.readers[index]
            .head
            .take()
            .expect("selected run has a head");
        self.readers[index].head = read_head(
            &mut self.readers[index].reader,
            self.key_count,
            self.row_width,
        )?;
        Ok(Some(row))
    }
}

/// Reads the next row of a run file.
fn read_head(
    reader: &mut BufReader<File>,
    key_count: usize,
    row_width: usize,
) -> Result<Option<BufferedRow>, ExecError> {
    Ok(
        read_record(reader, key_count, row_width)?.map(|(sequence, key, row)| BufferedRow {
            sequence,
            key,
            row,
            tid: Tid::INVALID,
        }),
    )
}

/// Buffers, sorts and streams rows, spilling sorted runs when needed.
struct SortNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    keys: Rc<Vec<SortKey>>,
    registry: Rc<Registry>,
    batch_size: usize,
    budget: Option<usize>,
    memory: MemoryAccount,
    buffer: Vec<BufferedRow>,
    buffer_bytes: usize,
    next_sequence: u64,
    runs: Vec<PathBuf>,
    in_memory: Option<Vec<BufferedRow>>,
    in_memory_position: usize,
    merge: Option<MergeCursor>,
    spill_dir: Option<SpillDir>,
    filled: bool,
    cancel: Option<Arc<AtomicBool>>,
}

impl SortNode {
    /// Sorts and spills the current buffer to a run file.
    fn spill(&mut self) -> Result<(), ExecError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        sort_rows(&self.registry, &self.keys, &mut self.buffer)?;
        if self.spill_dir.is_none() {
            self.spill_dir = Some(SpillDir::create("rusty_exec_sort")?);
        }
        let path = self
            .spill_dir
            .as_ref()
            .expect("spill directory exists")
            .next_run_path();
        {
            let mut writer = BufWriter::new(File::create(&path)?);
            for row in &self.buffer {
                write_record(&mut writer, row.sequence, &row.key, &row.row)?;
            }
            writer.flush()?;
        }
        self.runs.push(path);
        self.buffer.clear();
        self.buffer_bytes = 0;
        self.memory.reset();
        Ok(())
    }

    /// Reduces the runs to at most one merge fan-in and opens the final merge.
    fn open_merge(&mut self, mut runs: Vec<PathBuf>) -> Result<MergeCursor, ExecError> {
        let row_width = self.schema.len();
        while runs.len() > MERGE_FAN_IN {
            let mut next = Vec::new();
            for group in runs.chunks(MERGE_FAN_IN) {
                if group.len() == 1 {
                    next.push(group[0].clone());
                    continue;
                }
                let path = self
                    .spill_dir
                    .as_ref()
                    .expect("spill directory exists")
                    .next_run_path();
                merge_group_to_file(group, &path, &self.keys, &self.registry, row_width)?;
                for old in group {
                    let _ = std::fs::remove_file(old);
                }
                next.push(path);
            }
            runs = next;
        }
        MergeCursor::open(
            &runs,
            &self.keys,
            &self.registry,
            self.keys.len(),
            row_width,
        )
    }

    /// Drains the input, spilling runs and preparing the merge or memory sort.
    fn fill(&mut self) -> Result<(), ExecError> {
        loop {
            let batch = match self.input.next_batch() {
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(error),
                None => break,
            };
            let key_vectors = self
                .keys
                .iter()
                .map(|key| key.expr.eval(&batch))
                .collect::<Result<Vec<_>, _>>()?;
            let batch_rows = batch.rows();
            let bytes: usize = batch_rows.iter().map(|row| row_width(row)).sum();
            if let Some(budget) = self.budget {
                if !self.buffer.is_empty() && self.buffer_bytes.saturating_add(bytes) > budget {
                    self.spill()?;
                }
            }
            self.memory.reserve(bytes)?;
            self.buffer_bytes = self.buffer_bytes.saturating_add(bytes);
            for (index, row) in batch_rows.into_iter().enumerate() {
                let key = key_vectors
                    .iter()
                    .map(|vector| vector.get(index).unwrap_or(Datum::Null))
                    .collect();
                self.buffer.push(BufferedRow {
                    sequence: self.next_sequence,
                    key,
                    row,
                    tid: batch.tid(index).unwrap_or(Tid::INVALID),
                });
                self.next_sequence = self.next_sequence.saturating_add(1);
            }
        }
        if self.runs.is_empty() {
            let mut rows = std::mem::take(&mut self.buffer);
            sort_rows(&self.registry, &self.keys, &mut rows)?;
            self.in_memory = Some(rows);
        } else {
            if !self.buffer.is_empty() {
                self.spill()?;
            }
            let runs = std::mem::take(&mut self.runs);
            self.merge = Some(self.open_merge(runs)?);
        }
        Ok(())
    }
}

impl ExecNode for SortNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        if !self.filled {
            self.filled = true;
            if let Err(error) = self.fill() {
                return Some(Err(error));
            }
        }
        if let Some(rows) = &mut self.in_memory {
            if self.in_memory_position >= rows.len() {
                return None;
            }
            let end = self
                .in_memory_position
                .saturating_add(self.batch_size)
                .min(rows.len());
            let chunk: Vec<Vec<Datum>> = rows[self.in_memory_position..end]
                .iter_mut()
                .map(|row| std::mem::take(&mut row.row))
                .collect();
            let tids: Vec<Tid> = rows[self.in_memory_position..end]
                .iter()
                .map(|row| row.tid)
                .collect();
            self.in_memory_position = end;
            return Some(
                Batch::from_owned_rows(chunk, &self.types).map(|batch| batch.with_tids(tids)),
            );
        }
        let merge = self.merge.as_mut()?;
        if let Err(error) = crate::exec::check_cancelled(&self.cancel) {
            return Some(Err(error));
        }
        let mut chunk = Vec::with_capacity(self.batch_size);
        let mut tids = Vec::with_capacity(self.batch_size);
        for _ in 0..self.batch_size {
            match merge.next_row() {
                Ok(Some(row)) => {
                    chunk.push(row.row);
                    tids.push(row.tid);
                }
                Ok(None) => break,
                Err(error) => return Some(Err(error)),
            }
        }
        if chunk.is_empty() {
            return None;
        }
        Some(Batch::from_rows(&chunk, &self.types).map(|batch| batch.with_tids(tids)))
    }
}

/// Sorts rows stably by their keys, surfacing comparison errors.
fn sort_rows(
    registry: &Registry,
    keys: &[SortKey],
    rows: &mut [BufferedRow],
) -> Result<(), ExecError> {
    let mut sort_error: Option<ExecError> = None;
    rows.sort_by(|left, right| {
        if sort_error.is_some() {
            return Ordering::Equal;
        }
        match compare_keys(registry, keys, &left.key, &right.key) {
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

/// Merges a group of runs into one sorted run file.
fn merge_group_to_file(
    paths: &[PathBuf],
    output: &Path,
    keys: &Rc<Vec<SortKey>>,
    registry: &Rc<Registry>,
    row_width: usize,
) -> Result<(), ExecError> {
    let mut cursor = MergeCursor::open(paths, keys, registry, keys.len(), row_width)?;
    let mut writer = BufWriter::new(File::create(output)?);
    while let Some(row) = cursor.next_row()? {
        write_record(&mut writer, row.sequence, &row.key, &row.row)?;
    }
    writer.flush()?;
    Ok(())
}

/// Compares two key tuples, honoring direction and NULL placement.
fn compare_keys(
    registry: &Registry,
    keys: &[SortKey],
    left: &[Datum],
    right: &[Datum],
) -> Result<Ordering, ExecError> {
    for (index, key) in keys.iter().enumerate() {
        let left_value = left.get(index).unwrap_or(&Datum::Null);
        let right_value = right.get(index).unwrap_or(&Datum::Null);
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
            (false, false) => {
                let ordering = compare_values(registry, left_value, right_value)?;
                if key.ascending {
                    ordering
                } else {
                    ordering.reverse()
                }
            }
        };
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    Ok(Ordering::Equal)
}

/// Compiles a [`Sort`].
pub(crate) fn compile(compiler: &Compiler, node: &Sort) -> Result<Box<dyn ExecNode>, ExecError> {
    let input = compiler.compile_plan(&node.input)?;
    let layout = compiler.layout_of(&node.input)?;
    let keys = node
        .sort_keys
        .iter()
        .map(|clause| {
            Ok(SortKey {
                expr: compiler.expr(&layout, &clause.expr)?,
                ascending: clause.ascending,
                nulls_first: clause.nulls_first,
            })
        })
        .collect::<Result<Vec<_>, ExecError>>()?;
    let types: Vec<u32> = node.schema.iter().map(|column| column.type_oid).collect();
    let budget = compiler.work_mem();
    Ok(Box::new(SortNode {
        schema: node.schema.clone(),
        types,
        input,
        keys: Rc::new(keys),
        registry: compiler.registry(),
        batch_size: compiler.batch_size(),
        budget,
        memory: compiler.memory_account("sort", budget),
        buffer: Vec::new(),
        buffer_bytes: 0,
        next_sequence: 0,
        runs: Vec::new(),
        in_memory: None,
        in_memory_position: 0,
        merge: None,
        spill_dir: None,
        filled: false,
        cancel: compiler.cancel_flag(),
    }))
}
