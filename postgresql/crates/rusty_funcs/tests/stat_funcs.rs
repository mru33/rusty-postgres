//! Integration tests for the `pg_stat_get_*` statistics functions.

use std::sync::{Arc, Mutex};

use rusty_funcs::stats::{DatabaseStat, RelationStat, SessionStat, StatsSnapshot};
use rusty_funcs::{Registry, set_stats_provider};
use rusty_types::datetime::TimestampTz;
use rusty_types::datum::Datum;
use rusty_types::network::Inet;
use rusty_types::oid::{
    OID_FLOAT8, OID_INET, OID_INT4, OID_INT4_ARRAY, OID_INT8, OID_OID, OID_TEXT, OID_TIMESTAMPTZ,
};

/// Serializes tests that touch the process-wide statistics provider.
static PROVIDER_LOCK: Mutex<()> = Mutex::new(());

fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

#[test]
fn getters_return_defaults_without_provider() {
    let _guard = PROVIDER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_stats_provider(None);
    let registry = Registry::bootstrap();

    // Relation counters return 0 for both oid and int4 arguments.
    assert_eq!(
        call(&registry, "pg_stat_get_numscans", &[Datum::Oid(42)]),
        Datum::Int8(0)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_numscans", &[Datum::Int4(42)]),
        Datum::Int8(0)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_tuples_inserted", &[Datum::Oid(42)]),
        Datum::Int8(0)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_live_tuples", &[Datum::Oid(42)]),
        Datum::Int8(0)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_lastscan", &[Datum::Oid(42)]),
        Datum::Null
    );

    // Database counters return 0 and timestamps return NULL.
    assert_eq!(
        call(&registry, "pg_stat_get_db_xact_commit", &[Datum::Oid(5)]),
        Datum::Int8(0)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_numbackends", &[Datum::Oid(5)]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_blk_read_time", &[Datum::Oid(5)]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_db_stat_reset_time",
            &[Datum::Oid(5)]
        ),
        Datum::Null
    );

    // Function, backend and server-wide getters use zero/NULL defaults.
    assert_eq!(
        call(&registry, "pg_stat_get_function_calls", &[Datum::Oid(7)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_stat_get_backend_pid", &[Datum::Int4(7)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_stat_get_backend_activity", &[Datum::Int4(7)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_stat_get_backend_idset", &[]),
        Datum::Array(Vec::new())
    );
    assert_eq!(
        call(&registry, "pg_stat_get_buf_alloc", &[]),
        Datum::Int8(0)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_checkpointer_sync_time", &[]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_checkpointer_stat_reset_time", &[]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_stat_get_snapshot_timestamp", &[]),
        Datum::Null
    );

    // Signatures match PostgreSQL's declared argument and result types.
    let definition = registry.lookup("pg_stat_get_numscans", &[OID_OID]).unwrap();
    assert_eq!(definition.ret, OID_INT8);
    assert!(registry.lookup("pg_stat_get_numscans", &[OID_INT4]).is_ok());
    assert_eq!(
        registry
            .lookup("pg_stat_get_lastscan", &[OID_OID])
            .unwrap()
            .ret,
        OID_TIMESTAMPTZ
    );
    assert_eq!(
        registry
            .lookup("pg_stat_get_db_xact_commit", &[OID_OID])
            .unwrap()
            .ret,
        OID_INT8
    );
    assert_eq!(
        registry
            .lookup("pg_stat_get_db_blk_read_time", &[OID_OID])
            .unwrap()
            .ret,
        OID_FLOAT8
    );
    assert_eq!(
        registry
            .lookup("pg_stat_get_backend_dbid", &[OID_INT4])
            .unwrap()
            .ret,
        OID_OID
    );
    assert_eq!(
        registry
            .lookup("pg_stat_get_backend_activity", &[OID_INT4])
            .unwrap()
            .ret,
        OID_TEXT
    );
    assert_eq!(
        registry
            .lookup("pg_stat_get_backend_client_addr", &[OID_INT4])
            .unwrap()
            .ret,
        OID_INET
    );
    assert_eq!(
        registry
            .lookup("pg_stat_get_backend_idset", &[])
            .unwrap()
            .ret,
        OID_INT4_ARRAY
    );

    set_stats_provider(None);
}

#[test]
fn getters_read_values_from_installed_provider() {
    let _guard = PROVIDER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let registry = Registry::bootstrap();
    let abs_oid = registry.lookup("abs", &[OID_INT4]).unwrap().oid;
    let snapshot = StatsSnapshot {
        started: Some(1_234_567),
        databases: vec![DatabaseStat {
            oid: 5,
            xact_commit: 7,
            xact_rollback: 1,
            blks_read: 10,
            blks_hit: 20,
            tup_returned: 30,
            tup_fetched: 40,
            tup_inserted: 50,
            tup_updated: 60,
            tup_deleted: 70,
            conflicts: 80,
            temp_files: 2,
            temp_bytes: 4096,
            deadlocks: 3,
            blk_read_time: 1.5,
            blk_write_time: 2.5,
            sessions: 9,
            sessions_abandoned: 1,
            sessions_fatal: 2,
            sessions_killed: 3,
            stats_reset: Some(1_000_000),
        }],
        relations: vec![RelationStat {
            oid: 42,
            numscans: 4,
            tuples_returned: 11,
            tuples_fetched: 5,
            tuples_inserted: 2,
            tuples_updated: 1,
            tuples_deleted: 1,
            blocks_fetched: 8,
            blocks_hit: 6,
            lastscan: Some(2_000_000),
            live_tuples: 9,
            dead_tuples: 2,
        }],
        sessions: vec![SessionStat {
            pid: 123,
            database_oid: 5,
            user_oid: 10,
            activity: "SELECT 1".to_owned(),
            state: "active".to_owned(),
            backend_start: Some(10),
            xact_start: Some(20),
            query_start: Some(30),
            state_change: Some(40),
            client_addr: Some("127.0.0.1".to_owned()),
            client_port: 5432,
            wait_event_type: Some("Client".to_owned()),
            wait_event: Some("ClientRead".to_owned()),
        }],
        function_calls: vec![("abs".to_owned(), 7, 1.5, 0.5)],
    };
    set_stats_provider(Some(Arc::new(move || snapshot.clone())));

    // Relation getters.
    assert_eq!(
        call(&registry, "pg_stat_get_numscans", &[Datum::Oid(42)]),
        Datum::Int8(4)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_numscans", &[Datum::Int4(42)]),
        Datum::Int8(4)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_tuples_returned", &[Datum::Oid(42)]),
        Datum::Int8(11)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_tuples_fetched", &[Datum::Oid(42)]),
        Datum::Int8(5)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_tuples_inserted", &[Datum::Oid(42)]),
        Datum::Int8(2)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_tuples_updated", &[Datum::Oid(42)]),
        Datum::Int8(1)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_tuples_deleted", &[Datum::Oid(42)]),
        Datum::Int8(1)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_blocks_fetched", &[Datum::Oid(42)]),
        Datum::Int8(8)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_blocks_hit", &[Datum::Oid(42)]),
        Datum::Int8(6)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_live_tuples", &[Datum::Oid(42)]),
        Datum::Int8(9)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_dead_tuples", &[Datum::Oid(42)]),
        Datum::Int8(2)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_lastscan", &[Datum::Oid(42)]),
        Datum::TimestampTz(TimestampTz::from_micros(2_000_000))
    );
    // Unknown OIDs report zero/NULL.
    assert_eq!(
        call(&registry, "pg_stat_get_numscans", &[Datum::Oid(999)]),
        Datum::Int8(0)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_lastscan", &[Datum::Oid(999)]),
        Datum::Null
    );

    // Database getters.
    assert_eq!(
        call(&registry, "pg_stat_get_db_xact_commit", &[Datum::Oid(5)]),
        Datum::Int8(7)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_xact_rollback", &[Datum::Oid(5)]),
        Datum::Int8(1)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_blocks_fetched", &[Datum::Oid(5)]),
        Datum::Int8(30)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_blocks_hit", &[Datum::Oid(5)]),
        Datum::Int8(20)
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_db_tuples_inserted",
            &[Datum::Oid(5)]
        ),
        Datum::Int8(50)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_conflict_all", &[Datum::Oid(5)]),
        Datum::Int8(80)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_temp_bytes", &[Datum::Oid(5)]),
        Datum::Int8(4096)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_deadlocks", &[Datum::Oid(5)]),
        Datum::Int8(3)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_blk_read_time", &[Datum::Oid(5)]),
        Datum::Float8(1.5)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_blk_write_time", &[Datum::Oid(5)]),
        Datum::Float8(2.5)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_sessions", &[Datum::Oid(5)]),
        Datum::Int8(9)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_db_numbackends", &[Datum::Oid(5)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_db_stat_reset_time",
            &[Datum::Oid(5)]
        ),
        Datum::TimestampTz(TimestampTz::from_micros(1_000_000))
    );

    // Function getters.
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_function_calls",
            &[Datum::Oid(abs_oid)]
        ),
        Datum::Int8(7)
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_function_total_time",
            &[Datum::Oid(abs_oid)]
        ),
        Datum::Float8(1.5)
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_function_self_time",
            &[Datum::Oid(abs_oid)]
        ),
        Datum::Float8(0.5)
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_xact_function_calls",
            &[Datum::Oid(abs_oid)]
        ),
        Datum::Null
    );

    // Backend getters.
    assert_eq!(
        call(&registry, "pg_stat_get_backend_pid", &[Datum::Int4(123)]),
        Datum::Int4(123)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_backend_dbid", &[Datum::Int4(123)]),
        Datum::Oid(5)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_backend_userid", &[Datum::Int4(123)]),
        Datum::Oid(10)
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_backend_activity",
            &[Datum::Int4(123)]
        ),
        Datum::Text("SELECT 1".to_owned())
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_backend_wait_event_type",
            &[Datum::Int4(123)]
        ),
        Datum::Text("Client".to_owned())
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_backend_wait_event",
            &[Datum::Int4(123)]
        ),
        Datum::Text("ClientRead".to_owned())
    );
    assert_eq!(
        call(&registry, "pg_stat_get_backend_start", &[Datum::Int4(123)]),
        Datum::TimestampTz(TimestampTz::from_micros(10))
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_backend_activity_start",
            &[Datum::Int4(123)]
        ),
        Datum::TimestampTz(TimestampTz::from_micros(30))
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_backend_xact_start",
            &[Datum::Int4(123)]
        ),
        Datum::TimestampTz(TimestampTz::from_micros(20))
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_backend_client_addr",
            &[Datum::Int4(123)]
        ),
        Datum::Inet(Inet::new("127.0.0.1".parse().unwrap(), 32).unwrap())
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_get_backend_client_port",
            &[Datum::Int4(123)]
        ),
        Datum::Int4(5432)
    );
    assert_eq!(
        call(&registry, "pg_stat_get_backend_idset", &[]),
        Datum::Array(vec![Datum::Int4(123)])
    );
    assert_eq!(
        call(&registry, "pg_stat_get_backend_pid", &[Datum::Int4(999)]),
        Datum::Null
    );

    // Snapshot timestamp reflects the provider's start time.
    assert_eq!(
        call(&registry, "pg_stat_get_snapshot_timestamp", &[]),
        Datum::TimestampTz(TimestampTz::from_micros(1_234_567))
    );

    set_stats_provider(None);
}
