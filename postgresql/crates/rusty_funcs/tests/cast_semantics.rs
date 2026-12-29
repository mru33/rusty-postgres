//! Cast semantic parity tests.

use rusty_funcs::{FuncError, cast};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_INT2, OID_INT4, OID_INT8};

fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

#[test]
fn bool_cast_rejects_ambiguous_o_prefix() {
    // PostgreSQL rejects a lone "o"/"O" as ambiguous (prefix of both on/off).
    for input in ["o", "O", " o "] {
        let err = cast(&text(input), OID_BOOL).unwrap_err();
        assert_eq!(err.sqlstate(), "22P02", "input={input:?}");
        assert!(
            err.to_string().contains("invalid input syntax for type boolean"),
            "input={input:?} err={err}"
        );
    }

    // Unambiguous prefixes still work.
    assert_eq!(cast(&text("on"), OID_BOOL).unwrap(), Datum::Bool(true));
    assert_eq!(cast(&text("of"), OID_BOOL).unwrap(), Datum::Bool(false));
    assert_eq!(cast(&text("off"), OID_BOOL).unwrap(), Datum::Bool(false));
}

#[test]
fn integer_text_out_of_range_uses_22003() {
    // A syntactically valid integer that does not fit the target type must
    // report numeric_value_out_of_range (22003), not invalid_text_representation.
    let huge = "99999999999999999999999999999999999999";
    let err = cast(&text(huge), OID_INT4).unwrap_err();
    assert_eq!(err, FuncError::Overflow);
    assert_eq!(err.sqlstate(), "22003");

    let err = cast(&text(huge), OID_INT2).unwrap_err();
    assert_eq!(err, FuncError::SmallintOverflow);
    assert_eq!(err.sqlstate(), "22003");

    let err = cast(&text(&format!("-{huge}")), OID_INT8).unwrap_err();
    assert_eq!(err, FuncError::BigintOverflow);
    assert_eq!(err.sqlstate(), "22003");
}

#[test]
fn integer_cast_range_error_is_type_specific() {
    // Out-of-range cast must name the target type (PostgreSQL does this).
    let err = cast(&text("32768"), OID_INT2).unwrap_err();
    assert_eq!(err, FuncError::SmallintOverflow);
    assert_eq!(err.to_string(), "smallint out of range");

    let err = cast(&text("2147483648"), OID_INT4).unwrap_err();
    assert_eq!(err, FuncError::Overflow);
    assert_eq!(err.to_string(), "integer out of range");

    let err = cast(&Datum::Int4(i32::MAX), OID_INT2).unwrap_err();
    assert_eq!(err, FuncError::SmallintOverflow);
    assert_eq!(err.to_string(), "smallint out of range");
}

#[test]
fn float_nan_and_infinity_to_int_are_out_of_range() {
    // PostgreSQL: SELECT 'NaN'::float8::int4 => integer out of range (22003)
    let nan = Datum::Float8(f64::NAN);
    let inf = Datum::Float8(f64::INFINITY);
    let err = cast(&nan, OID_INT4).unwrap_err();
    assert_eq!(err, FuncError::Overflow);
    assert_eq!(err.sqlstate(), "22003");
    let err = cast(&nan, OID_INT2).unwrap_err();
    assert_eq!(err, FuncError::SmallintOverflow);
    assert_eq!(err.sqlstate(), "22003");
    let err = cast(&inf, OID_INT8).unwrap_err();
    assert_eq!(err, FuncError::BigintOverflow);
    assert_eq!(err.sqlstate(), "22003");
}
