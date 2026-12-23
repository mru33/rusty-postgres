//! Constraint entries, the in-memory form of `pg_constraint` rows.

use crate::error::CatalogError;
use crate::name::Ident;
use crate::oid::Oid;

/// The kind of a constraint (`pg_constraint.contype`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConstraintKind {
    /// A `CHECK` constraint (`c`).
    Check,
    /// A `NOT NULL` constraint (`n`).
    NotNull,
    /// A `UNIQUE` constraint (`u`).
    Unique,
    /// A `PRIMARY KEY` constraint (`p`).
    PrimaryKey,
    /// A `FOREIGN KEY` constraint (`f`).
    ForeignKey,
    /// An `EXCLUDE` constraint (`x`).
    Exclusion,
}

impl ConstraintKind {
    /// Returns the one-byte `pg_constraint.contype` code.
    pub const fn code(self) -> char {
        match self {
            Self::Check => 'c',
            Self::NotNull => 'n',
            Self::Unique => 'u',
            Self::PrimaryKey => 'p',
            Self::ForeignKey => 'f',
            Self::Exclusion => 'x',
        }
    }

    /// Returns `true` if the constraint is backed by an index.
    pub const fn has_index(self) -> bool {
        matches!(self, Self::Unique | Self::PrimaryKey | Self::Exclusion)
    }

    /// Parses a `pg_constraint.contype` code.
    pub const fn from_code(code: char) -> Option<Self> {
        match code {
            'c' => Some(Self::Check),
            'n' => Some(Self::NotNull),
            'u' => Some(Self::Unique),
            'p' => Some(Self::PrimaryKey),
            'f' => Some(Self::ForeignKey),
            'x' => Some(Self::Exclusion),
            _ => None,
        }
    }
}

/// A table or domain constraint (`pg_constraint`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstraintEntry {
    /// Constraint OID (`pg_constraint.oid`).
    pub oid: Oid,
    /// Constraint name (`conname`), stored in normalized form.
    pub name: String,
    /// Namespace OID (`connamespace`).
    pub namespace: Oid,
    /// Relation OID the constraint belongs to (`conrelid`), or
    /// [`Oid::INVALID`] for domain constraints.
    pub relation: Oid,
    /// Constraint kind (`contype`).
    pub kind: ConstraintKind,
    /// Constrained attribute numbers (`conkey`).
    pub columns: Vec<i16>,
    /// Raw `CHECK` expression text (`consrc` equivalent), if any.
    pub expression: Option<String>,
    /// Backing index OID (`conindid`) for unique/primary/exclusion constraints.
    pub index_oid: Oid,
    /// Referenced relation OID (`confrelid`) for foreign keys.
    pub referenced_relation: Oid,
}

impl ConstraintEntry {
    /// Creates a constraint with no columns, expression or backing index.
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
        kind: ConstraintKind,
    ) -> Result<Self, CatalogError> {
        Ok(Self {
            oid,
            name: Ident::stored(name.as_ref())?.into_string(),
            namespace,
            relation,
            kind,
            columns: Vec::new(),
            expression: None,
            index_oid: Oid::INVALID,
            referenced_relation: Oid::INVALID,
        })
    }

    /// Sets the constrained attribute numbers.
    pub fn with_columns(mut self, columns: Vec<i16>) -> Self {
        self.columns = columns;
        self
    }

    /// Sets the raw check expression.
    pub fn with_expression(mut self, expression: impl Into<String>) -> Self {
        self.expression = Some(expression.into());
        self
    }

    /// Sets the backing index OID.
    pub fn with_index(mut self, index_oid: Oid) -> Self {
        self.index_oid = index_oid;
        self
    }

    /// Sets the referenced relation OID for a foreign key.
    pub fn with_referenced_relation(mut self, relation: Oid) -> Self {
        self.referenced_relation = relation;
        self
    }
}
