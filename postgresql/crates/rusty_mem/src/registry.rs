//! A process-wide registry of live memory contexts.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use crate::{ContextKind, MemoryContext};

/// Mutable statistics published by one context.
#[derive(Debug)]
struct SharedStats {
    total: usize,
    peak: usize,
    blocks: usize,
    limit: Option<usize>,
    children: Vec<Weak<ContextShared>>,
}

/// The part of a context that can be observed without holding the context.
///
/// A context is not itself shareable across threads, but this handle is. The
/// registry stores weak references to it so dropped contexts disappear from
/// snapshots.
#[derive(Debug)]
pub(crate) struct ContextShared {
    name: String,
    kind: ContextKind,
    stats: Mutex<SharedStats>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ContextShared {
    pub(crate) fn new(name: String, kind: ContextKind) -> Self {
        Self {
            name,
            kind,
            stats: Mutex::new(SharedStats {
                total: 0,
                peak: 0,
                blocks: 0,
                limit: None,
                children: Vec::new(),
            }),
        }
    }

    pub(crate) fn set_limit(&self, limit: Option<usize>) {
        lock(&self.stats).limit = limit;
    }

    pub(crate) fn update(&self, total: usize, peak: usize, blocks: usize) {
        let mut stats = lock(&self.stats);
        stats.total = total;
        stats.peak = peak;
        stats.blocks = blocks;
    }

    pub(crate) fn add_child(&self, child: &Arc<Self>) {
        lock(&self.stats).children.push(Arc::downgrade(child));
    }
}

/// Statistics for one context and its subtree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextStats {
    /// Context name.
    pub name: String,
    /// Context lifetime style.
    pub kind: ContextKind,
    /// Bytes live in this context alone.
    pub total: usize,
    /// High-water mark of bytes live in this context.
    pub peak: usize,
    /// Configured byte limit, if any.
    pub limit: Option<usize>,
    /// Backing storage blocks owned by this context.
    pub blocks: usize,
    /// Statistics for child contexts.
    pub children: Vec<ContextStats>,
}

impl ContextStats {
    /// Renders this subtree in PostgreSQL's `MemoryContextStats` style.
    #[must_use]
    pub fn render(&self) -> String {
        let mut output = String::new();
        self.render_into(&mut output, 0);
        output
    }

    fn render_into(&self, output: &mut String, depth: usize) {
        let indent = "  ".repeat(depth);
        let _ = write!(
            output,
            "{indent}MemoryContextStats({}): {} total in {} blocks; {} used; peak {}",
            self.name, self.total, self.blocks, self.total, self.peak
        );
        match self.limit {
            Some(limit) => {
                let _ = writeln!(output, "; limit {limit}");
            }
            None => output.push('\n'),
        }
        for child in &self.children {
            child.render_into(output, depth + 1);
        }
    }
}

fn collect_totals(stats: &ContextStats, total: &mut usize, blocks: &mut usize) {
    *total = (*total).saturating_add(stats.total);
    *blocks = (*blocks).saturating_add(stats.blocks);
    for child in &stats.children {
        collect_totals(child, total, blocks);
    }
}

/// A registry of live memory context trees.
///
/// The registry holds weak references, so a context is removed automatically
/// when it is dropped. [`global`](Self::global) provides the process-wide
/// instance; [`new`](Self::new) creates an isolated one for tests or tools.
#[derive(Debug, Default)]
pub struct MemoryRegistry {
    contexts: Mutex<Vec<Weak<ContextShared>>>,
}

impl MemoryRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            contexts: Mutex::new(Vec::new()),
        }
    }

    /// Returns the process-wide registry.
    #[must_use]
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<MemoryRegistry> = OnceLock::new();
        GLOBAL.get_or_init(MemoryRegistry::new)
    }

    /// Registers a context tree.
    ///
    /// The registry keeps only a weak reference, so it does not extend the
    /// context's lifetime.
    pub fn register(&self, context: &Arc<MemoryContext>) {
        lock(&self.contexts).push(Arc::downgrade(&context.shared));
    }

    pub(crate) fn register_shared_handle(&self, shared: &Arc<ContextShared>) {
        lock(&self.contexts).push(Arc::downgrade(shared));
    }

    /// Returns a snapshot of every live registered context tree.
    ///
    /// Entries whose contexts have been dropped are pruned.
    #[must_use]
    pub fn snapshot(&self) -> Vec<ContextStats> {
        let mut contexts = lock(&self.contexts);
        contexts.retain(|weak| weak.strong_count() > 0);
        contexts
            .iter()
            .filter_map(Weak::upgrade)
            .map(|shared| build_stats(&shared))
            .collect()
    }

    /// Renders every registered context tree in `MemoryContextStats` style.
    #[must_use]
    pub fn render(&self) -> String {
        let snapshot = self.snapshot();
        let mut output = String::new();
        let mut total = 0;
        let mut blocks = 0;
        for stats in &snapshot {
            output.push_str(&stats.render());
            collect_totals(stats, &mut total, &mut blocks);
        }
        let _ = writeln!(output, "Grand total: {total} bytes in {blocks} blocks");
        output
    }
}

fn build_stats(shared: &Arc<ContextShared>) -> ContextStats {
    let (total, peak, blocks, limit, children) = {
        let stats = lock(&shared.stats);
        (
            stats.total,
            stats.peak,
            stats.blocks,
            stats.limit,
            stats.children.clone(),
        )
    };
    ContextStats {
        name: shared.name.clone(),
        kind: shared.kind,
        total,
        peak,
        limit,
        blocks,
        children: children
            .iter()
            .filter_map(Weak::upgrade)
            .map(|child| build_stats(&child))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arc_with_non_send_sync)]

    use super::{ContextStats, MemoryRegistry};
    use crate::{ContextKind, MemoryContext};
    use std::sync::Arc;

    #[test]
    fn registry_snapshot_reports_context_tree() {
        let registry = MemoryRegistry::new();
        let mut root = MemoryContext::with_kind("root", ContextKind::Session);
        root.alloc(8).unwrap();
        let child = root.create_child("child", ContextKind::Query);
        root.child_mut(child).unwrap().alloc(4).unwrap();
        let root = Arc::new(root);

        registry.register(&root);
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].name, "root");
        assert_eq!(snapshot[0].kind, ContextKind::Session);
        assert_eq!(snapshot[0].total, 8);
        assert_eq!(snapshot[0].children.len(), 1);
        assert_eq!(snapshot[0].children[0].name, "child");
        assert_eq!(snapshot[0].children[0].total, 4);
    }

    #[test]
    fn context_drop_unregisters() {
        let registry = MemoryRegistry::new();
        let context = Arc::new(MemoryContext::new("temporary"));
        registry.register(&context);
        assert_eq!(registry.snapshot().len(), 1);
        drop(context);
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn global_registry_is_process_wide() {
        let first = MemoryRegistry::global();
        let second = MemoryRegistry::global();
        assert!(std::ptr::eq(first, second));

        let context = Arc::new(MemoryContext::new("global-registry-test"));
        first.register(&context);
        assert!(
            first
                .snapshot()
                .iter()
                .any(|stats| stats.name == "global-registry-test")
        );
        drop(context);
        assert!(
            !first
                .snapshot()
                .iter()
                .any(|stats| stats.name == "global-registry-test")
        );
    }

    #[test]
    fn dump_rendering_matches_golden_output() {
        let stats = ContextStats {
            name: "root".to_string(),
            kind: ContextKind::Session,
            total: 4096,
            peak: 4096,
            limit: Some(8192),
            blocks: 8,
            children: vec![ContextStats {
                name: "child".to_string(),
                kind: ContextKind::Query,
                total: 1024,
                peak: 1024,
                limit: None,
                blocks: 2,
                children: Vec::new(),
            }],
        };
        let expected = concat!(
            "MemoryContextStats(root): 4096 total in 8 blocks; 4096 used; peak 4096; limit 8192\n",
            "  MemoryContextStats(child): 1024 total in 2 blocks; 1024 used; peak 1024\n",
        );
        assert_eq!(stats.render(), expected);
    }

    #[test]
    fn registry_render_includes_grand_total() {
        let registry = MemoryRegistry::new();
        assert_eq!(registry.render(), "Grand total: 0 bytes in 0 blocks\n");

        let context = Arc::new(MemoryContext::new("render"));
        registry.register(&context);
        let rendered = registry.render();
        assert!(rendered.contains("MemoryContextStats(render):"));
        assert!(rendered.ends_with("Grand total: 0 bytes in 0 blocks\n"));
    }
}
