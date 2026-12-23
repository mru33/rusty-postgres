//! Relations and their attributes, the in-memory form of `pg_class` and
//! `pg_attribute` rows.

use std::fmt;

use crate::acl::Acl;
use crate::error::CatalogError;
use crate::name::Ident;
use crate::oid::Oid;

/// What a relation is (`pg_class.relkind`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RelKind {
    /// An ordinary table (`r`).
    #[default]
    Table,
    /// An index (`i`).
    Index,
    /// A sequence (`S`).
    Sequence,
    /// A TOAST table (`t`).
    ToastTable,
    /// A view (`v`).
    View,
    /// A materialized view (`m`).
    MaterializedView,
    /// A composite type (`c`).
    CompositeType,
    /// A foreign table (`f`).
    ForeignTable,
    /// A partitioned table (`p`).
    PartitionedTable,
    /// A partitioned index (`I`).
    PartitionedIndex,
}

impl RelKind {
    /// Returns the one-byte `pg_class.relkind` code.
    pub const fn code(self) -> char {
        match self {
            Self::Table => 'r',
            Self::Index => 'i',
            Self::Sequence => 'S',
            Self::ToastTable => 't',
            Self::View => 'v',
            Self::MaterializedView => 'm',
            Self::CompositeType => 'c',
            Self::ForeignTable => 'f',
            Self::PartitionedTable => 'p',
            Self::PartitionedIndex => 'I',
        }
    }

    /// Parses a `pg_class.relkind` code, returning `None` for unknown codes.
    pub const fn from_code(code: char) -> Option<Self> {
        match code {
            'r' => Some(Self::Table),
            'i' => Some(Self::Index),
            'S' => Some(Self::Sequence),
            't' => Some(Self::ToastTable),
            'v' => Some(Self::View),
            'm' => Some(Self::MaterializedView),
            'c' => Some(Self::CompositeType),
            'f' => Some(Self::ForeignTable),
            'p' => Some(Self::PartitionedTable),
            'I' => Some(Self::PartitionedIndex),
            _ => None,
        }
    }

    /// Returns `true` if relations of this kind can own physical storage.
    pub const fn has_storage(self) -> bool {
        matches!(
            self,
            Self::Table | Self::MaterializedView | Self::Sequence | Self::ToastTable
        )
    }
}

/// Whether a relation survives a crash (`pg_class.relpersistence`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Persistence {
    /// Written through WAL and fsync (`p`).
    #[default]
    Permanent,
    /// Not WAL-logged; truncated on crash (`u`).
    Unlogged,
    /// Session-local, dropped at disconnect (`t`).
    Temporary,
}

impl Persistence {
    /// Returns the one-byte `pg_class.relpersistence` code.
    pub const fn code(self) -> char {
        match self {
            Self::Permanent => 'p',
            Self::Unlogged => 'u',
            Self::Temporary => 't',
        }
    }

    /// Parses a `pg_class.relpersistence` code.
    pub const fn from_code(code: char) -> Option<Self> {
        match code {
            'p' => Some(Self::Permanent),
            'u' => Some(Self::Unlogged),
            't' => Some(Self::Temporary),
            _ => None,
        }
    }
}

/// Storage options for a relation (`pg_class.reloptions` and `relam`).
///
/// This is a small typed subset: the access method name, an optional
/// fillfactor and the tablespace. Validation of the fillfactor range is a DDL
/// concern and is not repeated here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelationOptions {
    /// Name of the table access method, for example `heap` or `columnar`.
    pub access_method: String,
    /// Optional `fillfactor` (`10..=100`).
    pub fillfactor: Option<u8>,
    /// Tablespace OID, or [`Oid::INVALID`] for the database default.
    pub tablespace: Oid,
}

impl RelationOptions {
    /// Returns the defaults used by system catalogs and other heap relations.
    pub fn heap() -> Self {
        Self {
            access_method: "heap".to_owned(),
            fillfactor: None,
            tablespace: Oid::INVALID,
        }
    }

    /// Returns the columnar access method defaults.
    pub fn columnar() -> Self {
        Self {
            access_method: "columnar".to_owned(),
            fillfactor: None,
            tablespace: Oid::INVALID,
        }
    }

    /// Sets the fillfactor.
    pub fn with_fillfactor(mut self, fillfactor: u8) -> Self {
        self.fillfactor = Some(fillfactor);
        self
    }

    /// Sets the tablespace.
    pub fn with_tablespace(mut self, tablespace: Oid) -> Self {
        self.tablespace = tablespace;
        self
    }
}

impl Default for RelationOptions {
    fn default() -> Self {
        Self::heap()
    }
}

/// One column of a relation (`pg_attribute`).
///
/// Dropped columns stay in the list (PostgreSQL keeps their `pg_attribute`
/// row) but are hidden from name lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attribute {
    /// Column name (`attname`), stored in normalized form.
    pub name: String,
    /// Type OID (`atttypid`).
    pub type_oid: Oid,
    /// Type modifier (`atttypmod`), `-1` when there is none.
    pub typmod: i32,
    /// Whether the column is declared `NOT NULL` (`attnotnull`).
    pub not_null: bool,
    /// Default expression as raw SQL text, or `None`.
    ///
    /// This is a projection of the `pg_attrdef` row with the same
    /// `(adrelid, adnum)` key: the expression lives in `pg_attrdef.adbin` and
    /// is copied here when the catalog is loaded or changed. Parsing and
    /// planning happen in the SQL layer; PostgreSQL also stores a parsed
    /// `pg_node_tree` in `pg_attrdef`.
    pub default_expr: Option<String>,
    /// Attribute number (`attnum`): positive for user columns, negative for
    /// system columns.
    pub attnum: i16,
    /// Whether the column was dropped (`attisdropped`).
    pub dropped: bool,
    /// The column ACL (`pg_attribute.attacl`); empty means owner-only.
    pub acl: Acl,
}

impl Attribute {
    /// Creates a non-nullable-by-default (nullable) attribute with no typmod
    /// and no default.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if the name is empty or contains
    /// a NUL byte.
    pub fn new(name: impl AsRef<str>, type_oid: Oid, attnum: i16) -> Result<Self, CatalogError> {
        let name = Ident::stored(name.as_ref())?.into_string();
        Ok(Self {
            name,
            type_oid,
            typmod: -1,
            not_null: false,
            default_expr: None,
            attnum,
            dropped: false,
            acl: Acl::default(),
        })
    }

    /// Sets the type modifier.
    pub fn with_typmod(mut self, typmod: i32) -> Self {
        self.typmod = typmod;
        self
    }

    /// Sets the `NOT NULL` flag.
    pub fn with_not_null(mut self, not_null: bool) -> Self {
        self.not_null = not_null;
        self
    }

    /// Sets the raw default expression.
    pub fn with_default(mut self, expression: impl Into<String>) -> Self {
        self.default_expr = Some(expression.into());
        self
    }

    /// Sets the dropped flag.
    pub fn with_dropped(mut self, dropped: bool) -> Self {
        self.dropped = dropped;
        self
    }

    /// Sets the column ACL.
    pub fn with_acl(mut self, acl: Acl) -> Self {
        self.acl = acl;
        self
    }
}

/// A relation: table, index, sequence, view, or a system catalog.
///
/// Mirrors the parts of a `pg_class` row that the in-memory catalog needs,
/// plus its `pg_attribute` columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relation {
    /// Relation OID (`pg_class.oid`).
    pub oid: Oid,
    /// Relation name (`relname`), stored in normalized form.
    pub name: String,
    /// Namespace OID (`relnamespace`).
    pub namespace: Oid,
    /// What kind of relation this is (`relkind`).
    pub relkind: RelKind,
    /// Owning role OID (`relowner`).
    pub owner: Oid,
    /// Columns in `attnum` order (`pg_attribute` rows).
    pub columns: Vec<Attribute>,
    /// Storage options (`relam`, `reloptions`, `reltablespace`).
    pub options: RelationOptions,
    /// Crash-safety class (`relpersistence`).
    pub persistence: Persistence,
    /// The relation ACL (`pg_class.relacl`); empty means owner-only.
    pub acl: Acl,
    /// Whether row-level security is enabled (`pg_class.relrowsecurity`).
    pub row_security: bool,
    /// Whether row-level security also applies to the owner
    /// (`pg_class.relforcerowsecurity`).
    pub force_row_security: bool,
}

impl Relation {
    /// Creates an empty relation with default (heap, permanent) options.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::InvalidName`] if the name is empty or contains
    /// a NUL byte.
    pub fn new(
        oid: Oid,
        name: impl AsRef<str>,
        namespace: Oid,
        relkind: RelKind,
        owner: Oid,
    ) -> Result<Self, CatalogError> {
        let name = Ident::stored(name.as_ref())?.into_string();
        Ok(Self {
            oid,
            name,
            namespace,
            relkind,
            owner,
            columns: Vec::new(),
            options: RelationOptions::heap(),
            persistence: Persistence::Permanent,
            acl: Acl::default(),
            row_security: false,
            force_row_security: false,
        })
    }

    /// Sets the relation ACL.
    pub fn with_acl(mut self, acl: Acl) -> Self {
        self.acl = acl;
        self
    }

    /// Appends a column.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Duplicate`] if a live column with the same name
    /// or any column with the same attribute number already exists.
    pub fn add_attribute(&mut self, attribute: Attribute) -> Result<(), CatalogError> {
        if self
            .columns
            .iter()
            .any(|column| column.attnum == attribute.attnum)
        {
            return Err(CatalogError::Duplicate(format!(
                "attribute number {} of relation \"{}\"",
                attribute.attnum, self.name
            )));
        }
        if !attribute.dropped
            && self
                .columns
                .iter()
                .any(|column| !column.dropped && column.name == attribute.name)
        {
            return Err(CatalogError::Duplicate(format!(
                "column \"{}\" of relation \"{}\"",
                attribute.name, self.name
            )));
        }
        self.columns.push(attribute);
        Ok(())
    }

    /// Looks up a live column by name, applying identifier folding.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no live column matches and
    /// [`CatalogError::InvalidName`] if `name` is not a valid identifier.
    pub fn attribute(&self, name: &str) -> Result<&Attribute, CatalogError> {
        let ident = Ident::parse(name)?;
        self.columns
            .iter()
            .find(|column| !column.dropped && column.name == ident.as_str())
            .ok_or_else(|| {
                CatalogError::NotFound(format!("column \"{name}\" of relation \"{}\"", self.name))
            })
    }

    /// Looks up a column by attribute number, including dropped columns.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::NotFound`] if no column has that number.
    pub fn attribute_by_number(&self, attnum: i16) -> Result<&Attribute, CatalogError> {
        self.columns
            .iter()
            .find(|column| column.attnum == attnum)
            .ok_or_else(|| {
                CatalogError::NotFound(format!(
                    "attribute number {attnum} of relation \"{}\"",
                    self.name
                ))
            })
    }

    /// Iterates over columns that were not dropped, in stored order.
    pub fn visible_attributes(&self) -> impl Iterator<Item = &Attribute> {
        self.columns.iter().filter(|column| !column.dropped)
    }

    /// Returns `true` if this relation lives in `pg_catalog`.
    pub fn is_system(&self) -> bool {
        self.namespace == crate::oid::PG_CATALOG_NAMESPACE
    }
}

impl fmt::Display for Relation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (OID {})", self.name, self.oid)
    }
}
