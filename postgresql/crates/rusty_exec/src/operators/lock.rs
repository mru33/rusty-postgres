//! `LockRows` operator: acquires a row lock for every row that passes through.

use std::cell::RefCell;
use std::rc::Rc;

use rusty_planner::plan::PlanColumn;

use crate::error::ExecError;
use crate::exec::ExecNode;
use crate::index::Tid;
use crate::lock::{LockManager, LockMode, LockOutcome, LockWaitPolicy};
use crate::vector::Batch;

/// Locks each input row in order and drops rows skipped by `SKIP LOCKED`.
pub(crate) struct LockRowsNode {
    schema: Vec<PlanColumn>,
    types: Vec<u32>,
    input: Box<dyn ExecNode>,
    manager: Rc<RefCell<dyn LockManager>>,
    mode: LockMode,
    wait: LockWaitPolicy,
    xid: u32,
    position: u64,
}

impl LockRowsNode {
    /// Creates a lock-rows node.
    pub(crate) fn new(
        schema: Vec<PlanColumn>,
        input: Box<dyn ExecNode>,
        manager: Rc<RefCell<dyn LockManager>>,
        mode: LockMode,
        wait: LockWaitPolicy,
        xid: u32,
    ) -> Self {
        Self {
            types: schema.iter().map(|column| column.type_oid).collect(),
            schema,
            input,
            manager,
            mode,
            wait,
            xid,
            position: 0,
        }
    }
}

impl ExecNode for LockRowsNode {
    fn schema(&self) -> &[PlanColumn] {
        &self.schema
    }

    fn next_batch(&mut self) -> Option<Result<Batch, ExecError>> {
        loop {
            let batch = match self.input.next_batch()? {
                Ok(batch) => batch,
                Err(error) => return Some(Err(error)),
            };
            let mut kept = Vec::new();
            for row in batch.rows() {
                let tid = Tid::new(self.position);
                self.position = self.position.saturating_add(1);
                match self
                    .manager
                    .borrow_mut()
                    .lock(tid, self.mode, self.xid, self.wait)
                {
                    Ok(LockOutcome::Acquired) => kept.push(row),
                    Ok(LockOutcome::Skipped) => {}
                    Err(error) => return Some(Err(error)),
                }
            }
            if !kept.is_empty() {
                return Some(Batch::from_rows(&kept, &self.types));
            }
        }
    }
}
