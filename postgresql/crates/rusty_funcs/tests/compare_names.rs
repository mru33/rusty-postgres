//! Integration tests for PostgreSQL comparison, ordering and concatenation
//! function names.

use std::collections::BTreeSet;

use rusty_funcs::{FuncError, Registry};
use rusty_types::bitstring::BitString;
use rusty_types::catalog::{Cid, PgLsn, Tid, Xid, Xid8};
use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::money::Money;
use rusty_types::network::{MacAddr, MacAddr8};
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CID, OID_DATE, OID_FLOAT4, OID_FLOAT8,
    OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL, OID_JSONB, OID_MACADDR, OID_MACADDR8, OID_MONEY,
    OID_NAME, OID_NUMERIC, OID_OID, OID_PG_LSN, OID_TEXT, OID_TID, OID_TIME, OID_TIMESTAMP,
    OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSQUERY, OID_TSVECTOR, OID_VARBIT, OID_XID, OID_XID8,
};
use rusty_types::tsquery::TsQuery;
use rusty_types::tsvector::TsVector;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Parses a date datum.
fn date(value: &str) -> Datum {
    Datum::Date(value.parse::<Date>().unwrap())
}

/// Parses a time datum.
fn time(value: &str) -> Datum {
    Datum::Time(value.parse::<Time>().unwrap())
}

/// Parses a timetz datum.
fn timetz(value: &str) -> Datum {
    Datum::TimeTz(value.parse::<TimeTz>().unwrap())
}

/// Parses a timestamp datum.
fn timestamp(value: &str) -> Datum {
    Datum::Timestamp(value.parse::<Timestamp>().unwrap())
}

/// Parses a timestamptz datum.
fn timestamptz(value: &str) -> Datum {
    Datum::TimestampTz(value.parse::<TimestampTz>().unwrap())
}

/// Parses an interval datum.
fn interval(value: &str) -> Datum {
    Datum::Interval(Interval::parse(value).unwrap())
}

/// Parses a numeric datum.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse::<Numeric>().unwrap())
}

/// Parses a `bit` datum.
fn bit(value: &str) -> Datum {
    Datum::Bit(BitString::parse(value).unwrap())
}

/// Parses a `varbit` datum.
fn varbit(value: &str) -> Datum {
    Datum::VarBit(BitString::parse(value).unwrap())
}

/// Parses a `money` datum.
fn money(value: &str) -> Datum {
    Datum::Money(Money::parse(value).unwrap())
}

/// Parses a `tsvector` datum.
fn tsvector(value: &str) -> Datum {
    Datum::TsVector(TsVector::parse(value).unwrap())
}

/// Parses a `tsquery` datum.
fn tsquery(value: &str) -> Datum {
    Datum::TsQuery(TsQuery::parse(value).unwrap())
}

/// Calls a function, panicking with context on error.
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

#[test]
fn numeric_larger_smaller_and_comparisons() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "int4larger", &[Datum::Int4(2), Datum::Int4(5)]),
        Datum::Int4(5)
    );
    assert_eq!(
        call(&registry, "int4smaller", &[Datum::Int4(2), Datum::Int4(5)]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "int2larger", &[Datum::Int2(-1), Datum::Int2(3)]),
        Datum::Int2(3)
    );
    assert_eq!(
        call(&registry, "int2smaller", &[Datum::Int2(-1), Datum::Int2(3)]),
        Datum::Int2(-1)
    );
    assert_eq!(
        call(&registry, "int8larger", &[Datum::Int8(9), Datum::Int8(4)]),
        Datum::Int8(9)
    );
    assert_eq!(
        call(&registry, "int8smaller", &[Datum::Int8(9), Datum::Int8(4)]),
        Datum::Int8(4)
    );
    assert_eq!(
        call(
            &registry,
            "float4larger",
            &[Datum::Float4(1.5), Datum::Float4(2.5)]
        ),
        Datum::Float4(2.5)
    );
    assert_eq!(
        call(
            &registry,
            "float4smaller",
            &[Datum::Float4(1.5), Datum::Float4(2.5)]
        ),
        Datum::Float4(1.5)
    );
    assert_eq!(
        call(
            &registry,
            "float8larger",
            &[Datum::Float8(1.5), Datum::Float8(2.5)]
        ),
        Datum::Float8(2.5)
    );
    assert!(matches!(
        call(
            &registry,
            "float8larger",
            &[Datum::Float8(1.5), Datum::Float8(f64::NAN)]
        ),
        Datum::Float8(value) if value.is_nan()
    ));
    assert_eq!(
        call(
            &registry,
            "float8smaller",
            &[Datum::Float8(1.5), Datum::Float8(f64::NAN)]
        ),
        Datum::Float8(1.5)
    );
    assert_eq!(
        call(&registry, "numeric_cmp", &[numeric("2.5"), numeric("1.5")]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(
            &registry,
            "numeric_larger",
            &[numeric("2.5"), numeric("1.5")]
        ),
        numeric("2.5")
    );
    assert_eq!(
        call(
            &registry,
            "numeric_smaller",
            &[numeric("2.5"), numeric("1.5")]
        ),
        numeric("1.5")
    );
    assert_eq!(
        call(&registry, "int4eq", &[Datum::Int4(2), Datum::Int4(2)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "int4lt", &[Datum::Int4(2), Datum::Int4(3)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "int42eq", &[Datum::Int4(2), Datum::Int2(2)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "float48lt",
            &[Datum::Float4(1.0), Datum::Float8(2.0)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "float84gt",
            &[Datum::Float8(2.0), Datum::Float4(1.0)]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn boolean_comparisons_use_false_before_true() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "booleq",
            &[Datum::Bool(false), Datum::Bool(false)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "boolne",
            &[Datum::Bool(false), Datum::Bool(true)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "boollt",
            &[Datum::Bool(false), Datum::Bool(true)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "boollt",
            &[Datum::Bool(true), Datum::Bool(false)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "boolle", &[Datum::Bool(true), Datum::Bool(true)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "boolgt",
            &[Datum::Bool(true), Datum::Bool(false)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "boolge",
            &[Datum::Bool(true), Datum::Bool(false)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "boollt", &[Datum::Null, Datum::Bool(true)]),
        Datum::Null
    );
}

#[test]
fn text_bpchar_name_and_char_comparisons() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "texteq", &[text("a"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "textne", &[text("a"), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "text_lt", &[text("a"), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "text_le", &[text("a"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "text_gt", &[text("b"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "text_ge", &[text("a"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "text_larger", &[text("a"), text("b")]),
        text("b")
    );
    assert_eq!(
        call(&registry, "text_smaller", &[text("a"), text("b")]),
        text("a")
    );
    assert_eq!(
        call(&registry, "bpcharcmp", &[text("a "), text("a")]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "bpchareq", &[text("a  "), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpcharlt", &[text("a"), text("b  ")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpchar_larger", &[text("a "), text("b")]),
        text("b")
    );
    assert_eq!(
        call(&registry, "bpchar_smaller", &[text("a "), text("b")]),
        text("a ")
    );
    assert_eq!(
        call(&registry, "nameeq", &[text("abc"), text("abc")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "namelttext", &[text("a"), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "namegetext", &[text("b"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "texteqname", &[text("a"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "textltname", &[text("a"), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "chareq", &[text("a"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "charlt", &[text("a"), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "chargt", &[text("b"), text("a")]),
        Datum::Bool(true)
    );
    assert!(
        registry
            .lookup("bpcharcmp", &[OID_BPCHAR, OID_BPCHAR])
            .is_ok()
    );
    assert!(registry.lookup("nameeqtext", &[OID_NAME, OID_TEXT]).is_ok());
    assert!(registry.lookup("chareq", &[OID_CHAR, OID_CHAR]).is_ok());
}

#[test]
fn bytea_comparisons_and_concat() {
    let registry = Registry::bootstrap();
    let left = Datum::Bytea(vec![1, 2]);
    let right = Datum::Bytea(vec![1, 3]);
    assert_eq!(
        call(&registry, "byteaeq", &[left.clone(), left.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "byteane", &[left.clone(), right.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bytealt", &[left.clone(), right.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "byteale", &[left.clone(), left.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "byteagt", &[right.clone(), left.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "byteage", &[left.clone(), left.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "byteacmp", &[left.clone(), right.clone()]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "bytea_larger", &[left.clone(), right.clone()]),
        right
    );
    assert_eq!(
        call(&registry, "bytea_smaller", &[left.clone(), right]),
        left
    );
    assert_eq!(
        call(
            &registry,
            "byteacat",
            &[Datum::Bytea(vec![1, 2]), Datum::Bytea(vec![3])]
        ),
        Datum::Bytea(vec![1, 2, 3])
    );
}

#[test]
fn date_time_comparisons_and_cross_type_pairs() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "date_cmp",
            &[date("2024-01-01"), date("2024-01-02")]
        ),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(
            &registry,
            "date_eq",
            &[date("2024-01-01"), date("2024-01-01")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_ne",
            &[date("2024-01-01"), date("2024-01-02")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_lt",
            &[date("2024-01-01"), date("2024-01-02")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_le",
            &[date("2024-01-01"), date("2024-01-01")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_gt",
            &[date("2024-01-02"), date("2024-01-01")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_ge",
            &[date("2024-01-01"), date("2024-01-01")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_larger",
            &[date("2024-01-01"), date("2024-01-02")]
        ),
        date("2024-01-02")
    );
    assert_eq!(
        call(
            &registry,
            "date_smaller",
            &[date("2024-01-01"), date("2024-01-02")]
        ),
        date("2024-01-01")
    );

    assert_eq!(
        call(
            &registry,
            "date_cmp_timestamp",
            &[date("2024-01-01"), timestamp("2024-01-01 00:00:00")]
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "date_lt_timestamp",
            &[date("2024-01-01"), timestamp("2024-01-01 00:00:01")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_gt_timestamp",
            &[date("2024-01-02"), timestamp("2024-01-01 23:59:59")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_eq_timestamp",
            &[date("2024-01-01"), timestamp("2024-01-01 00:00:00")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_ne_timestamp",
            &[date("2024-01-01"), timestamp("2024-01-02 00:00:00")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_le_timestamp",
            &[date("2024-01-01"), timestamp("2024-01-01 00:00:00")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "date_ge_timestamp",
            &[date("2024-01-01"), timestamp("2024-01-01 00:00:00")]
        ),
        Datum::Bool(true)
    );

    assert_eq!(
        call(
            &registry,
            "timestamp_cmp_date",
            &[timestamp("2024-01-01 00:00:00"), date("2024-01-01")]
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "date_cmp_timestamptz",
            &[date("2024-01-01"), timestamptz("2024-01-02 00:00:00+00")]
        ),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(
            &registry,
            "date_eq_timestamptz",
            &[date("2024-01-01"), timestamptz("2024-01-01 00:00:00+00")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "timestamptz_cmp_date",
            &[timestamptz("2024-01-02 00:00:00+00"), date("2024-01-01")]
        ),
        Datum::Int4(1)
    );
    assert_eq!(
        call(
            &registry,
            "timestamp_cmp_timestamptz",
            &[
                timestamp("2024-01-01 00:00:00"),
                timestamptz("2024-01-01 00:00:00+00")
            ]
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "timestamp_lt_timestamptz",
            &[
                timestamp("2024-01-01 00:00:00"),
                timestamptz("2024-01-02 00:00:00+00")
            ]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "timestamptz_cmp_timestamp",
            &[
                timestamptz("2024-01-02 00:00:00+00"),
                timestamp("2024-01-01 00:00:00")
            ]
        ),
        Datum::Int4(1)
    );
    assert_eq!(
        call(
            &registry,
            "timestamptz_eq_timestamp",
            &[
                timestamptz("2024-01-01 00:00:00+00"),
                timestamp("2024-01-01 00:00:00")
            ]
        ),
        Datum::Bool(true)
    );

    assert_eq!(
        call(&registry, "time_cmp", &[time("12:00:00"), time("13:00:00")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "time_eq", &[time("12:00:00"), time("12:00:00")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "time_larger",
            &[time("12:00:00"), time("13:00:00")]
        ),
        time("13:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "time_smaller",
            &[time("12:00:00"), time("13:00:00")]
        ),
        time("12:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "timetz_lt",
            &[timetz("09:00:00+00"), timetz("10:00:00+00")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "timetz_cmp",
            &[timetz("10:00:00+00"), timetz("10:00:00+00")]
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "timetz_larger",
            &[timetz("09:00:00+00"), timetz("10:00:00+00")]
        ),
        timetz("10:00:00+00")
    );

    assert_eq!(
        call(
            &registry,
            "timestamp_cmp",
            &[
                timestamp("2024-01-01 00:00:00"),
                timestamp("2024-01-01 00:00:01")
            ]
        ),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(
            &registry,
            "timestamp_larger",
            &[
                timestamp("2024-01-01 00:00:00"),
                timestamp("2024-01-01 00:00:01")
            ]
        ),
        timestamp("2024-01-01 00:00:01")
    );
    assert_eq!(
        call(
            &registry,
            "timestamp_smaller",
            &[
                timestamp("2024-01-01 00:00:00"),
                timestamp("2024-01-01 00:00:01")
            ]
        ),
        timestamp("2024-01-01 00:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "timestamptz_cmp",
            &[
                timestamptz("2024-01-01 00:00:00+00"),
                timestamptz("2024-01-01 00:00:01+00")
            ]
        ),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(
            &registry,
            "timestamptz_eq",
            &[
                timestamptz("2024-01-01 00:00:00+00"),
                timestamptz("2024-01-01 00:00:00+00")
            ]
        ),
        Datum::Bool(true)
    );

    assert_eq!(
        call(
            &registry,
            "interval_cmp",
            &[interval("1 day"), interval("2 days")]
        ),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(
            &registry,
            "interval_eq",
            &[interval("1 day"), interval("1 day")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "interval_larger",
            &[interval("1 day"), interval("2 days")]
        ),
        interval("2 days")
    );
    assert_eq!(
        call(
            &registry,
            "interval_smaller",
            &[interval("1 day"), interval("2 days")]
        ),
        interval("1 day")
    );
    assert_eq!(
        call(
            &registry,
            "interval_cmp",
            &[interval("1 mon"), interval("30 days")]
        ),
        Datum::Int4(0)
    );
}

#[test]
fn bit_and_varbit_comparisons_and_constructors() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "bitcmp", &[bit("101"), bit("110")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "biteq", &[bit("101"), bit("101")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bitne", &[bit("101"), bit("110")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bitlt", &[bit("101"), bit("110")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bitle", &[bit("101"), bit("101")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bitgt", &[bit("110"), bit("101")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bitge", &[bit("101"), bit("101")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "varbitcmp", &[varbit("1"), varbit("10")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "varbiteq", &[varbit("010"), varbit("010")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "varbitne", &[varbit("010"), varbit("011")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "varbitlt", &[varbit("010"), varbit("011")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "varbitle", &[varbit("010"), varbit("010")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "varbitgt", &[varbit("011"), varbit("010")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "varbitge", &[varbit("010"), varbit("010")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bitcat", &[varbit("10"), varbit("01")]),
        varbit("1001")
    );

    assert_eq!(
        call(&registry, "bit", &[Datum::Int4(5), Datum::Int4(4)]),
        bit("0101")
    );
    assert_eq!(
        call(&registry, "bit", &[Datum::Int4(-1), Datum::Int4(8)]),
        bit("11111111")
    );
    assert_eq!(
        call(&registry, "bit", &[Datum::Int8(-1), Datum::Int4(16)]),
        bit("1111111111111111")
    );
    assert_eq!(
        call(&registry, "bit", &[Datum::Int8(5), Datum::Int4(16)]),
        bit("0000000000000101")
    );
    assert_eq!(
        call(
            &registry,
            "bit",
            &[bit("101"), Datum::Int4(5), Datum::Bool(true)]
        ),
        bit("10100")
    );
    assert_eq!(
        call(
            &registry,
            "bit",
            &[bit("1010"), Datum::Int4(2), Datum::Bool(true)]
        ),
        bit("10")
    );
    let error = call_err(
        &registry,
        "bit",
        &[bit("101"), Datum::Int4(5), Datum::Bool(false)],
    );
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn identity_type_comparisons() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "oideq", &[Datum::Oid(1), Datum::Oid(1)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidlt", &[Datum::Oid(1), Datum::Oid(2)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidgt", &[Datum::Oid(2), Datum::Oid(1)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidle", &[Datum::Oid(1), Datum::Oid(1)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidge", &[Datum::Oid(1), Datum::Oid(1)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidne", &[Datum::Oid(1), Datum::Oid(2)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "oidlarger", &[Datum::Oid(1), Datum::Oid(2)]),
        Datum::Oid(2)
    );
    assert_eq!(
        call(&registry, "oidsmaller", &[Datum::Oid(1), Datum::Oid(2)]),
        Datum::Oid(1)
    );

    let tid_a = Datum::Tid(Tid::new(1, 2));
    let tid_b = Datum::Tid(Tid::new(1, 3));
    assert_eq!(
        call(&registry, "tideq", &[tid_a.clone(), tid_a.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "tidlt", &[tid_a.clone(), tid_b.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "tidlarger", &[tid_a.clone(), tid_b.clone()]),
        tid_b
    );
    assert_eq!(
        call(&registry, "tidsmaller", &[tid_a.clone(), tid_b.clone()]),
        tid_a
    );

    assert_eq!(
        call(
            &registry,
            "cideq",
            &[Datum::Cid(Cid(1)), Datum::Cid(Cid(1))]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "xideq",
            &[Datum::Xid(Xid(1)), Datum::Xid(Xid(1))]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "xidneq",
            &[Datum::Xid(Xid(1)), Datum::Xid(Xid(2))]
        ),
        Datum::Bool(true)
    );

    assert_eq!(
        call(
            &registry,
            "xid8eq",
            &[Datum::Xid8(Xid8(1)), Datum::Xid8(Xid8(1))]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "xid8lt",
            &[Datum::Xid8(Xid8(1)), Datum::Xid8(Xid8(2))]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "xid8cmp",
            &[Datum::Xid8(Xid8(2)), Datum::Xid8(Xid8(5))]
        ),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(
            &registry,
            "xid8_larger",
            &[Datum::Xid8(Xid8(2)), Datum::Xid8(Xid8(5))]
        ),
        Datum::Xid8(Xid8(5))
    );
    assert_eq!(
        call(
            &registry,
            "xid8_smaller",
            &[Datum::Xid8(Xid8(2)), Datum::Xid8(Xid8(5))]
        ),
        Datum::Xid8(Xid8(2))
    );

    let lsn_a = Datum::PgLsn(PgLsn::parse("0/1").unwrap());
    let lsn_b = Datum::PgLsn(PgLsn::parse("1/0").unwrap());
    assert_eq!(
        call(&registry, "pg_lsn_cmp", &[lsn_a.clone(), lsn_b.clone()]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "pg_lsn_lt", &[lsn_a.clone(), lsn_b.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "pg_lsn_larger", &[lsn_a.clone(), lsn_b.clone()]),
        lsn_b
    );
    assert_eq!(
        call(&registry, "pg_lsn_smaller", &[lsn_a.clone(), lsn_b.clone()]),
        lsn_a
    );

    let mac_a = Datum::MacAddr("08:00:2b:01:02:03".parse::<MacAddr>().unwrap());
    let mac_b = Datum::MacAddr("08:00:2b:01:02:05".parse::<MacAddr>().unwrap());
    assert_eq!(
        call(&registry, "macaddr_cmp", &[mac_a, mac_b]),
        Datum::Int4(-1)
    );
    let mac8_a = Datum::MacAddr8("08:00:2b:01:02:03:04:05".parse::<MacAddr8>().unwrap());
    let mac8_b = Datum::MacAddr8("08:00:2b:01:02:03:04:06".parse::<MacAddr8>().unwrap());
    assert_eq!(
        call(&registry, "macaddr8_cmp", &[mac8_a, mac8_b]),
        Datum::Int4(-1)
    );

    let low = Datum::Enum {
        oid: 42,
        label: "a".to_owned(),
    };
    let high = Datum::Enum {
        oid: 42,
        label: "b".to_owned(),
    };
    assert_eq!(
        call(&registry, "enum_larger", &[low.clone(), high.clone()]),
        high
    );
    assert_eq!(call(&registry, "enum_smaller", &[low.clone(), high]), low);
}

#[test]
fn money_text_search_and_concat_comparisons() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "cash_cmp", &[money("1.00"), money("2.00")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "cash_cmp", &[money("2.00"), money("2.00")]),
        Datum::Int4(0)
    );

    assert_eq!(
        call(&registry, "tsvector_cmp", &[tsvector("a"), tsvector("b")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(
            &registry,
            "tsvector_eq",
            &[tsvector("a b"), tsvector("b a")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "tsvector_ne", &[tsvector("a"), tsvector("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "tsvector_lt", &[tsvector("a"), tsvector("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "tsvector_le", &[tsvector("a"), tsvector("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "tsvector_gt", &[tsvector("b"), tsvector("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "tsvector_ge", &[tsvector("a"), tsvector("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "tsvector_concat",
            &[tsvector("a"), tsvector("b")]
        ),
        tsvector("a b")
    );

    assert_eq!(
        call(&registry, "tsquery_cmp", &[tsquery("a"), tsquery("b")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(
            &registry,
            "tsquery_eq",
            &[tsquery("a & b"), tsquery("a & b")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "tsquery_lt", &[tsquery("a"), tsquery("b")]),
        Datum::Bool(true)
    );

    assert_eq!(
        call(&registry, "anytextcat", &[Datum::Int4(42), text(" items")]),
        text("42 items")
    );
    assert_eq!(
        call(&registry, "textanycat", &[text("count "), Datum::Int4(42)]),
        text("count 42")
    );
    assert_eq!(
        call(&registry, "anytextcat", &[text("a"), text("b")]),
        text("ab")
    );
    assert_eq!(
        call(&registry, "anytextcat", &[text("count "), Datum::Int4(42)]),
        text("count 42")
    );
    assert_eq!(
        call(&registry, "textanycat", &[Datum::Int4(42), text(" items")]),
        text("42 items")
    );
    assert_eq!(
        call(&registry, "anytextcat", &[Datum::Null, text("b")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "textanycat", &[text("a"), Datum::Null]),
        Datum::Null
    );
}

#[test]
fn bool_and_char_constructors() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "bool", &[Datum::Int4(1)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bool", &[Datum::Int4(0)]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "bool", &[Datum::Jsonb("true".into())]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bool", &[Datum::Jsonb("null".into())]),
        Datum::Null
    );
    assert_eq!(call(&registry, "char", &[Datum::Int4(65)]), text("A"));
    assert_eq!(call(&registry, "char", &[text("xyz")]), text("x"));
    assert_eq!(call(&registry, "char", &[text("")]), text(""));
    let error = call_err(&registry, "char", &[Datum::Int4(1000)]);
    assert_eq!(error.sqlstate(), "22003");
}

#[test]
fn lookup_and_registration_sweep() {
    let registry = Registry::bootstrap();
    let registered: BTreeSet<&str> = registry.iter().map(|def| def.name).collect();
    let added = [
        "int2eq",
        "int2ne",
        "int2lt",
        "int2le",
        "int2gt",
        "int2ge",
        "int2larger",
        "int2smaller",
        "int4eq",
        "int4ne",
        "int4lt",
        "int4le",
        "int4gt",
        "int4ge",
        "int4larger",
        "int4smaller",
        "int8eq",
        "int8ne",
        "int8lt",
        "int8le",
        "int8gt",
        "int8ge",
        "int8larger",
        "int8smaller",
        "float4eq",
        "float4ne",
        "float4lt",
        "float4le",
        "float4gt",
        "float4ge",
        "float4larger",
        "float4smaller",
        "float8eq",
        "float8ne",
        "float8lt",
        "float8le",
        "float8gt",
        "float8ge",
        "float8larger",
        "float8smaller",
        "numeric_cmp",
        "numeric_eq",
        "numeric_ne",
        "numeric_lt",
        "numeric_le",
        "numeric_gt",
        "numeric_ge",
        "numeric_larger",
        "numeric_smaller",
        "int24eq",
        "int24ne",
        "int24lt",
        "int24le",
        "int24gt",
        "int24ge",
        "int42eq",
        "int42ne",
        "int42lt",
        "int42le",
        "int42gt",
        "int42ge",
        "int28eq",
        "int28ne",
        "int28lt",
        "int28le",
        "int28gt",
        "int28ge",
        "int82eq",
        "int82ne",
        "int82lt",
        "int82le",
        "int82gt",
        "int82ge",
        "int48eq",
        "int48ne",
        "int48lt",
        "int48le",
        "int48gt",
        "int48ge",
        "int84eq",
        "int84ne",
        "int84lt",
        "int84le",
        "int84gt",
        "int84ge",
        "float48eq",
        "float48ne",
        "float48lt",
        "float48le",
        "float48gt",
        "float48ge",
        "float84eq",
        "float84ne",
        "float84lt",
        "float84le",
        "float84gt",
        "float84ge",
        "booleq",
        "boolne",
        "boollt",
        "boolle",
        "boolgt",
        "boolge",
        "texteq",
        "textne",
        "text_lt",
        "text_le",
        "text_gt",
        "text_ge",
        "text_larger",
        "text_smaller",
        "bpchareq",
        "bpcharne",
        "bpcharlt",
        "bpcharle",
        "bpchargt",
        "bpcharge",
        "bpcharcmp",
        "bpchar_larger",
        "bpchar_smaller",
        "nameeq",
        "namene",
        "namelt",
        "namele",
        "namegt",
        "namege",
        "nameeqtext",
        "namenetext",
        "namelttext",
        "nameletext",
        "namegttext",
        "namegetext",
        "texteqname",
        "textnename",
        "textltname",
        "textlename",
        "textgtname",
        "textgename",
        "chareq",
        "charne",
        "charlt",
        "charle",
        "chargt",
        "charge",
        "byteaeq",
        "byteane",
        "bytealt",
        "byteale",
        "byteagt",
        "byteage",
        "byteacmp",
        "bytea_larger",
        "bytea_smaller",
        "byteacat",
        "date_cmp",
        "date_eq",
        "date_ne",
        "date_lt",
        "date_le",
        "date_gt",
        "date_ge",
        "date_larger",
        "date_smaller",
        "time_cmp",
        "time_eq",
        "time_ne",
        "time_lt",
        "time_le",
        "time_gt",
        "time_ge",
        "time_larger",
        "time_smaller",
        "timetz_cmp",
        "timetz_eq",
        "timetz_ne",
        "timetz_lt",
        "timetz_le",
        "timetz_gt",
        "timetz_ge",
        "timetz_larger",
        "timetz_smaller",
        "timestamp_cmp",
        "timestamp_eq",
        "timestamp_ne",
        "timestamp_lt",
        "timestamp_le",
        "timestamp_gt",
        "timestamp_ge",
        "timestamp_larger",
        "timestamp_smaller",
        "timestamptz_cmp",
        "timestamptz_eq",
        "timestamptz_ne",
        "timestamptz_lt",
        "timestamptz_le",
        "timestamptz_gt",
        "timestamptz_ge",
        "timestamptz_larger",
        "timestamptz_smaller",
        "interval_cmp",
        "interval_eq",
        "interval_ne",
        "interval_lt",
        "interval_le",
        "interval_gt",
        "interval_ge",
        "interval_larger",
        "interval_smaller",
        "date_cmp_timestamp",
        "date_eq_timestamp",
        "date_ne_timestamp",
        "date_lt_timestamp",
        "date_le_timestamp",
        "date_gt_timestamp",
        "date_ge_timestamp",
        "date_cmp_timestamptz",
        "date_eq_timestamptz",
        "date_ne_timestamptz",
        "date_lt_timestamptz",
        "date_le_timestamptz",
        "date_gt_timestamptz",
        "date_ge_timestamptz",
        "timestamp_cmp_date",
        "timestamp_eq_date",
        "timestamp_ne_date",
        "timestamp_lt_date",
        "timestamp_le_date",
        "timestamp_gt_date",
        "timestamp_ge_date",
        "timestamptz_cmp_date",
        "timestamptz_eq_date",
        "timestamptz_ne_date",
        "timestamptz_lt_date",
        "timestamptz_le_date",
        "timestamptz_gt_date",
        "timestamptz_ge_date",
        "timestamp_cmp_timestamptz",
        "timestamp_eq_timestamptz",
        "timestamp_ne_timestamptz",
        "timestamp_lt_timestamptz",
        "timestamp_le_timestamptz",
        "timestamp_gt_timestamptz",
        "timestamp_ge_timestamptz",
        "timestamptz_cmp_timestamp",
        "timestamptz_eq_timestamp",
        "timestamptz_ne_timestamp",
        "timestamptz_lt_timestamp",
        "timestamptz_le_timestamp",
        "timestamptz_gt_timestamp",
        "timestamptz_ge_timestamp",
        "oideq",
        "oidne",
        "oidlt",
        "oidle",
        "oidgt",
        "oidge",
        "oidlarger",
        "oidsmaller",
        "tideq",
        "tidne",
        "tidlt",
        "tidle",
        "tidgt",
        "tidge",
        "tidlarger",
        "tidsmaller",
        "cideq",
        "xideq",
        "xidneq",
        "xid8eq",
        "xid8ne",
        "xid8lt",
        "xid8le",
        "xid8gt",
        "xid8ge",
        "xid8cmp",
        "xid8_larger",
        "xid8_smaller",
        "pg_lsn_cmp",
        "pg_lsn_eq",
        "pg_lsn_ne",
        "pg_lsn_lt",
        "pg_lsn_le",
        "pg_lsn_gt",
        "pg_lsn_ge",
        "pg_lsn_larger",
        "pg_lsn_smaller",
        "macaddr_cmp",
        "macaddr8_cmp",
        "cash_cmp",
        "tsvector_cmp",
        "tsvector_eq",
        "tsvector_ne",
        "tsvector_lt",
        "tsvector_le",
        "tsvector_gt",
        "tsvector_ge",
        "tsvector_concat",
        "tsquery_cmp",
        "tsquery_eq",
        "tsquery_ne",
        "tsquery_lt",
        "tsquery_le",
        "tsquery_gt",
        "tsquery_ge",
        "enum_larger",
        "enum_smaller",
        "anytextcat",
        "textanycat",
        "bool",
        "char",
        "bit",
        "bitcmp",
        "biteq",
        "bitne",
        "bitlt",
        "bitle",
        "bitgt",
        "bitge",
        "varbitcmp",
        "varbiteq",
        "varbitne",
        "varbitlt",
        "varbitle",
        "varbitgt",
        "varbitge",
    ];
    for name in added {
        assert!(registered.contains(name), "missing registered name {name}");
    }

    for def in registry.iter() {
        registry.lookup(def.name, def.args).unwrap_or_else(|error| {
            panic!("lookup failed for {} {:?}: {error}", def.name, def.args)
        });
    }

    let signatures: &[(&str, &[u32])] = &[
        ("int4larger", &[OID_INT4, OID_INT4]),
        ("int8larger", &[OID_INT8, OID_INT8]),
        ("float8smaller", &[OID_FLOAT8, OID_FLOAT8]),
        ("boollt", &[OID_BOOL, OID_BOOL]),
        ("numeric_cmp", &[OID_NUMERIC, OID_NUMERIC]),
        ("int24eq", &[OID_INT2, OID_INT4]),
        ("float84ge", &[OID_FLOAT8, OID_FLOAT4]),
        ("texteq", &[OID_TEXT, OID_TEXT]),
        ("bpchar_larger", &[OID_BPCHAR, OID_BPCHAR]),
        ("nameeq", &[OID_NAME, OID_NAME]),
        ("nameeqtext", &[OID_NAME, OID_TEXT]),
        ("chareq", &[OID_CHAR, OID_CHAR]),
        ("byteacat", &[OID_BYTEA, OID_BYTEA]),
        ("date_cmp_timestamp", &[OID_DATE, OID_TIMESTAMP]),
        ("time_eq", &[OID_TIME, OID_TIME]),
        ("timestamp_eq", &[OID_TIMESTAMP, OID_TIMESTAMP]),
        ("timestamptz_eq", &[OID_TIMESTAMPTZ, OID_TIMESTAMPTZ]),
        ("timetz_larger", &[OID_TIMETZ, OID_TIMETZ]),
        ("interval_larger", &[OID_INTERVAL, OID_INTERVAL]),
        ("bitcmp", &[OID_BIT, OID_BIT]),
        ("varbitcmp", &[OID_VARBIT, OID_VARBIT]),
        ("oidlarger", &[OID_OID, OID_OID]),
        ("tidlarger", &[OID_TID, OID_TID]),
        ("cideq", &[OID_CID, OID_CID]),
        ("xidneq", &[OID_XID, OID_XID]),
        ("xid8cmp", &[OID_XID8, OID_XID8]),
        ("pg_lsn_cmp", &[OID_PG_LSN, OID_PG_LSN]),
        ("macaddr_cmp", &[OID_MACADDR, OID_MACADDR]),
        ("macaddr8_cmp", &[OID_MACADDR8, OID_MACADDR8]),
        ("cash_cmp", &[OID_MONEY, OID_MONEY]),
        ("tsvector_concat", &[OID_TSVECTOR, OID_TSVECTOR]),
        ("tsquery_cmp", &[OID_TSQUERY, OID_TSQUERY]),
        ("anytextcat", &[OID_INT4, OID_TEXT]),
        ("textanycat", &[OID_TEXT, OID_INT4]),
        ("bool", &[OID_INT4]),
        ("bool", &[OID_JSONB]),
        ("char", &[OID_TEXT]),
        ("bit", &[OID_INT4, OID_INT4]),
    ];
    for (name, args) in signatures {
        let definition = registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("lookup {name} {args:?}: {error}"));
        assert_eq!(definition.name, *name);
    }
    assert!(
        registry
            .lookup("bpcharcmp", &[OID_BPCHAR, OID_BPCHAR])
            .is_ok()
    );
    assert!(registry.lookup("nameeq", &[OID_NAME, OID_NAME]).is_ok());
    assert!(registry.lookup("chareq", &[OID_CHAR, OID_CHAR]).is_ok());
}
