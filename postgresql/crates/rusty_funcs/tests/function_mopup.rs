//! Integration tests for the remaining user-facing PostgreSQL function names.
//!
//! Expected values follow PostgreSQL 18's implementation of the functions.

use rusty_funcs::{FuncError, Registry};
use rusty_types::catalog::{OidVector, PgLsn, Xid};
use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::money::Money;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4,
    OID_INT4_ARRAY, OID_INT8, OID_INTERVAL, OID_JSONB, OID_MONEY, OID_NAME, OID_OID,
    OID_OIDVECTOR, OID_PG_LSN, OID_REGNAMESPACE, OID_TEXT, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ, OID_TIMETZ, OID_UUID, OID_VOID, OID_XID,
};
use rusty_types::uuid::Uuid;

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}) failed: {error}"))
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    match registry.call(name, args) {
        Ok(value) => panic!("{name}({args:?}) unexpectedly succeeded with {value:?}"),
        Err(error) => error,
    }
}

fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

fn date(year: i32, month: u32, day: u32) -> Datum {
    Datum::Date(Date::from_ymd(year, month, day).unwrap())
}

fn time(value: &str) -> Datum {
    Datum::Time(value.parse::<Time>().unwrap())
}

fn timetz(value: &str) -> Datum {
    Datum::TimeTz(value.parse::<TimeTz>().unwrap())
}

fn timestamp(value: &str) -> Datum {
    Datum::Timestamp(value.parse::<Timestamp>().unwrap())
}

fn timestamptz(value: &str) -> Datum {
    Datum::TimestampTz(value.parse::<TimestampTz>().unwrap())
}

fn interval(value: &str) -> Datum {
    Datum::Interval(Interval::parse(value).unwrap())
}

fn money(value: &str) -> Datum {
    Datum::Money(Money::parse(value).unwrap())
}

fn oidvector(values: &[u32]) -> Datum {
    Datum::OidVector(OidVector(values.to_vec()))
}

// ---------------------------------------------------------------------------
// Text, bpchar, name and bytea pattern functions
// ---------------------------------------------------------------------------

#[test]
fn bpchar_name_and_bytea_like_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "bpcharlike", &[text("abc"), text("a%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpcharlike", &[text("abc"), text("b%")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "bpchariclike", &[text("ABC"), text("a%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpcharnlike", &[text("abc"), text("b%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpcharicnlike", &[text("ABC"), text("b%")]),
        Datum::Bool(true)
    );

    assert_eq!(
        call(&registry, "namelike", &[text("abc"), text("a%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "namelike", &[text("abc"), text("b%")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "nameiclike", &[text("ABC"), text("a%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "namenlike", &[text("abc"), text("b%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "nameicnlike", &[text("ABC"), text("b%")]),
        Datum::Bool(true)
    );

    let bytes = Datum::Bytea(vec![0x61, 0xff, 0x62]);
    assert_eq!(
        call(
            &registry,
            "bytealike",
            &[bytes.clone(), Datum::Bytea(vec![b'a', b'_', b'b'])]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "bytealike",
            &[bytes.clone(), Datum::Bytea(vec![b'x', b'%'])]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "byteanlike",
            &[bytes.clone(), Datum::Bytea(vec![b'x', b'%'])]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "bytealike",
            &[Datum::Bytea(b"abc".to_vec()), Datum::Bytea(b"a%".to_vec())]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call_err(&registry, "bpcharlike", &[text("abc"), text("a\\")]),
        FuncError::InvalidEscapeSequence("LIKE pattern must not end with escape character".into())
    );
}

#[test]
fn bpchar_pattern_comparisons() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "bpchar_pattern_lt", &[text("a "), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpchar_pattern_lt", &[text("a"), text("a  ")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "bpchar_pattern_le", &[text("a  "), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpchar_pattern_gt", &[text("b"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpchar_pattern_gt", &[text("a"), text("a ")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "bpchar_pattern_ge", &[text("a"), text("a ")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpchar_pattern_ge", &[text("a"), text("b")]),
        Datum::Bool(false)
    );
    // Bytewise comparison: 'B' (0x42) sorts before 'a' (0x61).
    assert_eq!(
        call(&registry, "bpchar_pattern_lt", &[text("B"), text("a")]),
        Datum::Bool(true)
    );
}

#[test]
fn textlen_counts_characters() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "textlen", &[text("héllo")]),
        Datum::Int4(5)
    );
    assert_eq!(call(&registry, "textlen", &[text("")]), Datum::Int4(0));
    let def = registry.lookup("textlen", &[OID_TEXT]).unwrap();
    assert_eq!(def.ret, OID_INT4);
}

// ---------------------------------------------------------------------------
// Money arithmetic
// ---------------------------------------------------------------------------

#[test]
fn money_multiplication_and_division_variants() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(
            &registry,
            "cash_mul_int2",
            &[money("$1.50"), Datum::Int2(4)]
        ),
        money("$6.00")
    );
    assert_eq!(
        call(
            &registry,
            "cash_mul_int8",
            &[money("$1.50"), Datum::Int8(4)]
        ),
        money("$6.00")
    );
    assert_eq!(
        call(
            &registry,
            "cash_mul_int2",
            &[money("$1.50"), Datum::Int2(-2)]
        ),
        money("$-3.00")
    );

    // Integer division truncates toward zero, like PostgreSQL's cash_div_int64.
    assert_eq!(
        call(
            &registry,
            "cash_div_int2",
            &[money("$2.00"), Datum::Int2(3)]
        ),
        money("$0.66")
    );
    assert_eq!(
        call(
            &registry,
            "cash_div_int8",
            &[money("$2.00"), Datum::Int8(3)]
        ),
        money("$0.66")
    );
    assert_eq!(
        call(
            &registry,
            "cash_div_int2",
            &[Datum::Money(Money::from_cents(-200)), Datum::Int2(3)]
        ),
        Datum::Money(Money::from_cents(-66))
    );

    assert_eq!(
        call(
            &registry,
            "cash_div_flt4",
            &[money("$10.00"), Datum::Float4(4.0)]
        ),
        money("$2.50")
    );
    assert_eq!(
        call(
            &registry,
            "cash_div_flt4",
            &[money("$1.00"), Datum::Float4(8.0)]
        ),
        Datum::Money(Money::from_cents(12))
    );
    assert_eq!(
        call(
            &registry,
            "cash_div_cash",
            &[money("$10.00"), money("$2.50")]
        ),
        Datum::Float8(4.0)
    );
    assert_eq!(
        call(
            &registry,
            "cash_div_cash",
            &[money("$1.00"), money("$3.00")]
        ),
        Datum::Float8(1.0 / 3.0)
    );

    assert_eq!(
        call_err(
            &registry,
            "cash_div_cash",
            &[money("$1.00"), money("$0.00")]
        ),
        FuncError::DivisionByZero
    );
    assert_eq!(
        call_err(
            &registry,
            "cash_div_int2",
            &[money("$1.00"), Datum::Int2(0)]
        ),
        FuncError::DivisionByZero
    );
    assert_eq!(
        call_err(
            &registry,
            "cash_div_int8",
            &[money("$1.00"), Datum::Int8(0)]
        ),
        FuncError::DivisionByZero
    );
    assert_eq!(
        call_err(
            &registry,
            "cash_div_flt4",
            &[money("$1.00"), Datum::Float4(0.0)]
        ),
        FuncError::DivisionByZero
    );
    assert_eq!(
        call_err(
            &registry,
            "cash_mul_int8",
            &[Datum::Money(Money::from_cents(i64::MAX)), Datum::Int8(2)]
        ),
        FuncError::OutOfRange("money out of range".into())
    );
    assert_eq!(
        call_err(
            &registry,
            "cash_div_int8",
            &[Datum::Money(Money::from_cents(i64::MIN)), Datum::Int8(-1)]
        ),
        FuncError::OutOfRange("money out of range".into())
    );
}

// ---------------------------------------------------------------------------
// Date/time arithmetic
// ---------------------------------------------------------------------------

#[test]
fn date_add_and_date_subtract_functions() {
    let registry = Registry::bootstrap();
    let base = timestamptz("2000-01-01 00:00:00+00");
    let one_day = interval("1 day");

    assert_eq!(
        call(&registry, "date_add", &[base.clone(), one_day.clone()]),
        timestamptz("2000-01-02 00:00:00+00")
    );
    assert_eq!(
        call(
            &registry,
            "date_subtract",
            &[timestamptz("2000-01-02 00:00:00+00"), one_day.clone()]
        ),
        base
    );
    // Three-argument forms apply the interval in the named time zone. Across
    // the US spring-forward transition, adding one local day is 23 hours.
    assert_eq!(
        call(
            &registry,
            "date_add",
            &[
                timestamptz("2021-03-13 12:00:00+00"),
                one_day.clone(),
                text("America/New_York"),
            ]
        ),
        timestamptz("2021-03-14 11:00:00+00")
    );
    assert_eq!(
        call(
            &registry,
            "date_subtract",
            &[
                timestamptz("2021-03-14 11:00:00+00"),
                one_day.clone(),
                text("America/New_York"),
            ]
        ),
        timestamptz("2021-03-13 12:00:00+00")
    );
    assert_eq!(
        call(
            &registry,
            "date_add",
            &[base, one_day, text("UTC")]
        ),
        timestamptz("2000-01-02 00:00:00+00")
    );
}

#[test]
fn interval_and_date_plus_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(
            &registry,
            "interval_pl_date",
            &[interval("1 day"), date(2000, 1, 1)]
        ),
        timestamp("2000-01-02 00:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "interval_pl_timestamp",
            &[interval("1 hour 30 minutes"), timestamp("2000-01-01 10:00:00")]
        ),
        timestamp("2000-01-01 11:30:00")
    );
    assert_eq!(
        call(
            &registry,
            "interval_pl_timestamptz",
            &[
                interval("1 day"),
                timestamptz("2000-01-01 00:00:00+00")
            ]
        ),
        timestamptz("2000-01-02 00:00:00+00")
    );
    assert_eq!(
        call(
            &registry,
            "integer_pl_date",
            &[Datum::Int4(31), date(2000, 1, 1)]
        ),
        date(2000, 2, 1)
    );
    assert_eq!(
        call(
            &registry,
            "integer_pl_date",
            &[Datum::Int4(-1), date(2000, 3, 1)]
        ),
        date(2000, 2, 29)
    );
    assert_eq!(
        call(
            &registry,
            "mul_d_interval",
            &[Datum::Float8(2.0), interval("1 day 02:00:00")]
        ),
        interval("2 days 04:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "mul_d_interval",
            &[Datum::Float8(0.5), interval("1 mon")]
        ),
        interval("15 days")
    );
}

// ---------------------------------------------------------------------------
// Hash functions
// ---------------------------------------------------------------------------

#[test]
fn time_and_timestamp_hash_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "time_hash", &[time("00:00:00")]),
        Datum::Int4(-272_711_505)
    );
    assert_eq!(
        call(&registry, "time_hash", &[time("01:00:00")]),
        Datum::Int4(2_088_495_825)
    );
    assert_eq!(
        call(
            &registry,
            "time_hash_extended",
            &[time("01:00:00"), Datum::Int8(42)]
        ),
        Datum::Int8(-2_910_251_971_150_185_258)
    );
    assert_eq!(
        call(&registry, "timestamp_hash", &[timestamp("2000-01-01 00:00:00")]),
        Datum::Int4(-272_711_505)
    );
    assert_eq!(
        call(&registry, "timestamp_hash", &[timestamp("2000-01-02 00:00:00")]),
        Datum::Int4(-2_053_980_660)
    );
    assert_eq!(
        call(
            &registry,
            "timestamp_hash_extended",
            &[timestamp("2000-01-02 00:00:00"), Datum::Int8(42)]
        ),
        Datum::Int8(-7_971_927_715_471_599_515)
    );
    assert_eq!(
        call(
            &registry,
            "timestamptz_hash",
            &[timestamptz("2000-01-01 00:00:00+00")]
        ),
        Datum::Int4(-272_711_505)
    );
    assert_eq!(
        call(
            &registry,
            "timestamptz_hash_extended",
            &[timestamptz("2000-01-02 00:00:00+00"), Datum::Int8(42)]
        ),
        Datum::Int8(-7_971_927_715_471_599_515)
    );
    assert_ne!(
        call(
            &registry,
            "time_hash_extended",
            &[time("01:00:00"), Datum::Int8(0)]
        ),
        call(
            &registry,
            "time_hash_extended",
            &[time("01:00:00"), Datum::Int8(42)]
        )
    );
}

#[test]
fn timetz_interval_uuid_lsn_and_jsonb_hash_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "timetz_hash", &[timetz("00:00:00+00")]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "timetz_hash", &[timetz("01:00:00+02")]),
        Datum::Int4(-656_737_890)
    );
    assert_eq!(
        call(
            &registry,
            "timetz_hash_extended",
            &[timetz("01:00:00+02"), Datum::Int8(42)]
        ),
        Datum::Int8(-7_175_771_661_343_501_814)
    );
    assert_eq!(
        call(
            &registry,
            "interval_hash",
            &[Datum::Interval(Interval::new(0, 0, 0))]
        ),
        Datum::Int4(-272_711_505)
    );
    assert_eq!(
        call(&registry, "interval_hash", &[interval("1 day")]),
        Datum::Int4(-2_053_980_660)
    );
    assert_eq!(
        call(
            &registry,
            "interval_hash_extended",
            &[interval("1 day"), Datum::Int8(42)]
        ),
        Datum::Int8(-7_971_927_715_471_599_515)
    );
    assert_ne!(
        call(
            &registry,
            "interval_hash_extended",
            &[interval("1 day"), Datum::Int8(0)]
        ),
        call(
            &registry,
            "interval_hash_extended",
            &[interval("1 day"), Datum::Int8(42)]
        )
    );

    let nil_uuid = Datum::Uuid(Uuid::parse("00000000-0000-0000-0000-000000000000").unwrap());
    assert_eq!(
        call(&registry, "uuid_hash", &[nil_uuid.clone()]),
        Datum::Int4(1_353_656_403)
    );
    assert_eq!(
        call(
            &registry,
            "uuid_hash_extended",
            &[nil_uuid.clone(), Datum::Int8(0)]
        ),
        Datum::Int8(-6_859_010_066_814_654_381)
    );
    assert_eq!(
        call(
            &registry,
            "uuid_hash_extended",
            &[nil_uuid, Datum::Int8(42)]
        ),
        Datum::Int8(-3_882_004_234_363_783_809)
    );

    let lsn_zero = Datum::PgLsn(PgLsn::parse("0/0").unwrap());
    let lsn = Datum::PgLsn(PgLsn::parse("1/2").unwrap());
    assert_eq!(
        call(&registry, "pg_lsn_hash", &[lsn_zero]),
        Datum::Int4(-272_711_505)
    );
    assert_eq!(
        call(&registry, "pg_lsn_hash", &[lsn.clone()]),
        Datum::Int4(-28_094_569)
    );
    assert_eq!(
        call(
            &registry,
            "pg_lsn_hash_extended",
            &[lsn, Datum::Int8(42)]
        ),
        Datum::Int8(-3_891_836_156_565_055_914)
    );

    let jsonb = Datum::Jsonb(r#"{"a": 1}"#.to_owned());
    let reordered = Datum::Jsonb(r#"{"b":2,"a":1}"#.to_owned());
    assert_eq!(
        call(
            &registry,
            "jsonb_hash_extended",
            &[jsonb.clone(), Datum::Int8(0)]
        ),
        Datum::Int8(8_393_972_797_727_113_770)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_hash_extended",
            &[jsonb.clone(), Datum::Int8(42)]
        ),
        Datum::Int8(-7_403_670_797_757_165_046)
    );
    assert_ne!(
        call(
            &registry,
            "jsonb_hash_extended",
            &[jsonb.clone(), Datum::Int8(0)]
        ),
        call(
            &registry,
            "jsonb_hash_extended",
            &[jsonb, Datum::Int8(42)]
        )
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_hash_extended",
            &[Datum::Jsonb("{}".to_owned()), Datum::Int8(42)]
        ),
        Datum::Int8(42)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_hash_extended",
            &[reordered, Datum::Int8(42)]
        ),
        call(
            &registry,
            "jsonb_hash_extended",
            &[Datum::Jsonb(r#"{"a":1,"b":2}"#.to_owned()), Datum::Int8(42)]
        )
    );
}

// ---------------------------------------------------------------------------
// OID vector and xid comparisons
// ---------------------------------------------------------------------------

#[test]
fn oidvector_comparisons() {
    let registry = Registry::bootstrap();
    let vector = oidvector(&[1, 2, 3]);
    let same = oidvector(&[1, 2, 3]);
    let shorter = oidvector(&[1, 2]);
    let smaller = oidvector(&[1, 2, 2]);

    assert_eq!(
        call(&registry, "oidvectoreq", &[vector.clone(), same.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidvectorne", &[vector.clone(), smaller.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidvectorne", &[vector.clone(), same.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "oidvectorlt", &[shorter.clone(), vector.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidvectorle", &[vector.clone(), same]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidvectorgt", &[vector.clone(), smaller.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidvectorgt", &[smaller.clone(), vector.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "oidvectorge", &[vector.clone(), vector.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidvectorlt", &[vector.clone(), shorter]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "oidvectorge", &[vector, oidvector(&[1, 2, 4])]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "oidvectorle", &[smaller.clone(), oidvector(&[1, 2, 4])]),
        Datum::Bool(true)
    );
}

#[test]
fn xid_int4_comparisons() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "xideqint4", &[Datum::Xid(Xid(5)), Datum::Int4(5)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "xideqint4", &[Datum::Xid(Xid(5)), Datum::Int4(6)]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "xideqint4",
            &[Datum::Xid(Xid(u32::MAX)), Datum::Int4(-1)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "xidneqint4",
            &[Datum::Xid(Xid(5)), Datum::Int4(5)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "xidneqint4",
            &[Datum::Xid(Xid(5)), Datum::Int4(6)]
        ),
        Datum::Bool(true)
    );
}

// ---------------------------------------------------------------------------
// System and administration functions
// ---------------------------------------------------------------------------

#[test]
fn backend_and_statistics_administration_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "pg_terminate_backend", &[Datum::Int4(1)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_terminate_backend",
            &[Datum::Int4(1), Datum::Int8(0)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_cancel_backend", &[Datum::Int4(1)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_blocking_pids", &[Datum::Int4(1)]),
        Datum::Array(Vec::new())
    );
    assert_eq!(
        call(&registry, "pg_trigger_depth", &[]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "pg_stat_reset_shared", &[text("all")]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_reset_single_function_counters",
            &[Datum::Oid(42)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_reset_backend_stats",
            &[Datum::Int4(1)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_stat_force_next_flush", &[]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_have_stats",
            &[text("relation"), Datum::Oid(1), Datum::Int8(2)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_stat_have_stats",
            &[text("relation"), Datum::Oid(1), Datum::Oid(2)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_isolation_test_session_is_blocked",
            &[Datum::Int4(1), Datum::Array(vec![Datum::Int4(2)])]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_import_system_collations",
            &[Datum::Oid(2200)]
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "pg_log_backend_memory_contexts",
            &[Datum::Int4(1)]
        ),
        Datum::Bool(true)
    );
}

// ---------------------------------------------------------------------------
// Lookup sweep
// ---------------------------------------------------------------------------

#[test]
fn function_mopup_lookup_sweep() {
    let registry = Registry::bootstrap();
    let signatures: &[(&str, &[u32], u32)] = &[
        ("bpcharlike", &[OID_BPCHAR, OID_TEXT], OID_BOOL),
        ("bpchariclike", &[OID_BPCHAR, OID_TEXT], OID_BOOL),
        ("bpcharnlike", &[OID_BPCHAR, OID_TEXT], OID_BOOL),
        ("bpcharicnlike", &[OID_BPCHAR, OID_TEXT], OID_BOOL),
        ("namelike", &[OID_NAME, OID_TEXT], OID_BOOL),
        ("nameiclike", &[OID_NAME, OID_TEXT], OID_BOOL),
        ("namenlike", &[OID_NAME, OID_TEXT], OID_BOOL),
        ("nameicnlike", &[OID_NAME, OID_TEXT], OID_BOOL),
        ("bytealike", &[OID_BYTEA, OID_BYTEA], OID_BOOL),
        ("byteanlike", &[OID_BYTEA, OID_BYTEA], OID_BOOL),
        ("bpchar_pattern_lt", &[OID_BPCHAR, OID_BPCHAR], OID_BOOL),
        ("bpchar_pattern_le", &[OID_BPCHAR, OID_BPCHAR], OID_BOOL),
        ("bpchar_pattern_gt", &[OID_BPCHAR, OID_BPCHAR], OID_BOOL),
        ("bpchar_pattern_ge", &[OID_BPCHAR, OID_BPCHAR], OID_BOOL),
        ("textlen", &[OID_TEXT], OID_INT4),
        ("cash_div_cash", &[OID_MONEY, OID_MONEY], OID_FLOAT8),
        ("cash_div_flt4", &[OID_MONEY, OID_FLOAT4], OID_MONEY),
        ("cash_div_int2", &[OID_MONEY, OID_INT2], OID_MONEY),
        ("cash_div_int8", &[OID_MONEY, OID_INT8], OID_MONEY),
        ("cash_mul_int2", &[OID_MONEY, OID_INT2], OID_MONEY),
        ("cash_mul_int8", &[OID_MONEY, OID_INT8], OID_MONEY),
        (
            "date_add",
            &[OID_TIMESTAMPTZ, OID_INTERVAL],
            OID_TIMESTAMPTZ,
        ),
        (
            "date_add",
            &[OID_TIMESTAMPTZ, OID_INTERVAL, OID_TEXT],
            OID_TIMESTAMPTZ,
        ),
        (
            "date_subtract",
            &[OID_TIMESTAMPTZ, OID_INTERVAL],
            OID_TIMESTAMPTZ,
        ),
        (
            "date_subtract",
            &[OID_TIMESTAMPTZ, OID_INTERVAL, OID_TEXT],
            OID_TIMESTAMPTZ,
        ),
        (
            "interval_pl_date",
            &[OID_INTERVAL, OID_DATE],
            OID_TIMESTAMP,
        ),
        (
            "interval_pl_timestamp",
            &[OID_INTERVAL, OID_TIMESTAMP],
            OID_TIMESTAMP,
        ),
        (
            "interval_pl_timestamptz",
            &[OID_INTERVAL, OID_TIMESTAMPTZ],
            OID_TIMESTAMPTZ,
        ),
        ("integer_pl_date", &[OID_INT4, OID_DATE], OID_DATE),
        (
            "mul_d_interval",
            &[OID_FLOAT8, OID_INTERVAL],
            OID_INTERVAL,
        ),
        ("time_hash", &[OID_TIME], OID_INT4),
        ("time_hash_extended", &[OID_TIME, OID_INT8], OID_INT8),
        ("timestamp_hash", &[OID_TIMESTAMP], OID_INT4),
        (
            "timestamp_hash_extended",
            &[OID_TIMESTAMP, OID_INT8],
            OID_INT8,
        ),
        ("timestamptz_hash", &[OID_TIMESTAMPTZ], OID_INT4),
        (
            "timestamptz_hash_extended",
            &[OID_TIMESTAMPTZ, OID_INT8],
            OID_INT8,
        ),
        ("timetz_hash", &[OID_TIMETZ], OID_INT4),
        ("timetz_hash_extended", &[OID_TIMETZ, OID_INT8], OID_INT8),
        ("interval_hash", &[OID_INTERVAL], OID_INT4),
        (
            "interval_hash_extended",
            &[OID_INTERVAL, OID_INT8],
            OID_INT8,
        ),
        ("uuid_hash", &[OID_UUID], OID_INT4),
        ("uuid_hash_extended", &[OID_UUID, OID_INT8], OID_INT8),
        ("pg_lsn_hash", &[OID_PG_LSN], OID_INT4),
        ("pg_lsn_hash_extended", &[OID_PG_LSN, OID_INT8], OID_INT8),
        ("jsonb_hash_extended", &[OID_JSONB, OID_INT8], OID_INT8),
        ("oidvectoreq", &[OID_OIDVECTOR, OID_OIDVECTOR], OID_BOOL),
        ("oidvectorne", &[OID_OIDVECTOR, OID_OIDVECTOR], OID_BOOL),
        ("oidvectorlt", &[OID_OIDVECTOR, OID_OIDVECTOR], OID_BOOL),
        ("oidvectorle", &[OID_OIDVECTOR, OID_OIDVECTOR], OID_BOOL),
        ("oidvectorgt", &[OID_OIDVECTOR, OID_OIDVECTOR], OID_BOOL),
        ("oidvectorge", &[OID_OIDVECTOR, OID_OIDVECTOR], OID_BOOL),
        ("xideqint4", &[OID_XID, OID_INT4], OID_BOOL),
        ("xidneqint4", &[OID_XID, OID_INT4], OID_BOOL),
        ("pg_terminate_backend", &[OID_INT4], OID_BOOL),
        ("pg_terminate_backend", &[OID_INT4, OID_INT8], OID_BOOL),
        ("pg_cancel_backend", &[OID_INT4], OID_BOOL),
        ("pg_blocking_pids", &[OID_INT4], OID_INT4_ARRAY),
        ("pg_trigger_depth", &[], OID_INT4),
        ("pg_stat_reset_shared", &[OID_TEXT], OID_VOID),
        (
            "pg_stat_reset_single_function_counters",
            &[OID_OID],
            OID_VOID,
        ),
        ("pg_stat_reset_backend_stats", &[OID_INT4], OID_VOID),
        ("pg_stat_force_next_flush", &[], OID_VOID),
        (
            "pg_stat_have_stats",
            &[OID_TEXT, OID_OID, OID_INT8],
            OID_BOOL,
        ),
        (
            "pg_stat_have_stats",
            &[OID_TEXT, OID_OID, OID_OID],
            OID_BOOL,
        ),
        (
            "pg_isolation_test_session_is_blocked",
            &[OID_INT4, OID_INT4_ARRAY],
            OID_BOOL,
        ),
        (
            "pg_import_system_collations",
            &[OID_REGNAMESPACE],
            OID_INT4,
        ),
        (
            "pg_log_backend_memory_contexts",
            &[OID_INT4],
            OID_BOOL,
        ),
    ];
    for (name, args, ret) in signatures {
        let def = registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("lookup({name}, {args:?}) failed: {error}"));
        assert_eq!(def.name, *name, "{name}");
        assert_eq!(def.ret, *ret, "{name}");
        assert!(def.kind == rusty_funcs::FunctionKind::Scalar, "{name}");
        assert!(
            registry.iter().any(|definition| definition.name == *name),
            "{name} is not registered"
        );
    }
}
