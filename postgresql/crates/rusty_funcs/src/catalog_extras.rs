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
    OID_BOOL, OID_INT2, OID_INT4, OID_INT8, OID_NAME, OID_OID, OID_OID_ARRAY, OID_PG_LSN,
    OID_REGCLASS, OID_REGPROC, OID_REGPROCEDURE, OID_TEXT, OID_TIMESTAMPTZ, OID_VOID, OID_XID,
    OID_XID8,
};
use rusty_types::datetime::TimestampTz;
use rusty_wal::{
    ControlFile, DEFAULT_SEGMENT_SIZE, Lsn, SegmentNaming, TimelineId, WalSummarizer,
};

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
    /// `pg_available_extensions()`.
    AvailableExtensions,
    /// `pg_hba_file_rules()`.
    HbaFileRules,
    /// `pg_ident_file_mappings()`.
    IdentFileMappings,
    /// `pg_tablespace_databases(tablespace)`.
    TablespaceDatabases {
        /// Tablespace OID.
        tablespace: u32,
    },
    /// `pg_nextoid(rel, attname, oid)`.
    NextOid {
        /// System catalog relation OID.
        relation_oid: u32,
        /// OID column name.
        attname: String,
        /// Index OID on the column.
        index_oid: u32,
    },
    /// Partition key count of a hash-partitioned table.
    HashPartitionKeyCount {
        /// Parent table OID.
        parent_oid: u32,
    },
    /// `fmgr_sql_validator(funcoid)`.
    ValidateSqlFunction {
        /// Function OID.
        function_oid: u32,
    },
    /// `fmgr_internal_validator(funcoid)`.
    ValidateInternalFunction {
        /// Function OID.
        function_oid: u32,
    },
    /// `fmgr_c_validator(funcoid)`.
    ValidateCFunction {
        /// Function OID.
        function_oid: u32,
    },
    /// `amvalidate(opclassoid)`.
    AmValidate {
        /// Access method or operator class OID.
        oid: u32,
    },
    /// `row_security_active(relation)`.
    RowSecurityActive {
        /// Relation OID.
        relation_oid: u32,
    },
    /// `brin_summarize_new_values(relation)`.
    BrinSummarizeNewValues {
        /// Relation OID.
        relation_oid: u32,
    },
    /// `brin_summarize_range(relation, block)`.
    BrinSummarizeRange {
        /// Relation OID.
        relation_oid: u32,
        /// Heap block number.
        block_number: i64,
    },
    /// `brin_desummarize_range(relation, block)`.
    BrinDesummarizeRange {
        /// Relation OID.
        relation_oid: u32,
        /// Heap block number.
        block_number: i64,
    },
    /// `gin_clean_pending_list(index)`.
    GinCleanPendingList {
        /// GIN index relation OID.
        relation_oid: u32,
    },
    /// `pg_get_function_sqlbody(function_oid)`.
    GetFunctionSqlBody {
        /// Function OID.
        function_oid: u32,
    },
    /// `pg_get_partition_constraintdef(relation_oid)`.
    GetPartitionConstraintDef {
        /// Relation OID.
        relation_oid: u32,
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

/// Provider for index-maintenance requests that need mutable engine state.
///
/// This is a thread-local, non-`Send` callback installed by the engine while
/// evaluating a statement on the engine thread.
pub type IndexMaintenanceProvider = std::rc::Rc<dyn Fn(&CatalogExtrasRequest) -> Result<Datum, FuncError>>;

thread_local! {
    /// Per-thread index-maintenance provider installed by the engine.
    static INDEX_MAINTENANCE_PROVIDER: RefCell<Option<IndexMaintenanceProvider>> =
        const { RefCell::new(None) };
}

/// Installs the index-maintenance provider for the current thread.
pub fn set_index_maintenance_provider(
    provider: Option<IndexMaintenanceProvider>,
) -> Option<IndexMaintenanceProvider> {
    INDEX_MAINTENANCE_PROVIDER.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), provider))
}

fn dispatch_index(request: CatalogExtrasRequest, fallback: Datum) -> Result<Datum, FuncError> {
    if let Some(provider) = INDEX_MAINTENANCE_PROVIDER.with(|slot| slot.borrow().clone()) {
        return provider(&request);
    }
    // Fall back to the regular catalog extras provider (returns NULL/default).
    dispatch(request, fallback)
}

/// Returns whether row-level security is active for `relation_oid`.
pub fn row_security_active_relation(relation_oid: u32) -> Result<Datum, FuncError> {
    dispatch(
        CatalogExtrasRequest::RowSecurityActive { relation_oid },
        Datum::Bool(false),
    )
}

/// Summarizes new BRIN ranges for `relation_oid`.
pub fn brin_summarize_new_values_relation(relation_oid: u32) -> Result<Datum, FuncError> {
    dispatch_index(
        CatalogExtrasRequest::BrinSummarizeNewValues { relation_oid },
        Datum::Int4(0),
    )
}

/// Summarizes the BRIN range containing `block_number`.
pub fn brin_summarize_range_relation(
    relation_oid: u32,
    block_number: i64,
) -> Result<Datum, FuncError> {
    dispatch_index(
        CatalogExtrasRequest::BrinSummarizeRange {
            relation_oid,
            block_number,
        },
        Datum::Int8(0),
    )
}

/// Desummarizes the BRIN range containing `block_number`.
pub fn brin_desummarize_range_relation(
    relation_oid: u32,
    block_number: i64,
) -> Result<Datum, FuncError> {
    dispatch_index(
        CatalogExtrasRequest::BrinDesummarizeRange {
            relation_oid,
            block_number,
        },
        Datum::Bool(false),
    )
}

/// Cleans the GIN pending list for `relation_oid`.
pub fn gin_clean_pending_list_relation(relation_oid: u32) -> Result<Datum, FuncError> {
    dispatch_index(
        CatalogExtrasRequest::GinCleanPendingList { relation_oid },
        Datum::Int8(0),
    )
}

/// Returns the SQL body of `function_oid` when available.
pub fn pg_get_function_sqlbody_oid(function_oid: u32) -> Result<Datum, FuncError> {
    dispatch(
        CatalogExtrasRequest::GetFunctionSqlBody { function_oid },
        Datum::Null,
    )
}

/// Returns the partition constraint expression for `relation_oid`.
pub fn pg_get_partition_constraintdef_oid(relation_oid: u32) -> Result<Datum, FuncError> {
    dispatch(
        CatalogExtrasRequest::GetPartitionConstraintDef { relation_oid },
        Datum::Null,
    )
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

    register_function(
        registry,
        "pg_available_extensions",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_available_extensions,
    )?;
    register_function(
        registry,
        "pg_hba_file_rules",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_hba_file_rules,
    )?;
    register_function(
        registry,
        "pg_ident_file_mappings",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_ident_file_mappings,
    )?;
    register_function(
        registry,
        "pg_tablespace_databases",
        &[OID_OID],
        OID_OID_ARRAY,
        Volatility::Stable,
        true,
        pg_tablespace_databases,
    )?;
    register_function(
        registry,
        "pg_tablespace_databases",
        &[OID_INT4],
        OID_OID_ARRAY,
        Volatility::Stable,
        true,
        pg_tablespace_databases,
    )?;

    for args in NEXT_OID_SIGNATURES {
        register_function(
            registry,
            "pg_nextoid",
            args,
            OID_OID,
            Volatility::Volatile,
            true,
            pg_nextoid,
        )?;
    }

    for args in SATISFIES_HASH_PARTITION_SIGNATURES {
        register_function(
            registry,
            "satisfies_hash_partition",
            args,
            OID_BOOL,
            Volatility::Volatile,
            false,
            satisfies_hash_partition,
        )?;
    }

    for args in FDW_VALIDATOR_SIGNATURES {
        register_function(
            registry,
            "postgresql_fdw_validator",
            args,
            OID_BOOL,
            Volatility::Stable,
            false,
            postgresql_fdw_validator,
        )?;
    }

    for args in VALIDATOR_SIGNATURES {
        register_function(
            registry,
            "fmgr_sql_validator",
            args,
            OID_VOID,
            Volatility::Stable,
            false,
            fmgr_sql_validator,
        )?;
        register_function(
            registry,
            "fmgr_internal_validator",
            args,
            OID_VOID,
            Volatility::Stable,
            false,
            fmgr_internal_validator,
        )?;
        register_function(
            registry,
            "fmgr_c_validator",
            args,
            OID_VOID,
            Volatility::Stable,
            false,
            fmgr_c_validator,
        )?;
    }

    register_function(
        registry,
        "amvalidate",
        &[OID_OID],
        OID_BOOL,
        Volatility::Volatile,
        true,
        amvalidate,
    )?;
    register_function(
        registry,
        "amvalidate",
        &[OID_INT4],
        OID_BOOL,
        Volatility::Volatile,
        true,
        amvalidate,
    )?;

    register_function(
        registry,
        "pg_available_wal_summaries",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_available_wal_summaries,
    )?;
    for args in WAL_SUMMARY_CONTENTS_SIGNATURES {
        register_function(
            registry,
            "pg_wal_summary_contents",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            true,
            pg_wal_summary_contents,
        )?;
    }
    register_function(
        registry,
        "pg_get_wal_summarizer_state",
        &[],
        OID_TEXT_ARRAY,
        Volatility::Volatile,
        true,
        pg_get_wal_summarizer_state,
    )?;
    for (name, function) in [
        (
            "pg_get_wal_resource_managers",
            pg_get_wal_resource_managers as fn(&[Datum]) -> Result<Datum, FuncError>,
        ),
        ("pg_get_loaded_modules", pg_get_loaded_modules),
        ("pg_get_aios", pg_get_aios),
        ("pg_get_backend_memory_contexts", pg_get_backend_memory_contexts),
        ("pg_get_shmem_allocations", pg_get_shmem_allocations),
        ("pg_get_shmem_allocations_numa", pg_get_shmem_allocations_numa),
    ] {
        register_function(
            registry,
            name,
            &[],
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            true,
            function,
        )?;
    }
    Ok(())
}

const NEXT_OID_SIGNATURES: [&[u32]; 4] = [
    &[OID_REGCLASS, OID_NAME, OID_REGCLASS],
    &[OID_REGCLASS, OID_NAME, OID_OID],
    &[OID_OID, OID_NAME, OID_OID],
    &[OID_OID, OID_NAME, OID_REGCLASS],
];

const SATISFIES_HASH_PARTITION_SIGNATURES: [&[u32]; 2] = [
    &[OID_REGCLASS, OID_INT4, OID_INT4, OID_ANY],
    &[OID_OID, OID_INT4, OID_INT4, OID_ANY],
];

const FDW_VALIDATOR_SIGNATURES: [&[u32]; 3] = [
    &[OID_TEXT_ARRAY, OID_OID],
    &[OID_TEXT_ARRAY, OID_REGCLASS],
    &[OID_TEXT_ARRAY, OID_INT4],
];

const VALIDATOR_SIGNATURES: [&[u32]; 6] = [
    &[OID_OID],
    &[OID_INT4],
    &[OID_INT8],
    &[OID_REGPROC],
    &[OID_REGPROCEDURE],
    &[OID_TEXT],
];

const WAL_SUMMARY_CONTENTS_SIGNATURES: [&[u32]; 4] = [
    &[OID_PG_LSN, OID_PG_LSN, OID_OID],
    &[OID_PG_LSN, OID_PG_LSN, OID_INT8],
    &[OID_PG_LSN, OID_PG_LSN, OID_INT4],
    &[OID_PG_LSN, OID_PG_LSN, OID_TEXT],
];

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

// -- Catalog function counterparts -------------------------------------------

/// `pg_available_extensions()`: `(name, default_version, comment)` per
/// available extension.
fn pg_available_extensions(_: &[Datum]) -> Result<Datum, FuncError> {
    dispatch(
        CatalogExtrasRequest::AvailableExtensions,
        empty_rows(),
    )
}

/// `pg_hba_file_rules()`: `(line_number, type, database, user_name, address,
/// netmask, auth_method, options, error)` per HBA rule.
fn pg_hba_file_rules(_: &[Datum]) -> Result<Datum, FuncError> {
    dispatch(CatalogExtrasRequest::HbaFileRules, empty_rows())
}

/// `pg_ident_file_mappings()`: `(line_number, map_name, sys_name,
/// pg_user_name, error)` per ident mapping.
fn pg_ident_file_mappings(_: &[Datum]) -> Result<Datum, FuncError> {
    dispatch(CatalogExtrasRequest::IdentFileMappings, empty_rows())
}

/// `pg_tablespace_databases(tablespace oid)`: database OIDs with objects in
/// the tablespace.
fn pg_tablespace_databases(args: &[Datum]) -> Result<Datum, FuncError> {
    let tablespace = oid_arg(args, 0, "oid")?;
    dispatch(
        CatalogExtrasRequest::TablespaceDatabases { tablespace },
        Datum::Array(Vec::new()),
    )
}

/// `pg_nextoid(rel regclass, attname name, index_oid regclass)`: next OID for
/// a catalog column.
fn pg_nextoid(args: &[Datum]) -> Result<Datum, FuncError> {
    let relation_oid = match args.first() {
        Some(Datum::Null) | None => {
            return Err(runtime_error("22023", "argument \"rel\" must not be null"));
        }
        Some(value) => oid_value(value).ok_or_else(|| wrong_type("regclass", Some(value)))?,
    };
    let attname = match args.get(1) {
        Some(Datum::Text(value)) => value.clone(),
        Some(Datum::Null) | None => {
            return Err(runtime_error(
                "22023",
                "argument \"attname\" must not be null",
            ));
        }
        Some(value) => return Err(wrong_type("name", Some(value))),
    };
    let index_oid = match args.get(2) {
        Some(Datum::Null) | None => {
            return Err(runtime_error("22023", "argument \"oid\" must not be null"));
        }
        Some(value) => oid_value(value).ok_or_else(|| wrong_type("regclass", Some(value)))?,
    };
    dispatch(
        CatalogExtrasRequest::NextOid {
            relation_oid,
            attname,
            index_oid,
        },
        Datum::Oid(0),
    )
}

/// The seed PostgreSQL mixes into partition-key hashes.
const HASH_PARTITION_SEED: u64 = 0x7A5B_2236_7996_DCFD;

/// PostgreSQL's `hash_combine64`.
fn hash_combine64(a: u64, b: u64) -> u64 {
    a ^ b
        .wrapping_add(0x49a0_f4dd_15e5_a8e3)
        .wrapping_add(a << 54)
        .wrapping_add(a >> 7)
}

/// `satisfies_hash_partition(parent oid, modulus int4, remainder int4,
/// VARIADIC key "any")`: whether the key hashes to `remainder` modulo
/// `modulus`.
fn satisfies_hash_partition(args: &[Datum]) -> Result<Datum, FuncError> {
    if args.len() < 3
        || matches!(args[0], Datum::Null)
        || matches!(args[1], Datum::Null)
        || matches!(args[2], Datum::Null)
    {
        return Ok(Datum::Bool(false));
    }
    let parent_oid =
        oid_value(&args[0]).ok_or_else(|| wrong_type("oid", args.first()))?;
    let modulus = int4_arg(args, 1)?;
    let remainder = int4_arg(args, 2)?;
    if modulus <= 0 {
        return Err(runtime_error(
            "22023",
            "modulus for hash partition must be an integer value greater than zero",
        ));
    }
    if remainder < 0 {
        return Err(runtime_error(
            "22023",
            "remainder for hash partition must be an integer value greater than or equal to zero",
        ));
    }
    if remainder >= modulus {
        return Err(runtime_error(
            "22023",
            "remainder for hash partition must be less than modulus",
        ));
    }
    let key_count = match dispatch(
        CatalogExtrasRequest::HashPartitionKeyCount { parent_oid },
        Datum::Int4(0),
    )? {
        Datum::Int4(value) => value,
        Datum::Int8(value) => i32::try_from(value).unwrap_or(i32::MAX),
        Datum::Oid(value) => i32::try_from(value).unwrap_or(i32::MAX),
        _ => 0,
    };
    let key_values = &args[3..];
    if i32::try_from(key_values.len()).unwrap_or(i32::MAX) != key_count {
        return Err(runtime_error(
            "22023",
            format!(
                "number of partitioning columns ({key_count}) does not match number of partition keys provided ({})",
                key_values.len()
            ),
        ));
    }
    let mut row_hash = 0u64;
    for value in key_values {
        if value.is_null() {
            continue;
        }
        let element_hash = crate::hash::hash_datum_extended(value, HASH_PARTITION_SEED)?;
        row_hash = hash_combine64(row_hash, element_hash);
    }
    Ok(Datum::Bool(
        row_hash % u64::from(modulus as u32) == u64::from(remainder as u32),
    ))
}

/// OIDs of the catalogs whose option context is understood by
/// `postgresql_fdw_validator`.
const FOREIGN_SERVER_RELATION_OID: u32 = 1417;
const USER_MAPPING_RELATION_OID: u32 = 1418;
const FOREIGN_TABLE_RELATION_OID: u32 = 3113;

/// Connection options accepted by `postgresql_fdw_validator` and the catalog
/// context each one belongs to.
const LIBPQ_CONNINFO_OPTIONS: &[(&str, u32)] = &[
    ("authtype", FOREIGN_SERVER_RELATION_OID),
    ("service", FOREIGN_SERVER_RELATION_OID),
    ("user", USER_MAPPING_RELATION_OID),
    ("password", USER_MAPPING_RELATION_OID),
    ("passfile", FOREIGN_SERVER_RELATION_OID),
    ("connect_timeout", FOREIGN_SERVER_RELATION_OID),
    ("dbname", FOREIGN_SERVER_RELATION_OID),
    ("host", FOREIGN_SERVER_RELATION_OID),
    ("hostaddr", FOREIGN_SERVER_RELATION_OID),
    ("port", FOREIGN_SERVER_RELATION_OID),
    ("tty", FOREIGN_SERVER_RELATION_OID),
    ("options", FOREIGN_SERVER_RELATION_OID),
    ("application_name", FOREIGN_SERVER_RELATION_OID),
    ("keepalives", FOREIGN_SERVER_RELATION_OID),
    ("keepalives_idle", FOREIGN_SERVER_RELATION_OID),
    ("keepalives_interval", FOREIGN_SERVER_RELATION_OID),
    ("keepalives_count", FOREIGN_SERVER_RELATION_OID),
    ("tcp_user_timeout", FOREIGN_SERVER_RELATION_OID),
    ("requiressl", FOREIGN_SERVER_RELATION_OID),
    ("sslmode", FOREIGN_SERVER_RELATION_OID),
    ("sslnegotiation", FOREIGN_SERVER_RELATION_OID),
    ("sslcompression", FOREIGN_SERVER_RELATION_OID),
    ("sslcert", FOREIGN_SERVER_RELATION_OID),
    ("sslkey", FOREIGN_SERVER_RELATION_OID),
    ("sslcertmode", FOREIGN_SERVER_RELATION_OID),
    ("sslrootcert", FOREIGN_SERVER_RELATION_OID),
    ("sslcrl", FOREIGN_SERVER_RELATION_OID),
    ("sslcrldir", FOREIGN_SERVER_RELATION_OID),
    ("sslsni", FOREIGN_SERVER_RELATION_OID),
    ("requirepeer", FOREIGN_SERVER_RELATION_OID),
    ("require_auth", FOREIGN_SERVER_RELATION_OID),
    ("min_protocol_version", FOREIGN_SERVER_RELATION_OID),
    ("max_protocol_version", FOREIGN_SERVER_RELATION_OID),
    ("ssl_min_protocol_version", FOREIGN_SERVER_RELATION_OID),
    ("ssl_max_protocol_version", FOREIGN_SERVER_RELATION_OID),
    ("gssencmode", FOREIGN_SERVER_RELATION_OID),
    ("krbsrvname", FOREIGN_SERVER_RELATION_OID),
    ("gsslib", FOREIGN_SERVER_RELATION_OID),
    ("gssdelegation", FOREIGN_SERVER_RELATION_OID),
    ("target_session_attrs", FOREIGN_SERVER_RELATION_OID),
    ("load_balance_hosts", FOREIGN_SERVER_RELATION_OID),
    ("channel_binding", FOREIGN_SERVER_RELATION_OID),
    ("sslpassword", USER_MAPPING_RELATION_OID),
    ("sslcert", USER_MAPPING_RELATION_OID),
    ("sslkey", USER_MAPPING_RELATION_OID),
    ("gssdelegation", USER_MAPPING_RELATION_OID),
];

/// Options accepted by the postgres_fdw extension on servers, user mappings
/// and foreign tables in addition to the core libpq connection options.
const POSTGRES_FDW_OPTIONS: &[(&str, u32)] = &[
    ("use_remote_estimate", FOREIGN_SERVER_RELATION_OID),
    ("use_remote_estimate", FOREIGN_TABLE_RELATION_OID),
    ("fdw_startup_cost", FOREIGN_SERVER_RELATION_OID),
    ("fdw_tuple_cost", FOREIGN_SERVER_RELATION_OID),
    ("extensions", FOREIGN_SERVER_RELATION_OID),
    ("updatable", FOREIGN_SERVER_RELATION_OID),
    ("updatable", FOREIGN_TABLE_RELATION_OID),
    ("truncatable", FOREIGN_SERVER_RELATION_OID),
    ("truncatable", FOREIGN_TABLE_RELATION_OID),
    ("fetch_size", FOREIGN_SERVER_RELATION_OID),
    ("fetch_size", FOREIGN_TABLE_RELATION_OID),
    ("batch_size", FOREIGN_SERVER_RELATION_OID),
    ("batch_size", FOREIGN_TABLE_RELATION_OID),
    ("async_capable", FOREIGN_SERVER_RELATION_OID),
    ("async_capable", FOREIGN_TABLE_RELATION_OID),
    ("parallel_commit", FOREIGN_SERVER_RELATION_OID),
    ("parallel_abort", FOREIGN_SERVER_RELATION_OID),
    ("keep_connections", FOREIGN_SERVER_RELATION_OID),
    ("password_required", USER_MAPPING_RELATION_OID),
    ("analyze_sampling", FOREIGN_SERVER_RELATION_OID),
    ("analyze_sampling", FOREIGN_TABLE_RELATION_OID),
    ("use_scram_passthrough", FOREIGN_SERVER_RELATION_OID),
    ("use_scram_passthrough", USER_MAPPING_RELATION_OID),
    ("schema_name", FOREIGN_TABLE_RELATION_OID),
    ("table_name", FOREIGN_TABLE_RELATION_OID),
];

/// `postgresql_fdw_validator(text[], oid)`: validates FDW option names and
/// values for the catalog identified by the second argument.
fn postgresql_fdw_validator(args: &[Datum]) -> Result<Datum, FuncError> {
    let raw_options = match args.first() {
        Some(Datum::Null) | None => Vec::new(),
        Some(value) => text_list(value).ok_or_else(|| wrong_type("text[]", Some(value)))?,
    };
    let catalog = oid_arg(args, 1, "oid")?;
    for raw in raw_options {
        let (name, value) = match raw.split_once('=') {
            Some((name, value)) => (name.trim().to_owned(), value.to_owned()),
            None => (raw.trim().to_owned(), String::new()),
        };
        let valid = LIBPQ_CONNINFO_OPTIONS
            .iter()
            .chain(POSTGRES_FDW_OPTIONS.iter())
            .any(|(keyword, context)| *keyword == name && *context == catalog);
        if !valid {
            return Err(runtime_error("42704", format!("invalid option \"{name}\"")));
        }
        match name.as_str() {
            "port" => {
                let parsed = value.parse::<u16>().map_err(|_| {
                    runtime_error(
                        "22023",
                        format!("invalid value for option \"port\": \"{value}\""),
                    )
                })?;
                if parsed == 0 {
                    return Err(runtime_error(
                        "22023",
                        format!("invalid value for option \"port\": \"{value}\""),
                    ));
                }
            }
            "connect_timeout" => {
                if value.parse::<u32>().is_err() {
                    return Err(runtime_error(
                        "22023",
                        format!("invalid value for option \"connect_timeout\": \"{value}\""),
                    ));
                }
            }
            "sslmode" => {
                if !matches!(
                    value.as_str(),
                    "disable" | "allow" | "prefer" | "require" | "verify-ca" | "verify-full"
                ) {
                    return Err(runtime_error(
                        "22023",
                        format!("invalid value for option \"sslmode\": \"{value}\""),
                    ));
                }
            }
            "requiressl" | "gssdelegation" => {
                if !matches!(
                    value.to_ascii_lowercase().as_str(),
                    "0" | "1" | "true" | "false" | "yes" | "no" | "on" | "off"
                ) {
                    return Err(runtime_error(
                        "22023",
                        format!("invalid value for option \"{name}\": \"{value}\""),
                    ));
                }
            }
            "use_remote_estimate"
            | "updatable"
            | "truncatable"
            | "async_capable"
            | "parallel_commit"
            | "parallel_abort"
            | "keep_connections"
            | "password_required" => {
                if !matches!(
                    value.to_ascii_lowercase().as_str(),
                    "0" | "1" | "true" | "false" | "yes" | "no" | "on" | "off"
                ) {
                    return Err(runtime_error(
                        "22023",
                        format!("invalid value for boolean option \"{name}\": {value}"),
                    ));
                }
            }
            "fdw_startup_cost" | "fdw_tuple_cost" => {
                let parsed = value.parse::<f64>().map_err(|_| {
                    runtime_error(
                        "22023",
                        format!("invalid value for floating point option \"{name}\": {value}"),
                    )
                })?;
                if !parsed.is_finite() || parsed < 0.0 {
                    return Err(runtime_error(
                        "22023",
                        format!(
                            "\"{name}\" must be a floating point value greater than or equal to zero"
                        ),
                    ));
                }
            }
            "fetch_size" | "batch_size" => {
                let parsed = value.parse::<i64>().map_err(|_| {
                    runtime_error(
                        "22023",
                        format!("invalid value for integer option \"{name}\": {value}"),
                    )
                })?;
                if parsed <= 0 {
                    return Err(runtime_error(
                        "22023",
                        format!("\"{name}\" must be an integer value greater than zero"),
                    ));
                }
            }
            "analyze_sampling" => {
                if !matches!(
                    value.as_str(),
                    "off" | "auto" | "random" | "system" | "bernoulli"
                ) {
                    return Err(runtime_error(
                        "22023",
                        format!("invalid value for string option \"{name}\": {value}"),
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(Datum::Bool(true))
}

/// `fmgr_sql_validator(funcoid oid)`: parses the SQL function body.
fn fmgr_sql_validator(args: &[Datum]) -> Result<Datum, FuncError> {
    let function_oid = oid_arg(args, 0, "oid")?;
    dispatch(
        CatalogExtrasRequest::ValidateSqlFunction { function_oid },
        Datum::Null,
    )
}

/// `fmgr_internal_validator(funcoid oid)`: checks that the internal symbol
/// names a registered built-in.
fn fmgr_internal_validator(args: &[Datum]) -> Result<Datum, FuncError> {
    let function_oid = oid_arg(args, 0, "oid")?;
    dispatch(
        CatalogExtrasRequest::ValidateInternalFunction { function_oid },
        Datum::Null,
    )
}

/// `fmgr_c_validator(funcoid oid)`: C-language functions are not supported.
fn fmgr_c_validator(args: &[Datum]) -> Result<Datum, FuncError> {
    let function_oid = oid_arg(args, 0, "oid")?;
    dispatch(
        CatalogExtrasRequest::ValidateCFunction { function_oid },
        Datum::Null,
    )
}

/// `amvalidate(oid)`: validates an access method or operator class.
fn amvalidate(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = oid_arg(args, 0, "oid")?;
    dispatch(CatalogExtrasRequest::AmValidate { oid }, Datum::Bool(false))
}

// -- WAL summary helpers -----------------------------------------------------

/// Resolves the timeline and segment size from `pg_control`, falling back to
/// the defaults when the control file is unavailable.
fn wal_timeline_and_segment_size(data_dir: &str) -> (TimelineId, u64) {
    let path = Path::new(data_dir).join("global").join("pg_control");
    match ControlFile::read(&path) {
        Ok(control) => (control.timeline, control.wal_segment_size),
        Err(_) => (TimelineId::FIRST, DEFAULT_SEGMENT_SIZE),
    }
}

/// Loads every persisted segment summary from `PGDATA/pg_wal/summaries`.
fn load_wal_summaries() -> Result<(TimelineId, SegmentNaming, Vec<rusty_wal::SegmentSummary>), FuncError>
{
    let Some(directory) = data_directory() else {
        let naming = SegmentNaming::new(TimelineId::FIRST, DEFAULT_SEGMENT_SIZE)
            .expect("default WAL segment size is valid");
        return Ok((TimelineId::FIRST, naming, Vec::new()));
    };
    let (timeline, segment_size) = wal_timeline_and_segment_size(&directory);
    let naming = SegmentNaming::new(timeline, segment_size).unwrap_or_else(|_| {
        SegmentNaming::new(TimelineId::FIRST, DEFAULT_SEGMENT_SIZE)
            .expect("default WAL segment size is valid")
    });
    let summary_dir = Path::new(&directory).join("pg_wal").join("summaries");
    let mut summarizer = WalSummarizer::new(&summary_dir, naming);
    summarizer.load_all().map_err(|error| {
        runtime_error(
            "58P01",
            format!("could not read WAL summaries: {error}"),
        )
    })?;
    let mut summaries: Vec<rusty_wal::SegmentSummary> =
        summarizer.summaries().cloned().collect();
    summaries.sort_by_key(|summary| (summary.start_lsn().as_u64(), summary.segment()));
    Ok((timeline, naming, summaries))
}

/// Extracts a `pg_lsn` argument.
fn pg_lsn_arg(args: &[Datum], index: usize) -> Result<PgLsn, FuncError> {
    match args.get(index) {
        Some(Datum::PgLsn(value)) => Ok(*value),
        Some(Datum::Text(value)) => PgLsn::parse(value).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type pg_lsn: \"{value}\""
            ))
        }),
        other => Err(wrong_type("pg_lsn", other)),
    }
}

/// `pg_available_wal_summaries()`: `(start_lsn, end_lsn, tli)` per summary.
fn pg_available_wal_summaries(_: &[Datum]) -> Result<Datum, FuncError> {
    let (timeline, _, summaries) = load_wal_summaries()?;
    let rows = summaries
        .iter()
        .map(|summary| {
            composite_row(&[
                Datum::PgLsn(PgLsn(summary.start_lsn().as_u64())),
                Datum::PgLsn(PgLsn(summary.end_lsn().as_u64())),
                Datum::Int8(i64::from(timeline.as_u32())),
            ])
        })
        .collect();
    Ok(Datum::Array(rows))
}

/// `pg_wal_summary_contents(start_lsn pg_lsn, end_lsn pg_lsn, tli oid)`:
/// `(relfilenode, reltablespace, reldatabase, relblocknumber, is_limit_block)`
/// per changed block.
fn pg_wal_summary_contents(args: &[Datum]) -> Result<Datum, FuncError> {
    let start = pg_lsn_arg(args, 0)?;
    let end = pg_lsn_arg(args, 1)?;
    let tli = oid_arg(args, 2, "oid")?;
    if tli == 0 || tli > i32::MAX as u32 {
        return Err(runtime_error("22023", format!("invalid timeline {tli}")));
    }
    let (timeline, naming, summaries) = load_wal_summaries()?;
    let Some(summary) = summaries.iter().find(|summary| {
        summary.start_lsn().as_u64() == start.0
            && summary.end_lsn().as_u64() == end.0
            && timeline.as_u32() == tli
    }) else {
        let segment = naming.segment_number(Lsn::new(start.0));
        let path = Path::new(&data_directory().unwrap_or_default())
            .join("pg_wal")
            .join("summaries")
            .join(format!("{segment:08X}.summary"));
        return Err(runtime_error(
            "58P01",
            format!(
                "could not open file \"{}\": No such file or directory",
                path.display()
            ),
        ));
    };
    let mut rows = Vec::new();
    for (relfilenode, ranges) in summary.relations() {
        for range in ranges {
            for block in range.start..range.end {
                rows.push(composite_row(&[
                    Datum::Oid(*relfilenode),
                    Datum::Oid(0),
                    Datum::Oid(0),
                    Datum::Int8(i64::from(block)),
                    Datum::Bool(false),
                ]));
            }
        }
    }
    Ok(Datum::Array(rows))
}

/// `pg_get_wal_summarizer_state()`: `(summarized_tli, summarized_upto,
/// pending_lsn, summarizer_pid)`.
fn pg_get_wal_summarizer_state(_: &[Datum]) -> Result<Datum, FuncError> {
    let (timeline, _, summaries) = load_wal_summaries()?;
    let row = if summaries.is_empty() {
        composite_row(&[
            Datum::Int8(0),
            Datum::PgLsn(PgLsn(0)),
            Datum::PgLsn(PgLsn(0)),
            Datum::Null,
        ])
    } else {
        let summarized = summaries
            .iter()
            .map(|summary| summary.end_lsn().as_u64())
            .max()
            .unwrap_or(0);
        let pending = current_wal_lsn().0.max(summarized);
        composite_row(&[
            Datum::Int8(i64::from(timeline.as_u32())),
            Datum::PgLsn(PgLsn(summarized)),
            Datum::PgLsn(PgLsn(pending)),
            Datum::Null,
        ])
    };
    Ok(Datum::Array(vec![row]))
}

/// `pg_get_wal_resource_managers() -> setof record`.
/// No WAL resource manager catalog is exposed; return an empty set.
fn pg_get_wal_resource_managers(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Array(Vec::new()))
}

/// `pg_get_loaded_modules() -> setof record`.
/// No dynamically loaded extension modules are tracked; return an empty set.
fn pg_get_loaded_modules(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Array(Vec::new()))
}

/// `pg_get_aios() -> setof record`.
/// No AIO subsystem is exposed; return an empty set.
fn pg_get_aios(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Array(Vec::new()))
}

/// `pg_get_backend_memory_contexts() -> setof record`.
/// Backend memory contexts are not tracked at SQL layer; return an empty set.
fn pg_get_backend_memory_contexts(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Array(Vec::new()))
}

/// `pg_get_shmem_allocations() -> setof record`.
/// Shared memory allocations are not tracked; return an empty set.
fn pg_get_shmem_allocations(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Array(Vec::new()))
}

/// `pg_get_shmem_allocations_numa() -> setof record`.
/// NUMA shared memory mappings are not tracked; return an empty set.
fn pg_get_shmem_allocations_numa(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Array(Vec::new()))
}
