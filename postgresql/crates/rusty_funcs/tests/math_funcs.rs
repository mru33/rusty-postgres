//! Integration tests for the standard mathematical functions.

use std::f64::consts::PI;

use rusty_funcs::{FuncError, Registry};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_NUMERIC};

/// Builds a numeric datum from a decimal string.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse::<Numeric>().expect("valid numeric"))
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}) failed: {error}"))
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry
        .call(name, args)
        .expect_err(&format!("{name}({args:?}) should fail"))
}

/// Returns the `float8` value of a call.
fn call_float8(registry: &Registry, name: &str, args: &[Datum]) -> f64 {
    match call(registry, name, args) {
        Datum::Float8(value) => value,
        other => panic!("{name}({args:?}) returned {other:?}, expected float8"),
    }
}

/// Asserts two floating-point values are equal within a tight tolerance.
fn assert_close(actual: f64, expected: f64, label: &str) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "{label}: {actual} != {expected}"
    );
}

#[test]
fn abs_overloads_and_prefix_operator() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "abs", &[Datum::Int2(-5)]), Datum::Int2(5));
    assert_eq!(call(&registry, "abs", &[Datum::Int4(-5)]), Datum::Int4(5));
    assert_eq!(call(&registry, "abs", &[Datum::Int8(-5)]), Datum::Int8(5));
    assert_eq!(call(&registry, "abs", &[numeric("-5.50")]), numeric("5.50"));
    assert_eq!(
        call(&registry, "abs", &[Datum::Float4(-1.5)]),
        Datum::Float4(1.5)
    );
    assert_eq!(
        call(&registry, "abs", &[Datum::Float8(-1.5)]),
        Datum::Float8(1.5)
    );

    assert_eq!(call(&registry, "@", &[Datum::Int2(-7)]), Datum::Int2(7));
    assert_eq!(call(&registry, "@", &[Datum::Int4(-7)]), Datum::Int4(7));
    assert_eq!(call(&registry, "@", &[Datum::Int8(-7)]), Datum::Int8(7));
    assert_eq!(call(&registry, "@", &[numeric("-7.50")]), numeric("7.50"));
    assert_eq!(
        call(&registry, "@", &[Datum::Float4(-2.5)]),
        Datum::Float4(2.5)
    );
    assert_eq!(
        call(&registry, "@", &[Datum::Float8(-2.5)]),
        Datum::Float8(2.5)
    );

    let smallint = call_err(&registry, "abs", &[Datum::Int2(i16::MIN)]);
    assert_eq!(smallint, FuncError::SmallintOverflow);
    assert_eq!(smallint.sqlstate(), "22003");
    let int = call_err(&registry, "abs", &[Datum::Int4(i32::MIN)]);
    assert_eq!(int, FuncError::Overflow);
    assert_eq!(int.sqlstate(), "22003");
    let bigint = call_err(&registry, "abs", &[Datum::Int8(i64::MIN)]);
    assert_eq!(bigint, FuncError::BigintOverflow);
    assert_eq!(bigint.sqlstate(), "22003");
}

#[test]
fn ceil_ceiling_floor_overloads() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "ceil", &[Datum::Float8(2.4)]),
        Datum::Float8(3.0)
    );
    assert_eq!(
        call(&registry, "ceiling", &[Datum::Float8(2.4)]),
        Datum::Float8(3.0)
    );
    assert_eq!(
        call(&registry, "ceil", &[Datum::Float8(-2.4)]),
        Datum::Float8(-2.0)
    );
    assert_eq!(
        call(&registry, "floor", &[Datum::Float8(-2.4)]),
        Datum::Float8(-3.0)
    );
    assert_eq!(
        call(&registry, "floor", &[Datum::Float8(2.4)]),
        Datum::Float8(2.0)
    );

    assert_eq!(call(&registry, "ceil", &[numeric("2.40")]), numeric("3"));
    assert_eq!(
        call(&registry, "ceiling", &[numeric("-2.40")]),
        numeric("-2")
    );
    assert_eq!(call(&registry, "floor", &[numeric("-2.40")]), numeric("-3"));
    assert_eq!(call(&registry, "floor", &[numeric("2.40")]), numeric("2"));
    assert_eq!(call(&registry, "ceil", &[numeric("2.40")]).to_string(), "3");
    assert_eq!(
        call(&registry, "floor", &[numeric("-2.40")]).to_string(),
        "-3"
    );
}

#[test]
fn round_overloads() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "round", &[Datum::Float8(2.4)]),
        Datum::Float8(2.0)
    );
    assert_eq!(
        call(&registry, "round", &[Datum::Float8(2.5)]),
        Datum::Float8(2.0)
    );
    assert_eq!(
        call(&registry, "round", &[Datum::Float8(3.5)]),
        Datum::Float8(4.0)
    );

    assert_eq!(call(&registry, "round", &[numeric("2.4")]), numeric("2"));
    assert_eq!(call(&registry, "round", &[numeric("2.5")]), numeric("3"));
    assert_eq!(call(&registry, "round", &[numeric("-2.5")]), numeric("-3"));
    assert_eq!(
        call(&registry, "round", &[numeric("123.456"), Datum::Int4(2)]),
        numeric("123.46")
    );
    assert_eq!(
        call(&registry, "round", &[numeric("125"), Datum::Int4(-1)]),
        numeric("130")
    );
    assert_eq!(
        call(&registry, "round", &[numeric("150"), Datum::Int4(-2)]),
        numeric("200")
    );
    assert_eq!(
        call(&registry, "round", &[numeric("125"), Datum::Int4(-2)]),
        numeric("100")
    );
    assert_eq!(
        call(&registry, "round", &[numeric("-125"), Datum::Int4(-2)]),
        numeric("-100")
    );
}

#[test]
fn trunc_overloads() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "trunc", &[Datum::Float8(2.9)]),
        Datum::Float8(2.0)
    );
    assert_eq!(
        call(&registry, "trunc", &[Datum::Float8(-2.9)]),
        Datum::Float8(-2.0)
    );
    assert_eq!(
        call(&registry, "trunc", &[numeric("123.456")]),
        numeric("123")
    );
    assert_eq!(
        call(&registry, "trunc", &[numeric("-123.456")]),
        numeric("-123")
    );
    assert_eq!(
        call(&registry, "trunc", &[numeric("123.456"), Datum::Int4(2)]),
        numeric("123.45")
    );
    assert_eq!(
        call(&registry, "trunc", &[numeric("123.456"), Datum::Int4(-1)]),
        numeric("120")
    );
    assert_eq!(
        call(&registry, "trunc", &[numeric("-123.456"), Datum::Int4(-2)]),
        numeric("-100")
    );
    assert_eq!(
        call(&registry, "trunc", &[numeric("99.9"), Datum::Int4(-2)]),
        numeric("0")
    );
}

#[test]
fn sqrt_overloads() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "sqrt", &[Datum::Float8(16.0)]),
        Datum::Float8(4.0)
    );
    assert_eq!(
        call(&registry, "sqrt", &[Datum::Float8(0.0)]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(&registry, "sqrt", &[numeric("16")]).to_string(),
        "4.000000000000000"
    );
    assert_eq!(
        call(&registry, "sqrt", &[numeric("2")]),
        numeric("1.414213562373095")
    );
    for value in [
        call_err(&registry, "sqrt", &[Datum::Float8(-1.0)]),
        call_err(&registry, "sqrt", &[numeric("-1")]),
    ] {
        assert_eq!(value.sqlstate(), "2201F");
        assert_eq!(
            value.to_string(),
            "cannot take square root of a negative number"
        );
    }
    assert!(call_float8(&registry, "sqrt", &[Datum::Float8(f64::NAN)]).is_nan());
    assert_eq!(
        call(&registry, "sqrt", &[Datum::Float8(f64::INFINITY)]),
        Datum::Float8(f64::INFINITY)
    );
    assert_eq!(
        call(&registry, "cbrt", &[Datum::Float8(27.0)]),
        Datum::Float8(3.0)
    );
    assert_eq!(
        call(&registry, "cbrt", &[Datum::Float8(-8.0)]),
        Datum::Float8(-2.0)
    );
    assert_eq!(
        call(&registry, "cbrt", &[Datum::Float8(0.0)]),
        Datum::Float8(0.0)
    );
}

#[test]
fn exp_overloads() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "exp", &[Datum::Float8(0.0)]),
        Datum::Float8(1.0)
    );
    assert_close(
        call_float8(&registry, "exp", &[Datum::Float8(1.0)]),
        std::f64::consts::E,
        "exp(1.0)",
    );
    assert_eq!(
        call(&registry, "exp", &[Datum::Float8(f64::NEG_INFINITY)]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(&registry, "exp", &[Datum::Float8(f64::INFINITY)]),
        Datum::Float8(f64::INFINITY)
    );
    assert_eq!(
        call(&registry, "exp", &[numeric("0")]).to_string(),
        "1.0000000000000000"
    );
    assert_eq!(
        call(&registry, "exp", &[numeric("1")]).to_string(),
        "2.7182818284590452"
    );
    assert_eq!(
        call(&registry, "exp", &[numeric("-Infinity")]),
        numeric("0")
    );
    assert_eq!(
        call(&registry, "exp", &[numeric("Infinity")]),
        numeric("Infinity")
    );
    match call(&registry, "exp", &[numeric("NaN")]) {
        Datum::Numeric(value) => assert!(value.is_nan()),
        other => panic!("expected numeric NaN, got {other:?}"),
    }
    let overflow = call_err(&registry, "exp", &[Datum::Float8(1000.0)]);
    assert_eq!(overflow.sqlstate(), "22003");
    assert!(overflow.to_string().contains("overflow"));
}

#[test]
fn ln_overloads_and_errors() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "ln", &[Datum::Float8(1.0)]),
        Datum::Float8(0.0)
    );
    assert_close(
        call_float8(&registry, "ln", &[Datum::Float8(std::f64::consts::E)]),
        1.0,
        "ln(e)",
    );
    assert_eq!(
        call(&registry, "ln", &[numeric("1")]).to_string(),
        "0.0000000000000000"
    );
    assert_eq!(
        call(&registry, "ln", &[numeric("2")]).to_string(),
        "0.6931471805599453"
    );
    assert_eq!(
        call(&registry, "ln", &[numeric("10")]).to_string(),
        "2.3025850929940457"
    );
    assert_eq!(
        call(&registry, "ln", &[numeric("3")]).to_string(),
        "1.0986122886681097"
    );
    for error in [
        call_err(&registry, "ln", &[Datum::Float8(0.0)]),
        call_err(&registry, "ln", &[numeric("0")]),
        call_err(&registry, "log", &[Datum::Float8(0.0)]),
        call_err(&registry, "log", &[numeric("0")]),
        call_err(&registry, "log10", &[Datum::Float8(0.0)]),
    ] {
        assert_eq!(error.sqlstate(), "2201E");
        assert_eq!(error.to_string(), "cannot take logarithm of zero");
    }
    for error in [
        call_err(&registry, "ln", &[Datum::Float8(-1.0)]),
        call_err(&registry, "ln", &[numeric("-1")]),
        call_err(&registry, "log", &[Datum::Float8(-1.0)]),
        call_err(&registry, "log", &[numeric("-1")]),
        call_err(&registry, "log10", &[Datum::Float8(-1.0)]),
    ] {
        assert_eq!(error.sqlstate(), "2201E");
        assert_eq!(
            error.to_string(),
            "cannot take logarithm of a negative number"
        );
    }
    assert!(call_float8(&registry, "ln", &[Datum::Float8(f64::NAN)]).is_nan());
    match call(&registry, "ln", &[numeric("NaN")]) {
        Datum::Numeric(value) => assert!(value.is_nan()),
        other => panic!("expected numeric NaN, got {other:?}"),
    }
}

#[test]
fn log_and_log10_overloads() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "log", &[Datum::Float8(100.0)]),
        Datum::Float8(2.0)
    );
    assert_eq!(
        call(&registry, "log10", &[Datum::Float8(1000.0)]),
        Datum::Float8(3.0)
    );
    assert_eq!(
        call(&registry, "log", &[Datum::Float8(1.0)]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(&registry, "log", &[numeric("100")]).to_string(),
        "2.0000000000000000"
    );
    assert_eq!(
        call(&registry, "log10", &[numeric("100")]).to_string(),
        "2.0000000000000000"
    );
    assert_eq!(
        call(&registry, "log", &[numeric("2"), numeric("8")]).to_string(),
        "3.0000000000000000"
    );
    assert_eq!(
        call(&registry, "log", &[numeric("10"), numeric("100")]),
        numeric("2")
    );
    let zero = call_err(&registry, "log", &[numeric("2"), numeric("0")]);
    assert_eq!(zero.sqlstate(), "2201E");
    assert_eq!(zero.to_string(), "cannot take logarithm of zero");
    let negative = call_err(&registry, "log", &[numeric("2"), numeric("-8")]);
    assert_eq!(negative.sqlstate(), "2201E");
    assert_eq!(
        negative.to_string(),
        "cannot take logarithm of a negative number"
    );
    let base_one = call_err(&registry, "log", &[numeric("1"), numeric("10")]);
    assert_eq!(base_one, FuncError::DivisionByZero);
    assert_eq!(base_one.sqlstate(), "22012");
}

#[test]
fn power_and_pow_overloads() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "power",
            &[Datum::Float8(2.0), Datum::Float8(10.0)]
        ),
        Datum::Float8(1024.0)
    );
    assert_eq!(
        call(&registry, "pow", &[Datum::Float8(2.0), Datum::Float8(10.0)]),
        Datum::Float8(1024.0)
    );
    assert_eq!(
        call(
            &registry,
            "power",
            &[Datum::Float8(0.0), Datum::Float8(0.0)]
        ),
        Datum::Float8(1.0)
    );
    assert_eq!(
        call(
            &registry,
            "power",
            &[Datum::Float8(-8.0), Datum::Float8(2.0)]
        ),
        Datum::Float8(64.0)
    );
    assert_eq!(
        call(
            &registry,
            "power",
            &[Datum::Float8(-2.0), Datum::Float8(3.0)]
        ),
        Datum::Float8(-8.0)
    );
    assert_eq!(
        call(&registry, "power", &[numeric("2.0"), numeric("10.0")]),
        numeric("1024")
    );
    assert_eq!(
        call(&registry, "power", &[numeric("2.0"), numeric("10.0")]).to_string(),
        "1024.0000000000000"
    );
    assert_eq!(
        call(&registry, "pow", &[numeric("4"), numeric("0.5")]),
        numeric("2")
    );
    assert_eq!(
        call(&registry, "power", &[numeric("2"), numeric("-1")]),
        numeric("0.5")
    );
    assert_eq!(
        call(&registry, "power", &[numeric("0"), numeric("0")]),
        numeric("1")
    );

    let zero_negative = call_err(
        &registry,
        "power",
        &[Datum::Float8(0.0), Datum::Float8(-1.0)],
    );
    assert_eq!(zero_negative.sqlstate(), "2201F");
    assert_eq!(
        zero_negative.to_string(),
        "zero raised to a negative power is undefined"
    );
    let zero_negative_numeric = call_err(&registry, "power", &[numeric("0"), numeric("-1")]);
    assert_eq!(zero_negative_numeric.sqlstate(), "2201F");
    assert_eq!(
        zero_negative_numeric.to_string(),
        "zero raised to a negative power is undefined"
    );
    let complex = call_err(
        &registry,
        "power",
        &[Datum::Float8(-8.0), Datum::Float8(0.5)],
    );
    assert_eq!(complex.sqlstate(), "2201F");
    assert_eq!(
        complex.to_string(),
        "a negative number raised to a non-integer power yields a complex result"
    );
    let complex_numeric = call_err(&registry, "power", &[numeric("-2"), numeric("0.5")]);
    assert_eq!(complex_numeric.sqlstate(), "2201F");
    assert_eq!(
        complex_numeric.to_string(),
        "a negative number raised to a non-integer power yields a complex result"
    );
    let overflow = call_err(
        &registry,
        "power",
        &[Datum::Float8(1e308), Datum::Float8(2.0)],
    );
    assert_eq!(overflow.sqlstate(), "22003");
    assert_eq!(
        call(
            &registry,
            "power",
            &[Datum::Float8(f64::NAN), Datum::Float8(0.0)]
        ),
        Datum::Float8(1.0)
    );
    assert_eq!(
        call(
            &registry,
            "power",
            &[Datum::Float8(f64::INFINITY), Datum::Float8(0.0)]
        ),
        Datum::Float8(1.0)
    );
    assert_close(
        call_float8(
            &registry,
            "power",
            &[Datum::Float8(2.0), Datum::Float8(0.5)],
        ),
        std::f64::consts::SQRT_2,
        "power(2,0.5)",
    );
}

#[test]
fn pi_sign_and_scale() {
    let registry = Registry::bootstrap();
    assert_close(call_float8(&registry, "pi", &[]), PI, "pi()");

    assert_eq!(
        call(&registry, "sign", &[Datum::Float8(-2.5)]),
        Datum::Float8(-1.0)
    );
    assert_eq!(
        call(&registry, "sign", &[Datum::Float8(0.0)]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(&registry, "sign", &[Datum::Float8(3.5)]),
        Datum::Float8(1.0)
    );
    assert_eq!(
        call(&registry, "sign", &[Datum::Float8(f64::NAN)]),
        Datum::Float8(0.0)
    );
    assert_eq!(call(&registry, "sign", &[numeric("-2.5")]), numeric("-1"));
    assert_eq!(call(&registry, "sign", &[numeric("0")]), numeric("0"));
    assert_eq!(call(&registry, "sign", &[numeric("2.5")]), numeric("1"));
    match call(&registry, "sign", &[numeric("NaN")]) {
        Datum::Numeric(value) => assert!(value.is_nan()),
        other => panic!("expected numeric NaN, got {other:?}"),
    }

    assert_eq!(
        call(&registry, "scale", &[numeric("1.230")]),
        Datum::Int4(3)
    );
    assert_eq!(call(&registry, "scale", &[numeric("12")]), Datum::Int4(0));
    assert_eq!(
        call(&registry, "scale", &[numeric("12.00")]),
        Datum::Int4(2)
    );
    assert_eq!(call(&registry, "scale", &[numeric("NaN")]), Datum::Null);
    assert_eq!(
        call(&registry, "scale", &[numeric("Infinity")]),
        Datum::Null
    );
}

#[test]
fn sign_floating_nan_and_negative_zero_return_zero() {
    let registry = Registry::bootstrap();

    for value in [f64::NAN, -0.0_f64] {
        assert_eq!(
            call(&registry, "sign", &[Datum::Float8(value)]),
            Datum::Float8(0.0),
            "sign(float8 {value}) must be zero"
        );
    }
    for value in [f32::NAN, -0.0_f32] {
        assert_eq!(
            call(&registry, "sign", &[Datum::Float4(value)]),
            Datum::Float4(0.0),
            "sign(float4 {value}) must be zero"
        );
    }

    // The numeric overload keeps NaN, matching PostgreSQL's numeric sign.
    match call(&registry, "sign", &[numeric("NaN")]) {
        Datum::Numeric(value) => assert!(value.is_nan()),
        other => panic!("expected numeric NaN, got {other:?}"),
    }
}

#[test]
fn div_numeric_truncates_toward_zero() {
    let registry = Registry::bootstrap();
    let div = |left: &str, right: &str| call(&registry, "div", &[numeric(left), numeric(right)]);

    assert_eq!(div("11", "3"), numeric("3"));
    assert_eq!(div("10", "3"), numeric("3"));
    assert_eq!(div("11.9", "3"), numeric("3"));
    assert_eq!(div("10.9", "3"), numeric("3"));
    assert_eq!(div("-11", "3"), numeric("-3"));
    assert_eq!(div("-10.9", "3"), numeric("-3"));
    assert_eq!(div("11", "-3"), numeric("-3"));
    assert_eq!(div("-11", "-3"), numeric("3"));
    assert_eq!(div("11.0", "3.0"), numeric("3"));
    assert_eq!(div("5.5", "2"), numeric("2"));
    assert_eq!(div("100", "0.1"), numeric("1000"));
    assert_eq!(div("1", "0.3"), numeric("3"));
    assert_eq!(div("0.3", "0.1"), numeric("3"));

    let zero = call_err(&registry, "div", &[numeric("1"), numeric("0")]);
    assert_eq!(zero, FuncError::DivisionByZero);
    assert_eq!(zero.sqlstate(), "22012");
}

#[test]
fn div_numeric_preserves_nan_and_infinity() {
    let registry = Registry::bootstrap();
    let div = |left: Datum, right: Datum| call(&registry, "div", &[left, right]);

    match div(numeric("NaN"), numeric("3")) {
        Datum::Numeric(value) => assert!(value.is_nan()),
        other => panic!("div(NaN, 3) should be NaN, got {other:?}"),
    }
    // NaN is detected before the zero divisor check, as in PostgreSQL.
    match div(numeric("NaN"), numeric("0")) {
        Datum::Numeric(value) => assert!(value.is_nan()),
        other => panic!("div(NaN, 0) should be NaN, got {other:?}"),
    }
    assert_eq!(
        div(Datum::Numeric(Numeric::infinity()), numeric("3")),
        Datum::Numeric(Numeric::infinity())
    );
    assert_eq!(
        div(Datum::Numeric(Numeric::neg_infinity()), numeric("3")),
        Datum::Numeric(Numeric::neg_infinity())
    );
    assert_eq!(
        div(numeric("1"), Datum::Numeric(Numeric::infinity())),
        numeric("0")
    );
    match div(
        Datum::Numeric(Numeric::infinity()),
        Datum::Numeric(Numeric::infinity()),
    ) {
        Datum::Numeric(value) => assert!(value.is_nan()),
        other => panic!("div(Inf, Inf) should be NaN, got {other:?}"),
    }
}

#[test]
fn trigonometric_and_hyperbolic_functions() {
    let registry = Registry::bootstrap();
    for (name, argument, expected) in [
        ("sin", 0.0, 0.0),
        ("sin", PI / 2.0, 1.0),
        ("cos", 0.0, 1.0),
        ("cos", PI, -1.0),
        ("tan", PI / 4.0, 1.0),
        ("asin", 1.0, PI / 2.0),
        ("acos", 0.0, PI / 2.0),
        ("atan", 1.0, PI / 4.0),
        ("sinh", 1.0, 1.1752011936438014),
        ("cosh", 1.0, 1.5430806348152437),
        ("tanh", 1.0, 0.7615941559557649),
        ("asinh", 1.0, 0.881373587019543),
        ("acosh", 2.0, 1.3169578969248166),
        ("atanh", 0.5, 0.5493061443340549),
    ] {
        let actual = call_float8(&registry, name, &[Datum::Float8(argument)]);
        assert_close(actual, expected, name);
    }
    assert_close(
        call_float8(
            &registry,
            "atan2",
            &[Datum::Float8(1.0), Datum::Float8(1.0)],
        ),
        PI / 4.0,
        "atan2(1,1)",
    );
    assert_close(
        call_float8(
            &registry,
            "atan2",
            &[Datum::Float8(0.0), Datum::Float8(-1.0)],
        ),
        PI,
        "atan2(0,-1)",
    );
    assert_close(
        call_float8(
            &registry,
            "atan2",
            &[Datum::Float8(-1.0), Datum::Float8(0.0)],
        ),
        -PI / 2.0,
        "atan2(-1,0)",
    );

    assert_eq!(
        call(&registry, "acosh", &[Datum::Float8(1.0)]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(&registry, "asinh", &[Datum::Float8(0.0)]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(&registry, "atanh", &[Datum::Float8(0.0)]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(&registry, "atanh", &[Datum::Float8(1.0)]),
        Datum::Float8(f64::INFINITY)
    );
    assert_eq!(
        call(&registry, "atanh", &[Datum::Float8(-1.0)]),
        Datum::Float8(f64::NEG_INFINITY)
    );
    assert_eq!(
        call(&registry, "sinh", &[Datum::Float8(f64::INFINITY)]),
        Datum::Float8(f64::INFINITY)
    );
    assert_eq!(
        call(&registry, "cosh", &[Datum::Float8(f64::INFINITY)]),
        Datum::Float8(f64::INFINITY)
    );
    assert_eq!(
        call(&registry, "tanh", &[Datum::Float8(f64::INFINITY)]),
        Datum::Float8(1.0)
    );
    assert_eq!(
        call(&registry, "asinh", &[Datum::Float8(f64::NEG_INFINITY)]),
        Datum::Float8(f64::NEG_INFINITY)
    );
    assert_eq!(
        call(&registry, "acosh", &[Datum::Float8(f64::INFINITY)]),
        Datum::Float8(f64::INFINITY)
    );

    for (name, argument) in [
        ("asin", 2.0),
        ("acos", -2.0),
        ("acosh", 0.5),
        ("atanh", 1.5),
        ("sin", f64::INFINITY),
        ("cos", f64::NEG_INFINITY),
        ("tan", f64::INFINITY),
    ] {
        let error = call_err(&registry, name, &[Datum::Float8(argument)]);
        assert_eq!(error.sqlstate(), "22003", "{name}({argument})");
        assert_eq!(
            error.to_string(),
            "input is out of range",
            "{name}({argument})"
        );
    }
}

#[test]
fn operator_aliases() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "|/", &[Datum::Float8(25.0)]),
        Datum::Float8(5.0)
    );
    assert_eq!(
        call(&registry, "||/", &[Datum::Float8(27.0)]),
        Datum::Float8(3.0)
    );
    assert_eq!(
        call(&registry, "^", &[Datum::Float8(2.0), Datum::Float8(10.0)]),
        Datum::Float8(1024.0)
    );
    assert_eq!(
        call(&registry, "^", &[numeric("2"), numeric("10")]),
        numeric("1024")
    );
}

#[test]
fn registered_signatures_keep_postgresql_oids() {
    let registry = Registry::bootstrap();
    let signatures: &[(&str, &[u32], u32)] = &[
        ("abs", &[OID_INT2], OID_INT2),
        ("abs", &[OID_INT4], OID_INT4),
        ("abs", &[OID_INT8], OID_INT8),
        ("abs", &[OID_NUMERIC], OID_NUMERIC),
        ("abs", &[OID_FLOAT4], OID_FLOAT4),
        ("abs", &[OID_FLOAT8], OID_FLOAT8),
        ("ceil", &[OID_FLOAT8], OID_FLOAT8),
        ("ceil", &[OID_NUMERIC], OID_NUMERIC),
        ("ceiling", &[OID_FLOAT8], OID_FLOAT8),
        ("ceiling", &[OID_NUMERIC], OID_NUMERIC),
        ("floor", &[OID_FLOAT8], OID_FLOAT8),
        ("floor", &[OID_NUMERIC], OID_NUMERIC),
        ("round", &[OID_FLOAT8], OID_FLOAT8),
        ("round", &[OID_NUMERIC], OID_NUMERIC),
        ("round", &[OID_NUMERIC, OID_INT4], OID_NUMERIC),
        ("trunc", &[OID_FLOAT8], OID_FLOAT8),
        ("trunc", &[OID_NUMERIC], OID_NUMERIC),
        ("trunc", &[OID_NUMERIC, OID_INT4], OID_NUMERIC),
        ("sqrt", &[OID_FLOAT8], OID_FLOAT8),
        ("sqrt", &[OID_NUMERIC], OID_NUMERIC),
        ("cbrt", &[OID_FLOAT8], OID_FLOAT8),
        ("exp", &[OID_FLOAT8], OID_FLOAT8),
        ("exp", &[OID_NUMERIC], OID_NUMERIC),
        ("ln", &[OID_FLOAT8], OID_FLOAT8),
        ("ln", &[OID_NUMERIC], OID_NUMERIC),
        ("log", &[OID_FLOAT8], OID_FLOAT8),
        ("log", &[OID_NUMERIC], OID_NUMERIC),
        ("log", &[OID_NUMERIC, OID_NUMERIC], OID_NUMERIC),
        ("log10", &[OID_FLOAT8], OID_FLOAT8),
        ("pi", &[], OID_FLOAT8),
        ("power", &[OID_FLOAT8, OID_FLOAT8], OID_FLOAT8),
        ("power", &[OID_NUMERIC, OID_NUMERIC], OID_NUMERIC),
        ("pow", &[OID_FLOAT8, OID_FLOAT8], OID_FLOAT8),
        ("pow", &[OID_NUMERIC, OID_NUMERIC], OID_NUMERIC),
        ("scale", &[OID_NUMERIC], OID_INT4),
        ("sign", &[OID_FLOAT8], OID_FLOAT8),
        ("sign", &[OID_NUMERIC], OID_NUMERIC),
        ("atan2", &[OID_FLOAT8, OID_FLOAT8], OID_FLOAT8),
        ("tanh", &[OID_FLOAT8], OID_FLOAT8),
    ];
    for (name, args, expected) in signatures {
        let definition = registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("lookup {name}({args:?}) failed: {error}"));
        assert_eq!(definition.ret, *expected, "{name}({args:?})");
    }
    for name in [
        "sin", "cos", "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh", "asinh", "acosh",
        "atanh",
    ] {
        let definition = registry.lookup(name, &[OID_FLOAT8]).expect(name);
        assert_eq!(definition.ret, OID_FLOAT8, "{name}");
    }
}

#[test]
fn null_propagation() {
    let registry = Registry::bootstrap();
    for (name, args) in [
        ("abs", vec![Datum::Null]),
        ("ceil", vec![Datum::Null]),
        ("floor", vec![Datum::Null]),
        ("round", vec![Datum::Null]),
        ("trunc", vec![Datum::Null]),
        ("sqrt", vec![Datum::Null]),
        ("cbrt", vec![Datum::Null]),
        ("exp", vec![Datum::Null]),
        ("ln", vec![Datum::Null]),
        ("log", vec![Datum::Null]),
        ("log", vec![Datum::Null, numeric("2")]),
        ("power", vec![Datum::Null, Datum::Null]),
        ("sign", vec![Datum::Null]),
        ("scale", vec![Datum::Null]),
        ("sin", vec![Datum::Null]),
        ("atan2", vec![Datum::Null, Datum::Float8(1.0)]),
        ("@", vec![Datum::Null]),
    ] {
        assert_eq!(call(&registry, name, &args), Datum::Null, "{name}");
    }
}
