//! Index entries, the in-memory form of `pg_index` rows.

use crate::error::CatalogError;
use crate::name::Ident;
use crate::oid::Oid;

/// An index definition (`pg_index`, plus the index's own `pg_class` identity).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    /// Index relation OID (`pg_index.indexrelid`).
    pub oid: Oid,
    /// Index name, stored in normalized form.
    pub name: String,
    /// Namespace OID of the index.
    pub namespace: Oid,
    /// Indexed relation OID (`pg_index.indrelid`).
    pub relation: Oid,
    /// Index access method OID (`pg_class.relam`, see `pg_am`).
    pub access_method: Oid,
    /// Whether the index enforces uniqueness (`indisunique`).
    pub unique: bool,
    /// Whether the index backs a primary key (`indisprimary`).
    pub primary: bool,
    /// Indexed attribute numbers (`indkey`); `0` marks an expression.
    pub columns: Vec<i16>,
    /// Expression texts for expression index columns (`indexprs`), as raw SQL.
    pub expressions: Vec<String>,
    /// Partial-index predicate (`indpred`) as raw SQL, if any.
    pub predicate: Option<String>,
    /// Whether the index is clustered on (`indisclustered`).
    pub clustered: bool,
    /// Whether the index is valid and usable (`indisvalid`).
    pub valid: bool,
}

impl IndexEntry {
    /// Creates a non-unique, non-primary index.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if the name is empty or contains
    /// a NUL byte.
    pub fn new(
        oid: Oid,
        name: impl AsRef<str>,
        namespace: Oid,
        relation: Oid,
        access_method: Oid,
    ) -> Result<Self, CatalogError> {
        Ok(Self {
            oid,
            name: Ident::stored(name.as_ref())?.into_string(),
            namespace,
            relation,
            access_method,
            unique: false,
            primary: false,
            columns: Vec::new(),
            expressions: Vec::new(),
            predicate: None,
            clustered: false,
            valid: true,
        })
    }

    /// Marks the index as unique.
    pub fn with_unique(mut self, unique: bool) -> Self {
        self.unique = unique;
        self
    }

    /// Marks the index as a primary-key index.
    pub fn with_primary(mut self, primary: bool) -> Self {
        self.primary = primary;
        self
    }

    /// Sets the indexed attribute numbers.
    pub fn with_columns(mut self, columns: Vec<i16>) -> Self {
        self.columns = columns;
        self
    }

    /// Adds an expression index column.
    pub fn with_expression(mut self, expression: impl Into<String>) -> Self {
        self.expressions.push(expression.into());
        self
    }

    /// Sets the partial-index predicate.
    pub fn with_predicate(mut self, predicate: impl Into<String>) -> Self {
        self.predicate = Some(predicate.into());
        self
    }

    /// Sets the clustered flag.
    pub fn with_clustered(mut self, clustered: bool) -> Self {
        self.clustered = clustered;
        self
    }

    /// Sets the valid flag.
    pub fn with_valid(mut self, valid: bool) -> Self {
        self.valid = valid;
        self
    }
}
