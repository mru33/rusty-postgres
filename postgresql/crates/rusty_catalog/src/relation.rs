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

/// The partitioning strategy of a partitioned relation
/// (`pg_partitioned_table.partstrat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PartitionStrategy {
    /// Range partitioning (`r`).
    Range,
    /// List partitioning (`l`).
    List,
    /// Hash partitioning (`h`).
    Hash,
}

impl PartitionStrategy {
    /// Returns the one-byte `pg_partitioned_table.partstrat` code.
    pub const fn code(self) -> char {
        match self {
            Self::Range => 'r',
            Self::List => 'l',
            Self::Hash => 'h',
        }
    }

    /// Parses a `pg_partitioned_table.partstrat` code.
    pub const fn from_code(code: char) -> Option<Self> {
        match code {
            'r' => Some(Self::Range),
            'l' => Some(Self::List),
            'h' => Some(Self::Hash),
            _ => None,
        }
    }

    /// Returns the SQL keyword of the strategy.
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::Range => "RANGE",
            Self::List => "LIST",
            Self::Hash => "HASH",
        }
    }
}

/// One key column of a partitioned relation.
///
/// A key is either a plain column (`attnum`, no expression) or an expression
/// over one or more columns, kept as raw SQL text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionKeyColumn {
    /// Attribute number of the key column, or `0` for an expression.
    pub attnum: i16,
    /// Raw SQL text of an expression key, or `None` for a column key.
    pub expression: Option<String>,
}

impl PartitionKeyColumn {
    /// Creates a key on a stored column.
    pub const fn column(attnum: i16) -> Self {
        Self {
            attnum,
            expression: None,
        }
    }

    /// Creates a key on an expression.
    pub fn expression(expression: impl Into<String>) -> Self {
        Self {
            attnum: 0,
            expression: Some(expression.into()),
        }
    }
}

/// The partition key of a partitioned relation (`pg_partitioned_table`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionKey {
    /// The partitioning strategy.
    pub strategy: PartitionStrategy,
    /// Key columns or expressions, in order.
    pub columns: Vec<PartitionKeyColumn>,
}

impl PartitionKey {
    /// Creates a partition key.
    pub fn new(strategy: PartitionStrategy, columns: Vec<PartitionKeyColumn>) -> Self {
        Self { strategy, columns }
    }
}

/// One value of a partition bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartitionBoundValue {
    /// `MINVALUE`.
    MinValue,
    /// `MAXVALUE`.
    MaxValue,
    /// `NULL`.
    Null,
    /// A literal, stored as its unquoted input text.
    Value(String),
}

impl PartitionBoundValue {
    /// Renders the value the way `pg_get_partkeydef`/`psql` display it.
    ///
    /// `quote` selects SQL literal quoting, used for string-like key types.
    pub fn render(&self, quote: bool) -> String {
        match self {
            Self::MinValue => "MINVALUE".to_owned(),
            Self::MaxValue => "MAXVALUE".to_owned(),
            Self::Null => "NULL".to_owned(),
            Self::Value(text) if quote => {
                format!("'{}'", text.replace('\'', "''"))
            }
            Self::Value(text) => text.clone(),
        }
    }
}

/// The bound of one partition (`pg_class.relpartbound`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartitionBound {
    /// `FOR VALUES FROM (...) TO (...)`.
    Range {
        /// Lower bound values, one per key column.
        from: Vec<PartitionBoundValue>,
        /// Upper bound values, one per key column.
        to: Vec<PartitionBoundValue>,
    },
    /// `FOR VALUES IN (...)`; each entry is one row of key values.
    List {
        /// The accepted key rows.
        values: Vec<Vec<PartitionBoundValue>>,
    },
    /// `FOR VALUES WITH (MODULUS m, REMAINDER r)`.
    Hash {
        /// Number of hash buckets.
        modulus: u32,
        /// Bucket this partition owns.
        remainder: u32,
    },
    /// `DEFAULT`.
    Default,
}

impl PartitionBoundValue {
    /// Renders the value with SQL quoting inferred from its text.
    ///
    /// Numbers and booleans are printed bare; everything else is quoted as a
    /// string literal, which is the common case for display purposes.
    pub fn render_display(&self) -> String {
        match self {
            Self::Value(text)
                if text.parse::<f64>().is_err() && text != "true" && text != "false" =>
            {
                self.render(true)
            }
            _ => self.render(false),
        }
    }
}

impl PartitionBound {
    /// Renders the bound for display, quoting values heuristically.
    pub fn render_display(&self) -> String {
        match self {
            Self::Range { from, to } => {
                let values = |values: &[PartitionBoundValue]| {
                    values
                        .iter()
                        .map(PartitionBoundValue::render_display)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                format!("FOR VALUES FROM ({}) TO ({})", values(from), values(to))
            }
            Self::List { values: rows } => {
                let rendered = rows
                    .iter()
                    .map(|row| {
                        if row.len() == 1 {
                            row[0].render_display()
                        } else {
                            format!(
                                "({})",
                                row.iter()
                                    .map(PartitionBoundValue::render_display)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("FOR VALUES IN ({rendered})")
            }
            Self::Hash { modulus, remainder } => {
                format!("FOR VALUES WITH (MODULUS {modulus}, REMAINDER {remainder})")
            }
            Self::Default => "DEFAULT".to_owned(),
        }
    }

    /// Renders the bound as the SQL text PostgreSQL keeps in
    /// `pg_class.relpartbound`.
    ///
    /// `quote` selects SQL literal quoting for string-like key types.
    pub fn render(&self, quote: bool) -> String {
        fn values(values: &[PartitionBoundValue], quote: bool) -> String {
            values
                .iter()
                .map(|value| value.render(quote))
                .collect::<Vec<_>>()
                .join(", ")
        }
        match self {
            Self::Range { from, to } => {
                format!(
                    "FOR VALUES FROM ({}) TO ({})",
                    values(from, quote),
                    values(to, quote)
                )
            }
            Self::List { values: rows } => {
                let rendered = rows
                    .iter()
                    .map(|row| {
                        if row.len() == 1 {
                            row[0].render(quote)
                        } else {
                            format!("({})", values(row, quote))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("FOR VALUES IN ({rendered})")
            }
            Self::Hash { modulus, remainder } => {
                format!("FOR VALUES WITH (MODULUS {modulus}, REMAINDER {remainder})")
            }
            Self::Default => "DEFAULT".to_owned(),
        }
    }
}

/// A relation: table, index, sequence, view, or a system catalog.
///
/// Mirrors the parts of a `pg_class` row that the in-memory catalog needs,
/// plus its `pg_attribute` columns.
#[derive(Clone, Debug, PartialEq)]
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
    /// Parent relations (`pg_inherits.inhparent`), in sequence order.
    ///
    /// A partition has exactly one parent; a table created with `INHERITS`
    /// may have several.
    pub parents: Vec<Oid>,
    /// Partition bound (`pg_class.relpartbound`); `Some` marks a partition
    /// (`relispartition`).
    pub partition_bound: Option<PartitionBound>,
    /// Partition key (`pg_partitioned_table`); `Some` marks a partitioned
    /// relation.
    pub partition_key: Option<PartitionKey>,
    /// Whether row-level security is enabled (`pg_class.relrowsecurity`).
    pub row_security: bool,
    /// Whether row-level security also applies to the owner
    /// (`pg_class.relforcerowsecurity`).
    pub force_row_security: bool,
    /// Estimated number of pages (`pg_class.relpages`).
    pub relpages: i32,
    /// Estimated number of live rows (`pg_class.reltuples`).
    pub reltuples: f32,
    /// Estimated number of all-visible pages (`pg_class.relallvisible`).
    pub relallvisible: i32,
    /// Estimated number of all-frozen pages (`pg_class.relallfrozen`).
    pub relallfrozen: i32,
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
            parents: Vec::new(),
            partition_bound: None,
            partition_key: None,
            row_security: false,
            force_row_security: false,
            relpages: 0,
            reltuples: -1.0,
            relallvisible: 0,
            relallfrozen: 0,
        })
    }

    /// Returns `true` when this relation is a partition
    /// (`pg_class.relispartition`).
    pub fn is_partition(&self) -> bool {
        self.partition_bound.is_some()
    }

    /// Returns `true` when this relation is partitioned
    /// (`pg_class.relkind = 'p'`).
    pub fn is_partitioned(&self) -> bool {
        self.relkind == RelKind::PartitionedTable
    }

    /// Returns `true` when this relation can have inheritance children.
    pub fn can_have_children(&self) -> bool {
        matches!(self.relkind, RelKind::Table | RelKind::PartitionedTable)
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
