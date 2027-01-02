//! Cast semantic parity tests.

use rusty_funcs::{FuncError, cast};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_BYTEA, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_JSON, OID_JSONB,
    OID_NUMERIC, OID_OID,
};

fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

#[test]
fn bytea_cast_decodes_text_and_reports_postgres_errors() {
    for (input, bytes) in [
        ("", b"".as_slice()),
        ("\\x00 ff", b"\0\xff".as_slice()),
        (r" \000\377\\ ", b" \0\xff\\ ".as_slice()),
    ] {
        assert_eq!(
            cast(&text(input), OID_BYTEA).unwrap(),
            Datum::Bytea(bytes.to_vec())
        );
    }
    for (input, code) in [
        ("\\x0", "22023"),
        ("\\x0 0", "22023"),
        (r"\q", "22P02"),
        (r"\400", "22P02"),
        ("\0", "22021"),
    ] {
        assert_eq!(cast(&text(input), OID_BYTEA).unwrap_err().sqlstate(), code);
    }
    assert_eq!(cast(&Datum::Null, OID_BYTEA).unwrap(), Datum::Null);
    assert_eq!(
        cast(&Datum::Bytea(vec![0, 255]), OID_BYTEA).unwrap(),
        Datum::Bytea(vec![0, 255])
    );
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
    // PostgreSQL includes the input value and target type in the message.
    let huge = "99999999999999999999999999999999999999";
    let err = cast(&text(huge), OID_INT4).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        format!("value \"{huge}\" is out of range for type integer")
    );

    let err = cast(&text(huge), OID_INT2).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        format!("value \"{huge}\" is out of range for type smallint")
    );

    let neg = format!("-{huge}");
    let err = cast(&text(&neg), OID_INT8).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        format!("value \"{neg}\" is out of range for type bigint")
    );
}

#[test]
fn integer_cast_range_error_is_type_specific() {
    // Out-of-range text cast must name the target type (PostgreSQL does this).
    let err = cast(&text("32768"), OID_INT2).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "value \"32768\" is out of range for type smallint"
    );

    let err = cast(&text("2147483648"), OID_INT4).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "value \"2147483648\" is out of range for type integer"
    );

    let err = cast(&text("-2147483649"), OID_INT4).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "value \"-2147483649\" is out of range for type integer"
    );

    // Non-text cast keeps PostgreSQL's short form.
    let err = cast(&Datum::Int4(i32::MAX), OID_INT2).unwrap_err();
    assert_eq!(err, FuncError::SmallintOverflow);
    assert_eq!(err.to_string(), "smallint out of range");
}

#[test]
fn bytea_to_int_overflow_is_type_specific() {
    // PostgreSQL: bytea->int2/int4/int8 reports target-specific out of range.
    let err = cast(&Datum::Bytea(vec![0x01, 0x02, 0x03]), OID_INT2).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(err.to_string(), "smallint out of range");

    let err = cast(
        &Datum::Bytea(vec![0x01, 0x02, 0x03, 0x04, 0x05]),
        OID_INT4,
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(err.to_string(), "integer out of range");

    let err = cast(&Datum::Bytea(vec![0; 9]), OID_INT8).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(err.to_string(), "bigint out of range");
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

#[test]
fn signed_nan_text_casts_to_float() {
    // PostgreSQL accepts +NaN/-NaN for float input and normalizes to NaN.
    for input in ["+NaN", "-NaN", "+nan", "-nan", "  -NAN  "] {
        match cast(&text(input), OID_FLOAT8).unwrap() {
            Datum::Float8(value) => assert!(value.is_nan(), "float8 {input:?}"),
            other => panic!("expected float8 for {input:?}, got {other:?}"),
        }
        match cast(&text(input), OID_FLOAT4).unwrap() {
            Datum::Float4(value) => assert!(value.is_nan(), "float4 {input:?}"),
            other => panic!("expected float4 for {input:?}, got {other:?}"),
        }
    }
}

#[test]
fn signed_nan_text_casts_to_numeric() {
    for input in ["+NaN", "-NaN", "+nan", "-nan", "  -NAN  "] {
        match cast(&text(input), OID_NUMERIC).unwrap() {
            Datum::Numeric(value) => {
                assert!(value.is_nan(), "numeric {input:?}");
                assert_eq!(value.to_string(), "NaN");
            }
            other => panic!("expected numeric for {input:?}, got {other:?}"),
        }
    }
}

#[test]
fn float_special_values_cast_to_numeric() {
    // PostgreSQL preserves NaN and infinities when casting float to numeric.
    match cast(&Datum::Float8(f64::NAN), OID_NUMERIC).unwrap() {
        Datum::Numeric(value) => assert!(value.is_nan()),
        other => panic!("expected numeric, got {other:?}"),
    }
    match cast(&Datum::Float4(f32::NAN), OID_NUMERIC).unwrap() {
        Datum::Numeric(value) => assert!(value.is_nan()),
        other => panic!("expected numeric, got {other:?}"),
    }
    match cast(&Datum::Float8(f64::INFINITY), OID_NUMERIC).unwrap() {
        Datum::Numeric(value) => assert_eq!(value.to_string(), "Infinity"),
        other => panic!("expected numeric, got {other:?}"),
    }
    match cast(&Datum::Float8(f64::NEG_INFINITY), OID_NUMERIC).unwrap() {
        Datum::Numeric(value) => assert_eq!(value.to_string(), "-Infinity"),
        other => panic!("expected numeric, got {other:?}"),
    }
    match cast(&Datum::Float4(f32::INFINITY), OID_NUMERIC).unwrap() {
        Datum::Numeric(value) => assert_eq!(value.to_string(), "Infinity"),
        other => panic!("expected numeric, got {other:?}"),
    }
    match cast(&Datum::Float4(f32::NEG_INFINITY), OID_NUMERIC).unwrap() {
        Datum::Numeric(value) => assert_eq!(value.to_string(), "-Infinity"),
        other => panic!("expected numeric, got {other:?}"),
    }
}

#[test]
fn numeric_special_values_cast_to_float() {
    // PostgreSQL preserves NaN and infinities when casting numeric to float.
    let nan = cast(&text("NaN"), OID_NUMERIC).unwrap();
    let inf = cast(&text("Infinity"), OID_NUMERIC).unwrap();
    let neg_inf = cast(&text("-Infinity"), OID_NUMERIC).unwrap();

    match cast(&nan, OID_FLOAT8).unwrap() {
        Datum::Float8(value) => assert!(value.is_nan()),
        other => panic!("expected float8, got {other:?}"),
    }
    match cast(&inf, OID_FLOAT8).unwrap() {
        Datum::Float8(value) => assert!(value.is_infinite() && value.is_sign_positive()),
        other => panic!("expected float8, got {other:?}"),
    }
    match cast(&neg_inf, OID_FLOAT8).unwrap() {
        Datum::Float8(value) => assert!(value.is_infinite() && value.is_sign_negative()),
        other => panic!("expected float8, got {other:?}"),
    }
    match cast(&nan, OID_FLOAT4).unwrap() {
        Datum::Float4(value) => assert!(value.is_nan()),
        other => panic!("expected float4, got {other:?}"),
    }
    match cast(&inf, OID_FLOAT4).unwrap() {
        Datum::Float4(value) => assert!(value.is_infinite() && value.is_sign_positive()),
        other => panic!("expected float4, got {other:?}"),
    }
    match cast(&neg_inf, OID_FLOAT4).unwrap() {
        Datum::Float4(value) => assert!(value.is_infinite() && value.is_sign_negative()),
        other => panic!("expected float4, got {other:?}"),
    }
}

#[test]
fn invalid_json_cast_uses_22p02() {
    // PostgreSQL reports invalid JSON input as invalid_text_representation (22P02).
    let err = cast(&text("not json"), OID_JSON).unwrap_err();
    assert_eq!(err.sqlstate(), "22P02");
    assert!(err.to_string().contains("invalid input syntax for type json"));

    let err = cast(&text("{]"), OID_JSONB).unwrap_err();
    assert_eq!(err.sqlstate(), "22P02");
    assert!(err.to_string().contains("invalid input syntax for type json"));
}

#[test]
fn oid_out_of_range_uses_22003_and_oid_message() {
    // PostgreSQL: SELECT '-1'::oid => ERROR:  oid out of range (22003)
    let err = cast(&text("-1"), OID_OID).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(err.to_string(), "oid out of range");

    let err = cast(&text("4294967296"), OID_OID).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(err.to_string(), "oid out of range");

    // Syntactically valid but too-large integer text is out of range, not bad syntax.
    let err = cast(&text("999999999999999999999999999999"), OID_OID).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(err.to_string(), "oid out of range");

    let err = cast(&Datum::Int4(-1), OID_OID).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(err.to_string(), "oid out of range");
}

#[test]
fn numeric_text_accepts_signed_infinity() {
    // PostgreSQL accepts +Infinity (and inf spellings) for numeric.
    let pos = cast(&text("+Infinity"), OID_NUMERIC).unwrap();
    let pos_inf = cast(&text("Infinity"), OID_NUMERIC).unwrap();
    assert_eq!(pos, pos_inf);

    let pos = cast(&text("+inf"), OID_NUMERIC).unwrap();
    assert_eq!(pos, pos_inf);

    let neg = cast(&text("-inf"), OID_NUMERIC).unwrap();
    let neg_inf = cast(&text("-Infinity"), OID_NUMERIC).unwrap();
    assert_eq!(neg, neg_inf);
}

#[test]
fn numeric_text_out_of_range_uses_22003() {
    // A numerically out-of-range numeric literal must report
    // numeric_value_out_of_range (22003), not a datetime field error.
    let err = cast(&text("1e99999999999999999999"), OID_NUMERIC).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert!(
        err.to_string().contains("value overflows numeric format"),
        "{err}"
    );
}

#[test]
fn integer_text_accepts_non_decimal_prefixes() {
    assert_eq!(cast(&text("0x10"), OID_INT4).unwrap(), Datum::Int4(16));
    assert_eq!(cast(&text("0Xff"), OID_INT4).unwrap(), Datum::Int4(255));
    assert_eq!(cast(&text("0b1010"), OID_INT4).unwrap(), Datum::Int4(10));
    assert_eq!(cast(&text("0B11"), OID_INT4).unwrap(), Datum::Int4(3));
    assert_eq!(cast(&text("0o17"), OID_INT4).unwrap(), Datum::Int4(15));
    assert_eq!(cast(&text("0O7"), OID_INT4).unwrap(), Datum::Int4(7));
    assert_eq!(cast(&text("-0x10"), OID_INT4).unwrap(), Datum::Int4(-16));
    assert_eq!(cast(&text("+0b10"), OID_INT4).unwrap(), Datum::Int4(2));
    assert_eq!(cast(&text("0x7FFFFFFF"), OID_INT4).unwrap(), Datum::Int4(i32::MAX));
    assert_eq!(
        cast(&text("-0x80000000"), OID_INT4).unwrap(),
        Datum::Int4(i32::MIN)
    );
    assert_eq!(
        cast(&text("-0x8000000000000000"), OID_INT8).unwrap(),
        Datum::Int8(i64::MIN)
    );

    let err = cast(&text("0x80000000"), OID_INT4).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "value \"0x80000000\" is out of range for type integer"
    );

    let err = cast(&text("0x"), OID_INT4).unwrap_err();
    assert_eq!(err.sqlstate(), "22P02");
    assert_eq!(
        err.to_string(),
        "invalid input syntax for type integer: \"0x\""
    );

    let err = cast(&text("0b2"), OID_INT4).unwrap_err();
    assert_eq!(err.sqlstate(), "22P02");
    assert_eq!(
        err.to_string(),
        "invalid input syntax for type integer: \"0b2\""
    );
}
