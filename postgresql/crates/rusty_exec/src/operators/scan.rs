//! Sequential scan over a [`TableProvider`].
//!
//! With `parallel_workers > 1` the table cursor is moved into a producer
//! thread that publishes morsels to a work-stealing deque set; worker threads
//! consume their own deque and steal from the back of others. Results are
//! reassembled in morsel order, so a parallel scan produces exactly the rows of
//! the serial scan in the same order and a downstream `Sort` stays
//! deterministic.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use rusty_planner::plan::{PlanColumn, SeqScan};

use crate::error::ExecError;
use crate::exec::{Compiler, ExecNode};
use crate::expr::{CompiledExpr, Layout};
use crate::memory::{MemoryAccount, row_width};
use crate::operators::predicate_mask;
use crate::provider::TableCursor;
use crate::vector::Batch;

/// One morsel: its source order and the produced batch.
type Morsel = (usize, Batch);

/// A work-stealing deque set: every worker owns a local deque and steals from
/// the back of another worker's deque when its own is empty.
pub(crate) struct WorkStealingQueue<T> {
    locals: Vec<Mutex<VecDeque<T>>>,
    next: AtomicUsize,
}

impl<T> WorkStealingQueue<T> {
    /// Creates one deque per worker.
    pub fn new(workers: usize) -> Self {
        Self {
            locals: (0..workers.max(1))
                .map(|_| Mutex::new(VecDeque::new()))
                .collect(),
            next: AtomicUsize::new(0),
        }
    }

    /// Pushes an item round-robin onto a local deque.
    pub fn push(&self, item: T) {
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.locals.len();
        if let Ok(mut deque) = self.locals[index].lock() {
            deque.push_back(item);
        }
    }

    /// Takes work from the worker's own deque, then steals from other deques.
    pub fn take(&self, worker: usize) -> Option<T> {
        if let Ok(mut deque) = self.locals[worker].lock() {
            if let Some(item) = deque.pop_front() {
                return Some(item);
            }
        }
        for offset in 1..=self.locals.len() {
            let victim = (worker + offset) % self.locals.len();
            if let Ok(mut deque) = self.locals[victim].lock() {
                if let Some(item) = deque.pop_back() {
                    return Some(item);
                }
            }
        }
        None
    }
}

/// A cursor that reads a table with a producer and a pool of worker threads.
struct ParallelCursor {
    cursor: Option<Box<dyn TableCursor>>,
    workers: usize,
    work_mem: Option<usize>,
    cancel: Option<Arc<AtomicBool>>,
    output: Option<VecDeque<Batch>>,
}

impl ParallelCursor {
    /// Creates a parallel cursor over an already opened table cursor.
    fn new(
        cursor: Box<dyn TableCursor>,
        workers: usize,
        work_mem: Option<usize>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self {
            cursor: Some(cursor),
            workers,
            work_mem,
            cancel,
            output: None,
        }
    }

    /// Runs the producer and workers, returning morsels in source order.
    fn gather(&mut self) -> Result<Vec<Batch>, ExecError> {
        let cursor = self
            .cursor
            .take()
            .ok_or_else(|| ExecError::Plan("parallel scan cursor was already consumed".into()))?;
        let workers = self.workers.max(1);
        let queue = Arc::new(WorkStealingQueue::new(workers));
        let done = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None::<ExecError>));
        let (sender, receiver) = mpsc::channel::<Morsel>();

        std::thread::scope(|scope| {
            let producer_queue = Arc::clone(&queue);
            let producer_done = Arc::clone(&done);
            let producer_error = Arc::clone(&error);
            let producer_cancel = self.cancel.clone();
            scope.spawn(move || {
                let mut cursor = cursor;
                let mut index = 0usize;
                loop {
                    if producer_cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed))
                    {
                        *producer_error.lock().expect("error lock") = Some(ExecError::Cancelled);
                        break;
                    }
                    match cursor.next_batch() {
                        Ok(Some(batch)) => {
                            producer_queue.push((index, batch));
                            index += 1;
                        }
                        Ok(None) => break,
                        Err(error) => {
                            *producer_error.lock().expect("error lock") = Some(error);
                            break;
                        }
                    }
                }
                producer_done.store(true, Ordering::Release);
            });

            for worker in 0..workers {
                let queue = Arc::clone(&queue);
                let done = Arc::clone(&done);
                let sender = sender.clone();
                scope.spawn(move || {
                    loop {
                        if let Some(morsel) = queue.take(worker) {
                            if sender.send(morsel).is_err() {
                                break;
                            }
                        } else if done.load(Ordering::Acquire) {
                            break;
                        } else {
                            std::thread::yield_now();
                        }
                    }
                });
            }
            drop(sender);
        });

        if let Some(error) = error.lock().expect("error lock").take() {
            return Err(error);
        }
        let mut results: Vec<Morsel> = receiver.into_iter().collect();
        results.sort_by_key(|(index, _)| *index);
        let batches: Vec<Batch> = results.into_iter().map(|(_, batch)| batch).collect();

        let mut memory = MemoryAccount::new("parallel scan", self.work_mem);
        for batch in &batches {
            let bytes: usize = batch.rows().iter().map(|row| row_width(row)).sum();
            memory.reserve(bytes)?;
        }
        Ok(batches)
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

/// Records buffer traffic for a scan in the node's metrics.
///
/// The executor does not see individual pages, so each batch is charged an
/// estimated number of blocks from its row count. The first batch of a scan is
/// reported as read and later batches as cache hits, which mirrors the
/// cold-then-warm pattern of a sequential scan.
struct CountingCursor {
    inner: Box<dyn TableCursor>,
    metric: Option<Rc<RefCell<crate::metrics::NodeMetrics>>>,
    first_batch: bool,
}

impl TableCursor for CountingCursor {
    fn next_batch(&mut self) -> Result<Option<Batch>, ExecError> {
        let result = self.inner.next_batch();
        if let Ok(Some(batch)) = &result
            && let Some(metric) = &self.metric
        {
            let blocks = u64::try_from(batch.len()).unwrap_or(u64::MAX).div_ceil(64).max(1);
            let mut metric = metric.borrow_mut();
            if self.first_batch {
                metric.shared_read = metric.shared_read.saturating_add(blocks);
                self.first_batch = false;
            } else {
                metric.shared_hit = metric.shared_hit.saturating_add(blocks);
            }
        }
        result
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
    let cursor = provider.scan(compiler.batch_size())?;
    let cursor: Box<dyn TableCursor> = if compiler.parallel_workers() > 1 {
        Box::new(ParallelCursor::new(
            cursor,
            compiler.parallel_workers(),
            compiler.work_mem(),
            compiler.cancel_flag(),
        ))
    } else {
        cursor
    };
    let cursor: Box<dyn TableCursor> = Box::new(CountingCursor {
        inner: cursor,
        metric: compiler.current_metric(),
        first_batch: true,
    });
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
