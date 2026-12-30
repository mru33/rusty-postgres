//! Push-based execution.
//!
//! A [`PushSink`] receives batches as they are produced, and a [`Pipeline`]
//! drives one plan segment: a pull source at the head, a chain of streaming
//! stages (filter, projection) and a sink at the tail. [`crate::Executor`]
//! compiles a plan into a pipeline, placing an aggregate sink at a
//! [`rusty_planner::plan::HashAggregate`] so `scan -> filter -> project ->
//! aggregate` runs without materializing intermediate results.
//!
//! The pull [`crate::ExecNode`] API remains the compatibility path; both
//! produce identical results. Blocking operators (sort, join, limit,
//! aggregation, DML) form pipeline boundaries and are executed as a pull source
//! whose output is pushed into the sink.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use rusty_planner::plan::PlanColumn;

use crate::error::ExecError;
use crate::exec::ExecNode;
use crate::expr::CompiledExpr;
use crate::operators::aggregate::{Aggregator, take_output_batch};
use crate::operators::predicate_mask;
use crate::vector::Batch;

/// Receives batches pushed by a [`Pipeline`].
pub trait PushSink {
    /// Consumes one batch.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when the sink cannot accept the batch.
    fn push(&mut self, batch: Batch) -> Result<(), ExecError>;

    /// Signals end of input and lets the sink flush its own output.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError`] when finalizing fails.
    fn finish(&mut self) -> Result<(), ExecError>;
}

/// A [`PushSink`] that collects every batch, shared through clones.
///
/// This is the simplest way to observe a pipeline's output.
#[derive(Clone, Debug, Default)]
pub struct CollectSink {
    batches: Rc<RefCell<Vec<Batch>>>,
}

impl CollectSink {
    /// Creates an empty collector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a snapshot of the collected batches.
    #[must_use]
    pub fn batches(&self) -> Vec<Batch> {
        self.batches.borrow().clone()
    }

    /// Drops every collected batch.
    pub fn clear(&self) {
        self.batches.borrow_mut().clear();
    }
}

impl PushSink for CollectSink {
    fn push(&mut self, batch: Batch) -> Result<(), ExecError> {
        self.batches.borrow_mut().push(batch);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), ExecError> {
        Ok(())
    }
}

/// One streaming stage of a pipeline.
pub(crate) enum Stage {
    /// Drops rows whose predicate is not true.
    Filter(CompiledExpr),
    /// Replaces each batch with computed expressions.
    Project(Vec<CompiledExpr>),
}

impl Stage {
    /// Applies the stage, returning `None` when the batch is fully filtered out.
    pub(crate) fn apply(&mut self, batch: Batch) -> Result<Option<Batch>, ExecError> {
        match self {
            Self::Filter(predicate) => {
                let predicate = predicate.eval_ref(&batch)?;
                let mask = predicate_mask(&predicate)?;
                let filtered = batch.filter(&mask);
                if filtered.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(filtered))
                }
            }
            Self::Project(expressions) => {
                let columns = expressions
                    .iter()
                    .map(|expression| expression.eval(&batch))
                    .collect::<Result<Vec<_>, _>>()?;
                let projected = Batch::try_new_with_len(columns, batch.len())?;
                Ok(Some(match batch.tids() {
                    Some(tids) => projected.with_tids(tids.to_vec()),
                    None => projected,
                }))
            }
        }
    }
}

/// A push-based pipeline over one plan segment.
pub struct Pipeline {
    source: Box<dyn ExecNode>,
    stages: Vec<Stage>,
    sink: Box<dyn PushSink>,
}

impl Pipeline {
    /// Assembles a pipeline from a pull source, streaming stages and a sink.
    pub(crate) fn new(
        source: Box<dyn ExecNode>,
        stages: Vec<Stage>,
        sink: Box<dyn PushSink>,
    ) -> Self {
        Self {
            source,
            stages,
            sink,
        }
    }

    /// Runs the source to exhaustion, pushing every batch through the stages
    /// into the sink, then finishes the sink.
    ///
    /// # Errors
    ///
    /// Returns the first [`ExecError`] raised by the source, a stage or the
    /// sink.
    pub fn run(&mut self) -> Result<(), ExecError> {
        loop {
            match self.source.next_batch() {
                None => break,
                Some(Err(error)) => return Err(error),
                Some(Ok(batch)) => {
                    let mut current = Some(batch);
                    for stage in &mut self.stages {
                        let Some(batch) = current.take() else {
                            break;
                        };
                        current = stage.apply(batch)?;
                    }
                    if let Some(batch) = current {
                        self.sink.push(batch)?;
                    }
                }
            }
        }
        self.sink.finish()
    }
}

/// A pipeline breaker that aggregates pushed batches and forwards the
/// finalized rows to a downstream sink.
pub(crate) struct AggregateSink {
    aggregator: Aggregator,
    downstream: Box<dyn PushSink>,
    types: Vec<u32>,
    batch_size: usize,
}

impl AggregateSink {
    /// Wraps an aggregator around a downstream sink.
    pub(crate) fn new(
        aggregator: Aggregator,
        downstream: Box<dyn PushSink>,
        types: Vec<u32>,
        batch_size: usize,
    ) -> Self {
        Self {
            aggregator,
            downstream,
            types,
            batch_size,
        }
    }
}

impl PushSink for AggregateSink {
    fn push(&mut self, batch: Batch) -> Result<(), ExecError> {
        self.aggregator.push_batch(&batch)
    }

    fn finish(&mut self) -> Result<(), ExecError> {
        let mut rows = self.aggregator.finish()?;
        let mut position = 0;
        while let Some(batch) =
            take_output_batch(&mut rows, &mut position, self.batch_size, &self.types)?
        {
            self.downstream.push(batch)?;
        }
        self.downstream.finish()
    }
}

/// A pull source over batches buffered by a [`WindowSink`].
pub(crate) struct BufferedSource {
    batches: Rc<RefCell<VecDeque<Batch>>>,
    schema: Vec<PlanColumn>,
}

impl BufferedSource {
    /// Creates a source that reads from `batches`.
    pub(crate) fn new(batches: Rc<RefCell<VecDeque<Batch>>>, schema: Vec<PlanColumn>) -> Self {
        Self { batches, schema }
    }
}

impl ExecNode for BufferedSource {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        self.batches.borrow_mut().pop_front().map(Ok)
    }
}

/// Buffers pushed batches, runs the window operator over them on finish, then
/// applies the stages that sit above the window and forwards to the downstream
/// sink.
pub(crate) struct WindowSink {
    window: Box<dyn ExecNode>,
    buffer: Rc<RefCell<VecDeque<Batch>>>,
    stages: Vec<Stage>,
    downstream: Box<dyn PushSink>,
}

impl WindowSink {
    /// Creates a window breaker.
    pub(crate) fn new(
        window: Box<dyn ExecNode>,
        buffer: Rc<RefCell<VecDeque<Batch>>>,
        stages: Vec<Stage>,
        downstream: Box<dyn PushSink>,
    ) -> Self {
        Self {
            window,
            buffer,
            stages,
            downstream,
        }
    }
}

impl PushSink for WindowSink {
    fn push(&mut self, batch: Batch) -> Result<(), ExecError> {
        self.buffer.borrow_mut().push_back(batch);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), ExecError> {
        loop {
            match self.window.next_batch() {
                None => break,
                Some(Err(error)) => return Err(error),
                Some(Ok(batch)) => {
                    let mut current = Some(batch);
                    for stage in &mut self.stages {
                        let Some(batch) = current.take() else {
                            break;
                        };
                        current = stage.apply(batch)?;
                    }
                    if let Some(batch) = current {
                        self.downstream.push(batch)?;
                    }
                }
            }
        }
        self.downstream.finish()
    }
}
