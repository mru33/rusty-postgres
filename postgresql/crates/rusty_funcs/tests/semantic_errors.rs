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
        &[Datum::Int4(24), Datum::Int4(0), Datum::Float8(1.0)],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "time field value out of range: 24:00:01");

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

#[test]
fn make_time_and_interval_nonfinite_seconds_report_datetime_field_overflow_sqlstate() {
    let registry = Registry::bootstrap();

    let err = call_err(
        &registry,
        "make_time",
        &[Datum::Int4(0), Datum::Int4(0), Datum::Float8(f64::INFINITY)],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "time field value out of range: 0:00:Infinity");

    let err = call_err(
        &registry,
        "make_time",
        &[
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Float8(f64::NEG_INFINITY),
        ],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(
        err.to_string(),
        "time field value out of range: 0:00:-Infinity"
    );

    let err = call_err(
        &registry,
        "make_interval",
        &[
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Float8(f64::NAN),
        ],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "interval out of range");

    let err = call_err(
        &registry,
        "make_interval",
        &[
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Int4(0),
            Datum::Float8(f64::INFINITY),
        ],
    );
    assert_eq!(err.sqlstate(), "22008");
    assert_eq!(err.to_string(), "interval out of range");
}

#[test]
fn decode_base64_rejects_nonzero_padding_bits() {
    let registry = Registry::bootstrap();

    // "QR==" decodes to the same bytes as "QQ==" ("M") only if the unused
    // low 4 padding bits are ignored; PostgreSQL rejects them.
    let err = call_err(
        &registry,
        "decode",
        &[Datum::Text("QR==".into()), Datum::Text("base64".into())],
    );
    assert_eq!(err.sqlstate(), "22023");
    assert_eq!(err.to_string(), "invalid base64 end sequence");

    // One padding char: the low 2 bits of the last sextet must be zero.
    let err = call_err(
        &registry,
        "decode",
        &[Datum::Text("QUJD=".into()), Datum::Text("base64".into())],
    );
    assert_eq!(err.sqlstate(), "22023");
    assert_eq!(err.to_string(), "invalid base64 end sequence");
}

#[test]
fn repeat_and_pad_report_program_limit_exceeded_sqlstate() {
    let registry = Registry::bootstrap();

    let err = call_err(&registry, "repeat", &[Datum::Text("a".into()), Datum::Int4(i32::MAX)]);
    assert_eq!(err.sqlstate(), "54000");
    assert_eq!(err.to_string(), "requested length too large");

    let err = call_err(
        &registry,
        "lpad",
        &[
            Datum::Text("a".into()),
            Datum::Int4(i32::MAX),
            Datum::Text("x".into()),
        ],
    );
    assert_eq!(err.sqlstate(), "54000");
    assert_eq!(err.to_string(), "requested length too large");

    let err = call_err(
        &registry,
        "rpad",
        &[
            Datum::Text("a".into()),
            Datum::Int4(i32::MAX),
            Datum::Text("x".into()),
        ],
    );
    assert_eq!(err.sqlstate(), "54000");
    assert_eq!(err.to_string(), "requested length too large");
}

#[test]
fn chr_error_sqlstates_match_postgresql() {
    let registry = Registry::bootstrap();

    let err = call_err(&registry, "chr", &[Datum::Int4(0)]);
    assert_eq!(err.sqlstate(), "54000");
    assert_eq!(err.to_string(), "null character not permitted");

    let err = call_err(&registry, "chr", &[Datum::Int4(-1)]);
    assert_eq!(err.sqlstate(), "22023");
    assert_eq!(err.to_string(), "character number must be positive");

    let err = call_err(&registry, "chr", &[Datum::Int4(1_114_112)]);
    assert_eq!(err.sqlstate(), "54000");
    assert_eq!(
        err.to_string(),
        "requested character too large for encoding: 1114112"
    );

    let err = call_err(&registry, "chr", &[Datum::Int4(55_296)]);
    assert_eq!(err.sqlstate(), "54000");
    assert_eq!(
        err.to_string(),
        "requested character not valid for encoding: 55296"
    );
}

#[test]
fn array_position_null_start_reports_null_value_not_allowed() {
    let registry = Registry::bootstrap();
    let array = Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)]);

    let err = call_err(
        &registry,
        "array_position",
        &[array, Datum::Int4(1), Datum::Null],
    );
    assert_eq!(err.sqlstate(), "22004");
    assert_eq!(err.to_string(), "initial position must not be null");
}

#[test]
fn regexp_match_number_errors_match_postgresql() {
    let registry = Registry::bootstrap();

    let substr_zero = call_err(
        &registry,
        "regexp_substr",
        &[
            Datum::Text("abc123".to_owned()),
            Datum::Text("[0-9]".to_owned()),
            Datum::Int4(1),
            Datum::Int4(0),
        ],
    );
    assert_eq!(substr_zero.sqlstate(), "22023");
    assert_eq!(
        substr_zero.to_string(),
        "invalid value for parameter \"n\": 0"
    );

    let substr_negative = call_err(
        &registry,
        "regexp_substr",
        &[
            Datum::Text("abc123".to_owned()),
            Datum::Text("[0-9]".to_owned()),
            Datum::Int4(1),
            Datum::Int4(-3),
        ],
    );
    assert_eq!(substr_negative.sqlstate(), "22023");
    assert_eq!(
        substr_negative.to_string(),
        "invalid value for parameter \"n\": -3"
    );

    let instr_zero = call_err(
        &registry,
        "regexp_instr",
        &[
            Datum::Text("abc123".to_owned()),
            Datum::Text("[0-9]".to_owned()),
            Datum::Int4(1),
            Datum::Int4(0),
        ],
    );
    assert_eq!(instr_zero.sqlstate(), "22023");
    assert_eq!(
        instr_zero.to_string(),
        "invalid value for parameter \"n\": 0"
    );

    let instr_negative = call_err(
        &registry,
        "regexp_instr",
        &[
            Datum::Text("abc123".to_owned()),
            Datum::Text("[0-9]".to_owned()),
            Datum::Int4(1),
            Datum::Int4(-2),
        ],
    );
    assert_eq!(instr_negative.sqlstate(), "22023");
    assert_eq!(
        instr_negative.to_string(),
        "invalid value for parameter \"n\": -2"
    );

    let replace_negative = call_err(
        &registry,
        "regexp_replace",
        &[
            Datum::Text("aaa".to_owned()),
            Datum::Text("a".to_owned()),
            Datum::Text("X".to_owned()),
            Datum::Int4(1),
            Datum::Int4(-1),
        ],
    );
    assert_eq!(replace_negative.sqlstate(), "22023");
    assert_eq!(
        replace_negative.to_string(),
        "invalid value for parameter \"n\": -1"
    );

    // regexp_replace treats N = 0 as "replace every match".
    let replaced = registry
        .call(
            "regexp_replace",
            &[
                Datum::Text("aaa".to_owned()),
                Datum::Text("a".to_owned()),
                Datum::Text("X".to_owned()),
                Datum::Int4(1),
                Datum::Int4(0),
            ],
        )
        .unwrap();
    assert_eq!(replaced, Datum::Text("XXX".to_owned()));

    // Positive match numbers keep their 1-based semantics.
    let second = registry
        .call(
            "regexp_substr",
            &[
                Datum::Text("a1b2".to_owned()),
                Datum::Text("[0-9]".to_owned()),
                Datum::Int4(1),
                Datum::Int4(2),
            ],
        )
        .unwrap();
    assert_eq!(second, Datum::Text("2".to_owned()));
}
