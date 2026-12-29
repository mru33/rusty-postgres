//! Durable metadata for DDL objects managed by the server engine.
//!
//! The catalog heaps hold the `pg_*` rows that clients can query, and
//! `relations.catalog` holds relation and index metadata. Objects whose
//! definition does not fit those tables (views, sequences, enum labels,
//! domain constraints, languages, triggers and policies) are also written to
//! `global/ddl.catalog`, a checksummed binary file reloaded at startup.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use rusty_catalog::{
    AuthMemberEntry, BOOTSTRAP_SUPERUSER, ColumnStatistics, ForeignKeyAction, FunctionEntry,
    FunctionKind, RelationStatistics, RoleEntry, Volatility,
};
use rusty_funcs::{
    TextSearchCatalog, TextSearchConfiguration, TextSearchDictionary, TextSearchParser,
    TextSearchTemplate,
};
use rusty_sql::ast::TriggerFireMode;

use crate::error::{DbError, sqlstate};

/// File name of the engine DDL metadata under `global/`.
pub(crate) const DDL_FILE: &str = "ddl.catalog";
/// Magic that starts the DDL metadata file.
const DDL_MAGIC: &[u8; 8] = b"RUSTYDDL";
/// Version of the DDL metadata layout.
const DDL_VERSION: u32 = 15;
/// Oldest DDL metadata layout that can still be read.
const DDL_MIN_VERSION: u32 = 3;

/// The kind of a user-defined type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UserTypeKind {
    /// An ordinary base type.
    Base,
    /// An enum type (`CREATE TYPE ... AS ENUM`).
    Enum,
    /// A composite type (`CREATE TYPE ... AS (...)`).
    Composite,
    /// A domain (`CREATE DOMAIN`).
    Domain,
}

impl UserTypeKind {
    const fn code(self) -> u8 {
        match self {
            Self::Base => 0,
            Self::Enum => 1,
            Self::Composite => 2,
            Self::Domain => 3,
        }
    }

    fn from_code(code: u8) -> Result<Self, DbError> {
        match code {
            0 => Ok(Self::Base),
            1 => Ok(Self::Enum),
            2 => Ok(Self::Composite),
            3 => Ok(Self::Domain),
            other => Err(corrupt(&format!("unknown type kind {other}"))),
        }
    }
}

/// One attribute of a composite type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TypeAttribute {
    /// Attribute name.
    pub name: String,
    /// Attribute type OID.
    pub type_oid: u32,
    /// Whether the attribute is `NOT NULL`.
    pub not_null: bool,
}

/// One `CHECK` constraint of a domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DomainCheck {
    /// Constraint name.
    pub name: String,
    /// Raw SQL expression over `VALUE`.
    pub expr: String,
}

/// Metadata of a user-defined type or domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TypeMeta {
    /// Type OID.
    pub oid: u32,
    /// Type name.
    pub name: String,
    /// Namespace OID.
    pub namespace: u32,
    /// Owning role OID.
    pub owner: u32,
    /// Kind of type.
    pub kind: UserTypeKind,
    /// `pg_type.typlen`.
    pub typlen: i16,
    /// `pg_type.typbyval`.
    pub typbyval: bool,
    /// `pg_type.typcategory`.
    pub category: char,
    /// Array type OID.
    pub array_oid: u32,
    /// Element type OID for array types.
    pub element_oid: u32,
    /// Base type OID for domains.
    pub base_type: u32,
    /// Whether a domain forbids NULL.
    pub not_null: bool,
    /// Domain default expression.
    pub default_expr: Option<String>,
    /// Enum labels in sort order.
    pub labels: Vec<String>,
    /// Composite type attributes.
    pub attributes: Vec<TypeAttribute>,
    /// Domain check constraints.
    pub checks: Vec<DomainCheck>,
    /// Backing row type relation OID for composite types, or `0`.
    pub relation_oid: u32,
}

/// Metadata of a function or procedure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FunctionMeta {
    /// Catalog entry.
    pub entry: FunctionEntry,
    /// Language name.
    pub language: String,
    /// Function body.
    pub body: Option<String>,
    /// Names of the input arguments.
    pub arg_names: Vec<String>,
    /// Argument modes (`i`, `o`, `b`, `v`).
    pub arg_modes: Vec<String>,
    /// Whether the routine is a procedure.
    pub is_procedure: bool,
    /// Whether the function returns a set of rows.
    pub returns_set: bool,
    /// Output columns of `RETURNS TABLE (...)`, as `(name, type OID)`.
    pub returns_table: Vec<(String, u32)>,
    /// Deparsed default expressions aligned with input arguments.
    pub arg_defaults: Vec<Option<String>>,
    /// Whether the function runs with its owner's privileges (`SECURITY DEFINER`).
    pub security_definer: bool,
}

/// Metadata of a view or materialized view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViewMeta {
    /// View relation OID.
    pub oid: u32,
    /// Defining query text.
    pub query: String,
    /// Whether this is a materialized view.
    pub materialized: bool,
    /// Whether a materialized view has been populated.
    pub populated: bool,
    /// Relations the view definition depends on.
    pub dependencies: Vec<u32>,
    /// `WITH CHECK OPTION` setting: `Some("LOCAL")`, `Some("CASCADED")` or `None`.
    pub check_option: Option<String>,
}

/// State of a sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SequenceMeta {
    /// Sequence relation OID.
    pub oid: u32,
    /// Sequence data type OID.
    pub data_type: u32,
    /// Increment step.
    pub increment: i64,
    /// Minimum value.
    pub min_value: i64,
    /// Maximum value.
    pub max_value: i64,
    /// Start value.
    pub start: i64,
    /// Cache size.
    pub cache: i64,
    /// Whether the sequence wraps around.
    pub cycle: bool,
    /// Last returned value.
    pub last_value: i64,
    /// Whether `last_value` has been returned by `nextval`.
    pub is_called: bool,
    /// Column that owns the sequence, if any.
    pub owned_by: Option<(u32, i16)>,
}

impl SequenceMeta {
    /// The default values of a new `bigint` sequence.
    pub(crate) fn new(oid: u32) -> Self {
        Self {
            oid,
            data_type: rusty_types::oid::OID_INT8,
            increment: 1,
            min_value: 1,
            max_value: i64::MAX,
            start: 1,
            cache: 1,
            cycle: false,
            last_value: 1,
            is_called: false,
            owned_by: None,
        }
    }
}

/// Metadata of a namespace created through DDL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NamespaceMeta {
    /// Namespace OID.
    pub oid: u32,
    /// Namespace name.
    pub name: String,
    /// Owning role OID.
    pub owner: u32,
}

/// Metadata of a database created through DDL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DatabaseMeta {
    /// Database OID.
    pub oid: u32,
    /// Database name.
    pub name: String,
    /// Owning role OID.
    pub owner: u32,
    /// Encoding code.
    pub encoding: u32,
    /// Whether connections are allowed.
    pub allow_connections: bool,
    /// Whether the database is a template.
    pub is_template: bool,
    /// LC_COLLATE value.
    pub collate: String,
    /// LC_CTYPE value.
    pub ctype: String,
    /// Connection limit.
    pub connection_limit: i32,
    /// Per-database parameter defaults set with `ALTER DATABASE ... SET`.
    pub settings: BTreeMap<String, String>,
}

/// Metadata of a role created through DDL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoleMeta {
    /// Catalog entry.
    pub entry: RoleEntry,
    /// Optional password validity.
    pub valid_until: Option<String>,
    /// Per-role parameter defaults set with `ALTER ROLE ... SET`.
    pub settings: BTreeMap<String, String>,
}

/// Metadata of a tablespace created through DDL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TablespaceMeta {
    /// Tablespace OID.
    pub oid: u32,
    /// Tablespace name.
    pub name: String,
    /// Owning role OID.
    pub owner: u32,
    /// Filesystem location.
    pub location: Option<String>,
    /// Raw tablespace options.
    pub options: Vec<String>,
}

/// Metadata of a trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TriggerMeta {
    /// Trigger OID.
    pub oid: u32,
    /// Trigger name.
    pub name: String,
    /// Relation the trigger is attached to.
    pub relation: u32,
    /// Trigger function OID.
    pub function_oid: u32,
    /// `BEFORE`, `AFTER` or `INSTEAD OF`.
    pub timing: String,
    /// Event list text.
    pub events: String,
    /// Whether the trigger is `FOR EACH ROW`.
    pub for_each_row: bool,
    /// Optional `WHEN` condition.
    pub when: Option<String>,
    /// String arguments passed to the trigger function.
    pub args: Vec<String>,
    /// How the trigger fires under `session_replication_role`
    /// (`pg_trigger.tgenabled`).
    pub fire_mode: TriggerFireMode,
}

/// Metadata of a row-level security policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PolicyMeta {
    /// Policy OID.
    pub oid: u32,
    /// Policy name.
    pub name: String,
    /// Relation the policy applies to.
    pub relation: u32,
    /// Command (`ALL`, `SELECT`, `INSERT`, `UPDATE`, `DELETE`).
    pub command: String,
    /// Whether the policy is permissive.
    pub permissive: bool,
    /// Roles the policy applies to.
    pub roles: Vec<String>,
    /// `USING` expression.
    pub qual: Option<String>,
    /// `WITH CHECK` expression.
    pub with_check: Option<String>,
}

/// Metadata of a language created through DDL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LanguageMeta {
    /// Language OID.
    pub oid: u32,
    /// Language name.
    pub name: String,
    /// Whether the language is trusted.
    pub trusted: bool,
    /// Call handler OID.
    pub handler: u32,
    /// Inline handler OID.
    pub inline: u32,
    /// Validator OID.
    pub validator: u32,
}

/// Metadata of an installed extension (`pg_extension` row).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtensionMeta {
    /// Extension OID.
    pub oid: u32,
    /// Extension name.
    pub name: String,
    /// Owning role OID.
    pub owner: u32,
    /// Namespace OID the extension belongs to.
    pub namespace: u32,
    /// Whether the extension can be relocated.
    pub relocatable: bool,
    /// Installed version string.
    pub version: String,
    /// Extension configuration tables and their dump conditions, as
    /// `(table OID, WHERE condition)` pairs recorded by
    /// `pg_extension_config_dump()`.
    pub config: Vec<(u32, String)>,
}

/// Metadata of a table `CHECK` constraint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TableCheckMeta {
    /// Constraint OID.
    pub oid: u32,
    /// Constraint name.
    pub name: String,
    /// Namespace OID.
    pub namespace: u32,
    /// Relation the constraint belongs to.
    pub relation: u32,
    /// Constrained attribute numbers.
    pub columns: Vec<i16>,
    /// Raw SQL check expression.
    pub expression: String,
}

/// Metadata of a table `FOREIGN KEY` constraint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TableForeignKeyMeta {
    /// Constraint OID.
    pub oid: u32,
    /// Constraint name.
    pub name: String,
    /// Namespace OID.
    pub namespace: u32,
    /// Referencing (child) relation OID.
    pub relation: u32,
    /// Referencing attribute numbers.
    pub columns: Vec<i16>,
    /// Referenced (parent) relation OID.
    pub referenced_relation: u32,
    /// Referenced attribute numbers.
    pub referenced_columns: Vec<i16>,
    /// Action taken when referenced rows are deleted.
    pub on_delete: ForeignKeyAction,
    /// Action taken when referenced keys are updated.
    pub on_update: ForeignKeyAction,
}

/// Metadata of an event trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EventTriggerMeta {
    /// Event trigger OID.
    pub oid: u32,
    /// Event trigger name.
    pub name: String,
    /// Event name (`ddl_command_start`, `ddl_command_end`, `sql_drop` or
    /// `table_rewrite`).
    pub event: String,
    /// `WHEN TAG IN (...)` command tags, empty for all commands.
    pub when_tags: Vec<String>,
    /// OID of the function to execute.
    pub function_oid: u32,
    /// Owning role OID.
    pub owner: u32,
    /// Whether the event trigger is enabled.
    pub enabled: bool,
}

/// The kind of object an `ALTER DEFAULT PRIVILEGES` entry applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DefaultPrivilegeKind {
    /// `ON TABLES` (tables, views and materialized views).
    Tables,
    /// `ON SEQUENCES`.
    Sequences,
    /// `ON FUNCTIONS` (functions, procedures and aggregates).
    Functions,
}

impl DefaultPrivilegeKind {
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Tables => 0,
            Self::Sequences => 1,
            Self::Functions => 2,
        }
    }

    fn from_code(code: u8) -> Result<Self, DbError> {
        match code {
            0 => Ok(Self::Tables),
            1 => Ok(Self::Sequences),
            2 => Ok(Self::Functions),
            other => Err(corrupt(&format!("unknown default privilege kind {other}"))),
        }
    }
}

/// One stored `ALTER DEFAULT PRIVILEGES` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DefaultPrivilegeMeta {
    /// Role whose newly created objects are affected.
    pub for_role: u32,
    /// Schema OID, or zero for all schemas.
    pub schema: u32,
    /// The kind of object the entry applies to.
    pub object_type: DefaultPrivilegeKind,
    /// Whether this is a `REVOKE`.
    pub revoke: bool,
    /// Whether `GRANT OPTION FOR` or `WITH GRANT OPTION` was written.
    pub grant_option: bool,
    /// Role receiving or losing the privilege, or zero for `PUBLIC`.
    pub grantee: u32,
    /// Rendered ACL privilege letters.
    pub privileges: String,
}

/// All engine-managed DDL metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DdlState {
    /// Namespaces created through DDL.
    pub namespaces: BTreeMap<u32, NamespaceMeta>,
    /// User-defined types and domains.
    pub types: BTreeMap<u32, TypeMeta>,
    /// User-defined functions and procedures.
    pub functions: BTreeMap<u32, FunctionMeta>,
    /// Views and materialized views.
    pub views: BTreeMap<u32, ViewMeta>,
    /// Sequences.
    pub sequences: BTreeMap<u32, SequenceMeta>,
    /// Databases created through DDL.
    pub databases: BTreeMap<u32, DatabaseMeta>,
    /// Roles created through DDL.
    pub roles: BTreeMap<u32, RoleMeta>,
    /// Role memberships granted through DDL.
    pub auth_members: BTreeMap<u32, AuthMemberEntry>,
    /// Tablespaces created through DDL.
    pub tablespaces: BTreeMap<u32, TablespaceMeta>,
    /// Triggers.
    pub triggers: BTreeMap<u32, TriggerMeta>,
    /// Row-level security policies.
    pub policies: BTreeMap<u32, PolicyMeta>,
    /// Languages created through DDL.
    pub languages: BTreeMap<u32, LanguageMeta>,
    /// Table `CHECK` constraints.
    pub table_checks: BTreeMap<u32, TableCheckMeta>,
    /// Table `FOREIGN KEY` constraints.
    pub foreign_keys: BTreeMap<u32, TableForeignKeyMeta>,
    /// Event triggers.
    pub event_triggers: BTreeMap<u32, EventTriggerMeta>,
    /// Replica identity per relation OID (`DEFAULT`, `FULL`, `NOTHING` or
    /// `USING INDEX <index OID>`).
    pub replica_identity: BTreeMap<u32, String>,
    /// Declared user type per `(relation OID, attnum)`.
    pub declared_types: BTreeMap<(u32, i16), u32>,
    /// Column default text per `(relation OID, attnum)`.
    pub defaults: BTreeMap<(u32, i16), String>,
    /// Stored generated column expression text per `(relation OID, attnum)`.
    pub generated_columns: BTreeMap<(u32, i16), String>,
    /// Virtual generated column expression text per `(relation OID, attnum)`.
    pub virtual_generated_columns: BTreeMap<(u32, i16), String>,
    /// Identity columns per `(relation OID, attnum)`, mapped to whether the
    /// column is `GENERATED ALWAYS AS IDENTITY` (otherwise `BY DEFAULT`).
    pub identity_columns: BTreeMap<(u32, i16), bool>,
    /// Rendered relation ACL (`aclitem[]` text) per relation OID.
    pub acls: BTreeMap<u32, String>,
    /// Rendered column ACL per `(relation OID, attnum)`.
    pub column_acls: BTreeMap<(u32, i16), String>,
    /// Rendered namespace ACL (`aclitem[]` text) per namespace OID.
    pub namespace_acls: BTreeMap<u32, String>,
    /// Rendered function ACL (`aclitem[]` text) per function OID.
    pub function_acls: BTreeMap<u32, String>,
    /// Rendered database ACL (`aclitem[]` text) per database OID.
    pub database_acls: BTreeMap<u32, String>,
    /// Default privileges set by `ALTER DEFAULT PRIVILEGES`, in application
    /// order.
    pub default_privileges: Vec<DefaultPrivilegeMeta>,
    /// Object comments keyed by `(classoid, objoid, objsubid)`.
    pub comments: BTreeMap<(u32, u32, i32), String>,
    /// Planner statistics collected by `ANALYZE` per relation OID.
    pub relation_statistics: BTreeMap<u32, RelationStatistics>,
    /// Installed extensions keyed by OID.
    pub extensions: BTreeMap<u32, ExtensionMeta>,
    /// Whether the default extension set has been installed once, so that
    /// dropping `plpgsql` is preserved across restarts.
    pub extensions_initialized: bool,
    /// User-created text search parsers, templates, dictionaries and
    /// configurations.
    pub text_search: TextSearchCatalog,
}

impl DdlState {
    /// Returns whether a column is a generated column (stored or virtual).
    pub(crate) fn is_generated_column(&self, relation: u32, attnum: i16) -> bool {
        let key = (relation, attnum);
        self.generated_columns.contains_key(&key)
            || self.virtual_generated_columns.contains_key(&key)
    }

    /// Returns whether a column is a virtual generated column.
    pub(crate) fn is_virtual_generated_column(&self, relation: u32, attnum: i16) -> bool {
        self.virtual_generated_columns
            .contains_key(&(relation, attnum))
    }
}

fn corrupt(reason: &str) -> DbError {
    DbError::new(
        sqlstate::INTERNAL_ERROR,
        format!("corrupt DDL metadata: {reason}"),
    )
}

fn put_u8(buffer: &mut Vec<u8>, value: u8) {
    buffer.push(value);
}

fn put_bool(buffer: &mut Vec<u8>, value: bool) {
    buffer.push(u8::from(value));
}

fn put_u32(buffer: &mut Vec<u8>, value: u32) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(buffer: &mut Vec<u8>, value: u64) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_i16(buffer: &mut Vec<u8>, value: i16) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_i32(buffer: &mut Vec<u8>, value: i32) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_i64(buffer: &mut Vec<u8>, value: i64) {
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_str(buffer: &mut Vec<u8>, value: &str) {
    put_u32(buffer, value.len() as u32);
    buffer.extend_from_slice(value.as_bytes());
}

fn put_opt_str(buffer: &mut Vec<u8>, value: Option<&str>) {
    match value {
        Some(text) => {
            put_u8(buffer, 1);
            put_str(buffer, text);
        }
        None => put_u8(buffer, 0),
    }
}

fn put_str_vec(buffer: &mut Vec<u8>, values: &[String]) {
    put_u32(buffer, values.len() as u32);
    for value in values {
        put_str(buffer, value);
    }
}

fn put_str_map(buffer: &mut Vec<u8>, values: &BTreeMap<String, String>) {
    put_u32(buffer, values.len() as u32);
    for (key, value) in values {
        put_str(buffer, key);
        put_str(buffer, value);
    }
}

fn put_u32_vec(buffer: &mut Vec<u8>, values: &[u32]) {
    put_u32(buffer, values.len() as u32);
    for value in values {
        put_u32(buffer, *value);
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], DbError> {
        if self.bytes.len().saturating_sub(self.position) < len {
            return Err(corrupt("file is truncated"));
        }
        let start = self.position;
        self.position += len;
        Ok(&self.bytes[start..self.position])
    }

    fn u8(&mut self) -> Result<u8, DbError> {
        Ok(self.take(1)?[0])
    }

    fn bool(&mut self) -> Result<bool, DbError> {
        Ok(self.u8()? != 0)
    }

    fn u32(&mut self) -> Result<u32, DbError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| corrupt("truncated u32"))?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, DbError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| corrupt("truncated u64"))?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn i16(&mut self) -> Result<i16, DbError> {
        let bytes: [u8; 2] = self
            .take(2)?
            .try_into()
            .map_err(|_| corrupt("truncated i16"))?;
        Ok(i16::from_le_bytes(bytes))
    }

    fn i32(&mut self) -> Result<i32, DbError> {
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| corrupt("truncated i32"))?;
        Ok(i32::from_le_bytes(bytes))
    }

    fn i64(&mut self) -> Result<i64, DbError> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| corrupt("truncated i64"))?;
        Ok(i64::from_le_bytes(bytes))
    }

    fn string(&mut self) -> Result<String, DbError> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| corrupt("string is not valid UTF-8"))
    }

    fn opt_string(&mut self) -> Result<Option<String>, DbError> {
        if self.bool()? {
            Ok(Some(self.string()?))
        } else {
            Ok(None)
        }
    }

    fn str_vec(&mut self) -> Result<Vec<String>, DbError> {
        let count = self.u32()? as usize;
        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            values.push(self.string()?);
        }
        Ok(values)
    }

    fn str_map(&mut self) -> Result<BTreeMap<String, String>, DbError> {
        let count = self.u32()? as usize;
        let mut values = BTreeMap::new();
        for _ in 0..count {
            let key = self.string()?;
            let value = self.string()?;
            values.insert(key, value);
        }
        Ok(values)
    }

    fn u32_vec(&mut self) -> Result<Vec<u32>, DbError> {
        let count = self.u32()? as usize;
        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            values.push(self.u32()?);
        }
        Ok(values)
    }
}

/// Reads the DDL metadata file, returning an empty state when absent.
///
/// # Errors
///
/// Returns a [`DbError`] when the file exists but is truncated, has a bad
/// checksum, or contains an unknown record.
pub(crate) fn read_ddl_state(path: &Path) -> Result<DdlState, DbError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DdlState::default());
        }
        Err(error) => {
            return Err(DbError::new(
                sqlstate::INTERNAL_ERROR,
                format!("i/o error on {}: {error}", path.display()),
            ));
        }
    };
    if bytes.len() < DDL_MAGIC.len() + 4 + 4 {
        return Err(corrupt("file is truncated"));
    }
    let (body, checksum) = bytes.split_at(bytes.len() - 4);
    let stored = u32::from_le_bytes(checksum.try_into().unwrap_or([0; 4]));
    if rusty_storage::crc32c(body) != stored {
        return Err(corrupt("checksum mismatch"));
    }
    if &body[..DDL_MAGIC.len()] != DDL_MAGIC {
        return Err(corrupt("magic does not match"));
    }
    let version = u32::from_le_bytes(
        body[DDL_MAGIC.len()..DDL_MAGIC.len() + 4]
            .try_into()
            .unwrap_or([0; 4]),
    );
    if !(DDL_MIN_VERSION..=DDL_VERSION).contains(&version) {
        return Err(corrupt(&format!("unsupported version {version}")));
    }
    let mut reader = Reader::new(&body[DDL_MAGIC.len() + 4..]);
    let mut state = DdlState::default();
    while reader.position < reader.bytes.len() {
        match reader.u8()? {
            b'N' => {
                let oid = reader.u32()?;
                state.namespaces.insert(
                    oid,
                    NamespaceMeta {
                        oid,
                        name: reader.string()?,
                        owner: reader.u32()?,
                    },
                );
            }
            b'T' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let namespace = reader.u32()?;
                let owner = reader.u32()?;
                let kind = UserTypeKind::from_code(reader.u8()?)?;
                let typlen = reader.i16()?;
                let typbyval = reader.bool()?;
                let category = char::from_u32(u32::from(reader.u8()?)).unwrap_or('U');
                let array_oid = reader.u32()?;
                let element_oid = reader.u32()?;
                let base_type = reader.u32()?;
                let not_null = reader.bool()?;
                let default_expr = reader.opt_string()?;
                let labels = reader.str_vec()?;
                let attribute_count = reader.u32()? as usize;
                let mut attributes = Vec::with_capacity(attribute_count);
                for _ in 0..attribute_count {
                    attributes.push(TypeAttribute {
                        name: reader.string()?,
                        type_oid: reader.u32()?,
                        not_null: reader.bool()?,
                    });
                }
                let check_count = reader.u32()? as usize;
                let mut checks = Vec::with_capacity(check_count);
                for _ in 0..check_count {
                    checks.push(DomainCheck {
                        name: reader.string()?,
                        expr: reader.string()?,
                    });
                }
                let relation_oid = reader.u32()?;
                state.types.insert(
                    oid,
                    TypeMeta {
                        oid,
                        name,
                        namespace,
                        owner,
                        kind,
                        typlen,
                        typbyval,
                        category,
                        array_oid,
                        element_oid,
                        base_type,
                        not_null,
                        default_expr,
                        labels,
                        attributes,
                        checks,
                        relation_oid,
                    },
                );
            }
            b'F' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let namespace = reader.u32()?;
                let owner = reader.u32()?;
                let return_type = reader.u32()?;
                let arg_types = reader
                    .u32_vec()?
                    .into_iter()
                    .map(rusty_catalog::Oid::new)
                    .collect();
                let source = reader.string()?;
                let kind = match reader.u8()? {
                    0 => FunctionKind::Normal,
                    1 => FunctionKind::Aggregate,
                    2 => FunctionKind::Window,
                    3 => FunctionKind::Procedure,
                    other => return Err(corrupt(&format!("unknown function kind {other}"))),
                };
                let volatility = match reader.u8()? {
                    0 => Volatility::Immutable,
                    1 => Volatility::Stable,
                    2 => Volatility::Volatile,
                    other => return Err(corrupt(&format!("unknown volatility {other}"))),
                };
                let strict = reader.bool()?;
                let language = reader.string()?;
                let body = reader.opt_string()?;
                let arg_names = reader.str_vec()?;
                let arg_modes = reader.str_vec()?;
                let is_procedure = reader.bool()?;
                let returns_set = reader.bool()?;
                let table_count = reader.u32()? as usize;
                let mut returns_table = Vec::with_capacity(table_count);
                for _ in 0..table_count {
                    returns_table.push((reader.string()?, reader.u32()?));
                }
                let arg_defaults = if version >= 4 {
                    let default_count = reader.u32()? as usize;
                    let mut defaults = Vec::with_capacity(default_count);
                    for _ in 0..default_count {
                        defaults.push(reader.opt_string()?);
                    }
                    defaults
                } else {
                    Vec::new()
                };
                let security_definer = if version >= 12 {
                    reader.bool()?
                } else {
                    false
                };
                let mut entry = FunctionEntry::new(
                    rusty_catalog::Oid::new(oid),
                    &name,
                    rusty_catalog::Oid::new(namespace),
                    rusty_catalog::Oid::new(owner),
                    arg_types,
                    rusty_catalog::Oid::new(return_type),
                    source,
                )
                .map_err(catalog_error)?;
                entry.kind = kind;
                entry.volatility = volatility;
                entry.strict = strict;
                state.functions.insert(
                    oid,
                    FunctionMeta {
                        entry,
                        language,
                        body,
                        arg_names,
                        arg_modes,
                        is_procedure,
                        returns_set,
                        returns_table,
                        arg_defaults,
                        security_definer,
                    },
                );
            }
            b'V' => {
                let oid = reader.u32()?;
                let query = reader.string()?;
                let materialized = reader.bool()?;
                let populated = reader.bool()?;
                let dependencies = reader.u32_vec()?;
                let check_option = if version >= 7 {
                    reader.opt_string()?
                } else {
                    None
                };
                state.views.insert(
                    oid,
                    ViewMeta {
                        oid,
                        query,
                        materialized,
                        populated,
                        dependencies,
                        check_option,
                    },
                );
            }
            b'S' => {
                let oid = reader.u32()?;
                let data_type = reader.u32()?;
                let increment = reader.i64()?;
                let min_value = reader.i64()?;
                let max_value = reader.i64()?;
                let start = reader.i64()?;
                let cache = reader.i64()?;
                let cycle = reader.bool()?;
                let last_value = reader.i64()?;
                let is_called = reader.bool()?;
                let owned_by = if reader.bool()? {
                    Some((reader.u32()?, reader.i16()?))
                } else {
                    None
                };
                state.sequences.insert(
                    oid,
                    SequenceMeta {
                        oid,
                        data_type,
                        increment,
                        min_value,
                        max_value,
                        start,
                        cache,
                        cycle,
                        last_value,
                        is_called,
                        owned_by,
                    },
                );
            }
            b'D' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let owner = reader.u32()?;
                let encoding = reader.u32()?;
                let allow_connections = reader.bool()?;
                let is_template = reader.bool()?;
                let collate = reader.string()?;
                let ctype = reader.string()?;
                let connection_limit = reader.i32()?;
                let settings = if version >= 5 {
                    reader.str_map()?
                } else {
                    BTreeMap::new()
                };
                state.databases.insert(
                    oid,
                    DatabaseMeta {
                        oid,
                        name,
                        owner,
                        encoding,
                        allow_connections,
                        is_template,
                        collate,
                        ctype,
                        connection_limit,
                        settings,
                    },
                );
            }
            b'R' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let superuser = reader.bool()?;
                let inherit = reader.bool()?;
                let create_role = reader.bool()?;
                let create_db = reader.bool()?;
                let login = reader.bool()?;
                let replication = reader.bool()?;
                let bypass_rls = reader.bool()?;
                let connection_limit = reader.i32()?;
                let password = reader.opt_string()?;
                let valid_until = reader.opt_string()?;
                let settings = if version >= 5 {
                    reader.str_map()?
                } else {
                    BTreeMap::new()
                };
                let entry = RoleEntry {
                    oid: rusty_catalog::Oid::new(oid),
                    name,
                    superuser,
                    inherit,
                    create_role,
                    create_db,
                    login,
                    replication,
                    bypass_rls,
                    connection_limit,
                    password,
                };
                state.roles.insert(
                    oid,
                    RoleMeta {
                        entry,
                        valid_until,
                        settings,
                    },
                );
            }
            b'm' => {
                let oid = reader.u32()?;
                let role = reader.u32()?;
                let member = reader.u32()?;
                let grantor = reader.u32()?;
                let admin_option = reader.bool()?;
                let inherit_option = reader.bool()?;
                let set_option = reader.bool()?;
                state.auth_members.insert(
                    oid,
                    AuthMemberEntry {
                        oid: rusty_catalog::Oid::new(oid),
                        role: rusty_catalog::Oid::new(role),
                        member: rusty_catalog::Oid::new(member),
                        grantor: rusty_catalog::Oid::new(grantor),
                        admin_option,
                        inherit_option,
                        set_option,
                    },
                );
            }
            b'B' => {
                let oid = reader.u32()?;
                state.tablespaces.insert(
                    oid,
                    TablespaceMeta {
                        oid,
                        name: reader.string()?,
                        owner: reader.u32()?,
                        location: reader.opt_string()?,
                        options: reader.str_vec()?,
                    },
                );
            }
            b'G' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let relation = reader.u32()?;
                let function_oid = reader.u32()?;
                let timing = reader.string()?;
                let events = reader.string()?;
                let for_each_row = reader.bool()?;
                let when = reader.opt_string()?;
                let args = reader.str_vec()?;
                let fire_mode = if version >= 13 {
                    let code = char::from(reader.u8()?);
                    TriggerFireMode::from_code(code).ok_or_else(|| {
                        corrupt(&format!("unknown trigger fire mode {code:?}"))
                    })?
                } else if reader.bool()? {
                    TriggerFireMode::Origin
                } else {
                    TriggerFireMode::Disabled
                };
                state.triggers.insert(
                    oid,
                    TriggerMeta {
                        oid,
                        name,
                        relation,
                        function_oid,
                        timing,
                        events,
                        for_each_row,
                        when,
                        args,
                        fire_mode,
                    },
                );
            }
            b'P' => {
                let oid = reader.u32()?;
                state.policies.insert(
                    oid,
                    PolicyMeta {
                        oid,
                        name: reader.string()?,
                        relation: reader.u32()?,
                        command: reader.string()?,
                        permissive: reader.bool()?,
                        roles: reader.str_vec()?,
                        qual: reader.opt_string()?,
                        with_check: reader.opt_string()?,
                    },
                );
            }
            b'L' => {
                let oid = reader.u32()?;
                state.languages.insert(
                    oid,
                    LanguageMeta {
                        oid,
                        name: reader.string()?,
                        trusted: reader.bool()?,
                        handler: reader.u32()?,
                        inline: reader.u32()?,
                        validator: reader.u32()?,
                    },
                );
            }
            b'X' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let owner = reader.u32()?;
                let namespace = reader.u32()?;
                let relocatable = reader.bool()?;
                let ext_version = reader.string()?;
                let mut config = Vec::new();
                if version >= 15 {
                    let count = reader.u32()? as usize;
                    for _ in 0..count {
                        config.push((reader.u32()?, reader.string()?));
                    }
                }
                state.extensions.insert(
                    oid,
                    ExtensionMeta {
                        oid,
                        name,
                        owner,
                        namespace,
                        relocatable,
                        version: ext_version,
                        config,
                    },
                );
            }
            b'x' => {
                state.extensions_initialized = true;
            }
            b'Y' => {
                let relation = reader.u32()?;
                let attnum = reader.i16()?;
                let type_oid = reader.u32()?;
                state.declared_types.insert((relation, attnum), type_oid);
            }
            b'A' => {
                let relation = reader.u32()?;
                let attnum = reader.i16()?;
                let expr = reader.string()?;
                state.defaults.insert((relation, attnum), expr);
            }
            b'H' => {
                let relation = reader.u32()?;
                let attnum = reader.i16()?;
                let expr = reader.string()?;
                state.generated_columns.insert((relation, attnum), expr);
            }
            b'v' => {
                let relation = reader.u32()?;
                let attnum = reader.i16()?;
                let expr = reader.string()?;
                state.virtual_generated_columns.insert((relation, attnum), expr);
            }
            b'I' => {
                let relation = reader.u32()?;
                let attnum = reader.i16()?;
                let always = reader.bool()?;
                state.identity_columns.insert((relation, attnum), always);
            }
            b'e' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let event = reader.string()?;
                let when_tags = reader.str_vec()?;
                let function_oid = reader.u32()?;
                let owner = if version >= 13 {
                    reader.u32()?
                } else {
                    BOOTSTRAP_SUPERUSER.value()
                };
                let enabled = reader.bool()?;
                state.event_triggers.insert(
                    oid,
                    EventTriggerMeta {
                        oid,
                        name,
                        event,
                        when_tags,
                        function_oid,
                        owner,
                        enabled,
                    },
                );
            }
            b'K' => {
                let oid = reader.u32()?;
                let acl = reader.string()?;
                state.acls.insert(oid, acl);
            }
            b'E' => {
                let relation = reader.u32()?;
                let attnum = reader.i16()?;
                let acl = reader.string()?;
                state.column_acls.insert((relation, attnum), acl);
            }
            b'J' => {
                let oid = reader.u32()?;
                let acl = reader.string()?;
                state.namespace_acls.insert(oid, acl);
            }
            b'u' => {
                let oid = reader.u32()?;
                let acl = reader.string()?;
                state.function_acls.insert(oid, acl);
            }
            b'j' => {
                let oid = reader.u32()?;
                let acl = reader.string()?;
                state.database_acls.insert(oid, acl);
            }
            b'p' => {
                let for_role = reader.u32()?;
                let schema = reader.u32()?;
                let object_type = DefaultPrivilegeKind::from_code(reader.u8()?)?;
                let revoke = reader.bool()?;
                let grant_option = reader.bool()?;
                let grantee = reader.u32()?;
                let privileges = reader.string()?;
                state.default_privileges.push(DefaultPrivilegeMeta {
                    for_role,
                    schema,
                    object_type,
                    revoke,
                    grant_option,
                    grantee,
                    privileges,
                });
            }
            b'C' => {
                let classoid = reader.u32()?;
                let objoid = reader.u32()?;
                let objsubid = reader.i32()?;
                let comment = reader.string()?;
                state.comments.insert((classoid, objoid, objsubid), comment);
            }
            b'Q' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let namespace = reader.u32()?;
                let relation = reader.u32()?;
                let column_count = reader.u32()? as usize;
                let mut columns = Vec::with_capacity(column_count);
                for _ in 0..column_count {
                    columns.push(reader.i16()?);
                }
                let expression = reader.string()?;
                state.table_checks.insert(
                    oid,
                    TableCheckMeta {
                        oid,
                        name,
                        namespace,
                        relation,
                        columns,
                        expression,
                    },
                );
            }
            b'Z' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let namespace = reader.u32()?;
                let relation = reader.u32()?;
                let column_count = reader.u32()? as usize;
                let mut columns = Vec::with_capacity(column_count);
                for _ in 0..column_count {
                    columns.push(reader.i16()?);
                }
                let referenced_relation = reader.u32()?;
                let referenced_count = reader.u32()? as usize;
                let mut referenced_columns = Vec::with_capacity(referenced_count);
                for _ in 0..referenced_count {
                    referenced_columns.push(reader.i16()?);
                }
                let on_delete_code = char::from(reader.u8()?);
                let on_delete = ForeignKeyAction::from_code(on_delete_code).ok_or_else(|| {
                    corrupt(&format!("unknown foreign key action {on_delete_code:?}"))
                })?;
                let on_update_code = char::from(reader.u8()?);
                let on_update = ForeignKeyAction::from_code(on_update_code).ok_or_else(|| {
                    corrupt(&format!("unknown foreign key action {on_update_code:?}"))
                })?;
                state.foreign_keys.insert(
                    oid,
                    TableForeignKeyMeta {
                        oid,
                        name,
                        namespace,
                        relation,
                        columns,
                        referenced_relation,
                        referenced_columns,
                        on_delete,
                        on_update,
                    },
                );
            }
            b'W' => {
                let oid = reader.u32()?;
                let identity = reader.string()?;
                state.replica_identity.insert(oid, identity);
            }
            b'M' => {
                let oid = reader.u32()?;
                let row_count = reader.u64()?;
                let column_count = reader.u32()? as usize;
                let mut columns = BTreeMap::new();
                for _ in 0..column_count {
                    let attnum = reader.i16()?;
                    let null_fraction = f64::from_bits(reader.u64()?);
                    let distinct_count = f64::from_bits(reader.u64()?);
                    let min = reader.opt_string()?;
                    let max = reader.opt_string()?;
                    let mcv_count = reader.u32()? as usize;
                    let mut common_values = Vec::with_capacity(mcv_count);
                    for _ in 0..mcv_count {
                        let value = reader.string()?;
                        let frequency = f64::from_bits(reader.u64()?);
                        common_values.push((value, frequency));
                    }
                    let (avg_width, correlation) = if version >= 15 {
                        let avg_width = if reader.bool()? {
                            Some(reader.i32()?)
                        } else {
                            None
                        };
                        let correlation = if reader.bool()? {
                            Some(f64::from_bits(reader.u64()?))
                        } else {
                            None
                        };
                        (avg_width, correlation)
                    } else {
                        (None, None)
                    };
                    columns.insert(
                        attnum,
                        ColumnStatistics {
                            null_fraction,
                            distinct_count,
                            min,
                            max,
                            common_values,
                            avg_width,
                            correlation,
                        },
                    );
                }
                state.relation_statistics.insert(
                    oid,
                    RelationStatistics {
                        row_count,
                        columns,
                    },
                );
            }
            b'b' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let template = reader.string()?;
                let options = reader.str_map()?;
                state.text_search.dictionaries.push(TextSearchDictionary {
                    oid,
                    name,
                    template,
                    options,
                });
            }
            b'q' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                let parser = reader.u32()?;
                let count = reader.u32()? as usize;
                let mut mappings = BTreeMap::new();
                for _ in 0..count {
                    let token = reader.i32()?;
                    let dictionaries = reader.u32_vec()?;
                    mappings.insert(token, dictionaries);
                }
                state
                    .text_search
                    .configurations
                    .push(TextSearchConfiguration {
                        oid,
                        name,
                        parser,
                        mappings,
                    });
            }
            b'h' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                state
                    .text_search
                    .parsers
                    .push(TextSearchParser { oid, name });
            }
            b'w' => {
                let oid = reader.u32()?;
                let name = reader.string()?;
                state
                    .text_search
                    .templates
                    .push(TextSearchTemplate { oid, name });
            }
            other => {
                return Err(corrupt(&format!("unknown record tag {other}")));
            }
        }
    }
    Ok(state)
}

fn catalog_error(error: rusty_catalog::CatalogError) -> DbError {
    DbError::new(sqlstate::INTERNAL_ERROR, error.to_string())
}

/// Writes the DDL metadata file atomically.
///
/// # Errors
///
/// Returns a [`DbError`] when the temporary file cannot be written or renamed.
pub(crate) fn write_ddl_state(path: &Path, state: &DdlState) -> Result<(), DbError> {
    let mut body = Vec::new();
    body.extend_from_slice(DDL_MAGIC);
    put_u32(&mut body, DDL_VERSION);
    for namespace in state.namespaces.values() {
        put_u8(&mut body, b'N');
        put_u32(&mut body, namespace.oid);
        put_str(&mut body, &namespace.name);
        put_u32(&mut body, namespace.owner);
    }
    for entry in state.types.values() {
        put_u8(&mut body, b'T');
        put_u32(&mut body, entry.oid);
        put_str(&mut body, &entry.name);
        put_u32(&mut body, entry.namespace);
        put_u32(&mut body, entry.owner);
        put_u8(&mut body, entry.kind.code());
        put_i16(&mut body, entry.typlen);
        put_bool(&mut body, entry.typbyval);
        put_u8(
            &mut body,
            u8::try_from(u32::from(entry.category)).unwrap_or(b'U'),
        );
        put_u32(&mut body, entry.array_oid);
        put_u32(&mut body, entry.element_oid);
        put_u32(&mut body, entry.base_type);
        put_bool(&mut body, entry.not_null);
        put_opt_str(&mut body, entry.default_expr.as_deref());
        put_str_vec(&mut body, &entry.labels);
        put_u32(&mut body, entry.attributes.len() as u32);
        for attribute in &entry.attributes {
            put_str(&mut body, &attribute.name);
            put_u32(&mut body, attribute.type_oid);
            put_bool(&mut body, attribute.not_null);
        }
        put_u32(&mut body, entry.checks.len() as u32);
        for check in &entry.checks {
            put_str(&mut body, &check.name);
            put_str(&mut body, &check.expr);
        }
        put_u32(&mut body, entry.relation_oid);
    }
    for entry in state.functions.values() {
        put_u8(&mut body, b'F');
        put_u32(&mut body, entry.entry.oid.value());
        put_str(&mut body, &entry.entry.name);
        put_u32(&mut body, entry.entry.namespace.value());
        put_u32(&mut body, entry.entry.owner.value());
        put_u32(&mut body, entry.entry.return_type.value());
        let arg_types: Vec<u32> = entry
            .entry
            .arg_types
            .iter()
            .map(|oid| oid.value())
            .collect();
        put_u32_vec(&mut body, &arg_types);
        put_str(&mut body, &entry.entry.source);
        put_u8(
            &mut body,
            match entry.entry.kind {
                FunctionKind::Normal => 0,
                FunctionKind::Aggregate => 1,
                FunctionKind::Window => 2,
                FunctionKind::Procedure => 3,
            },
        );
        put_u8(
            &mut body,
            match entry.entry.volatility {
                Volatility::Immutable => 0,
                Volatility::Stable => 1,
                Volatility::Volatile => 2,
            },
        );
        put_bool(&mut body, entry.entry.strict);
        put_str(&mut body, &entry.language);
        put_opt_str(&mut body, entry.body.as_deref());
        put_str_vec(&mut body, &entry.arg_names);
        put_str_vec(&mut body, &entry.arg_modes);
        put_bool(&mut body, entry.is_procedure);
        put_bool(&mut body, entry.returns_set);
        put_u32(&mut body, entry.returns_table.len() as u32);
        for (name, type_oid) in &entry.returns_table {
            put_str(&mut body, name);
            put_u32(&mut body, *type_oid);
        }
        put_u32(&mut body, entry.arg_defaults.len() as u32);
        for default in &entry.arg_defaults {
            put_opt_str(&mut body, default.as_deref());
        }
        put_bool(&mut body, entry.security_definer);
    }
    for entry in state.views.values() {
        put_u8(&mut body, b'V');
        put_u32(&mut body, entry.oid);
        put_str(&mut body, &entry.query);
        put_bool(&mut body, entry.materialized);
        put_bool(&mut body, entry.populated);
        put_u32_vec(&mut body, &entry.dependencies);
        put_opt_str(&mut body, entry.check_option.as_deref());
    }
    for entry in state.sequences.values() {
        put_u8(&mut body, b'S');
        put_u32(&mut body, entry.oid);
        put_u32(&mut body, entry.data_type);
        put_i64(&mut body, entry.increment);
        put_i64(&mut body, entry.min_value);
        put_i64(&mut body, entry.max_value);
        put_i64(&mut body, entry.start);
        put_i64(&mut body, entry.cache);
        put_bool(&mut body, entry.cycle);
        put_i64(&mut body, entry.last_value);
        put_bool(&mut body, entry.is_called);
        match entry.owned_by {
            Some((relation, attnum)) => {
                put_bool(&mut body, true);
                put_u32(&mut body, relation);
                put_i16(&mut body, attnum);
            }
            None => put_bool(&mut body, false),
        }
    }
    for entry in state.databases.values() {
        put_u8(&mut body, b'D');
        put_u32(&mut body, entry.oid);
        put_str(&mut body, &entry.name);
        put_u32(&mut body, entry.owner);
        put_u32(&mut body, entry.encoding);
        put_bool(&mut body, entry.allow_connections);
        put_bool(&mut body, entry.is_template);
        put_str(&mut body, &entry.collate);
        put_str(&mut body, &entry.ctype);
        put_i32(&mut body, entry.connection_limit);
        put_str_map(&mut body, &entry.settings);
    }
    for entry in state.roles.values() {
        put_u8(&mut body, b'R');
        put_u32(&mut body, entry.entry.oid.value());
        put_str(&mut body, &entry.entry.name);
        put_bool(&mut body, entry.entry.superuser);
        put_bool(&mut body, entry.entry.inherit);
        put_bool(&mut body, entry.entry.create_role);
        put_bool(&mut body, entry.entry.create_db);
        put_bool(&mut body, entry.entry.login);
        put_bool(&mut body, entry.entry.replication);
        put_bool(&mut body, entry.entry.bypass_rls);
        put_i32(&mut body, entry.entry.connection_limit);
        put_opt_str(&mut body, entry.entry.password.as_deref());
        put_opt_str(&mut body, entry.valid_until.as_deref());
        put_str_map(&mut body, &entry.settings);
    }
    for entry in state.auth_members.values() {
        put_u8(&mut body, b'm');
        put_u32(&mut body, entry.oid.value());
        put_u32(&mut body, entry.role.value());
        put_u32(&mut body, entry.member.value());
        put_u32(&mut body, entry.grantor.value());
        put_bool(&mut body, entry.admin_option);
        put_bool(&mut body, entry.inherit_option);
        put_bool(&mut body, entry.set_option);
    }
    for entry in state.tablespaces.values() {
        put_u8(&mut body, b'B');
        put_u32(&mut body, entry.oid);
        put_str(&mut body, &entry.name);
        put_u32(&mut body, entry.owner);
        put_opt_str(&mut body, entry.location.as_deref());
        put_str_vec(&mut body, &entry.options);
    }
    for entry in state.triggers.values() {
        put_u8(&mut body, b'G');
        put_u32(&mut body, entry.oid);
        put_str(&mut body, &entry.name);
        put_u32(&mut body, entry.relation);
        put_u32(&mut body, entry.function_oid);
        put_str(&mut body, &entry.timing);
        put_str(&mut body, &entry.events);
        put_bool(&mut body, entry.for_each_row);
        put_opt_str(&mut body, entry.when.as_deref());
        put_str_vec(&mut body, &entry.args);
        put_u8(&mut body, entry.fire_mode.code() as u8);
    }
    for entry in state.policies.values() {
        put_u8(&mut body, b'P');
        put_u32(&mut body, entry.oid);
        put_str(&mut body, &entry.name);
        put_u32(&mut body, entry.relation);
        put_str(&mut body, &entry.command);
        put_bool(&mut body, entry.permissive);
        put_str_vec(&mut body, &entry.roles);
        put_opt_str(&mut body, entry.qual.as_deref());
        put_opt_str(&mut body, entry.with_check.as_deref());
    }
    for entry in state.languages.values() {
        put_u8(&mut body, b'L');
        put_u32(&mut body, entry.oid);
        put_str(&mut body, &entry.name);
        put_bool(&mut body, entry.trusted);
        put_u32(&mut body, entry.handler);
        put_u32(&mut body, entry.inline);
        put_u32(&mut body, entry.validator);
    }
    for entry in state.extensions.values() {
        put_u8(&mut body, b'X');
        put_u32(&mut body, entry.oid);
        put_str(&mut body, &entry.name);
        put_u32(&mut body, entry.owner);
        put_u32(&mut body, entry.namespace);
        put_bool(&mut body, entry.relocatable);
        put_str(&mut body, &entry.version);
        put_u32(&mut body, entry.config.len() as u32);
        for (table_oid, condition) in &entry.config {
            put_u32(&mut body, *table_oid);
            put_str(&mut body, condition);
        }
    }
    if state.extensions_initialized {
        put_u8(&mut body, b'x');
    }
    for ((relation, attnum), type_oid) in &state.declared_types {
        put_u8(&mut body, b'Y');
        put_u32(&mut body, *relation);
        put_i16(&mut body, *attnum);
        put_u32(&mut body, *type_oid);
    }
    for ((relation, attnum), expr) in &state.defaults {
        put_u8(&mut body, b'A');
        put_u32(&mut body, *relation);
        put_i16(&mut body, *attnum);
        put_str(&mut body, expr);
    }
    for ((relation, attnum), expr) in &state.generated_columns {
        put_u8(&mut body, b'H');
        put_u32(&mut body, *relation);
        put_i16(&mut body, *attnum);
        put_str(&mut body, expr);
    }
    for ((relation, attnum), expr) in &state.virtual_generated_columns {
        put_u8(&mut body, b'v');
        put_u32(&mut body, *relation);
        put_i16(&mut body, *attnum);
        put_str(&mut body, expr);
    }
    for ((relation, attnum), always) in &state.identity_columns {
        put_u8(&mut body, b'I');
        put_u32(&mut body, *relation);
        put_i16(&mut body, *attnum);
        put_bool(&mut body, *always);
    }
    for (oid, acl) in &state.acls {
        put_u8(&mut body, b'K');
        put_u32(&mut body, *oid);
        put_str(&mut body, acl);
    }
    for ((relation, attnum), acl) in &state.column_acls {
        put_u8(&mut body, b'E');
        put_u32(&mut body, *relation);
        put_i16(&mut body, *attnum);
        put_str(&mut body, acl);
    }
    for (oid, acl) in &state.namespace_acls {
        put_u8(&mut body, b'J');
        put_u32(&mut body, *oid);
        put_str(&mut body, acl);
    }
    for (oid, acl) in &state.function_acls {
        put_u8(&mut body, b'u');
        put_u32(&mut body, *oid);
        put_str(&mut body, acl);
    }
    for (oid, acl) in &state.database_acls {
        put_u8(&mut body, b'j');
        put_u32(&mut body, *oid);
        put_str(&mut body, acl);
    }
    for entry in &state.default_privileges {
        put_u8(&mut body, b'p');
        put_u32(&mut body, entry.for_role);
        put_u32(&mut body, entry.schema);
        put_u8(&mut body, entry.object_type.code());
        put_bool(&mut body, entry.revoke);
        put_bool(&mut body, entry.grant_option);
        put_u32(&mut body, entry.grantee);
        put_str(&mut body, &entry.privileges);
    }
    for ((classoid, objoid, objsubid), comment) in &state.comments {
        put_u8(&mut body, b'C');
        put_u32(&mut body, *classoid);
        put_u32(&mut body, *objoid);
        put_i32(&mut body, *objsubid);
        put_str(&mut body, comment);
    }
    for check in state.table_checks.values() {
        put_u8(&mut body, b'Q');
        put_u32(&mut body, check.oid);
        put_str(&mut body, &check.name);
        put_u32(&mut body, check.namespace);
        put_u32(&mut body, check.relation);
        put_u32(&mut body, check.columns.len() as u32);
        for column in &check.columns {
            put_i16(&mut body, *column);
        }
        put_str(&mut body, &check.expression);
    }
    for foreign_key in state.foreign_keys.values() {
        put_u8(&mut body, b'Z');
        put_u32(&mut body, foreign_key.oid);
        put_str(&mut body, &foreign_key.name);
        put_u32(&mut body, foreign_key.namespace);
        put_u32(&mut body, foreign_key.relation);
        put_u32(&mut body, foreign_key.columns.len() as u32);
        for column in &foreign_key.columns {
            put_i16(&mut body, *column);
        }
        put_u32(&mut body, foreign_key.referenced_relation);
        put_u32(&mut body, foreign_key.referenced_columns.len() as u32);
        for column in &foreign_key.referenced_columns {
            put_i16(&mut body, *column);
        }
        put_u8(&mut body, foreign_key.on_delete.code() as u8);
        put_u8(&mut body, foreign_key.on_update.code() as u8);
    }
    for entry in state.event_triggers.values() {
        put_u8(&mut body, b'e');
        put_u32(&mut body, entry.oid);
        put_str(&mut body, &entry.name);
        put_str(&mut body, &entry.event);
        put_str_vec(&mut body, &entry.when_tags);
        put_u32(&mut body, entry.function_oid);
        put_u32(&mut body, entry.owner);
        put_bool(&mut body, entry.enabled);
    }
    for (oid, identity) in &state.replica_identity {
        put_u8(&mut body, b'W');
        put_u32(&mut body, *oid);
        put_str(&mut body, identity);
    }
    for (oid, statistics) in &state.relation_statistics {
        put_u8(&mut body, b'M');
        put_u32(&mut body, *oid);
        put_u64(&mut body, statistics.row_count);
        put_u32(&mut body, statistics.columns.len() as u32);
        for (attnum, column) in &statistics.columns {
            put_i16(&mut body, *attnum);
            put_u64(&mut body, column.null_fraction.to_bits());
            put_u64(&mut body, column.distinct_count.to_bits());
            put_opt_str(&mut body, column.min.as_deref());
            put_opt_str(&mut body, column.max.as_deref());
            put_u32(&mut body, column.common_values.len() as u32);
            for (value, frequency) in &column.common_values {
                put_str(&mut body, value);
                put_u64(&mut body, frequency.to_bits());
            }
            match column.avg_width {
                Some(width) => {
                    put_bool(&mut body, true);
                    put_i32(&mut body, width);
                }
                None => put_bool(&mut body, false),
            }
            match column.correlation {
                Some(correlation) => {
                    put_bool(&mut body, true);
                    put_u64(&mut body, correlation.to_bits());
                }
                None => put_bool(&mut body, false),
            }
        }
    }
    for dictionary in &state.text_search.dictionaries {
        put_u8(&mut body, b'b');
        put_u32(&mut body, dictionary.oid);
        put_str(&mut body, &dictionary.name);
        put_str(&mut body, &dictionary.template);
        put_str_map(&mut body, &dictionary.options);
    }
    for configuration in &state.text_search.configurations {
        put_u8(&mut body, b'q');
        put_u32(&mut body, configuration.oid);
        put_str(&mut body, &configuration.name);
        put_u32(&mut body, configuration.parser);
        put_u32(&mut body, configuration.mappings.len() as u32);
        for (token, dictionaries) in &configuration.mappings {
            put_i32(&mut body, *token);
            put_u32_vec(&mut body, dictionaries);
        }
    }
    for parser in &state.text_search.parsers {
        put_u8(&mut body, b'h');
        put_u32(&mut body, parser.oid);
        put_str(&mut body, &parser.name);
    }
    for template in &state.text_search.templates {
        put_u8(&mut body, b'w');
        put_u32(&mut body, template.oid);
        put_str(&mut body, &template.name);
    }
    let checksum = rusty_storage::crc32c(&body);
    put_u32(&mut body, checksum);
    let temporary = path.with_extension("catalog.tmp");
    fs::write(&temporary, &body).map_err(|error| {
        DbError::new(
            sqlstate::INTERNAL_ERROR,
            format!("could not write {}: {error}", temporary.display()),
        )
    })?;
    fs::rename(&temporary, path).map_err(|error| {
        DbError::new(
            sqlstate::INTERNAL_ERROR,
            format!("could not rename {}: {error}", temporary.display()),
        )
    })?;
    Ok(())
}
