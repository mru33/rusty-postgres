//! Statistics reset functions and row-returning statistics helpers.
//!
//! The function registry has no access to server statistics, the catalog or
//! the commit log, so the embedding server installs a [`StatHelperProvider`]
//! through [`set_stat_helper_provider`] while it evaluates a statement. The
//! provider returns real server state; without a provider the reset functions
//! are no-ops, row-returning helpers produce an empty set and property
//! inquiries return `NULL`.

use std::cell::RefCell;
use std::sync::Arc;

use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_INT4, OID_INT4_ARRAY, OID_INT8, OID_OID, OID_REGCLASS, OID_TEXT, OID_VOID,
};

use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::oid_names::OID_TEXT_ARRAY;
use crate::registry::Registry;

const ARG_NONE: &[u32] = &[];
const ARG_INT4: &[u32] = &[OID_INT4];
const ARG_INT8: &[u32] = &[OID_INT8];
const ARG_OID: &[u32] = &[OID_OID];
const ARG_TEXT: &[u32] = &[OID_TEXT];
const ARG_REGCLASS: &[u32] = &[OID_REGCLASS];

const OID_ARGUMENTS: [&[u32]; 5] = [ARG_OID, ARG_INT4, ARG_INT8, ARG_TEXT, ARG_REGCLASS];
const TEXT_ARGUMENTS: [&[u32]; 2] = [ARG_NONE, ARG_TEXT];
const OID_INT4_TEXT_ARGUMENTS: [&[u32]; 5] = [
    &[OID_REGCLASS, OID_INT4, OID_TEXT],
    &[OID_OID, OID_INT4, OID_TEXT],
    &[OID_INT4, OID_INT4, OID_TEXT],
    &[OID_INT8, OID_INT4, OID_TEXT],
    &[OID_TEXT, OID_INT4, OID_TEXT],
];
const OID_TEXT_ARGUMENTS: [&[u32]; 5] = [
    &[OID_OID, OID_TEXT],
    &[OID_INT4, OID_TEXT],
    &[OID_INT8, OID_TEXT],
    &[OID_TEXT, OID_TEXT],
    &[OID_REGCLASS, OID_TEXT],
];
const INDEX_OID_TEXT_ARGUMENTS: [&[u32]; 5] = [
    &[OID_REGCLASS, OID_TEXT],
    &[OID_OID, OID_TEXT],
    &[OID_INT4, OID_TEXT],
    &[OID_INT8, OID_TEXT],
    &[OID_TEXT, OID_TEXT],
];

/// A relation named by OID or by SQL name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelationRef {
    /// Resolved relation OID.
    Oid(u32),
    /// Unresolved relation name to look up in the server catalog.
    Name(String),
}

/// A statistics or catalog helper request sent to the installed provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatHelperRequest {
    /// `pg_stat_reset()`: reset every cumulative statistics counter.
    Reset,
    /// `pg_stat_reset_single_table_counters(oid)`.
    ResetTable(u32),
    /// `pg_stat_reset_single_function_counters(oid)`.
    ResetFunction(u32),
    /// `pg_stat_reset_shared(target)`; `None` or an empty string resets all
    /// shared statistics groups.
    ResetShared(Option<String>),
    /// `pg_stat_reset_slru(target)`; `None` resets every SLRU.
    ResetSlru(Option<String>),
    /// `pg_stat_reset_replication_slot(target)`; `None` resets every slot.
    ResetReplicationSlot(Option<String>),
    /// `pg_stat_reset_subscription_stats(oid)`; `None` resets every
    /// subscription.
    ResetSubscriptionStats(Option<u32>),
    /// `pg_stat_reset_backend_stats(pid)`.
    ResetBackendStats(i32),
    /// `pg_stat_get_activity(pid)`; `None` returns every backend.
    GetActivity(Option<i32>),
    /// `pg_stat_get_archiver()`.
    GetArchiver,
    /// `pg_stat_get_io()`.
    GetIo,
    /// `pg_stat_get_wal()`.
    GetWal,
    /// `pg_stat_get_wal_receiver()`.
    GetWalReceiver,
    /// `pg_stat_get_wal_senders()`.
    GetWalSenders,
    /// `pg_stat_get_slru()`.
    GetSlru,
    /// `pg_stat_get_progress_info(command)`.
    GetProgressInfo(String),
    /// `pg_stat_get_recovery_prefetch()`.
    GetRecoveryPrefetch,
    /// `pg_stat_get_subscription(oid)`; `None` returns every subscription.
    GetSubscription(Option<u32>),
    /// `pg_stat_get_subscription_stats(oid)`.
    GetSubscriptionStats(Option<u32>),
    /// `pg_stat_get_replication_slot(name)`; `None` returns every slot.
    GetReplicationSlot(Option<String>),
    /// `pg_stat_get_backend_io(pid)`.
    GetBackendIo(Option<i32>),
    /// `pg_stat_get_backend_subxact(pid)`.
    GetBackendSubxact(Option<i32>),
    /// `pg_stat_get_backend_wal(pid)`.
    GetBackendWal(Option<i32>),
    /// `pg_lock_status()`.
    LockStatus,
    /// `pg_prepared_xact()`.
    PreparedXact,
    /// `pg_partition_tree(relation)`.
    PartitionTree(RelationRef),
    /// `pg_sequence_parameters(relation)`.
    SequenceParameters(RelationRef),
    /// `pg_get_sequence_data(relation)`.
    SequenceData(RelationRef),
    /// `pg_index_has_property(index, property)`.
    IndexHasProperty {
        /// Index relation reference.
        index: RelationRef,
        /// Property name.
        property: String,
    },
    /// `pg_index_column_has_property(index, column, property)`.
    IndexColumnHasProperty {
        /// Index relation reference.
        index: RelationRef,
        /// One-based index column number.
        column: i32,
        /// Property name.
        property: String,
    },
    /// `pg_indexam_has_property(am, property)`.
    IndexAmHasProperty {
        /// Access method OID.
        am: u32,
        /// Property name.
        property: String,
    },
    /// `pg_indexam_progress_phasename(am, phase)`.
    IndexAmProgressPhaseName {
        /// Access method OID.
        am: u32,
        /// Phase number.
        phase: i64,
    },
    /// `pg_last_committed_xact()`.
    LastCommittedXact,
    /// `pg_safe_snapshot_blocking_pids(pid)`.
    SafeSnapshotBlockingPids(i32),
    /// `pg_get_wait_events()`.
    WaitEvents,
}

/// Callback evaluating one [`StatHelperRequest`] against live server state.
pub type StatHelperProvider =
    Arc<dyn Fn(&StatHelperRequest) -> Result<Datum, FuncError> + Send + Sync>;

thread_local! {
    /// Per-thread statistics helper provider.
    static STAT_HELPER_PROVIDER: RefCell<Option<StatHelperProvider>> =
        const { RefCell::new(None) };
}

/// Installs the statistics helper provider for the current thread.
///
/// Passing `None` clears the provider and restores the no-op/empty defaults.
pub fn set_stat_helper_provider(provider: Option<StatHelperProvider>) {
    STAT_HELPER_PROVIDER.with(|slot| *slot.borrow_mut() = provider);
}

fn stat_helper_provider() -> Option<StatHelperProvider> {
    STAT_HELPER_PROVIDER.with(|slot| slot.borrow().clone())
}

/// Registers the statistics reset and row-returning helper functions.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    register_function(
        registry,
        "pg_stat_reset",
        ARG_NONE,
        OID_VOID,
        Volatility::Volatile,
        false,
        pg_stat_reset,
    )?;
    for args in OID_ARGUMENTS {
        register_function(
            registry,
            "pg_stat_reset_single_table_counters",
            args,
            OID_VOID,
            Volatility::Volatile,
            false,
            pg_stat_reset_single_table_counters,
        )?;
        register_function(
            registry,
            "pg_stat_reset_single_function_counters",
            args,
            OID_VOID,
            Volatility::Volatile,
            false,
            pg_stat_reset_single_function_counters,
        )?;
    }
    for args in TEXT_ARGUMENTS {
        register_function(
            registry,
            "pg_stat_reset_shared",
            args,
            OID_VOID,
            Volatility::Volatile,
            false,
            pg_stat_reset_shared,
        )?;
        register_function(
            registry,
            "pg_stat_reset_slru",
            args,
            OID_VOID,
            Volatility::Volatile,
            false,
            pg_stat_reset_slru,
        )?;
        register_function(
            registry,
            "pg_stat_reset_replication_slot",
            args,
            OID_VOID,
            Volatility::Volatile,
            false,
            pg_stat_reset_replication_slot,
        )?;
    }
    for args in [
        &[OID_OID][..],
        &[OID_INT4],
        &[OID_INT8],
        &[OID_REGCLASS],
        ARG_NONE,
    ] {
        register_function(
            registry,
            "pg_stat_reset_subscription_stats",
            args,
            OID_VOID,
            Volatility::Volatile,
            false,
            pg_stat_reset_subscription_stats,
        )?;
    }
    for args in [ARG_INT4, ARG_INT8] {
        register_function(
            registry,
            "pg_stat_reset_backend_stats",
            args,
            OID_VOID,
            Volatility::Volatile,
            false,
            pg_stat_reset_backend_stats,
        )?;
    }

    register_function(
        registry,
        "pg_stat_get_activity",
        ARG_INT4,
        OID_TEXT_ARRAY,
        Volatility::Stable,
        false,
        pg_stat_get_activity,
    )?;
    for (name, function) in [
        (
            "pg_stat_get_archiver",
            pg_stat_get_archiver as crate::function::ScalarFn,
        ),
        ("pg_stat_get_io", pg_stat_get_io),
        ("pg_stat_get_wal", pg_stat_get_wal),
        ("pg_stat_get_wal_receiver", pg_stat_get_wal_receiver),
        ("pg_stat_get_wal_senders", pg_stat_get_wal_senders),
        ("pg_stat_get_slru", pg_stat_get_slru),
        (
            "pg_stat_get_recovery_prefetch",
            pg_stat_get_recovery_prefetch,
        ),
        ("pg_lock_status", pg_lock_status),
        ("pg_prepared_xact", pg_prepared_xact),
        ("pg_last_committed_xact", pg_last_committed_xact),
        ("pg_get_wait_events", pg_get_wait_events),
    ] {
        register_function(
            registry,
            name,
            ARG_NONE,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            false,
            function,
        )?;
    }
    register_function(
        registry,
        "pg_stat_get_progress_info",
        ARG_TEXT,
        OID_TEXT_ARRAY,
        Volatility::Stable,
        false,
        pg_stat_get_progress_info,
    )?;
    register_function(
        registry,
        "pg_stat_get_subscription",
        ARG_OID,
        OID_TEXT_ARRAY,
        Volatility::Stable,
        false,
        pg_stat_get_subscription,
    )?;
    register_function(
        registry,
        "pg_stat_get_subscription_stats",
        ARG_OID,
        OID_TEXT_ARRAY,
        Volatility::Stable,
        false,
        pg_stat_get_subscription_stats,
    )?;
    register_function(
        registry,
        "pg_stat_get_replication_slot",
        ARG_TEXT,
        OID_TEXT_ARRAY,
        Volatility::Stable,
        false,
        pg_stat_get_replication_slot,
    )?;
    for (name, function) in [
        (
            "pg_stat_get_backend_io",
            pg_stat_get_backend_io as crate::function::ScalarFn,
        ),
        ("pg_stat_get_backend_subxact", pg_stat_get_backend_subxact),
        ("pg_stat_get_backend_wal", pg_stat_get_backend_wal),
    ] {
        register_function(
            registry,
            name,
            ARG_INT4,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            false,
            function,
        )?;
    }

    for args in [ARG_REGCLASS, ARG_OID, ARG_INT4, ARG_INT8, ARG_TEXT] {
        register_function(
            registry,
            "pg_partition_tree",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            false,
            pg_partition_tree,
        )?;
        register_function(
            registry,
            "pg_sequence_parameters",
            args,
            OID_TEXT_ARRAY,
            Volatility::Stable,
            false,
            pg_sequence_parameters,
        )?;
        register_function(
            registry,
            "pg_get_sequence_data",
            args,
            OID_TEXT_ARRAY,
            Volatility::Volatile,
            false,
            pg_get_sequence_data,
        )?;
    }

    for args in INDEX_OID_TEXT_ARGUMENTS {
        register_function(
            registry,
            "pg_index_has_property",
            args,
            OID_BOOL,
            Volatility::Stable,
            false,
            pg_index_has_property,
        )?;
    }
    for args in OID_TEXT_ARGUMENTS {
        register_function(
            registry,
            "pg_indexam_has_property",
            args,
            OID_BOOL,
            Volatility::Stable,
            false,
            pg_indexam_has_property,
        )?;
    }
    for args in OID_INT4_TEXT_ARGUMENTS {
        register_function(
            registry,
            "pg_index_column_has_property",
            args,
            OID_BOOL,
            Volatility::Stable,
            false,
            pg_index_column_has_property,
        )?;
    }
    for args in [
        &[OID_OID, OID_INT8][..],
        &[OID_INT4, OID_INT8],
        &[OID_INT8, OID_INT8],
        &[OID_TEXT, OID_INT8],
        &[OID_REGCLASS, OID_INT8],
    ] {
        register_function(
            registry,
            "pg_indexam_progress_phasename",
            args,
            OID_TEXT,
            Volatility::Stable,
            false,
            pg_indexam_progress_phasename,
        )?;
    }

    register_function(
        registry,
        "pg_safe_snapshot_blocking_pids",
        ARG_INT4,
        OID_INT4_ARRAY,
        Volatility::Volatile,
        true,
        pg_safe_snapshot_blocking_pids,
    )?;

    Ok(())
}

/// Registers one scalar function with an explicit volatility and strictness.
#[allow(clippy::too_many_arguments)]
fn register_function(
    registry: &mut Registry,
    name: &'static str,
    args: &'static [u32],
    ret: u32,
    volatility: Volatility,
    strict: bool,
    function: crate::function::ScalarFn,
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

fn call_void(request: StatHelperRequest) -> Result<Datum, FuncError> {
    match stat_helper_provider() {
        Some(provider) => provider(&request),
        None => Ok(Datum::Null),
    }
}

fn call_rows(request: StatHelperRequest) -> Result<Datum, FuncError> {
    match stat_helper_provider() {
        Some(provider) => provider(&request),
        None => Ok(Datum::Array(Vec::new())),
    }
}

fn call_scalar(request: StatHelperRequest) -> Result<Datum, FuncError> {
    match stat_helper_provider() {
        Some(provider) => provider(&request),
        None => Ok(Datum::Null),
    }
}

fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("missing {expected} argument")),
    }
}

fn optional_text(args: &[Datum], index: usize) -> Result<Option<String>, FuncError> {
    match args.get(index) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::Text(value)) => Ok(Some(value.clone())),
        other => Err(wrong_type("text", other)),
    }
}

fn required_text(args: &[Datum], index: usize) -> Result<Option<String>, FuncError> {
    match args.get(index) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::Text(value)) => Ok(Some(value.clone())),
        other => Err(wrong_type("text", other)),
    }
}

fn optional_int4(args: &[Datum], index: usize) -> Result<Option<i32>, FuncError> {
    match args.get(index) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::Int2(value)) => Ok(Some(i32::from(*value))),
        Some(Datum::Int4(value)) => Ok(Some(*value)),
        Some(Datum::Int8(value)) => i32::try_from(*value)
            .map(Some)
            .map_err(|_| FuncError::Overflow),
        Some(Datum::Text(value)) => value.trim().parse::<i32>().map(Some).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type integer: \"{value}\""
            ))
        }),
        other => Err(wrong_type("integer", other)),
    }
}

fn optional_int8(args: &[Datum], index: usize) -> Result<Option<i64>, FuncError> {
    match args.get(index) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::Int2(value)) => Ok(Some(i64::from(*value))),
        Some(Datum::Int4(value)) => Ok(Some(i64::from(*value))),
        Some(Datum::Int8(value)) => Ok(Some(*value)),
        Some(Datum::Text(value)) => value.trim().parse::<i64>().map(Some).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type bigint: \"{value}\""
            ))
        }),
        other => Err(wrong_type("bigint", other)),
    }
}

fn optional_oid(args: &[Datum], index: usize) -> Result<Option<u32>, FuncError> {
    match args.get(index) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::Oid(value)) => Ok(Some(*value)),
        Some(Datum::RegClass(value)) => Ok(Some(value.0)),
        Some(Datum::RegType(value)) => Ok(Some(value.0)),
        Some(Datum::RegProc(value)) => Ok(Some(value.0)),
        Some(Datum::RegNamespace(value)) => Ok(Some(value.0)),
        Some(Datum::RegRole(value)) => Ok(Some(value.0)),
        Some(Datum::Int2(value)) => u32::try_from(*value)
            .map(Some)
            .map_err(|_| FuncError::Overflow),
        Some(Datum::Int4(value)) => u32::try_from(*value)
            .map(Some)
            .map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value)
            .map(Some)
            .map_err(|_| FuncError::Overflow),
        Some(Datum::Text(value)) => value.trim().parse::<u32>().map(Some).map_err(|_| {
            FuncError::InvalidTextRepresentation(format!(
                "invalid input syntax for type oid: \"{value}\""
            ))
        }),
        other => Err(wrong_type("oid", other)),
    }
}

fn relation_ref(args: &[Datum], index: usize) -> Result<RelationRef, FuncError> {
    match args.get(index) {
        Some(Datum::Oid(value)) => Ok(RelationRef::Oid(*value)),
        Some(Datum::RegClass(value)) => Ok(RelationRef::Oid(value.0)),
        Some(Datum::Int2(value)) => u32::try_from(*value)
            .map(RelationRef::Oid)
            .map_err(|_| FuncError::Overflow),
        Some(Datum::Int4(value)) => u32::try_from(*value)
            .map(RelationRef::Oid)
            .map_err(|_| FuncError::Overflow),
        Some(Datum::Int8(value)) => u32::try_from(*value)
            .map(RelationRef::Oid)
            .map_err(|_| FuncError::Overflow),
        Some(Datum::Text(value)) => match value.trim().parse::<u32>() {
            Ok(oid) => Ok(RelationRef::Oid(oid)),
            Err(_) => Ok(RelationRef::Name(value.clone())),
        },
        Some(Datum::Null) | None => Ok(RelationRef::Oid(0)),
        other => Err(wrong_type("regclass", other)),
    }
}

// -- reset functions --------------------------------------------------------

fn pg_stat_reset(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_void(StatHelperRequest::Reset)
}

fn pg_stat_reset_single_table_counters(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = optional_oid(args, 0)?.unwrap_or(0);
    call_void(StatHelperRequest::ResetTable(oid))
}

fn pg_stat_reset_single_function_counters(args: &[Datum]) -> Result<Datum, FuncError> {
    let oid = optional_oid(args, 0)?.unwrap_or(0);
    call_void(StatHelperRequest::ResetFunction(oid))
}

fn pg_stat_reset_shared(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = optional_text(args, 0)?;
    call_void(StatHelperRequest::ResetShared(target))
}

fn pg_stat_reset_slru(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = optional_text(args, 0)?;
    call_void(StatHelperRequest::ResetSlru(target))
}

fn pg_stat_reset_replication_slot(args: &[Datum]) -> Result<Datum, FuncError> {
    let target = optional_text(args, 0)?;
    call_void(StatHelperRequest::ResetReplicationSlot(target))
}

fn pg_stat_reset_subscription_stats(args: &[Datum]) -> Result<Datum, FuncError> {
    let subid = optional_oid(args, 0)?;
    call_void(StatHelperRequest::ResetSubscriptionStats(subid))
}

fn pg_stat_reset_backend_stats(args: &[Datum]) -> Result<Datum, FuncError> {
    let pid = optional_int4(args, 0)?.unwrap_or(0);
    call_void(StatHelperRequest::ResetBackendStats(pid))
}

// -- set-returning statistics helpers --------------------------------------

fn pg_stat_get_activity(args: &[Datum]) -> Result<Datum, FuncError> {
    let pid = optional_int4(args, 0)?;
    call_rows(StatHelperRequest::GetActivity(pid))
}

fn pg_stat_get_archiver(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::GetArchiver)
}

fn pg_stat_get_io(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::GetIo)
}

fn pg_stat_get_wal(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::GetWal)
}

fn pg_stat_get_wal_receiver(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::GetWalReceiver)
}

fn pg_stat_get_wal_senders(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::GetWalSenders)
}

fn pg_stat_get_slru(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::GetSlru)
}

fn pg_stat_get_progress_info(args: &[Datum]) -> Result<Datum, FuncError> {
    let command = required_text(args, 0)?.unwrap_or_default();
    call_rows(StatHelperRequest::GetProgressInfo(command))
}

fn pg_stat_get_recovery_prefetch(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::GetRecoveryPrefetch)
}

fn pg_stat_get_subscription(args: &[Datum]) -> Result<Datum, FuncError> {
    let subid = optional_oid(args, 0)?;
    call_rows(StatHelperRequest::GetSubscription(subid))
}

fn pg_stat_get_subscription_stats(args: &[Datum]) -> Result<Datum, FuncError> {
    let subid = optional_oid(args, 0)?;
    call_rows(StatHelperRequest::GetSubscriptionStats(subid))
}

fn pg_stat_get_replication_slot(args: &[Datum]) -> Result<Datum, FuncError> {
    let name = optional_text(args, 0)?;
    call_rows(StatHelperRequest::GetReplicationSlot(name))
}

fn pg_stat_get_backend_io(args: &[Datum]) -> Result<Datum, FuncError> {
    let pid = optional_int4(args, 0)?;
    call_rows(StatHelperRequest::GetBackendIo(pid))
}

fn pg_stat_get_backend_subxact(args: &[Datum]) -> Result<Datum, FuncError> {
    let pid = optional_int4(args, 0)?;
    call_rows(StatHelperRequest::GetBackendSubxact(pid))
}

fn pg_stat_get_backend_wal(args: &[Datum]) -> Result<Datum, FuncError> {
    let pid = optional_int4(args, 0)?;
    call_rows(StatHelperRequest::GetBackendWal(pid))
}

fn pg_lock_status(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::LockStatus)
}

fn pg_prepared_xact(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::PreparedXact)
}

fn pg_last_committed_xact(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::LastCommittedXact)
}

fn pg_get_wait_events(_args: &[Datum]) -> Result<Datum, FuncError> {
    call_rows(StatHelperRequest::WaitEvents)
}

// -- relation and catalog helpers -------------------------------------------

fn pg_partition_tree(args: &[Datum]) -> Result<Datum, FuncError> {
    let reference = relation_ref(args, 0)?;
    call_rows(StatHelperRequest::PartitionTree(reference))
}

fn pg_sequence_parameters(args: &[Datum]) -> Result<Datum, FuncError> {
    let reference = relation_ref(args, 0)?;
    call_rows(StatHelperRequest::SequenceParameters(reference))
}

fn pg_get_sequence_data(args: &[Datum]) -> Result<Datum, FuncError> {
    let reference = relation_ref(args, 0)?;
    call_rows(StatHelperRequest::SequenceData(reference))
}

fn pg_index_has_property(args: &[Datum]) -> Result<Datum, FuncError> {
    let index = relation_ref(args, 0)?;
    let Some(property) = required_text(args, 1)? else {
        return Ok(Datum::Null);
    };
    call_scalar(StatHelperRequest::IndexHasProperty { index, property })
}

fn pg_index_column_has_property(args: &[Datum]) -> Result<Datum, FuncError> {
    let index = relation_ref(args, 0)?;
    let Some(column) = optional_int4(args, 1)? else {
        return Ok(Datum::Null);
    };
    let Some(property) = required_text(args, 2)? else {
        return Ok(Datum::Null);
    };
    call_scalar(StatHelperRequest::IndexColumnHasProperty {
        index,
        column,
        property,
    })
}

fn pg_indexam_has_property(args: &[Datum]) -> Result<Datum, FuncError> {
    let Some(am) = optional_oid(args, 0)? else {
        return Ok(Datum::Null);
    };
    let Some(property) = required_text(args, 1)? else {
        return Ok(Datum::Null);
    };
    call_scalar(StatHelperRequest::IndexAmHasProperty { am, property })
}

fn pg_indexam_progress_phasename(args: &[Datum]) -> Result<Datum, FuncError> {
    let Some(am) = optional_oid(args, 0)? else {
        return Ok(Datum::Null);
    };
    let Some(phase) = optional_int8(args, 1)? else {
        return Ok(Datum::Null);
    };
    call_scalar(StatHelperRequest::IndexAmProgressPhaseName { am, phase })
}

fn pg_safe_snapshot_blocking_pids(args: &[Datum]) -> Result<Datum, FuncError> {
    let Some(pid) = optional_int4(args, 0)? else {
        return Ok(Datum::Null);
    };
    match stat_helper_provider() {
        Some(provider) => provider(&StatHelperRequest::SafeSnapshotBlockingPids(pid)),
        None => Ok(Datum::Array(Vec::new())),
    }
}
