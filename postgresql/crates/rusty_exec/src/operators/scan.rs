//! Sequential scan over a [`TableProvider`].
//!
//! With `parallel_workers > 1` the scan first materializes the provider's
//! batches, then hands morsels to worker threads through a work-stealing deque
//! scheduler. Results are reassembled in morsel order, so a parallel scan
//! produces exactly the rows of the serial scan in the same order. A later
//! `Sort` therefore sees the same input and produces the same ordered output.

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use rusty_planner::plan::{PlanColumn, SeqScan};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout};
use crate::memory::{MemoryAccount, row_width};
use crate::operators::predicate_mask;
use crate::provider::{TableCursor, TableProvider};
use crate::vector::Batch;

/// A work-stealing deque set: every worker owns a local deque and steals from
/// the back of another worker's deque when its own is empty.
struct WorkStealingQueue {
    locals: Vec<Mutex<VecDeque<usize>>>,
    next: AtomicUsize,
}

impl WorkStealingQueue {
    /// Creates one deque per worker.
    fn new(workers: usize) -> Self {
        Self {
            locals: (0..workers.max(1))
                .map(|_| Mutex::new(VecDeque::new()))
                .collect(),
            next: AtomicUsize::new(0),
        }
    }

    /// Pushes a morsel round-robin onto a local deque.
    fn push(&self, morsel: usize) {
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.locals.len();
        if let Ok(mut deque) = self.locals[index].lock() {
            deque.push_back(morsel);
        }
    }

    /// Takes work from the worker's own deque, then steals from other deques.
    fn take(&self, worker: usize) -> Option<usize> {
        if let Ok(mut deque) = self.locals[worker].lock() {
            if let Some(morsel) = deque.pop_front() {
                return Some(morsel);
            }
        }
        for offset in 1..=self.locals.len() {
            let victim = (worker + offset) % self.locals.len();
            if let Ok(mut deque) = self.locals[victim].lock() {
                if let Some(morsel) = deque.pop_back() {
                    return Some(morsel);
                }
            }
        }
        None
    }
}

/// A cursor that reads a table with a pool of worker threads.
struct ParallelCursor {
    provider: Rc<dyn TableProvider>,
    workers: usize,
    batch_size: usize,
    work_mem: Option<usize>,
    output: Option<VecDeque<Batch>>,
}

impl ParallelCursor {
    /// Creates a parallel cursor over `provider`.
    fn new(
        provider: Rc<dyn TableProvider>,
        workers: usize,
        batch_size: usize,
        work_mem: Option<usize>,
    ) -> Self {
        Self {
            provider,
            workers,
            batch_size,
            work_mem,
            output: None,
        }
    }

    /// Reads the provider and processes the morsels on worker threads.
    fn gather(&self) -> Result<Vec<Batch>, ExecError> {
        let mut cursor = self.provider.scan(self.batch_size)?;
        let mut memory = MemoryAccount::new("parallel scan", self.work_mem);
        let mut batches = Vec::new();
        while let Some(batch) = cursor.next_batch()? {
            let bytes: usize = batch.rows().iter().map(|row| row_width(row)).sum();
            memory.reserve(bytes)?;
            batches.push(batch);
        }
        if self.workers <= 1 || batches.len() <= 1 {
            return Ok(batches);
        }
        let workers = self.workers.min(batches.len());
        let batches = Arc::new(batches);
        let queue = Arc::new(WorkStealingQueue::new(workers));
        for index in 0..batches.len() {
            queue.push(index);
        }
        let (sender, receiver) = mpsc::channel::<(usize, Batch)>();
        std::thread::scope(|scope| {
            for worker in 0..workers {
                let queue = Arc::clone(&queue);
                let batches = Arc::clone(&batches);
                let sender = sender.clone();
                scope.spawn(move || {
                    while let Some(index) = queue.take(worker) {
                        if sender.send((index, batches[index].clone())).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(sender);
        });
        let mut results: Vec<(usize, Batch)> = receiver.into_iter().collect();
        results.sort_by_key(|(index, _)| *index);
        Ok(results.into_iter().map(|(_, batch)| batch).collect())
    }
}

impl TableCursor for ParallelCursor {
    fn next_batch(&mut self) -> Result<Option<Batch>, ExecError> {
        if self.output.is_none() {
            self.output = Some(self.gather()?.into());
        }
        Ok(self.output.as_mut().and_then(VecDeque::pop_front))
    }
}

/// A scan that optionally applies a pushed-down filter.
struct ScanNode {
    schema: Vec<PlanColumn>,
    cursor: Box<dyn TableCursor>,
    filter: Option<CompiledExpr>,
}

impl ExecNode for ScanNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            match self.cursor.next_batch() {
                Ok(Some(batch)) => {
                    let filtered = match &self.filter {
                        None => batch,
                        Some(filter) => match filter.eval(&batch) {
                            Ok(predicate) => match predicate_mask(&predicate) {
                                Ok(mask) => batch.filter(&mask),
                                Err(error) => return Some(Err(error)),
                            },
                            Err(error) => return Some(Err(error)),
                        },
                    };
                    if filtered.is_empty() {
                        continue;
                    }
                    return Some(Ok(filtered));
                }
                Ok(None) => return None,
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

/// Compiles a [`SeqScan`].
pub(crate) fn compile(compiler: &Compiler, node: &SeqScan) -> Result<Box<dyn ExecNode>, ExecError> {
    let provider = compiler.provider(node.relation_oid)?;
    let cursor: Box<dyn TableCursor> = if compiler.parallel_workers() > 1 {
        Box::new(ParallelCursor::new(
            Rc::clone(&provider),
            compiler.parallel_workers(),
            compiler.batch_size(),
            compiler.work_mem(),
        ))
    } else {
        provider.scan(compiler.batch_size())?
    };
    let layout = Layout::from_scan(node.rte_index, &node.schema);
    let filter = node
        .filter
        .as_ref()
        .map(|filter| compiler.expr(&layout, filter))
        .transpose()?;
    Ok(Box::new(ScanNode {
        schema: node.schema.clone(),
        cursor,
        filter,
    }))
}
