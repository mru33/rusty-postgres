//! Index metadata and pathkeys used by the planner.
//!
//! `rusty_catalog::IndexEntry` already carries the indexed attribute numbers
//! (`indkey`), so catalog indexes can be turned into [`IndexDescriptor`]s
//! directly with [`IndexDescriptor::from_entry`]. A [`IndexRegistry`] lets
//! callers (and tests) declare `CREATE INDEX`-like metadata that the catalog
//! does not model, such as the physical correlation between index order and
//! heap order.
//!
//! A [`PathKey`] describes an ordering a path can produce. The planner uses it
//! to skip an explicit `Sort` when an index already returns rows in the
//! required order.

use rusty_catalog::{Catalog, IndexEntry, Oid};

use crate::query::{Expr, SortGroupClause, Var};

/// One column of an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexColumn {
    /// Attribute number in the indexed relation.
    pub attnum: i16,
    /// Column name.
    pub name: String,
    /// Column type OID.
    pub type_oid: u32,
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
}

impl IndexDescriptor {
    /// Builds a descriptor from a catalog [`IndexEntry`].
    ///
    /// Returns `None` for expression indexes (an attribute number of `0`), for
    /// entries whose indexed relation or columns are missing, and for dropped
    /// columns: the planner cannot use those.
    #[must_use]
    pub fn from_entry(catalog: &Catalog, entry: &IndexEntry) -> Option<Self> {
        let relation = catalog.relation_by_oid(entry.relation).ok()?;
        let mut columns = Vec::with_capacity(entry.columns.len());
        for attnum in &entry.columns {
            if *attnum == 0 {
                return None;
            }
            let attribute = relation.attribute_by_number(*attnum).ok()?;
            if attribute.dropped {
                return None;
            }
            columns.push(IndexColumn {
                attnum: *attnum,
                name: attribute.name.clone(),
                type_oid: attribute.type_oid.value(),
            });
        }
        if columns.is_empty() {
            return None;
        }
        Some(Self {
            oid: entry.oid,
            name: entry.name.clone(),
            relation_oid: entry.relation,
            columns,
            unique: entry.unique,
            primary: entry.primary,
            predicate: entry.predicate.clone(),
            correlation: 0.0,
        })
    }

    /// Sets the index/heap correlation.
    #[must_use]
    pub fn with_correlation(mut self, correlation: f64) -> Self {
        self.correlation = correlation.clamp(-1.0, 1.0);
        self
    }

    /// Returns the position of `attnum` in the index, if it is indexed.
    #[must_use]
    pub fn column_position(&self, attnum: i16) -> Option<usize> {
        self.columns
            .iter()
            .position(|column| column.attnum == attnum)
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

/// Builds ascending pathkeys for the columns of an index starting at
/// `start`, as produced by an index scan on one range-table entry.
#[must_use]
pub fn index_pathkeys(
    index: &IndexDescriptor,
    rte_index: usize,
    relation: &str,
    start: usize,
) -> Vec<PathKey> {
    index
        .columns
        .iter()
        .skip(start)
        .map(|column| {
            PathKey::ascending(Expr::Var(Var {
                varno: rte_index,
                varattno: column.attnum,
                relation: relation.to_owned(),
                name: column.name.clone(),
                var_type: column.type_oid,
                varlevelsup: 0,
            }))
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
            columns: vec![
                IndexColumn {
                    attnum: 1,
                    name: "c1".to_owned(),
                    type_oid: 23,
                },
                IndexColumn {
                    attnum: 2,
                    name: "c2".to_owned(),
                    type_oid: 23,
                },
            ],
            unique: false,
            primary: false,
            predicate: None,
            correlation: 0.0,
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
    fn correlation_is_clamped() {
        let index = index().with_correlation(5.0);
        assert_eq!(index.correlation, 1.0);
        assert_eq!(index.column_position(2), Some(1));
        assert_eq!(index.column_position(3), None);
    }
}
