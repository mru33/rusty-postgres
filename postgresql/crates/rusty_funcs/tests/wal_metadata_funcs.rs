//! Integration tests for WAL/LSN, relation-location and metadata functions.

use rusty_funcs::{OID_TEXT_ARRAY, Registry};
use rusty_types::catalog::{PgLsn, RegClass};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_INT4, OID_NUMERIC, OID_OID, OID_PG_LSN, OID_REGCLASS, OID_TEXT, OID_TIMESTAMPTZ,
};

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Builds a `pg_lsn` datum.
fn lsn(value: &str) -> Datum {
    Datum::PgLsn(PgLsn::parse(value).unwrap())
}

/// Builds a numeric datum from an integer.
fn numeric(value: i64) -> Datum {
    Datum::Numeric(Numeric::from_i64(value))
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

/// The synthetic current LSN reported by the WAL position functions.
const SYNTHETIC_LSN: PgLsn = PgLsn(0x016B_6C50);

#[test]
fn wal_current_lsn_functions_are_consistent() {
    let registry = Registry::bootstrap();
    for name in [
        "pg_current_wal_lsn",
        "pg_current_wal_insert_lsn",
        "pg_current_wal_flush_lsn",
    ] {
        assert_eq!(
            call(&registry, name, &[]),
            Datum::PgLsn(SYNTHETIC_LSN),
            "{name}"
        );
        assert_eq!(
            registry.lookup(name, &[]).unwrap().ret,
            OID_PG_LSN,
            "{name}"
        );
    }
}

#[test]
fn wal_last_receive_replay_and_timestamp() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_last_wal_receive_lsn", &[]),
        Datum::PgLsn(SYNTHETIC_LSN)
    );
    assert_eq!(
        call(&registry, "pg_last_wal_replay_lsn", &[]),
        Datum::PgLsn(SYNTHETIC_LSN)
    );
    assert_eq!(
        call(&registry, "pg_last_xact_replay_timestamp", &[]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_last_xact_replay_timestamp", &[])
            .unwrap()
            .ret,
        OID_TIMESTAMPTZ
    );
}

#[test]
fn pg_wal_lsn_diff_computes_signed_byte_difference() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_wal_lsn_diff", &[lsn("1/34"), lsn("1/2A")]),
        numeric(10)
    );
    assert_eq!(
        call(&registry, "pg_wal_lsn_diff", &[lsn("1/2A"), lsn("1/34")]),
        numeric(-10)
    );
    assert_eq!(
        call(&registry, "pg_wal_lsn_diff", &[lsn("2/0"), lsn("1/0")]),
        numeric(0x1_0000_0000)
    );
    assert_eq!(
        registry
            .lookup("pg_wal_lsn_diff", &[OID_PG_LSN, OID_PG_LSN])
            .unwrap()
            .ret,
        OID_NUMERIC
    );
    assert_eq!(
        call(&registry, "pg_wal_lsn_diff", &[lsn("1/2A"), Datum::Null]),
        Datum::Null
    );
}

#[test]
fn pg_walfile_name_uses_postgresql_segment_naming() {
    let registry = Registry::bootstrap();
    for (input, expected) in [
        ("0/0", "000000010000000000000000"),
        ("0/16B6C50", "000000010000000000000001"),
        ("0/2000000", "000000010000000000000002"),
        ("1/0", "000000010000000100000000"),
    ] {
        assert_eq!(
            call(&registry, "pg_walfile_name", &[lsn(input)]),
            text(expected),
            "{input}"
        );
    }
    assert_eq!(
        call(&registry, "pg_walfile_name", &[Datum::Null]),
        Datum::Null
    );
}

#[test]
fn pg_current_logfile_is_null_without_logging_collector() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "pg_current_logfile", &[]), Datum::Null);
    assert_eq!(
        call(&registry, "pg_current_logfile", &[text("stderr")]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_current_logfile", &[OID_TEXT])
            .unwrap()
            .ret,
        OID_TEXT
    );
}

#[test]
fn pg_switch_wal_and_create_restore_point_return_current_lsn() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_switch_wal", &[]),
        Datum::PgLsn(SYNTHETIC_LSN)
    );
    assert_eq!(
        call(
            &registry,
            "pg_create_restore_point",
            &[text("before_upgrade")]
        ),
        Datum::PgLsn(SYNTHETIC_LSN)
    );
    assert_eq!(
        call(&registry, "pg_create_restore_point", &[Datum::Null]),
        Datum::Null
    );
}

#[test]
fn pg_relation_filepath_accepts_oid_regclass_text_and_integer() {
    let registry = Registry::bootstrap();
    for arg in [
        Datum::Oid(16384),
        Datum::RegClass(RegClass(16384)),
        text("16384"),
        Datum::Int4(16384),
        Datum::Int8(16384),
    ] {
        assert_eq!(
            call(&registry, "pg_relation_filepath", &[arg]),
            text("base/16384")
        );
    }
    assert_eq!(
        call(&registry, "pg_relation_filepath", &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_relation_filepath", &[OID_OID])
            .unwrap()
            .ret,
        OID_TEXT
    );
    assert_eq!(
        registry
            .lookup("pg_relation_filepath", &[OID_REGCLASS])
            .unwrap()
            .ret,
        OID_TEXT
    );
}

#[test]
fn pg_relation_filepath_falls_back_for_unresolvable_names() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_relation_filepath", &[text("no_such_table")]),
        text("base/0")
    );
}

#[test]
fn pg_relation_filenode_accepts_oid_regclass_text_and_integer() {
    let registry = Registry::bootstrap();
    for arg in [
        Datum::Oid(16384),
        Datum::RegClass(RegClass(16384)),
        text("16384"),
        Datum::Int4(16384),
        Datum::Int8(16384),
    ] {
        assert_eq!(
            call(&registry, "pg_relation_filenode", &[arg]),
            Datum::Oid(16384)
        );
    }
    assert_eq!(
        call(&registry, "pg_relation_filenode", &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_relation_filenode", &[OID_OID])
            .unwrap()
            .ret,
        OID_OID
    );
}

#[test]
fn pg_tablespace_location_returns_empty_for_default_tablespaces() {
    let registry = Registry::bootstrap();
    for arg in [
        Datum::Oid(1663),
        Datum::Oid(1664),
        Datum::Int4(1663),
        Datum::Int8(1663),
        text("1663"),
    ] {
        assert_eq!(call(&registry, "pg_tablespace_location", &[arg]), text(""));
    }
    assert_eq!(
        call(&registry, "pg_tablespace_location", &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_tablespace_location", &[OID_OID])
            .unwrap()
            .ret,
        OID_TEXT
    );
}

#[test]
fn pg_describe_object_formats_generic_description() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "pg_describe_object",
            &[Datum::Oid(1259), Datum::Oid(16384), Datum::Int4(0)]
        ),
        text("object 16384")
    );
    assert_eq!(
        call(
            &registry,
            "pg_describe_object",
            &[Datum::Int4(1259), Datum::Int4(16384), Datum::Int4(0)]
        ),
        text("object 16384")
    );
    assert_eq!(
        call(
            &registry,
            "pg_describe_object",
            &[Datum::Oid(1259), Datum::Oid(16384), Datum::Null]
        ),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_describe_object", &[OID_OID, OID_OID, OID_INT4])
            .unwrap()
            .ret,
        OID_TEXT
    );
}

#[test]
fn pg_get_statisticsobjdef_returns_null_without_catalog_definitions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_get_statisticsobjdef", &[Datum::Oid(16384)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_get_statisticsobjdef", &[Datum::Int4(16384)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_get_statisticsobjdef", &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_get_statisticsobjdef", &[OID_OID])
            .unwrap()
            .ret,
        OID_TEXT
    );
}

#[test]
fn pg_settings_get_flags_returns_empty_text_array() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_settings_get_flags", &[text("work_mem")]),
        Datum::Array(Vec::new())
    );
    assert_eq!(
        call(&registry, "pg_settings_get_flags", &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        registry
            .lookup("pg_settings_get_flags", &[OID_TEXT])
            .unwrap()
            .ret,
        OID_TEXT_ARRAY
    );
}
