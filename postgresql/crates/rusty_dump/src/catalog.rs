//! The in-memory catalog collected from a database.

use crate::archive::{EntryKind, Section};

/// The kind of server the catalog came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ServerFlavor {
    /// Stock PostgreSQL.
    #[default]
    Postgres,
    /// Rusty PostgreSQL.
    Rusty,
}

/// Everything discovered during a dump.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    /// Server the catalog was read from.
    pub flavor: ServerFlavor,
    /// The database being dumped.
    pub database: Database,
    /// Schemas, including `public`.
    pub schemas: Vec<Schema>,
    /// Installed extensions.
    pub extensions: Vec<Extension>,
    /// User-defined enum, domain and composite types.
    pub types: Vec<Type>,
    /// Sequences.
    pub sequences: Vec<Sequence>,
    /// Tables, partitions, foreign tables, views and materialized views.
    pub relations: Vec<Relation>,
    /// Functions and procedures.
    pub functions: Vec<Function>,
    /// Triggers.
    pub triggers: Vec<Trigger>,
    /// Additional objects that are emitted as prepared entries.
    pub extras: Vec<ExtraObject>,
    /// Large objects with their metadata and contents.
    pub large_objects: Vec<LargeObject>,
}

/// A catalog object that is emitted as a prepared archive entry.
///
/// Discovery builds the SQL because most of these objects have no
/// `pg_get_...def` function that returns a complete statement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtraObject {
    /// Entry kind.
    pub kind: EntryKind,
    /// Restore section.
    pub section: Section,
    /// Display name.
    pub name: String,
    /// Qualified table this object belongs to, when any.
    pub table: Option<String>,
    /// SQL that creates the object.
    pub sql: String,
    /// SQL that drops the object.
    pub drop: Option<String>,
    /// SQL that drops the object with `IF EXISTS`.
    pub drop_if_exists: Option<String>,
}

/// Properties of the database being dumped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Database {
    /// Database name.
    pub name: String,
    /// Server encoding, for example `UTF8`.
    pub encoding: String,
    /// Owner role.
    pub owner: String,
    /// ACL items, empty for the default privileges.
    pub acl: Vec<String>,
    /// Comment, if any.
    pub comment: Option<String>,
    /// LC_COLLATE setting.
    pub collate: String,
    /// LC_CTYPE setting.
    pub ctype: String,
}

/// A schema.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schema {
    /// Schema name.
    pub name: String,
    /// Owner role.
    pub owner: String,
    /// ACL items.
    pub acl: Vec<String>,
    /// Comment, if any.
    pub comment: Option<String>,
}

/// An installed extension.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extension {
    /// Extension name.
    pub name: String,
    /// Schema the extension installed into.
    pub schema: String,
    /// Comment, if any.
    pub comment: Option<String>,
}

/// A user-defined type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Type {
    /// Type OID; dumping in OID order respects creation dependencies.
    pub oid: u32,
    /// Schema name.
    pub schema: String,
    /// Type name.
    pub name: String,
    /// Owner role.
    pub owner: String,
    /// ACL items.
    pub acl: Vec<String>,
    /// Comment, if any.
    pub comment: Option<String>,
    /// What kind of type it is.
    pub kind: TypeKind,
}

/// The shape of a [`Type`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeKind {
    /// An enum with its labels in sort order.
    Enum(Vec<String>),
    /// A domain.
    Domain(Domain),
    /// A composite type with its fields.
    Composite(Vec<CompositeField>),
}

impl Default for TypeKind {
    fn default() -> Self {
        Self::Enum(Vec::new())
    }
}

/// A domain type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Domain {
    /// Base type as rendered by `format_type`.
    pub base_type: String,
    /// Whether the domain is `NOT NULL`.
    pub not_null: bool,
    /// Default expression, if any.
    pub default: Option<String>,
    /// Domain check constraints.
    pub constraints: Vec<Constraint>,
}

/// One field of a composite type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompositeField {
    /// Field name.
    pub name: String,
    /// Field type as rendered by `format_type`.
    pub type_name: String,
}

/// A table or domain constraint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Constraint {
    /// Constraint name.
    pub name: String,
    /// Constraint kind.
    pub kind: ConstraintKind,
    /// Definition from `pg_get_constraintdef`, for example `PRIMARY KEY (id)`.
    pub definition: String,
    /// Comment, if any.
    pub comment: Option<String>,
    /// Qualified referenced table for foreign keys.
    pub referenced_table: Option<String>,
}

/// The kind of a [`Constraint`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConstraintKind {
    /// Primary key.
    #[default]
    PrimaryKey,
    /// Unique constraint.
    Unique,
    /// Check constraint.
    Check,
    /// Exclusion constraint.
    Exclusion,
    /// Foreign key.
    ForeignKey,
}

/// A table-like relation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Relation {
    /// Relation OID.
    pub oid: u32,
    /// Schema name.
    pub schema: String,
    /// Relation name.
    pub name: String,
    /// Owner role.
    pub owner: String,
    /// ACL items.
    pub acl: Vec<String>,
    /// Comment, if any.
    pub comment: Option<String>,
    /// Relation kind.
    pub kind: RelationKind,
    /// Columns in attribute order.
    pub columns: Vec<Column>,
    /// Constraints defined directly on this relation.
    pub constraints: Vec<Constraint>,
    /// Indexes not backed by a constraint.
    pub indexes: Vec<Index>,
    /// View definition for views and materialized views.
    pub definition: Option<String>,
    /// Qualified parent table for a partition.
    pub partition_parent: Option<String>,
    /// Partition bound expression for a partition.
    pub partition_bound: Option<String>,
    /// Partition key for a partitioned table.
    pub partition_key: Option<String>,
    /// Foreign server for a foreign table.
    pub foreign_server: Option<String>,
    /// Whether this is an extension configuration table.
    ///
    /// Such tables are created by their extension, but their data is dumped.
    pub extension_config: bool,
    /// Whether row-level security is enabled on this relation.
    pub row_security: bool,
    /// Whether row-level security is forced for the table owner.
    pub force_row_security: bool,
}

impl Relation {
    /// The schema-qualified, quoted name.
    pub fn qualified_name(&self) -> String {
        crate::quote::qualified_name(&self.schema, &self.name)
    }

    /// Whether the relation holds rows that can be copied out.
    ///
    /// Materialized views are excluded: their data is restored by refreshing
    /// them after the base tables, because `COPY FROM` rejects them.
    pub fn has_data(&self) -> bool {
        self.kind == RelationKind::Table
    }

    /// Whether the relation is a table of some kind.
    pub fn is_table(&self) -> bool {
        matches!(
            self.kind,
            RelationKind::Table | RelationKind::PartitionedTable | RelationKind::ForeignTable
        )
    }
}

/// The kind of a [`Relation`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum RelationKind {
    /// An ordinary table, possibly a partition.
    #[default]
    Table,
    /// A partitioned table.
    PartitionedTable,
    /// A foreign table.
    ForeignTable,
    /// A view.
    View,
    /// A materialized view.
    MaterializedView,
}

/// A column.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Column {
    /// Column name.
    pub name: String,
    /// Type as rendered by `format_type`.
    pub type_name: String,
    /// Whether the column is `NOT NULL`.
    pub not_null: bool,
    /// Default expression, if any.
    pub default: Option<String>,
    /// Identity setting.
    pub identity: Identity,
    /// Generation expression for a stored generated column.
    pub generated: Option<String>,
    /// Comment, if any.
    pub comment: Option<String>,
    /// Column ACL items.
    pub acl: Vec<String>,
    /// Serial shorthand detected from an owned sequence.
    pub serial: Option<SerialKind>,
}

impl Column {
    /// Whether data can be written into the column.
    pub fn insertable(&self) -> bool {
        self.generated.is_none()
    }
}

/// Identity column setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Identity {
    /// Not an identity column.
    #[default]
    None,
    /// `GENERATED ALWAYS AS IDENTITY`.
    Always,
    /// `GENERATED BY DEFAULT AS IDENTITY`.
    ByDefault,
}

/// The serial shorthand for a column backed by an owned sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerialKind {
    /// `smallserial`.
    Small,
    /// `serial`.
    Regular,
    /// `bigserial`.
    Big,
}

impl SerialKind {
    /// The SQL shorthand name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Small => "smallserial",
            Self::Regular => "serial",
            Self::Big => "bigserial",
        }
    }
}

/// An index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Index {
    /// Index name.
    pub name: String,
    /// Full `CREATE INDEX` statement from `pg_get_indexdef`.
    pub definition: String,
    /// Comment, if any.
    pub comment: Option<String>,
    /// Owner role.
    pub owner: String,
}

/// A large object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LargeObject {
    /// Large object OID.
    pub oid: u32,
    /// Owner role.
    pub owner: String,
    /// ACL items.
    pub acl: Vec<String>,
    /// Comment, if any.
    pub comment: Option<String>,
    /// Raw contents.
    pub data: Vec<u8>,
}

/// A sequence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sequence {
    /// Sequence OID.
    pub oid: u32,
    /// Schema name.
    pub schema: String,
    /// Sequence name.
    pub name: String,
    /// Owner role.
    pub owner: String,
    /// ACL items.
    pub acl: Vec<String>,
    /// Comment, if any.
    pub comment: Option<String>,
    /// Sequence parameters.
    pub parameters: SequenceParameters,
    /// Whether `parameters` were read from the catalog rather than defaulted.
    pub parameters_known: bool,
    /// Current value, if it could be read.
    pub last_value: Option<i64>,
    /// Whether `last_value` has been returned by `nextval`.
    pub is_called: bool,
    /// Column the sequence is owned by.
    pub owned_by: Option<OwnedBy>,
    /// Whether this sequence backs an identity column.
    ///
    /// Identity sequences are created by their table definition, so only
    /// their current value is dumped.
    pub identity: bool,
}

impl Sequence {
    /// The schema-qualified, quoted name.
    pub fn qualified_name(&self) -> String {
        crate::quote::qualified_name(&self.schema, &self.name)
    }
}

/// Parameters of a sequence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SequenceParameters {
    /// First value.
    pub start: i64,
    /// Increment.
    pub increment: i64,
    /// Minimum value.
    pub min: i64,
    /// Maximum value.
    pub max: i64,
    /// Cache size.
    pub cache: i64,
    /// Whether the sequence cycles.
    pub cycle: bool,
}

/// A sequence's ownership link.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedBy {
    /// Schema of the owning table.
    pub schema: String,
    /// Owning table.
    pub table: String,
    /// Owning column.
    pub column: String,
}

/// A function or procedure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Function {
    /// Function OID.
    pub oid: u32,
    /// Schema name.
    pub schema: String,
    /// Function name.
    pub name: String,
    /// Identity arguments for `ALTER FUNCTION` and `COMMENT ON FUNCTION`.
    pub arguments: String,
    /// Owner role.
    pub owner: String,
    /// ACL items.
    pub acl: Vec<String>,
    /// Comment, if any.
    pub comment: Option<String>,
    /// Full definition from `pg_get_functiondef`.
    pub definition: String,
    /// Whether this is a function or a procedure.
    pub kind: FunctionKind,
}

impl Function {
    /// The quoted schema-qualified name with identity arguments.
    pub fn signature(&self) -> String {
        format!(
            "{}({})",
            crate::quote::qualified_name(&self.schema, &self.name),
            self.arguments
        )
    }
}

/// The kind of a [`Function`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FunctionKind {
    /// A function.
    #[default]
    Function,
    /// A procedure.
    Procedure,
}

/// A trigger.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trigger {
    /// Schema of the table.
    pub schema: String,
    /// Table name.
    pub table: String,
    /// Trigger name.
    pub name: String,
    /// Full `CREATE TRIGGER` statement from `pg_get_triggerdef`.
    pub definition: String,
    /// Comment, if any.
    pub comment: Option<String>,
}

impl Trigger {
    /// The qualified table name.
    pub fn table_name(&self) -> String {
        crate::quote::qualified_name(&self.schema, &self.table)
    }
}
