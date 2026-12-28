//! Integration tests for advisory locks, WAL replay control, small system
//! information functions, remaining `reg*` type I/O and transaction helpers.

use std::sync::{Mutex, MutexGuard};

use rusty_funcs::{FuncError, Registry};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_INT4, OID_INT8, OID_OID, OID_REGCLASS, OID_REGCOLLATION, OID_REGCONFIG,
    OID_REGDICTIONARY, OID_REGOPER, OID_REGOPERATOR, OID_REGPROCEDURE, OID_TEXT, OID_VOID,
};

/// Serializes tests that touch process-global advisory lock or replay state.
static STATE_LOCK: Mutex<()> = Mutex::new(());

/// Acquires the global state test lock.
fn state_guard() -> MutexGuard<'static, ()> {
    STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}) failed: {error}"))
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    match registry.call(name, args) {
        Ok(value) => panic!("{name}({args:?}) unexpectedly returned {value:?}"),
        Err(error) => error,
    }
}

// ---------------------------------------------------------------------------
// Advisory locks
// ---------------------------------------------------------------------------

#[test]
fn advisory_lock_acquire_and_unlock() {
    let _guard = state_guard();
    let registry = Registry::bootstrap();
    call(&registry, "pg_advisory_unlock_all", &[]);

    let key = Datum::Int8(910_001);
    assert_eq!(
        call(&registry, "pg_advisory_unlock", std::slice::from_ref(&key)),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "pg_advisory_lock", std::slice::from_ref(&key)),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_try_advisory_lock",
            std::slice::from_ref(&key)
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "pg_advisory_unlock", std::slice::from_ref(&key)),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_advisory_unlock", std::slice::from_ref(&key)),
        Datum::Bool(false)
    );

    let pair = [Datum::Int4(91_001), Datum::Int4(91_002)];
    assert_eq!(
        call(&registry, "pg_advisory_unlock", &pair),
        Datum::Bool(false)
    );
    assert_eq!(call(&registry, "pg_advisory_lock", &pair), Datum::Null);
    assert_eq!(
        call(&registry, "pg_advisory_unlock", &pair),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_advisory_unlock", &pair),
        Datum::Bool(false)
    );
}

#[test]
fn advisory_shared_locks_coexist() {
    let _guard = state_guard();
    let registry = Registry::bootstrap();
    call(&registry, "pg_advisory_unlock_all", &[]);

    let key = Datum::Int8(910_002);
    assert_eq!(
        call(
            &registry,
            "pg_advisory_lock_shared",
            std::slice::from_ref(&key)
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_advisory_lock_shared",
            std::slice::from_ref(&key)
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_try_advisory_lock_shared",
            std::slice::from_ref(&key)
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_try_advisory_lock",
            std::slice::from_ref(&key)
        ),
        Datum::Bool(false)
    );
    for _ in 0..3 {
        assert_eq!(
            call(
                &registry,
                "pg_advisory_unlock_shared",
                std::slice::from_ref(&key)
            ),
            Datum::Bool(true)
        );
    }
    assert_eq!(
        call(
            &registry,
            "pg_advisory_unlock_shared",
            std::slice::from_ref(&key)
        ),
        Datum::Bool(false)
    );

    let exclusive_key = Datum::Int8(910_003);
    assert_eq!(
        call(
            &registry,
            "pg_advisory_lock",
            std::slice::from_ref(&exclusive_key)
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_try_advisory_lock_shared",
            std::slice::from_ref(&exclusive_key)
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_advisory_unlock",
            std::slice::from_ref(&exclusive_key)
        ),
        Datum::Bool(true)
    );

    let pair = [Datum::Int4(91_003), Datum::Int4(91_004)];
    assert_eq!(
        call(&registry, "pg_advisory_lock_shared", &pair),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_advisory_unlock_shared", &pair),
        Datum::Bool(true)
    );
}

#[test]
fn advisory_try_and_xact_locks() {
    let _guard = state_guard();
    let registry = Registry::bootstrap();
    call(&registry, "pg_advisory_unlock_all", &[]);

    for (index, key) in [910_010i64, 910_011].into_iter().enumerate() {
        let datum = Datum::Int8(key);
        assert_eq!(
            call(
                &registry,
                "pg_try_advisory_lock",
                std::slice::from_ref(&datum)
            ),
            Datum::Bool(true),
            "try exclusive {index}"
        );
        assert_eq!(
            call(
                &registry,
                "pg_advisory_unlock",
                std::slice::from_ref(&datum)
            ),
            Datum::Bool(true)
        );
    }

    let pair = [Datum::Int4(91_010), Datum::Int4(91_011)];
    assert_eq!(
        call(&registry, "pg_try_advisory_lock", &pair),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_advisory_unlock", &pair),
        Datum::Bool(true)
    );

    let shared = Datum::Int8(910_012);
    assert_eq!(
        call(
            &registry,
            "pg_try_advisory_lock_shared",
            std::slice::from_ref(&shared)
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_advisory_unlock_shared",
            std::slice::from_ref(&shared)
        ),
        Datum::Bool(true)
    );

    let xact = Datum::Int8(910_013);
    assert_eq!(
        call(
            &registry,
            "pg_try_advisory_xact_lock",
            std::slice::from_ref(&xact)
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_advisory_unlock", std::slice::from_ref(&xact)),
        Datum::Bool(true)
    );

    let xact_shared = Datum::Int8(910_014);
    assert_eq!(
        call(
            &registry,
            "pg_try_advisory_xact_lock_shared",
            std::slice::from_ref(&xact_shared)
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_advisory_unlock_shared",
            std::slice::from_ref(&xact_shared)
        ),
        Datum::Bool(true)
    );

    let blocking_xact = Datum::Int8(910_015);
    assert_eq!(
        call(
            &registry,
            "pg_advisory_xact_lock",
            std::slice::from_ref(&blocking_xact)
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_advisory_unlock",
            std::slice::from_ref(&blocking_xact)
        ),
        Datum::Bool(true)
    );

    let blocking_xact_shared = Datum::Int8(910_016);
    assert_eq!(
        call(
            &registry,
            "pg_advisory_xact_lock_shared",
            std::slice::from_ref(&blocking_xact_shared)
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_advisory_unlock_shared",
            std::slice::from_ref(&blocking_xact_shared)
        ),
        Datum::Bool(true)
    );

    let xact_pair = [Datum::Int4(91_015), Datum::Int4(91_016)];
    assert_eq!(
        call(&registry, "pg_try_advisory_xact_lock", &xact_pair),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_advisory_unlock", &xact_pair),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_advisory_xact_lock", &xact_pair),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_advisory_unlock", &xact_pair),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_try_advisory_xact_lock_shared", &xact_pair),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_advisory_unlock_shared", &xact_pair),
        Datum::Bool(true)
    );
}

#[test]
fn advisory_unlock_all_clears_locks() {
    let _guard = state_guard();
    let registry = Registry::bootstrap();
    call(&registry, "pg_advisory_unlock_all", &[]);

    let exclusive = Datum::Int8(910_020);
    let shared = Datum::Int8(910_021);
    assert_eq!(
        call(
            &registry,
            "pg_advisory_lock",
            std::slice::from_ref(&exclusive)
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_advisory_lock_shared",
            std::slice::from_ref(&shared)
        ),
        Datum::Null
    );
    assert_eq!(call(&registry, "pg_advisory_unlock_all", &[]), Datum::Null);
    assert_eq!(
        call(
            &registry,
            "pg_advisory_unlock",
            std::slice::from_ref(&exclusive)
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_advisory_unlock_shared",
            std::slice::from_ref(&shared)
        ),
        Datum::Bool(false)
    );
}

// ---------------------------------------------------------------------------
// WAL replay control
// ---------------------------------------------------------------------------

#[test]
fn wal_replay_pause_state_transitions() {
    let _guard = state_guard();
    let registry = Registry::bootstrap();

    assert_eq!(call(&registry, "pg_wal_replay_resume", &[]), Datum::Null);
    assert_eq!(
        call(&registry, "pg_get_wal_replay_pause_state", &[]),
        text("not paused")
    );
    assert_eq!(
        call(&registry, "pg_is_wal_replay_paused", &[]),
        Datum::Bool(false)
    );

    assert_eq!(call(&registry, "pg_wal_replay_pause", &[]), Datum::Null);
    assert_eq!(
        call(&registry, "pg_get_wal_replay_pause_state", &[]),
        text("paused")
    );
    assert_eq!(
        call(&registry, "pg_is_wal_replay_paused", &[]),
        Datum::Bool(true)
    );

    assert_eq!(call(&registry, "pg_wal_replay_resume", &[]), Datum::Null);
    assert_eq!(
        call(&registry, "pg_get_wal_replay_pause_state", &[]),
        text("not paused")
    );
    assert_eq!(
        call(&registry, "pg_is_wal_replay_paused", &[]),
        Datum::Bool(false)
    );
}

// ---------------------------------------------------------------------------
// Small system information functions
// ---------------------------------------------------------------------------

#[test]
fn small_system_info_functions() {
    let _guard = state_guard();
    let registry = Registry::bootstrap();

    assert_eq!(call(&registry, "pg_jit_available", &[]), Datum::Bool(false));
    assert_eq!(
        call(&registry, "pg_numa_available", &[]),
        Datum::Bool(false)
    );
    assert_eq!(call(&registry, "pg_stat_clear_snapshot", &[]), Datum::Null);
    assert_eq!(
        call(&registry, "pg_collation_actual_version", &[Datum::Oid(123)]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_database_collation_actual_version",
            &[Datum::Oid(5)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_get_function_sqlbody", &[Datum::Oid(123)]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_get_partition_constraintdef",
            &[Datum::Oid(123)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_relation_is_publishable",
            &[Datum::Oid(16384)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_relation_is_publishable",
            &[text("some_relation")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(call(&registry, "inet_client_port", &[]), Datum::Int4(0));
    assert_eq!(
        call(&registry, "brin_summarize_new_values", &[Datum::Oid(16384)]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "brin_summarize_range",
            &[Datum::Oid(16384), Datum::Int8(0)]
        ),
        Datum::Int8(0)
    );
    assert_eq!(
        call(
            &registry,
            "brin_desummarize_range",
            &[Datum::Oid(16384), Datum::Int8(0)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "txid_current_if_assigned", &[]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_export_snapshot", &[]),
        text("00000001-00000001-1")
    );
}

// ---------------------------------------------------------------------------
// Remaining reg* type I/O
// ---------------------------------------------------------------------------

#[test]
fn reg_type_io_roundtrip() {
    let registry = Registry::bootstrap();
    let pairs = [
        ("regprocedurein", "regprocedureout", OID_REGPROCEDURE),
        ("regoperin", "regoperout", OID_REGOPER),
        ("regoperatorin", "regoperatorout", OID_REGOPERATOR),
        ("regconfigin", "regconfigout", OID_REGCONFIG),
        ("regdictionaryin", "regdictionaryout", OID_REGDICTIONARY),
        ("regcollationin", "regcollationout", OID_REGCOLLATION),
    ];
    for (input_name, output_name, _type_oid) in pairs {
        let parsed = call(&registry, input_name, &[text("12345")]);
        assert_eq!(parsed, Datum::Oid(12345), "{input_name}");
        let rendered = call(&registry, output_name, &[Datum::Oid(12345)]);
        assert_eq!(rendered, text("12345"), "{output_name}");
    }

    for (input_name, _, _) in pairs {
        let error = call_err(&registry, input_name, &[text("not-an-oid")]);
        assert_eq!(error.sqlstate(), "22P02", "{input_name}");
    }
}

// ---------------------------------------------------------------------------
// Registration sweep
// ---------------------------------------------------------------------------

#[test]
fn all_misc2_names_are_registered() {
    let registry = Registry::bootstrap();
    let cases: &[(&str, &[u32], u32)] = &[
        ("pg_advisory_lock", &[OID_INT8], OID_VOID),
        ("pg_advisory_lock", &[OID_INT4, OID_INT4], OID_VOID),
        ("pg_advisory_lock_shared", &[OID_INT8], OID_VOID),
        ("pg_advisory_lock_shared", &[OID_INT4, OID_INT4], OID_VOID),
        ("pg_try_advisory_lock", &[OID_INT8], OID_BOOL),
        ("pg_try_advisory_lock", &[OID_INT4, OID_INT4], OID_BOOL),
        ("pg_try_advisory_lock_shared", &[OID_INT8], OID_BOOL),
        (
            "pg_try_advisory_lock_shared",
            &[OID_INT4, OID_INT4],
            OID_BOOL,
        ),
        ("pg_advisory_xact_lock", &[OID_INT8], OID_VOID),
        ("pg_advisory_xact_lock", &[OID_INT4, OID_INT4], OID_VOID),
        ("pg_advisory_xact_lock_shared", &[OID_INT8], OID_VOID),
        (
            "pg_advisory_xact_lock_shared",
            &[OID_INT4, OID_INT4],
            OID_VOID,
        ),
        ("pg_try_advisory_xact_lock", &[OID_INT8], OID_BOOL),
        ("pg_try_advisory_xact_lock", &[OID_INT4, OID_INT4], OID_BOOL),
        ("pg_try_advisory_xact_lock_shared", &[OID_INT8], OID_BOOL),
        (
            "pg_try_advisory_xact_lock_shared",
            &[OID_INT4, OID_INT4],
            OID_BOOL,
        ),
        ("pg_advisory_unlock", &[OID_INT8], OID_BOOL),
        ("pg_advisory_unlock", &[OID_INT4, OID_INT4], OID_BOOL),
        ("pg_advisory_unlock_shared", &[OID_INT8], OID_BOOL),
        ("pg_advisory_unlock_shared", &[OID_INT4, OID_INT4], OID_BOOL),
        ("pg_advisory_unlock_all", &[], OID_VOID),
        ("pg_wal_replay_pause", &[], OID_VOID),
        ("pg_wal_replay_resume", &[], OID_VOID),
        ("pg_get_wal_replay_pause_state", &[], OID_TEXT),
        ("pg_is_wal_replay_paused", &[], OID_BOOL),
        ("pg_jit_available", &[], OID_BOOL),
        ("pg_numa_available", &[], OID_BOOL),
        ("pg_stat_clear_snapshot", &[], OID_VOID),
        ("pg_collation_actual_version", &[OID_OID], OID_TEXT),
        ("pg_database_collation_actual_version", &[OID_OID], OID_TEXT),
        ("pg_get_function_sqlbody", &[OID_OID], OID_TEXT),
        ("pg_get_partition_constraintdef", &[OID_OID], OID_TEXT),
        ("pg_relation_is_publishable", &[OID_REGCLASS], OID_BOOL),
        ("inet_client_port", &[], OID_INT4),
        ("brin_summarize_new_values", &[OID_REGCLASS], OID_INT4),
        ("brin_summarize_range", &[OID_REGCLASS, OID_INT8], OID_INT8),
        (
            "brin_desummarize_range",
            &[OID_REGCLASS, OID_INT8],
            OID_BOOL,
        ),
        ("regprocedurein", &[OID_TEXT], OID_REGPROCEDURE),
        ("regprocedureout", &[OID_REGPROCEDURE], OID_TEXT),
        ("regoperin", &[OID_TEXT], OID_REGOPER),
        ("regoperout", &[OID_REGOPER], OID_TEXT),
        ("regoperatorin", &[OID_TEXT], OID_REGOPERATOR),
        ("regoperatorout", &[OID_REGOPERATOR], OID_TEXT),
        ("regconfigin", &[OID_TEXT], OID_REGCONFIG),
        ("regconfigout", &[OID_REGCONFIG], OID_TEXT),
        ("regdictionaryin", &[OID_TEXT], OID_REGDICTIONARY),
        ("regdictionaryout", &[OID_REGDICTIONARY], OID_TEXT),
        ("regcollationin", &[OID_TEXT], OID_REGCOLLATION),
        ("regcollationout", &[OID_REGCOLLATION], OID_TEXT),
        ("txid_current_if_assigned", &[], OID_INT8),
        ("pg_export_snapshot", &[], OID_TEXT),
    ];
    for (name, args, ret) in cases {
        let definition = registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("{name} {args:?}: {error}"));
        assert_eq!(definition.ret, *ret, "{name} {args:?}");
    }
}
