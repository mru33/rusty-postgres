//! Regression tests for SQLSTATE / semantic parity gaps.

use rusty_funcs::{FuncError, Registry, cast};
use rusty_types::datum::Datum;
use rusty_types::datetime::Interval;
use rusty_types::oid::OID_INTERVAL;

fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

#[test]
fn interval_cast_overflow_reports_interval_out_of_range_sqlstate() {
    let err = cast(
        &Datum::Text("999999999999999999 years".to_owned()),
        OID_INTERVAL,
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "interval out of range");
}

#[test]
fn interval_arithmetic_overflow_reports_interval_out_of_range_sqlstate() {
    let registry = Registry::bootstrap();

    let mul_err = call_err(
        &registry,
        "interval_mul",
        &[Datum::Interval(Interval::new(i32::MAX, 0, 0)), Datum::Float8(2.0)],
    );
    assert_eq!(mul_err.sqlstate(), "22008");
    assert_eq!(mul_err.to_string(), "interval out of range");

    let add_err = call_err(
        &registry,
        "interval_pl",
        &[
            Datum::Interval(Interval::new(i32::MAX, 0, 0)),
            Datum::Interval(Interval::new(1, 0, 0)),
        ],
    );
    assert_eq!(add_err.sqlstate(), "22008");
    assert_eq!(add_err.to_string(), "interval out of range");
}

#[test]
fn infinite_interval_mismatch_reports_interval_out_of_range_sqlstate() {
    let registry = Registry::bootstrap();
    let err = call_err(
        &registry,
        "interval_pl",
        &[
            Datum::Interval(Interval::INFINITY),
            Datum::Interval(Interval::NEG_INFINITY),
        ],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "interval out of range");
}

#[test]
fn make_datetime_out_of_range_reports_datetime_field_overflow_sqlstate() {
    let registry = Registry::bootstrap();

    let err = call_err(
        &registry,
        "make_date",
        &[Datum::Int4(0), Datum::Int4(1), Datum::Int4(1)],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "date field value out of range: 0-01-01");

    let err = call_err(
        &registry,
        "make_time",
        &[Datum::Int4(24), Datum::Int4(0), Datum::Float8(0.0)],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "time field value out of range: 24:00:00");

    let err = call_err(
        &registry,
        "make_timestamp",
        &[
            Datum::Int4(0),
            Datum::Int4(1),
            Datum::Int4(1),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Float8(0.0),
        ],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "date field value out of range: 0-01-01");

    let err = call_err(
        &registry,
        "make_timestamptz",
        &[
            Datum::Int4(2024),
            Datum::Int4(1),
            Datum::Int4(1),
            Datum::Int4(25),
            Datum::Int4(0),
            Datum::Float8(0.0),
        ],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "time field value out of range: 25:00:00");
}
