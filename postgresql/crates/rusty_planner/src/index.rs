//! Index metadata and pathkeys used by the planner.
//!
//! `rusty_catalog::IndexEntry` carries the indexed attribute numbers
//! (`indkey`), raw expression texts (`indexprs`) and the partial-index
//! predicate (`indpred`). [`IndexDescriptor::from_entry`] copies that metadata;
//! expression texts are resolved by the planner against the indexed relation.
//!
//! Catalog statistics for indexes are not modeled, so [`IndexDescriptor`] also
//! accepts explicit `pages`/`tuples`/`correlation` values (see
//! [`IndexDescriptor::with_statistics`]). When they are absent the planner
//! falls back to documented heap-derived estimates.
//!
//! A [`PathKey`] describes an ordering a path can produce. The planner uses it
//! to skip an explicit `Sort` when an index already returns rows in the
//! required order.

use rusty_catalog::{Catalog, IndexEntry, Oid};

use crate::query::{Expr, SortGroupClause, Var};
use crate::types::OID_UNKNOWN;

/// One column of an index: either a relation attribute or an expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexColumn {
    /// Attribute number in the indexed relation, or `0` for an expression.
    pub attnum: i16,
    /// Column name, or a generated display name for an expression.
    pub name: String,
    /// Column type OID; `unknown` for an unresolved expression.
    pub type_oid: u32,
    /// Raw SQL text of an expression column.
    pub expression: Option<String>,
}

impl IndexColumn {
    /// Returns `true` when this index column is an expression.
    #[must_use]
    pub fn is_expression(&self) -> bool {
        self.expression.is_some()
    }
}

/// A usable index definition.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexDescriptor {
    /// Index relation OID.
    pub oid: Oid,
    /// Index name.
    pub name: String,
    /// Indexed relation OID.
    pub relation_oid: Oid,
    /// Index access method OID (`pg_class.relam`).
    pub access_method: Oid,
    /// Indexed columns, in index order.
    pub columns: Vec<IndexColumn>,
    /// Whether the index is unique.
    pub unique: bool,
    /// Whether the index backs a primary key.
    pub primary: bool,
    /// Raw partial-index predicate, when the index is partial.
    pub predicate: Option<String>,
    /// Physical correlation between index order and heap order, in
    /// `[-1, 1]`; `1` means perfectly correlated.
    pub correlation: f64,
    /// Index page count when known (`pg_class.relpages` of the index).
    pub pages: Option<f64>,
    /// Index tuple count when known (`pg_class.reltuples` of the index).
    pub tuples: Option<f64>,
    /// Fraction of heap pages marked all-visible in the visibility map, in
    /// `[0, 1]`. Index-only scans still fetch heap tuples from the remaining
    /// pages to check visibility.
    pub all_visible_fraction: f64,
}

impl IndexDescriptor {
    /// Builds a descriptor from a catalog [`IndexEntry`].
    ///
    /// Returns `None` when the indexed relation or a referenced attribute is
    /// missing. Expression columns keep their raw SQL text with attribute
    /// number `0`; the planner resolves them at plan time.
    #[must_use]
    pub fn from_entry(catalog: &Catalog, entry: &IndexEntry) -> Option<Self> {
        let relation = catalog.relation_by_oid(entry.relation).ok()?;
        let mut columns = Vec::with_capacity(entry.columns.len());
        let mut expression_index = 0;
        for attnum in &entry.columns {
            if *attnum == 0 {
                let text = entry.expressions.get(expression_index)?.clone();
                expression_index += 1;
                columns.push(IndexColumn {
                    attnum: 0,
                    name: format!("expr{}", columns.len() + 1),
                    type_oid: OID_UNKNOWN,
                    expression: Some(text),
                });
                continue;
            }
            let attribute = relation.attribute_by_number(*attnum).ok()?;
            if attribute.dropped {
                return None;
            }
            columns.push(IndexColumn {
                attnum: *attnum,
                name: attribute.name.clone(),
                type_oid: attribute.type_oid.value(),
                expression: None,
            });
        }
        if columns.is_empty() {
            return None;
        }
        Some(Self {
            oid: entry.oid,
            name: entry.name.clone(),
            relation_oid: entry.relation,
            access_method: entry.access_method,
            columns,
            unique: entry.unique,
            primary: entry.primary,
            predicate: entry.predicate.clone(),
            correlation: 0.0,
            pages: None,
            tuples: None,
            // Without a visibility map the planner assumes most pages are
            // visible, matching PostgreSQL's fresh-table assumption.
            all_visible_fraction: 0.9,
        })
    }

    /// Returns `true` when the index uses the BRIN access method.
    #[must_use]
    pub fn is_brin(&self) -> bool {
        self.access_method == rusty_catalog::BRIN_AM
    }

    /// Returns `true` when the index uses the GIN access method.
    #[must_use]
    pub fn is_gin(&self) -> bool {
        self.access_method == rusty_catalog::GIN_AM
    }

    /// Returns `true` when the index can produce ordered output.
    #[must_use]
    pub fn supports_ordering(&self) -> bool {
        !self.is_brin() && !self.is_gin()
    }

    /// Returns `true` when the index can answer a query without heap fetches.
    #[must_use]
    pub fn supports_index_only(&self) -> bool {
        !self.is_brin() && !self.is_gin()
    }

    /// Sets the index/heap correlation.
    #[must_use]
    pub fn with_correlation(mut self, correlation: f64) -> Self {
        self.correlation = correlation.clamp(-1.0, 1.0);
        self
    }

    /// Sets the fraction of heap pages that are all-visible.
    #[must_use]
    pub fn with_all_visible_fraction(mut self, fraction: f64) -> Self {
        self.all_visible_fraction = fraction.clamp(0.0, 1.0);
        self
    }

    /// Sets the index's own page and tuple counts.
    #[must_use]
    pub fn with_statistics(mut self, pages: f64, tuples: f64) -> Self {
        self.pages = Some(pages.max(1.0));
        self.tuples = Some(tuples.max(0.0));
        self
    }

    /// Returns the index page count.
    ///
    /// Uses the explicit value when set; otherwise falls back to 10% of the
    /// heap's pages, with at least one page.
    #[must_use]
    pub fn page_estimate(&self, heap_pages: f64) -> f64 {
        self.pages.unwrap_or((heap_pages * 0.1).max(1.0))
    }

    /// Returns the index tuple count.
    ///
    /// Uses the explicit value when set; otherwise assumes one index entry per
    /// heap tuple.
    #[must_use]
    pub fn tuple_estimate(&self, heap_tuples: f64) -> f64 {
        self.tuples.unwrap_or(heap_tuples)
    }

    /// Returns the position of `attnum` in the index, if it is indexed as a
    /// plain column.
    #[must_use]
    pub fn column_position(&self, attnum: i16) -> Option<usize> {
        self.columns
            .iter()
            .position(|column| column.attnum == attnum && !column.is_expression())
    }
}

/// A collection of index descriptors addressable by relation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IndexRegistry {
    indexes: Vec<IndexDescriptor>,
}

impl IndexRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a registry from every index in the catalog.
    #[must_use]
    pub fn from_catalog(catalog: &Catalog) -> Self {
        let mut registry = Self::new();
        for relation in catalog.relations() {
            for entry in catalog.indexes_on(relation.oid) {
                if let Some(descriptor) = IndexDescriptor::from_entry(catalog, entry) {
                    registry.add(descriptor);
                }
            }
        }
        registry
    }

    /// Adds one index descriptor.
    pub fn add(&mut self, index: IndexDescriptor) {
        self.indexes.push(index);
    }

    /// Iterates over the indexes of one relation.
    pub fn for_relation(&self, relation: Oid) -> impl Iterator<Item = &IndexDescriptor> {
        self.indexes
            .iter()
            .filter(move |index| index.relation_oid == relation)
    }

    /// Returns the number of registered indexes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.indexes.len()
    }

    /// Returns `true` when no index is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.indexes.is_empty()
    }
}

/// One ordering a path can produce.
#[derive(Debug, Clone, PartialEq)]
pub struct PathKey {
    /// The ordered expression.
    pub expr: Expr,
    /// `true` for ascending order.
    pub ascending: bool,
    /// `true` when NULLs come first.
    pub nulls_first: bool,
}

impl PathKey {
    /// Builds a pathkey from a resolved sort/group clause.
    #[must_use]
    pub fn from_sort_clause(clause: &SortGroupClause) -> Self {
        Self {
            expr: clause.expr.clone(),
            ascending: clause.ascending,
            nulls_first: clause.nulls_first,
        }
    }

    /// Builds an ascending, NULLS LAST pathkey for a column.
    #[must_use]
    pub fn ascending(expr: Expr) -> Self {
        Self {
            expr,
            ascending: true,
            nulls_first: false,
        }
    }

    /// Returns `true` when this pathkey satisfies `required`.
    #[must_use]
    pub fn satisfies(&self, required: &SortGroupClause) -> bool {
        self.expr == required.expr
            && self.ascending == required.ascending
            && self.nulls_first == required.nulls_first
    }
}

/// Returns `true` when `available` starts with every key in `required`.
///
/// An empty `required` list is always satisfied.
#[must_use]
pub fn pathkeys_satisfy(available: &[PathKey], required: &[SortGroupClause]) -> bool {
    required.len() <= available.len()
        && required
            .iter()
            .zip(available)
            .all(|(required, available)| available.satisfies(required))
}

/// Returns `true` when `available` starts with every key in `required`.
#[must_use]
pub fn pathkeys_match(available: &[PathKey], required: &[PathKey]) -> bool {
    required.len() <= available.len()
        && required.iter().zip(available).all(|(required, available)| {
            available.expr == required.expr
                && available.ascending == required.ascending
                && available.nulls_first == required.nulls_first
        })
}

/// Builds ascending pathkeys for the columns of an index starting at
/// `start`, as produced by an index scan on one range-table entry.
///
/// Expression columns produce the pathkey of their resolved expression;
/// callers pass the already resolved expression list.
#[must_use]
pub fn index_pathkeys(columns: &[(Expr, String)], rte_index: usize, start: usize) -> Vec<PathKey> {
    columns
        .iter()
        .skip(start)
        .map(|(expr, _)| match expr {
            Expr::Var(var) => PathKey::ascending(Expr::Var(Var {
                varno: rte_index,
                varattno: var.varattno,
                relation: var.relation.clone(),
                name: var.name.clone(),
                var_type: var.var_type,
                varlevelsup: 0,
            })),
            other => PathKey::ascending(other.clone()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{IndexColumn, IndexDescriptor, IndexRegistry, PathKey, pathkeys_satisfy};
    use crate::query::{Expr, SortGroupClause, Var};
    use rusty_catalog::Oid;

    fn var(attnum: i16) -> Expr {
        Expr::Var(Var {
            varno: 1,
            varattno: attnum,
            relation: "t".to_owned(),
            name: format!("c{attnum}"),
            var_type: 23,
            varlevelsup: 0,
        })
    }

    fn index() -> IndexDescriptor {
        IndexDescriptor {
            oid: Oid::new(16_384),
            name: "t_idx".to_owned(),
            relation_oid: Oid::new(16_000),
            access_method: rusty_catalog::BTREE_AM,
            columns: vec![
                IndexColumn {
                    attnum: 1,
                    name: "c1".to_owned(),
                    type_oid: 23,
                    expression: None,
                },
                IndexColumn {
                    attnum: 2,
                    name: "c2".to_owned(),
                    type_oid: 23,
                    expression: None,
                },
            ],
            unique: false,
            primary: false,
            predicate: None,
            correlation: 0.0,
            pages: None,
            tuples: None,
            all_visible_fraction: 0.9,
        }
    }

    #[test]
    fn registry_filters_by_relation() {
        let mut registry = IndexRegistry::new();
        registry.add(index());
        assert_eq!(registry.for_relation(Oid::new(16_000)).count(), 1);
        assert_eq!(registry.for_relation(Oid::new(1)).count(), 0);
        assert_eq!(registry.len(), 1);
        assert!(!registry.is_empty());
    }

    #[test]
    fn pathkeys_cover_the_required_prefix() {
        let available = vec![PathKey::ascending(var(1)), PathKey::ascending(var(2))];
        let required = vec![SortGroupClause {
            expr: var(1),
            ascending: true,
            nulls_first: false,
        }];
        assert!(pathkeys_satisfy(&available, &required));
        let wrong_direction = vec![SortGroupClause {
            expr: var(1),
            ascending: false,
            nulls_first: true,
        }];
        assert!(!pathkeys_satisfy(&available, &wrong_direction));
        assert!(pathkeys_satisfy(&available, &[]));
    }

    #[test]
    fn correlation_and_statistics_are_clamped() {
        let index = index().with_correlation(5.0).with_statistics(8.0, 400.0);
        assert_eq!(index.correlation, 1.0);
        assert_eq!(index.page_estimate(100.0), 8.0);
        assert_eq!(index.tuple_estimate(1000.0), 400.0);
        assert_eq!(index.column_position(2), Some(1));
        assert_eq!(index.column_position(3), None);
    }

    #[test]
    fn statistics_fall_back_to_heap_estimates() {
        let index = index();
        assert_eq!(index.page_estimate(100.0), 10.0);
        assert_eq!(index.tuple_estimate(1000.0), 1000.0);
    }
}
