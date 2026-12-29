//! Catalog introspection, statistics-maintenance and backup helper functions.
//!
//! Several of these functions need live catalog, DDL or commit-timestamp state
//! that the function registry cannot reach on its own. The server installs a
//! thread-local [`CatalogExtrasProvider`] through
//! [`set_catalog_extras_provider`] while it evaluates a statement. Without a
//! provider, row-returning helpers return an empty set, scalar helpers return
//! `NULL` and mutating helpers are no-ops. Functions that only depend on the
//! session snapshot or files under the data directory (cursors, backup state)
//! work without a provider.
//!
//! As with the other row-returning helpers in this crate, functions returning
//! `SETOF record` return a `text[]` whose elements are the PostgreSQL composite
//! text format of each row.

use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusty_replication::basebackup::{build_backup_label, build_tablespace_map};
use rusty_types::catalog::PgLsn;
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_INT2, OID_INT4, OID_INT8, OID_NAME, OID_OID, OID_PG_LSN, OID_REGCLASS,
    OID_TEXT, OID_TIMESTAMPTZ, OID_VOID, OID_XID, OID_XID8,
};
use rusty_types::datetime::TimestampTz;
use rusty_wal::{Lsn, TimelineId};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, ScalarFn, Volatility};
use crate::introspection::composite_row;
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::{OID_ANY, Registry};
use crate::session_context::{data_directory, session_context};
use crate::wal::current_wal_lsn;

/// Default WAL segment size used when building backup labels (16 MiB).
const WAL_SEGMENT_SIZE: u64 = 16 * 1024 * 1024;
/// Seconds between the Unix epoch and the PostgreSQL epoch (2000-01-01).
const POSTGRES_EPOCH_UNIX_SECONDS: i64 = 946_684_800;
/// File under `PGDATA/global` holding an in-progress online backup.
const BACKUP_STATE_FILE: &str = "backup_label.state";

/// How a relation is named in a statistics-maintenance call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelationTarget {
    /// A relation OID (resolved from `regclass` or an integer).
    Oid(u32),
    /// A schema/relation name pair; `schema` is `None` when unqualified.
    Name {
        /// Schema name, when explicitly supplied.
        schema: Option<String>,
        /// Relation name.
        name: String,
    },
}

/// Parsed arguments for `pg_restore_relation_stats()`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RelationStatsArgs {
    /// `pg_class.relpages`.
    pub relpages: Option<i32>,
    /// `pg_class.reltuples`.
    pub reltuples: Option<f32>,
    /// `pg_class.relallvisible`.
    pub relallvisible: Option<i32>,
    /// `pg_class.relallfrozen`.
    pub relallfrozen: Option<i32>,
    /// Whether every supplied argument was valid. When false the provider
    /// still applies the valid arguments and the SQL function returns false.
    pub all_valid: bool,
}

/// Parsed arguments for `pg_restore_attribute_stats()`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AttributeStatsArgs {
    /// Fraction of null values.
    pub null_frac: Option<f64>,
    /// Average width in bytes.
    pub avg_width: Option<i32>,
    /// Number of distinct values.
    pub n_distinct: Option<f64>,
    /// Most common values, parsed from the text array input.
    pub most_common_vals: Option<Vec<String>>,
    /// Frequencies matching [`Self::most_common_vals`].
    pub most_common_freqs: Option<Vec<f64>>,
    /// Histogram bounds, parsed from the text array input.
    pub histogram_bounds: Option<Vec<String>>,
    /// Correlation between physical and logical row order.
    pub correlation: Option<f64>,
    /// Whether every supplied argument was valid. When false the provider
    /// still applies the valid arguments and the SQL function returns false.
    pub all_valid: bool,
}

/// A row returned by `pg_event_trigger_ddl_commands()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventTriggerCommand {
    /// Catalog containing the object.
    pub classid: u32,
    /// Object OID.
    pub objid: u32,
    /// Sub-object id, usually zero.
    pub objsubid: i32,
    /// SQL command tag.
    pub command_tag: String,
    /// Object type name.
    pub object_type: String,
    /// Schema name, when applicable.
    pub schema_name: Option<String>,
    /// Complete object identity.
    pub object_identity: Option<String>,
    /// Whether the object belongs to an extension.
    pub in_extension: bool,
}

/// A row returned by `pg_event_trigger_dropped_objects()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventTriggerDroppedObject {
    /// Catalog containing the object.
    pub classid: u32,
    /// Object OID.
    pub objid: u32,
    /// Sub-object id, usually zero.
    pub objsubid: i32,
    /// Whether the object was named directly in the statement.
    pub original: bool,
    /// Whether the object is a normal (non-extension) object.
    pub normal: bool,
    /// Whether the object belongs to a temporary namespace.
    pub is_temporary: bool,
    /// Object type name.
    pub object_type: String,
    /// Schema name, when applicable.
    pub schema_name: Option<String>,
    /// Object name, when independently meaningful.
    pub object_name: Option<String>,
    /// Complete object identity.
    pub object_identity: Option<String>,
    /// Address name parts, when available.
    pub address_names: Option<Vec<String>>,
    /// Address argument parts, when available.
    pub address_args: Option<Vec<String>>,
}

/// Current event trigger invocation state visible to event trigger functions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventTriggerContext {
    /// Event name (`ddl_command_start`, `ddl_command_end`, `sql_drop` or
    /// `table_rewrite`).
    pub event: String,
    /// Command tag of the statement that fired the trigger.
    pub tag: String,
    /// Objects created or altered by a `ddl_command_end` command.
    pub ddl_commands: Vec<EventTriggerCommand>,
    /// Objects dropped by an `sql_drop` command.
    pub dropped_objects: Vec<EventTriggerDroppedObject>,
    /// Whether `pg_event_trigger_dropped_objects()` may be called.
    pub in_sql_drop: bool,
    /// Relation being rewritten during a `table_rewrite` event.
    pub table_rewrite_oid: Option<u32>,
    /// PostgreSQL `AT_REWRITE_*` reason code during a `table_rewrite` event.
    pub table_rewrite_reason: Option<i32>,
}

/// One request sent to the installed catalog-extras provider.
#[derive(Clone, Debug, PartialEq)]
pub enum CatalogExtrasRequest {
    /// `pg_available_extension_versions()`.
    AvailableExtensionVersions,
    /// `pg_extension_update_paths(name)`.
    ExtensionUpdatePaths {
        /// Extension name.
        name: String,
    },
    /// `pg_extension_config_dump(table, condition)`.
    ExtensionConfigDump {
        /// Table OID.
        table_oid: u32,
        /// Optional dump condition.
        condition: String,
    },
    /// `pg_clear_relation_stats(relation)`.
    ClearRelationStats {
        /// Relation to clear.
        target: RelationTarget,
    },
    /// `pg_clear_attribute_stats(relation, column, inherited)`.
    ClearAttributeStats {
        /// Relation containing the column.
        target: RelationTarget,
        /// Column name, when supplied by name.
        attname: Option<String>,
        /// Attribute number, when supplied numerically.
        attnum: Option<i16>,
        /// Whether inherited statistics are targeted.
        inherited: bool,
    },
    /// `pg_restore_relation_stats(...)`.
    RestoreRelationStats {
        /// Relation to update.
        target: RelationTarget,
        /// Parsed field updates.
        args: RelationStatsArgs,
    },
    /// `pg_restore_attribute_stats(...)`.
    RestoreAttributeStats {
        /// Relation containing the column.
        target: RelationTarget,
        /// Column name, when supplied by name.
        attname: Option<String>,
        /// Attribute number, when supplied numerically.
        attnum: Option<i16>,
        /// Whether inherited statistics are targeted.
        inherited: bool,
        /// Parsed field updates.
        args: AttributeStatsArgs,
    },
    /// `pg_identify_object(classid, objid, objsubid)`.
    IdentifyObject {
        /// Catalog OID.
        classid: u32,
        /// Object OID.
        objid: u32,
        /// Sub-object id.
        objsubid: i32,
    },
    /// `pg_identify_object_as_address(classid, objid, objsubid)`.
    IdentifyObjectAsAddress {
        /// Catalog OID.
        classid: u32,
        /// Object OID.
        objid: u32,
        /// Sub-object id.
        objsubid: i32,
    },
    /// `pg_get_object_address(type, object_names, object_args)`.
    GetObjectAddress {
        /// Object type string.
        object_type: String,
        /// Object name parts.
        object_names: Vec<String>,
        /// Function/operator argument type names.
        object_args: Vec<String>,
    },
    /// `pg_show_all_file_settings()`.
    ShowAllFileSettings,
    /// `pg_xact_commit_timestamp(xid)`.
    XactCommitTimestamp {
        /// Transaction id.
        xid: u32,
    },
    /// `pg_xact_commit_timestamp_origin(xid)`.
    XactCommitTimestampOrigin {
        /// Transaction id.
        xid: u32,
    },
}

/// Callback evaluating one [`CatalogExtrasRequest`] against live server state.
pub type CatalogExtrasProvider =
    Arc<dyn Fn(&CatalogExtrasRequest) -> Result<Datum, FuncError> + Send + Sync>;

thread_local! {
    /// Per-thread catalog-extras provider installed by the engine.
    static CATALOG_EXTRAS_PROVIDER: RefCell<Option<CatalogExtrasProvider>> =
        const { RefCell::new(None) };
    /// Current event trigger invocation context.
    static EVENT_TRIGGER_CONTEXT: RefCell<Option<EventTriggerContext>> =
        const { RefCell::new(None) };
}

/// Installs the catalog-extras provider for the current thread and returns
/// the previous provider, matching [`crate::snapshot::set_txid_status_provider`].
pub fn set_catalog_extras_provider(
    provider: Option<CatalogExtrasProvider>,
) -> Option<CatalogExtrasProvider> {
    CATALOG_EXTRAS_PROVIDER.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), provider))
}

/// Returns the catalog-extras provider installed for the current thread.
#[must_use]
pub fn catalog_extras_provider() -> Option<CatalogExtrasProvider> {
    CATALOG_EXTRAS_PROVIDER.with(|slot| slot.borrow().clone())
}

/// Installs the event trigger context for the current thread and returns the
/// previous context.
pub fn set_event_trigger_context(
    context: Option<EventTriggerContext>,
) -> Option<EventTriggerContext> {
    EVENT_TRIGGER_CONTEXT.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), context))
}

/// Returns the event trigger context installed for the current thread.
#[must_use]
pub fn event_trigger_context() -> Option<EventTriggerContext> {
    EVENT_TRIGGER_CONTEXT.with(|slot| slot.borrow().clone())
}

/// Runs `request` through the installed provider, or returns `fallback` when
/// no provider is installed.
fn dispatch(request: CatalogExtrasRequest, fallback: Datum) -> Result<Datum, FuncError> {
    match catalog_extras_provider() {
        Some(provider) => provider(&request),
        None => Ok(fallback),
    }
}

/// An empty `text[]` result.
fn empty_rows() -> Datum {
    Datum::Array(Vec::new())
}

/// Builds an error carrying an explicit SQLSTATE.
fn runtime_error(sqlstate: &'static str, message: impl Into<String>) -> FuncError {
    FuncError::Runtime {
        sqlstate,
        message: message.into(),
    }
}

/// Registers every catalog-extras function.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    register_function(
        registry,
        "pg_available_extension_versions",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_available_extension_versions,
    )?;
    register_function(
        registry,
        "pg_extension_update_paths",
        &[OID_NAME],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_extension_update_paths,
    )?;
    register_function(
        registry,
        "pg_extension_config_dump",
        &[OID_REGCLASS, OID_TEXT],
        OID_VOID,
        Volatility::Volatile,
        false,
        pg_extension_config_dump,
    )?;
    register_function(
        registry,
        "pg_cursor",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_cursor,
    )?;

    // `pg_clear_relation_stats`: PostgreSQL 18 signature (text, text) plus
    // regclass/OID convenience signatures.
    register_function(
        registry,
        "pg_clear_relation_stats",
        &[OID_TEXT, OID_TEXT],
        OID_VOID,
        Volatility::Volatile,
        false,
        pg_clear_relation_stats_named,
    )?;
    for args in CLEAR_RELATION_SIGNATURES {
        register_function(
            registry,
            "pg_clear_relation_stats",
            args,
            OID_VOID,
            Volatility::Volatile,
            false,
            pg_clear_relation_stats_oid,
        )?;
    }

    // `pg_clear_attribute_stats`: PostgreSQL 18 signature
    // (text, text, text, bool) plus regclass/OID + attnum convenience forms.
    register_function(
        registry,
        "pg_clear_attribute_stats",
        &[OID_TEXT, OID_TEXT, OID_TEXT, OID_BOOL],
        OID_VOID,
        Volatility::Volatile,
        false,
        pg_clear_attribute_stats_named,
    )?;
    for args in CLEAR_ATTRIBUTE_SIGNATURES {
        register_function(
            registry,
            "pg_clear_attribute_stats",
            args,
            OID_VOID,
            Volatility::Volatile,
            false,
            pg_clear_attribute_stats_oid,
        )?;
    }

    // `pg_restore_relation_stats(VARIADIC "any")` plus regclass/text[]
    // convenience forms.
    register_function(
        registry,
        "pg_restore_relation_stats",
        &[OID_ANY],
        OID_BOOL,
        Volatility::Volatile,
        false,
        pg_restore_relation_stats_variadic,
    )?;
    for args in RESTORE_RELATION_SIGNATURES {
        register_function(
            registry,
            "pg_restore_relation_stats",
            args,
            OID_BOOL,
            Volatility::Volatile,
            false,
            pg_restore_relation_stats_oid_array,
        )?;
    }

    // `pg_restore_attribute_stats(VARIADIC "any")` plus
    // regclass/attnum/text[] convenience forms.
    register_function(
        registry,
        "pg_restore_attribute_stats",
        &[OID_ANY],
        OID_BOOL,
        Volatility::Volatile,
        false,
        pg_restore_attribute_stats_variadic,
    )?;
    for args in RESTORE_ATTRIBUTE_SIGNATURES {
        register_function(
            registry,
            "pg_restore_attribute_stats",
            args,
            OID_BOOL,
            Volatility::Volatile,
            false,
            pg_restore_attribute_stats_oid_array,
        )?;
    }

    for args in OID_OID_INT4_ARGUMENTS {
        register_function(
            registry,
            "pg_identify_object",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            true,
            pg_identify_object,
        )?;
        register_function(
            registry,
            "pg_identify_object_as_address",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            true,
            pg_identify_object_as_address,
        )?;
    }
    register_function(
        registry,
        "pg_get_object_address",
        &[OID_TEXT, OID_TEXT_ARRAY, OID_TEXT_ARRAY],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_get_object_address,
    )?;
    register_function(
        registry,
        "pg_get_catalog_foreign_keys",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Stable,
        true,
        pg_get_catalog_foreign_keys,
    )?;
    register_function(
        registry,
        "pg_show_all_file_settings",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_show_all_file_settings,
    )?;

    for args in XID_ARGUMENTS {
        register_function(
            registry,
            "pg_xact_commit_timestamp",
            args,
            OID_TIMESTAMPTZ,
            Volatility::Volatile,
            false,
            pg_xact_commit_timestamp,
        )?;
        register_function(
            registry,
            "pg_xact_commit_timestamp_origin",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            false,
            pg_xact_commit_timestamp_origin,
        )?;
    }

    register_function(
        registry,
        "pg_backup_start",
        &[OID_TEXT],
        OID_PG_LSN,
        Volatility::Volatile,
        false,
        pg_backup_start_default,
    )?;
    register_function(
        registry,
        "pg_backup_start",
        &[OID_TEXT, OID_BOOL],
        OID_PG_LSN,
        Volatility::Volatile,
        false,
        pg_backup_start,
    )?;
    register_function(
        registry,
        "pg_backup_stop",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        false,
        pg_backup_stop_default,
    )?;
    register_function(
        registry,
        "pg_backup_stop",
        &[OID_BOOL],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        false,
        pg_backup_stop,
    )?;

    register_function(
        registry,
        "pg_promote",
        &[],
        OID_BOOL,
        Volatility::Volatile,
        true,
        pg_promote,
    )?;
    register_function(
        registry,
        "pg_promote",
        &[OID_BOOL],
        OID_BOOL,
        Volatility::Volatile,
        true,
        pg_promote,
    )?;
    register_function(
        registry,
        "pg_promote",
        &[OID_BOOL, OID_INT4],
        OID_BOOL,
        Volatility::Volatile,
        true,
        pg_promote,
    )?;

    register_function(
        registry,
        "pg_event_trigger_ddl_commands",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_event_trigger_ddl_commands,
    )?;
    register_function(
        registry,
        "pg_event_trigger_dropped_objects",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_event_trigger_dropped_objects,
    )?;
    register_function(
        registry,
        "pg_event_trigger_table_rewrite_oid",
        &[],
        OID_OID,
        Volatility::Volatile,
        true,
        pg_event_trigger_table_rewrite_oid,
    )?;
    register_function(
        registry,
        "pg_event_trigger_table_rewrite_reason",
        &[],
        OID_INT4,
        Volatility::Volatile,
        true,
        pg_event_trigger_table_rewrite_reason,
    )?;
    Ok(())
}

const CLEAR_RELATION_SIGNATURES: [&[u32]; 5] = [
    &[OID_REGCLASS],
    &[OID_OID],
    &[OID_INT4],
    &[OID_INT8],
    &[OID_TEXT],
];

const CLEAR_ATTRIBUTE_SIGNATURES: [&[u32]; 8] = [
    &[OID_REGCLASS, OID_INT2],
    &[OID_REGCLASS, OID_INT4],
    &[OID_OID, OID_INT2],
    &[OID_OID, OID_INT4],
    &[OID_INT4, OID_INT2],
    &[OID_INT4, OID_INT4],
    &[OID_INT8, OID_INT2],
    &[OID_INT8, OID_INT4],
];

const RESTORE_RELATION_SIGNATURES: [&[u32]; 4] = [
    &[OID_REGCLASS, OID_TEXT_ARRAY],
    &[OID_OID, OID_TEXT_ARRAY],
    &[OID_INT4, OID_TEXT_ARRAY],
    &[OID_INT8, OID_TEXT_ARRAY],
];

const RESTORE_ATTRIBUTE_SIGNATURES: [&[u32]; 8] = [
    &[OID_REGCLASS, OID_INT2, OID_TEXT_ARRAY],
    &[OID_REGCLASS, OID_INT4, OID_TEXT_ARRAY],
    &[OID_OID, OID_INT2, OID_TEXT_ARRAY],
    &[OID_OID, OID_INT4, OID_TEXT_ARRAY],
    &[OID_INT4, OID_INT2, OID_TEXT_ARRAY],
    &[OID_INT4, OID_INT4, OID_TEXT_ARRAY],
    &[OID_INT8, OID_INT2, OID_TEXT_ARRAY],
    &[OID_INT8, OID_INT4, OID_TEXT_ARRAY],
];

const OID_OID_INT4_ARGUMENTS: [&[u32]; 4] = [
    &[OID_OID, OID_OID, OID_INT4],
    &[OID_INT4, OID_INT4, OID_INT4],
    &[OID_INT8, OID_INT8, OID_INT4],
    &[OID_TEXT, OID_TEXT, OID_INT4],
];

const XID_ARGUMENTS: [&[u32]; 6] = [
    &[OID_XID],
    &[OID_XID8],
    &[OID_INT4],
    &[OID_INT8],
    &[OID_OID],
    &[OID_TEXT],
];

/// Registers one scalar function with explicit volatility and strictness.
#[allow(clippy::too_many_arguments)]
fn register_function(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    volatility: Volatility,
    strict: bool,
    function: ScalarFn,
) -> Result<(), FuncError> {
    registry.register_builtin(
        name,
        args,
        ret,
        FunctionKind::Scalar,
        volatility,
        strict,
        Implementation::Scalar(function),
    )?;
    Ok(())
}

// -- Shared argument helpers -------------------------------------------------

/// Returns a type error for an unexpected argument datum.
fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => FuncError::InvalidArgument(format!(
            "expected {expected}, got {}",
            value.type_name()
        )),
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

/// Extracts a required text argument.
fn text_arg(args: &[Datum], index: usize) -> Result<String, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value.clone()),
        other => Err(wrong_type("text", other)),
    }
}

/// Extracts a required non-null argument with a PostgreSQL-style message.
fn required_text_arg(
    args: &[Datum],
    index: usize,
    name: &str,
) -> Result<String, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => Ok(value.clone()),
        Some(Datum::Null) | None => Err(runtime_error(
            "22023",
            format!("argument \"{name}\" must not be null"),
        )),
        other => Err(wrong_type("text", other)),
    }
}

/// Extracts a required non-null boolean argument.
fn required_bool_arg(args: &[Datum], index: usize, name: &str) -> Result<bool, FuncError> {
    match args.get(index) {
        Some(Datum::Bool(value)) => Ok(*value),
        Some(Datum::Null) | None => Err(runtime_error(
            "22023",
            format!("argument \"{name}\" must not be null"),
        )),
        other => Err(wrong_type("boolean", other)),
    }
}

/// Extracts an `oid` as `u32`.
fn oid_value(value: &Datum) -> Option<u32> {
    match value {
        Datum::Oid(value) => Some(*value),
        Datum::RegClass(value) => Some(value.0),
        Datum::RegType(value) => Some(value.0),
        Datum::RegProc(value) => Some(value.0),
        Datum::RegNamespace(value) => Some(value.0),
        Datum::RegRole(value) => Some(value.0),
        Datum::Int2(value) => u32::try_from(*value).ok(),
        Datum::Int4(value) => u32::try_from(*value).ok(),
        Datum::Int8(value) => u32::try_from(*value).ok(),
        Datum::Text(value) => value.trim().parse::<u32>().ok(),
        _ => None,
    }
}

/// Extracts a required `oid`-like argument.
fn oid_arg(args: &[Datum], index: usize, expected: &str) -> Result<u32, FuncError> {
    match args.get(index) {
        Some(value) => oid_value(value).ok_or_else(|| wrong_type(expected, Some(value))),
        None => Err(wrong_type(expected, None)),
    }
}

/// Extracts a required `int4`-like argument.
fn int4_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int2(value)) => Ok(i32::from(*value)),
        Some(Datum::Int4(value)) => Ok(*value),
        Some(Datum::Int8(value)) => i32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Oid(value)) => i32::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(value) => Err(wrong_type("integer", Some(value))),
        None => Err(wrong_type("integer", None)),
    }
}

/// Extracts a required `int2`-like argument.
fn int2_arg(args: &[Datum], index: usize) -> Result<i16, FuncError> {
    match args.get(index) {
        Some(Datum::Int2(value)) => Ok(*value),
        Some(Datum::Int4(value)) => i16::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => i16::try_from(*value).map_err(|_| FuncError::Overflow),
        Some(value) => Err(wrong_type("smallint", Some(value))),
        None => Err(wrong_type("smallint", None)),
    }
}

/// Extracts a text array argument.
fn text_array_arg(args: &[Datum], index: usize) -> Result<Vec<String>, FuncError> {
    let Some(Datum::Array(items)) = args.get(index) else {
        return Err(wrong_type("text[]", args.get(index)));
    };
    items
        .iter()
        .map(|item| match item {
            Datum::Text(text) => Ok(text.clone()),
            Datum::Null => Ok(String::new()),
            other => Err(wrong_type("text", Some(other))),
        })
        .collect()
}

/// Converts a single relation argument to a [`RelationTarget`].
fn relation_target_arg(args: &[Datum], index: usize) -> Result<RelationTarget, FuncError> {
    match args.get(index) {
        Some(Datum::Text(value)) => {
            if let Ok(oid) = value.trim().parse::<u32>() {
                Ok(RelationTarget::Oid(oid))
            } else {
                Ok(RelationTarget::Name {
                    schema: None,
                    name: value.clone(),
                })
            }
        }
        Some(Datum::Null) | None => Err(runtime_error(
            "22023",
            "argument \"relation\" must not be null",
        )),
        Some(value) => oid_value(value)
            .map(RelationTarget::Oid)
            .ok_or_else(|| wrong_type("regclass", Some(value))),
    }
}

/// Parses a PostgreSQL text array literal such as `{1,2,3}` or `{a,b}`.
fn parse_text_array_literal(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or(trimmed);
    if inner.trim().is_empty() {
        return Vec::new();
    }
    let mut values = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut had_quotes = false;
    for character in inner.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        match character {
            '\\' if quoted => escaped = true,
            '"' => {
                quoted = !quoted;
                had_quotes = true;
            }
            ',' if !quoted => {
                values.push(trim_array_element(&current, had_quotes));
                current.clear();
                had_quotes = false;
            }
            other => current.push(other),
        }
    }
    values.push(trim_array_element(&current, had_quotes));
    values
}

fn trim_array_element(value: &str, quoted: bool) -> String {
    if quoted {
        value.to_owned()
    } else {
        value.trim().to_owned()
    }
}

/// Extracts a text datum as a list of values.
fn text_list(value: &Datum) -> Option<Vec<String>> {
    match value {
        Datum::Text(text) => Some(parse_text_array_literal(text)),
        Datum::Array(items) => items
            .iter()
            .map(|item| match item {
                Datum::Text(text) => Some(text.clone()),
                Datum::Null => Some(String::new()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// Extracts an integer-like value from a variadic argument.
fn datum_i64(value: &Datum) -> Option<i64> {
    match value {
        Datum::Int2(value) => Some(i64::from(*value)),
        Datum::Int4(value) => Some(i64::from(*value)),
        Datum::Int8(value) => Some(*value),
        Datum::Oid(value) => Some(i64::from(*value)),
        Datum::Numeric(value) => value.to_string().parse::<i64>().ok(),
        Datum::Text(value) => value.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Extracts a floating-point value from a variadic argument.
fn datum_f64(value: &Datum) -> Option<f64> {
    match value {
        Datum::Float4(value) => Some(f64::from(*value)),
        Datum::Float8(value) => Some(*value),
        Datum::Int2(value) => Some(f64::from(*value)),
        Datum::Int4(value) => Some(f64::from(*value)),
        Datum::Int8(value) => Some(*value as f64),
        Datum::Numeric(value) => value.to_string().parse::<f64>().ok(),
        Datum::Text(value) => value.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Extracts a float array from a variadic argument.
fn datum_f64_array(value: &Datum) -> Option<Vec<f64>> {
    match value {
        Datum::Array(items) => items.iter().map(datum_f64).collect(),
        Datum::Text(text) => parse_text_array_literal(text)
            .into_iter()
            .map(|item| item.parse::<f64>().ok())
            .collect(),
        _ => None,
    }
}

/// Expands variadic name/value arguments into pairs.
///
/// A single array argument is accepted as either a list of `name=value`
/// strings or an alternating `name, value` list.
fn expand_variadic_pairs(args: &[Datum]) -> Result<Vec<(String, Datum)>, FuncError> {
    if args.len() == 1
        && let Datum::Array(items) = &args[0]
    {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let all_text = items.iter().all(|item| matches!(item, Datum::Text(_)));
        if all_text
            && items
                .iter()
                .all(|item| matches!(item, Datum::Text(text) if text.contains('=')))
        {
            let mut pairs = Vec::with_capacity(items.len());
            for item in items {
                let Datum::Text(text) = item else {
                    unreachable!("checked all_text");
                };
                let (name, value) = text.split_once('=').ok_or_else(|| {
                    runtime_error("22023", "variadic arguments must be name/value pairs")
                })?;
                pairs.push((
                    name.trim().to_owned(),
                    Datum::Text(value.trim().to_owned()),
                ));
            }
            return Ok(pairs);
        }
        if items.len() % 2 != 0 {
            return Err(runtime_error(
                "22023",
                "variadic arguments must be name/value pairs",
            ));
        }
        let mut pairs = Vec::with_capacity(items.len() / 2);
        for pair in items.chunks(2) {
            let Datum::Text(name) = &pair[0] else {
                return Err(runtime_error(
                    "22023",
                    "name at variadic position has type unknown, expected type text",
                ));
            };
            pairs.push((name.clone(), pair[1].clone()));
        }
        return Ok(pairs);
    }
    if args.len() % 2 != 0 {
        return Err(runtime_error(
            "22023",
            "variadic arguments must be name/value pairs",
        ));
    }
    let mut pairs = Vec::with_capacity(args.len() / 2);
    for (index, pair) in args.chunks(2).enumerate() {
        let name = match &pair[0] {
            Datum::Text(name) => name.clone(),
            Datum::Null => {
                return Err(runtime_error(
                    "22023",
                    format!("name at variadic position {} is null", index * 2 + 1),
                ));
            }
            other => {
                return Err(runtime_error(
                    "22023",
                    format!(
                        "name at variadic position {} has type {}, expected type text",
                        index * 2 + 1,
                        other.type_name()
                    ),
                ));
            }
        };
        if matches!(pair[1], Datum::Null) {
            continue;
        }
        pairs.push((name, pair[1].clone()));
    }
    Ok(pairs)
}

/// Extracts a relation target from a `regclass`/OID argument.
fn relation_target_from_oid(value: &Datum) -> Result<RelationTarget, FuncError> {
    oid_value(value)
        .map(RelationTarget::Oid)
        .ok_or_else(|| wrong_type("regclass", Some(value)))
}

// -- Extension helpers -------------------------------------------------------

/// `pg_available_extension_versions()`.
fn pg_available_extension_versions(_: &[Datum]) -> Result<Datum, FuncError> {
    dispatch(
        CatalogExtrasRequest::AvailableExtensionVersions,
        empty_rows(),
    )
}

/// `pg_extension_update_paths(name)`.
fn pg_extension_update_paths(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = text_arg(args, 0)?;
    dispatch(
        CatalogExtrasRequest::ExtensionUpdatePaths { name },
        empty_rows(),
    )
}

/// `pg_extension_config_dump(regclass, text)`.
fn pg_extension_config_dump(args: &[Datum]) -> Result<Datum, FuncError> {
    let table_oid = match args.first() {
        Some(value) if !matches!(value, Datum::Null) => {
            oid_value(value).ok_or_else(|| wrong_type("regclass", Some(value)))?
        }
        _ => return Err(runtime_error(
            "22023",
            "argument \"tableoid\" must not be null",
        )),
    };
    let condition = required_text_arg(args, 1, "wherecond")?;
    dispatch(
        CatalogExtrasRequest::ExtensionConfigDump {
            table_oid,
            condition,
        },
        Datum::Null,
    )
}

// -- Cursor helpers ----------------------------------------------------------

/// `pg_cursor()`: one row per open cursor in the current session.
fn pg_cursor(_: &[Datum]) -> Result<Datum, FuncError> {
    let cursors = session_context()
        .map(|context| context.cursors)
        .unwrap_or_default();
    let rows = cursors
        .iter()
        .map(|cursor| {
            let seconds = i64::try_from(cursor.creation_time).unwrap_or(i64::MAX);
            let micros = seconds
                .saturating_sub(POSTGRES_EPOCH_UNIX_SECONDS)
                .saturating_mul(1_000_000);
            composite_row(&[
                Datum::Text(cursor.name.clone()),
                Datum::Text(cursor.statement.clone()),
                Datum::Bool(cursor.is_holdable),
                Datum::Bool(cursor.is_binary),
                Datum::Bool(cursor.is_scrollable),
                Datum::TimestampTz(TimestampTz::from_micros(micros)),
            ])
        })
        .collect();
    Ok(Datum::Array(rows))
}

// -- Statistics manipulation ------------------------------------------------

/// `pg_clear_relation_stats(schemaname text, relname text)`.
fn pg_clear_relation_stats_named(args: &[Datum]) -> Result<Datum, FuncError> {
    let schema = required_text_arg(args, 0, "relation")?;
    let name = required_text_arg(args, 1, "relation")?;
    dispatch(
        CatalogExtrasRequest::ClearRelationStats {
            target: RelationTarget::Name {
                schema: Some(schema),
                name,
            },
        },
        Datum::Null,
    )
}

/// `pg_clear_relation_stats(relation)` convenience form.
fn pg_clear_relation_stats_oid(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = relation_target_arg(args, 0)?;
    dispatch(
        CatalogExtrasRequest::ClearRelationStats { target },
        Datum::Null,
    )
}

/// `pg_clear_attribute_stats(schemaname text, relname text, attname text,
/// inherited boolean)`.
fn pg_clear_attribute_stats_named(args: &[Datum]) -> Result<Datum, FuncError> {
    let schema = required_text_arg(args, 0, "relation")?;
    let name = required_text_arg(args, 1, "relation")?;
    let attname = required_text_arg(args, 2, "attname")?;
    let inherited = required_bool_arg(args, 3, "inherited")?;
    dispatch(
        CatalogExtrasRequest::ClearAttributeStats {
            target: RelationTarget::Name {
                schema: Some(schema),
                name,
            },
            attname: Some(attname),
            attnum: None,
            inherited,
        },
        Datum::Null,
    )
}

/// `pg_clear_attribute_stats(relation, attnum)` convenience form.
fn pg_clear_attribute_stats_oid(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = relation_target_arg(args, 0)?;
    let attnum = int2_arg(args, 1)?;
    dispatch(
        CatalogExtrasRequest::ClearAttributeStats {
            target,
            attname: None,
            attnum: Some(attnum),
            inherited: false,
        },
        Datum::Null,
    )
}

/// Parses the relation-statistics fields from name/value pairs.
fn parse_relation_stats_pairs(
    pairs: &[(String, Datum)],
) -> Result<(Option<String>, Option<String>, RelationStatsArgs), FuncError> {
    let mut schemaname = None;
    let mut relname = None;
    let mut args = RelationStatsArgs {
        all_valid: true,
        ..RelationStatsArgs::default()
    };
    for (name, value) in pairs {
        match name.to_ascii_lowercase().as_str() {
            "schemaname" => {
                if let Datum::Text(text) = value {
                    schemaname = Some(text.clone());
                } else {
                    args.all_valid = false;
                }
            }
            "relname" => {
                if let Datum::Text(text) = value {
                    relname = Some(text.clone());
                } else {
                    args.all_valid = false;
                }
            }
            "version" => {}
            "relpages" => match datum_i64(value).and_then(|v| i32::try_from(v).ok()) {
                Some(v) if v >= 0 => args.relpages = Some(v),
                _ => args.all_valid = false,
            },
            "reltuples" => match datum_f64(value) {
                Some(v) if v >= -1.0 => args.reltuples = Some(v as f32),
                _ => args.all_valid = false,
            },
            "relallvisible" => match datum_i64(value).and_then(|v| i32::try_from(v).ok()) {
                Some(v) if v >= 0 => args.relallvisible = Some(v),
                _ => args.all_valid = false,
            },
            "relallfrozen" => match datum_i64(value).and_then(|v| i32::try_from(v).ok()) {
                Some(v) if v >= 0 => args.relallfrozen = Some(v),
                _ => args.all_valid = false,
            },
            _ => args.all_valid = false,
        }
    }
    Ok((schemaname, relname, args))
}

/// Requires `schemaname` and `relname` and builds the relation target.
fn named_relation_target(
    schemaname: Option<String>,
    relname: Option<String>,
) -> Result<RelationTarget, FuncError> {
    let schema = schemaname.ok_or_else(|| {
        runtime_error("22023", "argument \"schemaname\" must not be null")
    })?;
    let name = relname.ok_or_else(|| {
        runtime_error("22023", "argument \"relname\" must not be null")
    })?;
    Ok(RelationTarget::Name {
        schema: Some(schema),
        name,
    })
}

/// `pg_restore_relation_stats(VARIADIC "any")`.
fn pg_restore_relation_stats_variadic(args: &[Datum]) -> Result<Datum, FuncError> {
    let pairs = expand_variadic_pairs(args)?;
    let (schemaname, relname, args) = parse_relation_stats_pairs(&pairs)?;
    let target = named_relation_target(schemaname, relname)?;
    dispatch(
        CatalogExtrasRequest::RestoreRelationStats { target, args },
        Datum::Bool(false),
    )
}

/// `pg_restore_relation_stats(relation, text[])` convenience form.
fn pg_restore_relation_stats_oid_array(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = relation_target_from_oid(args.first().ok_or_else(|| wrong_type("regclass", None))?)?;
    let pair_items = text_array_arg(args, 1)?;
    let pairs = expand_variadic_pairs(&[Datum::Array(
        pair_items.into_iter().map(Datum::Text).collect(),
    )])?;
    let (_, _, stats_args) = parse_relation_stats_pairs(&pairs)?;
    dispatch(
        CatalogExtrasRequest::RestoreRelationStats {
            target,
            args: stats_args,
        },
        Datum::Bool(false),
    )
}

/// Parses attribute-statistics fields from name/value pairs.
fn parse_attribute_stats_pairs(
    pairs: &[(String, Datum)],
) -> Result<(Option<String>, Option<String>, Option<String>, Option<i16>, Option<bool>, AttributeStatsArgs), FuncError> {
    let mut schemaname = None;
    let mut relname = None;
    let mut attname = None;
    let mut attnum = None;
    let mut inherited = None;
    let mut args = AttributeStatsArgs {
        all_valid: true,
        ..AttributeStatsArgs::default()
    };
    for (name, value) in pairs {
        match name.to_ascii_lowercase().as_str() {
            "schemaname" => {
                if let Datum::Text(text) = value {
                    schemaname = Some(text.clone());
                } else {
                    args.all_valid = false;
                }
            }
            "relname" => {
                if let Datum::Text(text) = value {
                    relname = Some(text.clone());
                } else {
                    args.all_valid = false;
                }
            }
            "attname" => {
                if let Datum::Text(text) = value {
                    attname = Some(text.clone());
                } else {
                    args.all_valid = false;
                }
            }
            "attnum" => match datum_i64(value).and_then(|v| i16::try_from(v).ok()) {
                Some(v) => attnum = Some(v),
                None => args.all_valid = false,
            },
            "inherited" => match value {
                Datum::Bool(flag) => inherited = Some(*flag),
                Datum::Text(text) if text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("t") => {
                    inherited = Some(true);
                }
                Datum::Text(text) if text.eq_ignore_ascii_case("false") || text.eq_ignore_ascii_case("f") => {
                    inherited = Some(false);
                }
                _ => args.all_valid = false,
            },
            "version" => {}
            "null_frac" => match datum_f64(value) {
                Some(v) => args.null_frac = Some(v),
                None => args.all_valid = false,
            },
            "avg_width" => match datum_i64(value).and_then(|v| i32::try_from(v).ok()) {
                Some(v) => args.avg_width = Some(v),
                None => args.all_valid = false,
            },
            "n_distinct" => match datum_f64(value) {
                Some(v) => args.n_distinct = Some(v),
                None => args.all_valid = false,
            },
            "most_common_vals" => match text_list(value) {
                Some(values) => args.most_common_vals = Some(values),
                None => args.all_valid = false,
            },
            "most_common_freqs" => match datum_f64_array(value) {
                Some(values) => args.most_common_freqs = Some(values),
                None => args.all_valid = false,
            },
            "histogram_bounds" => match text_list(value) {
                Some(values) => args.histogram_bounds = Some(values),
                None => args.all_valid = false,
            },
            "correlation" => match datum_f64(value) {
                Some(v) => args.correlation = Some(v),
                None => args.all_valid = false,
            },
            "most_common_elems"
            | "most_common_elem_freqs"
            | "elem_count_histogram"
            | "range_length_histogram"
            | "range_empty_frac"
            | "range_bounds_histogram" => {
                args.all_valid = false;
            }
            _ => args.all_valid = false,
        }
    }
    Ok((
        schemaname,
        relname,
        attname,
        attnum,
        inherited,
        args,
    ))
}

/// Validates the column selector shared by the attribute statistics
/// functions.
fn attribute_selector(
    attname: Option<String>,
    attnum: Option<i16>,
) -> Result<(Option<String>, Option<i16>), FuncError> {
    match (attname, attnum) {
        (Some(_), Some(_)) => Err(runtime_error(
            "22023",
            "cannot specify both \"attname\" and \"attnum\"",
        )),
        (None, None) => Err(runtime_error(
            "22023",
            "must specify either \"attname\" or \"attnum\"",
        )),
        (Some(name), None) => Ok((Some(name), None)),
        (None, Some(num)) => Ok((None, Some(num))),
    }
}

/// `pg_restore_attribute_stats(VARIADIC "any")`.
fn pg_restore_attribute_stats_variadic(args: &[Datum]) -> Result<Datum, FuncError> {
    let pairs = expand_variadic_pairs(args)?;
    let (schemaname, relname, attname, attnum, inherited, args) =
        parse_attribute_stats_pairs(&pairs)?;
    let target = named_relation_target(schemaname, relname)?;
    let (attname, attnum) = attribute_selector(attname, attnum)?;
    let inherited = inherited.ok_or_else(|| {
        runtime_error("22023", "argument \"inherited\" must not be null")
    })?;
    dispatch(
        CatalogExtrasRequest::RestoreAttributeStats {
            target,
            attname,
            attnum,
            inherited,
            args,
        },
        Datum::Bool(false),
    )
}

/// `pg_restore_attribute_stats(relation, attnum, text[])` convenience form.
fn pg_restore_attribute_stats_oid_array(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = relation_target_from_oid(args.first().ok_or_else(|| wrong_type("regclass", None))?)?;
    let attnum = int2_arg(args, 1)?;
    let pair_items = text_array_arg(args, 2)?;
    let pairs = expand_variadic_pairs(&[Datum::Array(
        pair_items.into_iter().map(Datum::Text).collect(),
    )])?;
    let (_, _, _, _, _, stats_args) = parse_attribute_stats_pairs(&pairs)?;
    dispatch(
        CatalogExtrasRequest::RestoreAttributeStats {
            target,
            attname: None,
            attnum: Some(attnum),
            inherited: false,
            args: stats_args,
        },
        Datum::Bool(false),
    )
}

// -- Object addressing -------------------------------------------------------

/// `pg_identify_object(classid, objid, objsubid)`.
fn pg_identify_object(args: &[Datum]) -> Result<Datum, FuncError> {
    let classid = oid_arg(args, 0, "oid")?;
    let objid = oid_arg(args, 1, "oid")?;
    let objsubid = int4_arg(args, 2)?;
    dispatch(
        CatalogExtrasRequest::IdentifyObject {
            classid,
            objid,
            objsubid,
        },
        empty_rows(),
    )
}

/// `pg_identify_object_as_address(classid, objid, objsubid)`.
fn pg_identify_object_as_address(args: &[Datum]) -> Result<Datum, FuncError> {
    let classid = oid_arg(args, 0, "oid")?;
    let objid = oid_arg(args, 1, "oid")?;
    let objsubid = int4_arg(args, 2)?;
    dispatch(
        CatalogExtrasRequest::IdentifyObjectAsAddress {
            classid,
            objid,
            objsubid,
        },
        empty_rows(),
    )
}

/// `pg_get_object_address(type, object_names, object_args)`.
fn pg_get_object_address(args: &[Datum]) -> Result<Datum, FuncError> {
    let object_type = text_arg(args, 0)?;
    let object_names = text_array_arg(args, 1)?;
    let object_args = text_array_arg(args, 2)?;
    dispatch(
        CatalogExtrasRequest::GetObjectAddress {
            object_type,
            object_names,
            object_args,
        },
        empty_rows(),
    )
}

// -- Catalog foreign keys ----------------------------------------------------

/// One row of `pg_get_catalog_foreign_keys()`.
struct CatalogForeignKey {
    fktable: &'static str,
    fkcols: &'static [&'static str],
    pktable: &'static str,
    pkcols: &'static [&'static str],
    is_array: bool,
    is_opt: bool,
}

/// Foreign-key relationships among the system catalogs in
/// `rusty_catalog::system::SYSTEM_RELATIONS`.
const CATALOG_FOREIGN_KEYS: &[CatalogForeignKey] = &[
    CatalogForeignKey { fktable: "pg_tablespace", fkcols: &["spcowner"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_shdepend", fkcols: &["dbid"], pktable: "pg_database", pkcols: &["oid"], is_array: false, is_opt: true },
    CatalogForeignKey { fktable: "pg_type", fkcols: &["typnamespace"], pktable: "pg_namespace", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_type", fkcols: &["typelem"], pktable: "pg_type", pkcols: &["oid"], is_array: false, is_opt: true },
    CatalogForeignKey { fktable: "pg_type", fkcols: &["typarray"], pktable: "pg_type", pkcols: &["oid"], is_array: false, is_opt: true },
    CatalogForeignKey { fktable: "pg_attribute", fkcols: &["attrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_attribute", fkcols: &["atttypid"], pktable: "pg_type", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_proc", fkcols: &["pronamespace"], pktable: "pg_namespace", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_proc", fkcols: &["proowner"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_class", fkcols: &["relnamespace"], pktable: "pg_namespace", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_class", fkcols: &["relowner"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_class", fkcols: &["relam"], pktable: "pg_am", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_auth_members", fkcols: &["roleid"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_auth_members", fkcols: &["member"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_auth_members", fkcols: &["grantor"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_database", fkcols: &["datdba"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_attrdef", fkcols: &["adrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_constraint", fkcols: &["connamespace"], pktable: "pg_namespace", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_constraint", fkcols: &["conrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: true },
    CatalogForeignKey { fktable: "pg_constraint", fkcols: &["conindid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: true },
    CatalogForeignKey { fktable: "pg_constraint", fkcols: &["confrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: true },
    CatalogForeignKey { fktable: "pg_index", fkcols: &["indexrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_index", fkcols: &["indrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_inherits", fkcols: &["inhrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_inherits", fkcols: &["inhparent"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_rewrite", fkcols: &["ev_class"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_statistic", fkcols: &["starelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_trigger", fkcols: &["tgrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_trigger", fkcols: &["tgconstraint"], pktable: "pg_constraint", pkcols: &["oid"], is_array: false, is_opt: true },
    CatalogForeignKey { fktable: "pg_policy", fkcols: &["polrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_partitioned_table", fkcols: &["partrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_enum", fkcols: &["enumtypid"], pktable: "pg_type", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_subscription_rel", fkcols: &["srsubid"], pktable: "pg_subscription", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_subscription_rel", fkcols: &["srrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_publication_rel", fkcols: &["prpubid"], pktable: "pg_publication", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_publication_rel", fkcols: &["prrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_publication_namespace", fkcols: &["pnpubid"], pktable: "pg_publication", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_publication_namespace", fkcols: &["pnnspid"], pktable: "pg_namespace", pkcols: &["oid"], is_array: false, is_opt: false },
];

/// Additional system-catalog references, including the array-valued
/// `pg_extension.extconfig` column.
const CATALOG_FOREIGN_KEYS_EXTRA: &[CatalogForeignKey] = &[
    CatalogForeignKey { fktable: "pg_extension", fkcols: &["extowner"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_extension", fkcols: &["extnamespace"], pktable: "pg_namespace", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_extension", fkcols: &["extconfig"], pktable: "pg_class", pkcols: &["oid"], is_array: true, is_opt: true },
    CatalogForeignKey { fktable: "pg_publication", fkcols: &["pubowner"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_subscription", fkcols: &["subowner"], pktable: "pg_authid", pkcols: &["oid"], is_array: false, is_opt: false },
    CatalogForeignKey { fktable: "pg_policy", fkcols: &["polrelid"], pktable: "pg_class", pkcols: &["oid"], is_array: false, is_opt: false },
];

/// `pg_get_catalog_foreign_keys()`.
fn pg_get_catalog_foreign_keys(_: &[Datum]) -> Result<Datum, FuncError> {
    let rows = CATALOG_FOREIGN_KEYS
        .iter()
        .chain(CATALOG_FOREIGN_KEYS_EXTRA.iter())
        .map(|entry| {
            composite_row(&[
                Datum::Text(entry.fktable.to_owned()),
                Datum::Array(entry.fkcols.iter().map(|col| Datum::Text((*col).to_owned())).collect()),
                Datum::Text(entry.pktable.to_owned()),
                Datum::Array(entry.pkcols.iter().map(|col| Datum::Text((*col).to_owned())).collect()),
                Datum::Bool(entry.is_array),
                Datum::Bool(entry.is_opt),
            ])
        })
        .collect();
    Ok(Datum::Array(rows))
}

// -- File settings -----------------------------------------------------------

/// `pg_show_all_file_settings()`.
fn pg_show_all_file_settings(_: &[Datum]) -> Result<Datum, FuncError> {
    dispatch(CatalogExtrasRequest::ShowAllFileSettings, empty_rows())
}

// -- Commit timestamps -------------------------------------------------------

/// Extracts a transaction id from an argument datum.
fn xid_arg(args: &[Datum], index: usize) -> Result<Option<u32>, FuncError> {
    match args.get(index) {
        Some(Datum::Null) | None => Ok(None),
        Some(Datum::Xid(value)) => Ok(Some(value.0)),
        Some(Datum::Xid8(value)) => Ok(Some(u32::try_from(value.0).unwrap_or(u32::MAX))),
        Some(Datum::Int2(value)) => Ok(Some(u32::try_from(*value).unwrap_or(u32::MAX))),
        Some(Datum::Int4(value)) => Ok(Some(u32::try_from(*value).unwrap_or(u32::MAX))),
        Some(Datum::Int8(value)) => Ok(Some(u32::try_from(*value).unwrap_or(u32::MAX))),
        Some(Datum::Oid(value)) => Ok(Some(*value)),
        Some(Datum::Text(value)) => value.trim().parse::<u32>().map(Some).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type xid: \"{value}\""
            ))
        }),
        other => Err(wrong_type("xid", other)),
    }
}

/// `pg_xact_commit_timestamp(xid)`.
fn pg_xact_commit_timestamp(args: &[Datum]) -> Result<Datum, FuncError> {
    let Some(xid) = xid_arg(args, 0)? else {
        return Ok(Datum::Null);
    };
    dispatch(
        CatalogExtrasRequest::XactCommitTimestamp { xid },
        Datum::Null,
    )
}

/// `pg_xact_commit_timestamp_origin(xid)`.
fn pg_xact_commit_timestamp_origin(args: &[Datum]) -> Result<Datum, FuncError> {
    let Some(xid) = xid_arg(args, 0)? else {
        return Ok(Datum::Null);
    };
    dispatch(
        CatalogExtrasRequest::XactCommitTimestampOrigin { xid },
        Datum::Null,
    )
}

// -- Backup control ----------------------------------------------------------

/// Persisted state of an in-progress online backup.
struct BackupState {
    label: String,
    lsn: u64,
    timeline: u32,
    start_unix_seconds: u64,
}

/// Path of the backup-state file under the cluster data directory.
fn backup_state_path() -> Result<PathBuf, FuncError> {
    let directory = data_directory().ok_or_else(|| {
        runtime_error("55000", "no data directory is configured for backup control")
    })?;
    Ok(Path::new(&directory).join("global").join(BACKUP_STATE_FILE))
}

/// Returns whether an online backup is currently in progress.
#[must_use]
pub fn backup_in_progress() -> bool {
    backup_state_path()
        .map(|path| path.exists())
        .unwrap_or(false)
}

/// Reads the persisted backup state, if any.
fn read_backup_state() -> Result<Option<BackupState>, FuncError> {
    let path = backup_state_path()?;
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(runtime_error(
                "58030",
                format!("could not read file \"{}\": {error}", path.display()),
            ));
        }
    };
    let mut label = String::new();
    let mut lsn = 0u64;
    let mut timeline = 1u32;
    let mut start_unix_seconds = 0u64;
    for line in contents.lines() {
        if let Some(value) = line.strip_prefix("label=") {
            label = value.to_owned();
        } else if let Some(value) = line.strip_prefix("lsn=") {
            lsn = value.trim().parse::<u64>().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("timeline=") {
            timeline = value.trim().parse::<u32>().unwrap_or(1);
        } else if let Some(value) = line.strip_prefix("start=") {
            start_unix_seconds = value.trim().parse::<u64>().unwrap_or(0);
        }
    }
    Ok(Some(BackupState {
        label,
        lsn,
        timeline,
        start_unix_seconds,
    }))
}

/// Writes the backup-state file.
fn write_backup_state(state: &BackupState) -> Result<(), FuncError> {
    let path = backup_state_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            runtime_error(
                "58030",
                format!("could not create directory \"{}\": {error}", parent.display()),
            )
        })?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
        .map_err(|error| {
            runtime_error(
                "58030",
                format!("could not open file \"{}\" for writing: {error}", path.display()),
            )
        })?;
    let body = format!(
        "lsn={}\ntimeline={}\nstart={}\nlabel={}\n",
        state.lsn, state.timeline, state.start_unix_seconds, state.label
    );
    file.write_all(body.as_bytes()).map_err(|error| {
        runtime_error(
            "58030",
            format!("could not write file \"{}\": {error}", path.display()),
        )
    })?;
    file.sync_all().map_err(|error| {
        runtime_error(
            "58030",
            format!("could not sync file \"{}\": {error}", path.display()),
        )
    })?;
    Ok(())
}

/// Default `pg_backup_start(label)` form with `fast = true`.
fn pg_backup_start_default(args: &[Datum]) -> Result<Datum, FuncError> {
    let label = backup_label_arg(args)?;
    start_backup(label, true)
}

/// `pg_backup_start(label text, fast boolean)`.
fn pg_backup_start(args: &[Datum]) -> Result<Datum, FuncError> {
    let label = backup_label_arg(args)?;
    let fast = match args.get(1) {
        Some(Datum::Bool(value)) => *value,
        Some(Datum::Null) | None => true,
        other => return Err(wrong_type("boolean", other)),
    };
    start_backup(label, fast)
}

/// Validates the backup label argument.
fn backup_label_arg(args: &[Datum]) -> Result<String, FuncError> {
    match args.first() {
        Some(Datum::Text(label)) => {
            if label.contains('\n') || label.contains('\r') {
                return Err(runtime_error(
                    "22023",
                    "backup label must not contain newline characters",
                ));
            }
            Ok(label.clone())
        }
        Some(Datum::Null) | None => Err(runtime_error(
            "22023",
            "argument \"label\" must not be null",
        )),
        other => Err(wrong_type("text", other)),
    }
}

/// Starts an online backup and persists its label state.
fn start_backup(label: String, _fast: bool) -> Result<Datum, FuncError> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    if read_backup_state()?.is_some() {
        return Err(runtime_error(
            "55000",
            "a backup is already in progress in this session",
        ));
    }
    let start_unix_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let lsn = current_wal_lsn().0;
    let state = BackupState {
        label,
        lsn,
        timeline: 1,
        start_unix_seconds,
    };
    write_backup_state(&state)?;
    Ok(Datum::PgLsn(PgLsn(lsn)))
}

/// Default `pg_backup_stop()` form with `wait_for_archive = true`.
fn pg_backup_stop_default(_: &[Datum]) -> Result<Datum, FuncError> {
    stop_backup(true)
}

/// `pg_backup_stop([wait_for_archive boolean])`.
fn pg_backup_stop(args: &[Datum]) -> Result<Datum, FuncError> {
    let wait = match args.first() {
        Some(Datum::Bool(value)) => *value,
        Some(Datum::Null) | None => true,
        other => return Err(wrong_type("boolean", other)),
    };
    stop_backup(wait)
}

/// Finishes an online backup, returning `(lsn, backup_label, tablespace_map)`.
fn stop_backup(_wait_for_archive: bool) -> Result<Datum, FuncError> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(state) = read_backup_state()? else {
        return Err(runtime_error("55000", "backup is not in progress"));
    };
    let directory = data_directory().ok_or_else(|| {
        runtime_error("55000", "no data directory is configured for backup control")
    })?;
    let end_lsn = current_wal_lsn().0.max(state.lsn);
    let start_time =
        SystemTime::UNIX_EPOCH + Duration::from_secs(state.start_unix_seconds);
    let label = build_backup_label(
        &state.label,
        Lsn::new(state.lsn),
        TimelineId::new(state.timeline),
        WAL_SEGMENT_SIZE,
        start_time,
    )
    .map_err(|error| runtime_error("58030", error.to_string()))?;
    let tablespace_map = build_tablespace_map(Path::new(&directory))
        .map_err(|error| runtime_error("58030", error.to_string()))?;
    let path = backup_state_path()?;
    fs::remove_file(&path).map_err(|error| {
        runtime_error(
            "58030",
            format!("could not remove file \"{}\": {error}", path.display()),
        )
    })?;
    let row = composite_row(&[
        Datum::PgLsn(PgLsn(end_lsn)),
        Datum::Text(label),
        Datum::Text(tablespace_map),
    ]);
    Ok(Datum::Array(vec![row]))
}

// -- Event trigger helpers ---------------------------------------------------

/// Builds the protocol-violation error used outside the matching trigger
/// event.
fn event_trigger_error(message: &str) -> FuncError {
    runtime_error("39P03", message.to_owned())
}

/// `pg_promote([wait boolean [, wait_seconds integer]])`: the server has no
/// recovery mode, so promotion always reports PostgreSQL's
/// "recovery is not in progress" error.
fn pg_promote(_args: &[Datum]) -> Result<Datum, FuncError> {
    if !pg_is_in_recovery() {
        return Err(runtime_error("55000", "recovery is not in progress"));
    }
    Ok(Datum::Bool(true))
}

/// Returns whether recovery is in progress; this server does not implement
/// standby recovery, so it is always false.
fn pg_is_in_recovery() -> bool {
    false
}

/// `pg_event_trigger_ddl_commands()`.
fn pg_event_trigger_ddl_commands(_: &[Datum]) -> Result<Datum, FuncError> {
    let context = event_trigger_context().ok_or_else(|| {
        event_trigger_error("pg_event_trigger_ddl_commands() can only be called in an event trigger function")
    })?;
    let rows = context
        .ddl_commands
        .iter()
        .map(|command| {
            composite_row(&[
                Datum::Oid(command.classid),
                Datum::Oid(command.objid),
                Datum::Int4(command.objsubid),
                Datum::Text(command.command_tag.clone()),
                Datum::Text(command.object_type.clone()),
                command.schema_name.clone().map_or(Datum::Null, Datum::Text),
                command
                    .object_identity
                    .clone()
                    .map_or(Datum::Null, Datum::Text),
                Datum::Bool(command.in_extension),
                Datum::Null,
            ])
        })
        .collect();
    Ok(Datum::Array(rows))
}

/// `pg_event_trigger_dropped_objects()`.
fn pg_event_trigger_dropped_objects(_: &[Datum]) -> Result<Datum, FuncError> {
    let context = event_trigger_context().ok_or_else(|| {
        event_trigger_error(
            "pg_event_trigger_dropped_objects() can only be called in a sql_drop event trigger function",
        )
    })?;
    if !context.in_sql_drop {
        return Err(event_trigger_error(
            "pg_event_trigger_dropped_objects() can only be called in a sql_drop event trigger function",
        ));
    }
    let rows = context
        .dropped_objects
        .iter()
        .map(|object| {
            composite_row(&[
                Datum::Oid(object.classid),
                Datum::Oid(object.objid),
                Datum::Int4(object.objsubid),
                Datum::Bool(object.original),
                Datum::Bool(object.normal),
                Datum::Bool(object.is_temporary),
                Datum::Text(object.object_type.clone()),
                object.schema_name.clone().map_or(Datum::Null, Datum::Text),
                object.object_name.clone().map_or(Datum::Null, Datum::Text),
                object
                    .object_identity
                    .clone()
                    .map_or(Datum::Null, Datum::Text),
                object
                    .address_names
                    .as_ref()
                    .map_or(Datum::Null, |names| {
                        Datum::Array(names.iter().cloned().map(Datum::Text).collect())
                    }),
                object
                    .address_args
                    .as_ref()
                    .map_or(Datum::Null, |args| {
                        Datum::Array(args.iter().cloned().map(Datum::Text).collect())
                    }),
            ])
        })
        .collect();
    Ok(Datum::Array(rows))
}

/// `pg_event_trigger_table_rewrite_oid()`.
fn pg_event_trigger_table_rewrite_oid(_: &[Datum]) -> Result<Datum, FuncError> {
    let context = event_trigger_context().ok_or_else(|| {
        event_trigger_error(
            "pg_event_trigger_table_rewrite_oid() can only be called in a table_rewrite event trigger function",
        )
    })?;
    let oid = context.table_rewrite_oid.ok_or_else(|| {
        event_trigger_error(
            "pg_event_trigger_table_rewrite_oid() can only be called in a table_rewrite event trigger function",
        )
    })?;
    Ok(Datum::Oid(oid))
}

/// `pg_event_trigger_table_rewrite_reason()`.
fn pg_event_trigger_table_rewrite_reason(_: &[Datum]) -> Result<Datum, FuncError> {
    let context = event_trigger_context().ok_or_else(|| {
        event_trigger_error(
            "pg_event_trigger_table_rewrite_reason() can only be called in a table_rewrite event trigger function",
        )
    })?;
    let reason = context.table_rewrite_reason.ok_or_else(|| {
        event_trigger_error(
            "pg_event_trigger_table_rewrite_reason() can only be called in a table_rewrite event trigger function",
        )
    })?;
    Ok(Datum::Int4(reason))
}
