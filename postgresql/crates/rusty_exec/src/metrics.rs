//! `EXPLAIN ANALYZE` counters and rendering.
//!
//! [`NodeMetrics`] holds one executed plan node's counters: rows emitted,
//! batches produced, wall time spent inside the node and the peak bytes
//! accounted by its memory context. [`AnalyzedPlan`] collects the nodes in
//! pre-order with planning/execution totals and renders PostgreSQL-style
//! `(actual time=... rows=... loops=...)` lines plus a summary.
//!
//! The rendered format matches the planner's tree indentation:
//!
//! ```text
//! <prefix><node>  (cost=<startup>..<total> rows=<est> width=<w>) (actual time=<ms> rows=<rows> loops=1) [batches=<n> memory=<bytes>]
//! Planning Time: <ms>
//! Execution Time: <ms>
//! Rows: <rows>
//! Memory: peak <bytes> bytes
//! ```
//!
//! `loops` is always 1 because each plan node is instantiated once; `batches`
//! and `memory` are the executor's own additions to PostgreSQL's format.

use std::cell::RefCell;
use std::fmt;
use std::fmt::Write as _;
use std::rc::Rc;
use std::time::Duration;

/// Counters for one executed plan node.
#[derive(Clone, Debug, Default)]
pub struct NodeMetrics {
    /// Node label, e.g. `Seq Scan`.
    pub node: String,
    /// Depth in the plan tree (0 is the root).
    pub depth: usize,
    /// Estimated rows from the planner.
    pub estimated_rows: f64,
    /// Estimated row width from the planner.
    pub estimated_width: u32,
    /// Planner startup cost.
    pub startup_cost: f64,
    /// Planner total cost.
    pub total_cost: f64,
    /// Rows emitted to the parent.
    pub rows: u64,
    /// Batches emitted to the parent.
    pub batches: u64,
    /// Wall time spent inside the node.
    pub time: Duration,
    /// Peak bytes accounted by the node's memory context.
    pub memory_peak: usize,
    /// Shared buffer blocks found in cache.
    pub shared_hit: u64,
    /// Shared buffer blocks read from storage.
    pub shared_read: u64,
    /// Shared buffer blocks dirtied.
    pub shared_dirtied: u64,
    /// Shared buffer blocks written.
    pub shared_written: u64,
    /// Temporary blocks read.
    pub temp_read: u64,
    /// Temporary blocks written.
    pub temp_written: u64,
}

/// The analyzed result of one executed plan.
#[derive(Clone, Debug, Default)]
pub struct AnalyzedPlan {
    /// Per-node counters in pre-order.
    pub nodes: Vec<NodeMetrics>,
    /// Time spent compiling the plan into an execution tree.
    pub planning_time: Duration,
    /// Time spent running the execution tree.
    pub execution_time: Duration,
    /// Total rows produced by the root node.
    pub total_rows: u64,
    /// Largest per-node memory peak.
    pub memory_peak: usize,
}

impl AnalyzedPlan {
    /// Builds an analyzed plan from collected nodes and timings.
    pub(crate) fn new(
        nodes: Vec<NodeMetrics>,
        planning_time: Duration,
        execution_time: Duration,
    ) -> Self {
        let total_rows = nodes.first().map_or(0, |node| node.rows);
        let memory_peak = nodes.iter().map(|node| node.memory_peak).max().unwrap_or(0);
        Self {
            nodes,
            planning_time,
            execution_time,
            total_rows,
            memory_peak,
        }
    }

    /// Renders the analyzed plan as text.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        for node in &self.nodes {
            let prefix = node_prefix(node.depth);
            let millis = node.time.as_secs_f64() * 1_000.0;
            let _ = writeln!(
                out,
                "{prefix}{}  (cost={:.2}..{:.2} rows={:.0} width={}) (actual time={millis:.3} rows={} loops=1) [batches={} memory={} bytes]",
                node.node,
                node.startup_cost,
                node.total_cost,
                node.estimated_rows,
                node.estimated_width,
                node.rows,
                node.batches,
                node.memory_peak
            );
        }
        let _ = writeln!(
            out,
            "Planning Time: {:.3} ms",
            self.planning_time.as_secs_f64() * 1_000.0
        );
        let _ = writeln!(
            out,
            "Execution Time: {:.3} ms",
            self.execution_time.as_secs_f64() * 1_000.0
        );
        let _ = writeln!(out, "Rows: {}", self.total_rows);
        let _ = write!(out, "Memory: peak {} bytes", self.memory_peak);
        out
    }
}

/// Indentation matching the planner's text format.
fn node_prefix(depth: usize) -> String {
    if depth == 0 {
        String::new()
    } else {
        format!("{}->  ", " ".repeat(2 + 6 * (depth - 1)))
    }
}

impl fmt::Display for AnalyzedPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// Collects metrics while a plan is compiled and executed.
#[derive(Debug, Default)]
pub(crate) struct MetricsCollector {
    entries: RefCell<Vec<Rc<RefCell<NodeMetrics>>>>,
    stack: RefCell<Vec<usize>>,
}

impl MetricsCollector {
    /// Creates an empty collector.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a node, pushing it on the traversal stack.
    pub fn begin(&self, node: &str) -> Rc<RefCell<NodeMetrics>> {
        let depth = self.stack.borrow().len();
        let metrics = Rc::new(RefCell::new(NodeMetrics {
            node: node.to_owned(),
            depth,
            ..NodeMetrics::default()
        }));
        let index = self.entries.borrow().len();
        self.entries.borrow_mut().push(Rc::clone(&metrics));
        self.stack.borrow_mut().push(index);
        metrics
    }

    /// Finishes the node on top of the stack.
    pub fn end(&self) {
        self.stack.borrow_mut().pop();
    }

    /// Returns the metrics of the node being compiled, if any.
    pub fn current(&self) -> Option<Rc<RefCell<NodeMetrics>>> {
        let index = *self.stack.borrow().last()?;
        self.entries.borrow().get(index).cloned()
    }

    /// Returns a snapshot of every collected node.
    pub fn snapshot(&self) -> Vec<NodeMetrics> {
        self.entries
            .borrow()
            .iter()
            .map(|entry| entry.borrow().clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{AnalyzedPlan, MetricsCollector};
    use std::time::Duration;

    #[test]
    fn collector_keeps_preorder_and_depth() {
        let collector = MetricsCollector::new();
        let root = collector.begin("Root");
        {
            let _child = collector.begin("Child");
            collector.end();
        }
        collector.end();
        root.borrow_mut().rows = 3;
        let snapshot = collector.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].node, "Root");
        assert_eq!(snapshot[0].depth, 0);
        assert_eq!(snapshot[1].node, "Child");
        assert_eq!(snapshot[1].depth, 1);
        assert!(collector.current().is_none());
    }

    #[test]
    fn analyzed_plan_renders_summary() {
        let collector = MetricsCollector::new();
        {
            let node = collector.begin("Seq Scan");
            node.borrow_mut().rows = 5;
            collector.end();
        }
        let analyzed = AnalyzedPlan::new(
            collector.snapshot(),
            Duration::from_millis(1),
            Duration::from_millis(2),
        );
        let text = analyzed.render();
        assert!(text.contains("Seq Scan"));
        assert!(text.contains("(cost="));
        assert!(text.contains("(actual time="));
        assert!(text.contains("loops=1"));
        assert!(text.contains("Planning Time: 1.000 ms"));
        assert!(text.contains("Execution Time: 2.000 ms"));
        assert!(text.contains("Rows: 5"));
        assert_eq!(analyzed.total_rows, 5);
    }
}
