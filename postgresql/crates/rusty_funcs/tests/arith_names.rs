//! Tests for PostgreSQL arithmetic, bitwise, numeric and float function names.

use rusty_funcs::{FuncError, OID_ANY, Registry};
use rusty_types::datum::Datum;
use rusty_types::money::Money;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_MONEY, OID_NUMERIC,
};

/// Parses a numeric datum.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse::<Numeric>().expect("valid numeric"))
}

/// Parses a money datum.
fn money(value: &str) -> Datum {
    Datum::Money(Money::parse(value).expect("valid money"))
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

#[test]
fn mixed_integer_arithmetic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "int24pl", &[Datum::Int2(2), Datum::Int4(3)]),
        Datum::Int4(5)
    );
    assert_eq!(
        call(&registry, "int24mi", &[Datum::Int2(2), Datum::Int4(3)]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "int24mul", &[Datum::Int2(300), Datum::Int4(100_000)]),
        Datum::Int4(30_000_000)
    );
    assert_eq!(
        call(&registry, "int24div", &[Datum::Int2(-7), Datum::Int4(2)]),
        Datum::Int4(-3)
    );
    assert_eq!(
        call(&registry, "int42pl", &[Datum::Int4(3), Datum::Int2(2)]),
        Datum::Int4(5)
    );
    assert_eq!(
        call(&registry, "int42div", &[Datum::Int4(-7), Datum::Int2(2)]),
        Datum::Int4(-3)
    );
    assert_eq!(
        call(&registry, "int28pl", &[Datum::Int2(2), Datum::Int8(3)]),
        Datum::Int8(5)
    );
    assert_eq!(
        call(&registry, "int28mul", &[Datum::Int2(4), Datum::Int8(5)]),
        Datum::Int8(20)
    );
    assert_eq!(
        call(&registry, "int82div", &[Datum::Int8(9), Datum::Int2(4)]),
        Datum::Int8(2)
    );
    assert_eq!(
        call(&registry, "int48pl", &[Datum::Int4(3), Datum::Int8(4)]),
        Datum::Int8(7)
    );
    assert_eq!(
        call(&registry, "int48mul", &[Datum::Int4(3), Datum::Int8(4)]),
        Datum::Int8(12)
    );
    assert_eq!(
        call(&registry, "int84mi", &[Datum::Int8(10), Datum::Int4(3)]),
        Datum::Int8(7)
    );
    assert_eq!(
        call(&registry, "int84div", &[Datum::Int8(9), Datum::Int4(4)]),
        Datum::Int8(2)
    );

    let divide = call_err(
        &registry,
        "int24div",
        &[Datum::Int2(1), Datum::Int4(0)],
    );
    assert_eq!(divide, FuncError::DivisionByZero);
    assert_eq!(divide.sqlstate(), "22012");
    assert_eq!(
        call_err(&registry, "int84div", &[Datum::Int8(1), Datum::Int4(0)]).sqlstate(),
        "22012"
    );

    let overflow = call_err(
        &registry,
        "int24pl",
        &[Datum::Int2(i16::MAX), Datum::Int4(i32::MAX)],
    );
    assert_eq!(overflow, FuncError::Overflow);
    assert_eq!(overflow.sqlstate(), "22003");
    let bigint = call_err(
        &registry,
        "int48pl",
        &[Datum::Int4(i32::MAX), Datum::Int8(i64::MAX)],
    );
    assert_eq!(bigint, FuncError::BigintOverflow);
    assert_eq!(bigint.sqlstate(), "22003");
}

#[test]
fn mixed_float_arithmetic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "float48pl",
            &[Datum::Float4(1.5), Datum::Float8(2.5)]
        ),
        Datum::Float8(4.0)
    );
    assert_eq!(
        call(
            &registry,
            "float48mi",
            &[Datum::Float4(5.0), Datum::Float8(2.0)]
        ),
        Datum::Float8(3.0)
    );
    assert_eq!(
        call(
            &registry,
            "float48mul",
            &[Datum::Float4(1.5), Datum::Float8(2.0)]
        ),
        Datum::Float8(3.0)
    );
    assert_eq!(
        call(
            &registry,
            "float48div",
            &[Datum::Float4(1.0), Datum::Float8(2.0)]
        ),
        Datum::Float8(0.5)
    );
    assert_eq!(
        call(
            &registry,
            "float84pl",
            &[Datum::Float8(2.5), Datum::Float4(1.5)]
        ),
        Datum::Float8(4.0)
    );
    assert_eq!(
        call(
            &registry,
            "float84div",
            &[Datum::Float8(1.0), Datum::Float4(2.0)]
        ),
        Datum::Float8(0.5)
    );

    let error = call_err(
        &registry,
        "float48div",
        &[Datum::Float4(1.0), Datum::Float8(0.0)],
    );
    assert_eq!(error, FuncError::DivisionByZero);
    assert_eq!(error.sqlstate(), "22012");
}

#[test]
fn bitwise_and_abs_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "int2and", &[Datum::Int2(6), Datum::Int2(3)]),
        Datum::Int2(2)
    );
    assert_eq!(
        call(&registry, "int2or", &[Datum::Int2(6), Datum::Int2(3)]),
        Datum::Int2(7)
    );
    assert_eq!(
        call(&registry, "int2xor", &[Datum::Int2(6), Datum::Int2(3)]),
        Datum::Int2(5)
    );
    assert_eq!(
        call(&registry, "int2not", &[Datum::Int2(0)]),
        Datum::Int2(-1)
    );
    assert_eq!(
        call(&registry, "int2shl", &[Datum::Int2(1), Datum::Int4(3)]),
        Datum::Int2(8)
    );
    assert_eq!(
        call(&registry, "int2shr", &[Datum::Int2(8), Datum::Int4(2)]),
        Datum::Int2(2)
    );
    assert_eq!(
        call(&registry, "int2abs", &[Datum::Int2(-5)]),
        Datum::Int2(5)
    );

    assert_eq!(
        call(&registry, "int4and", &[Datum::Int4(6), Datum::Int4(3)]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "int4or", &[Datum::Int4(6), Datum::Int4(3)]),
        Datum::Int4(7)
    );
    assert_eq!(
        call(&registry, "int4xor", &[Datum::Int4(6), Datum::Int4(3)]),
        Datum::Int4(5)
    );
    assert_eq!(
        call(&registry, "int4not", &[Datum::Int4(0)]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "int4shl", &[Datum::Int4(1), Datum::Int4(4)]),
        Datum::Int4(16)
    );
    assert_eq!(
        call(&registry, "int4shr", &[Datum::Int4(16), Datum::Int4(2)]),
        Datum::Int4(4)
    );
    assert_eq!(
        call(&registry, "int4abs", &[Datum::Int4(-5)]),
        Datum::Int4(5)
    );
    assert_eq!(
        call(&registry, "int4inc", &[Datum::Int4(41)]),
        Datum::Int4(42)
    );

    assert_eq!(
        call(&registry, "int8and", &[Datum::Int8(6), Datum::Int8(3)]),
        Datum::Int8(2)
    );
    assert_eq!(
        call(&registry, "int8or", &[Datum::Int8(6), Datum::Int8(3)]),
        Datum::Int8(7)
    );
    assert_eq!(
        call(&registry, "int8xor", &[Datum::Int8(6), Datum::Int8(3)]),
        Datum::Int8(5)
    );
    assert_eq!(
        call(&registry, "int8not", &[Datum::Int8(0)]),
        Datum::Int8(-1)
    );
    assert_eq!(
        call(&registry, "int8shl", &[Datum::Int8(1), Datum::Int4(40)]),
        Datum::Int8(1 << 40)
    );
    assert_eq!(
        call(&registry, "int8shr", &[Datum::Int8(-8), Datum::Int4(1)]),
        Datum::Int8(-4)
    );
    assert_eq!(
        call(&registry, "int8abs", &[Datum::Int8(-5)]),
        Datum::Int8(5)
    );
    assert_eq!(
        call(&registry, "int8inc", &[Datum::Int8(41)]),
        Datum::Int8(42)
    );
    assert_eq!(
        call(&registry, "int8dec", &[Datum::Int8(41)]),
        Datum::Int8(40)
    );
    assert_eq!(
        call(
            &registry,
            "int8inc_any",
            &[Datum::Int8(41), Datum::Text("ignored".into())]
        ),
        Datum::Int8(42)
    );
    assert_eq!(
        call(
            &registry,
            "int8dec_any",
            &[Datum::Int8(41), Datum::Text("ignored".into())]
        ),
        Datum::Int8(40)
    );

    let smallint = call_err(&registry, "int2abs", &[Datum::Int2(i16::MIN)]);
    assert_eq!(smallint, FuncError::SmallintOverflow);
    assert_eq!(smallint.sqlstate(), "22003");
    let int = call_err(&registry, "int4abs", &[Datum::Int4(i32::MIN)]);
    assert_eq!(int, FuncError::Overflow);
    assert_eq!(int.sqlstate(), "22003");
    let bigint = call_err(&registry, "int8abs", &[Datum::Int8(i64::MIN)]);
    assert_eq!(bigint, FuncError::BigintOverflow);
    assert_eq!(bigint.sqlstate(), "22003");
    assert_eq!(
        call_err(&registry, "int4inc", &[Datum::Int4(i32::MAX)]),
        FuncError::Overflow
    );
    assert_eq!(
        call_err(&registry, "int8inc", &[Datum::Int8(i64::MAX)]),
        FuncError::BigintOverflow
    );
    assert_eq!(
        call_err(&registry, "int8dec", &[Datum::Int8(i64::MIN)]),
        FuncError::BigintOverflow
    );
}

#[test]
fn numeric_helper_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "numeric_abs", &[numeric("-5.50")]),
        numeric("5.50")
    );
    assert_eq!(
        call(&registry, "numeric_uplus", &[numeric("5.50")]),
        numeric("5.50")
    );
    assert_eq!(
        call(&registry, "numeric_inc", &[numeric("1.5")]),
        numeric("2.5")
    );
    assert_eq!(
        call(&registry, "numeric_cmp", &[numeric("1"), numeric("2")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "numeric_cmp", &[numeric("2"), numeric("2")]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "numeric_cmp", &[numeric("3"), numeric("2")]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "numeric_cmp", &[numeric("1"), numeric("NaN")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "numeric_cmp", &[numeric("NaN"), numeric("NaN")]),
        Datum::Int4(0)
    );

    assert_eq!(
        call(&registry, "numeric_eq", &[numeric("2"), numeric("2.00")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "numeric_ne", &[numeric("2"), numeric("2.00")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "numeric_lt", &[numeric("1"), numeric("2")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "numeric_le", &[numeric("2"), numeric("2")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "numeric_gt", &[numeric("3"), numeric("2")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "numeric_ge", &[numeric("1"), numeric("2")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "numeric_larger", &[numeric("1.5"), numeric("2.5")]),
        numeric("2.5")
    );
    assert_eq!(
        call(&registry, "numeric_smaller", &[numeric("1.5"), numeric("2.5")]),
        numeric("1.5")
    );
    assert_eq!(
        call(&registry, "numeric_larger", &[numeric("1"), numeric("NaN")]),
        numeric("NaN")
    );
    assert_eq!(
        call(&registry, "numeric_smaller", &[numeric("1"), numeric("NaN")]),
        numeric("1")
    );

    assert_eq!(
        call(&registry, "numeric_div_trunc", &[numeric("5.5"), numeric("2")]),
        numeric("2")
    );
    assert_eq!(
        call(
            &registry,
            "numeric_div_trunc",
            &[numeric("-5.5"), numeric("2")]
        ),
        numeric("-2")
    );
    assert_eq!(
        call(
            &registry,
            "numeric_div_trunc",
            &[numeric("5.5"), numeric("-2")]
        ),
        numeric("-2")
    );
    let divide = call_err(
        &registry,
        "numeric_div_trunc",
        &[numeric("1"), numeric("0")],
    );
    assert_eq!(divide, FuncError::DivisionByZero);
    assert_eq!(divide.sqlstate(), "22012");

    assert_eq!(
        call(&registry, "numeric_sqrt", &[numeric("16")]),
        call(&registry, "sqrt", &[numeric("16")])
    );
    assert_eq!(
        call(&registry, "numeric_exp", &[numeric("1")]),
        call(&registry, "exp", &[numeric("1")])
    );
    assert_eq!(
        call(&registry, "numeric_ln", &[numeric("2")]),
        call(&registry, "ln", &[numeric("2")])
    );
    assert_eq!(
        call(&registry, "numeric_log", &[numeric("10"), numeric("100")]),
        call(&registry, "log", &[numeric("10"), numeric("100")])
    );
    assert_eq!(
        call(&registry, "numeric_power", &[numeric("2"), numeric("10")]),
        call(&registry, "power", &[numeric("2"), numeric("10")])
    );

    assert_eq!(
        call_err(&registry, "numeric_sqrt", &[numeric("-1")]).sqlstate(),
        "2201F"
    );
    assert_eq!(
        call_err(&registry, "numeric_ln", &[numeric("0")]).sqlstate(),
        "2201E"
    );
    assert_eq!(
        call_err(
            &registry,
            "numeric_power",
            &[numeric("0"), numeric("-1")]
        )
        .sqlstate(),
        "2201F"
    );
}

#[test]
fn float_and_integer_helper_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "float4abs", &[Datum::Float4(-1.5)]),
        Datum::Float4(1.5)
    );
    assert_eq!(
        call(&registry, "float4up", &[Datum::Float4(1.5)]),
        Datum::Float4(1.5)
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
        call(&registry, "float8abs", &[Datum::Float8(-1.5)]),
        Datum::Float8(1.5)
    );
    assert_eq!(
        call(&registry, "float8up", &[Datum::Float8(1.5)]),
        Datum::Float8(1.5)
    );
    assert_eq!(
        call(
            &registry,
            "float8larger",
            &[Datum::Float8(1.5), Datum::Float8(2.5)]
        ),
        Datum::Float8(2.5)
    );
    assert_eq!(
        call(
            &registry,
            "float8smaller",
            &[Datum::Float8(1.5), Datum::Float8(2.5)]
        ),
        Datum::Float8(1.5)
    );

    // PostgreSQL orders NaN above every other float value.
    assert_eq!(
        call(
            &registry,
            "float8larger",
            &[Datum::Float8(1.5), Datum::Float8(f64::NAN)]
        )
        .to_string(),
        "NaN"
    );
    assert_eq!(
        call(
            &registry,
            "float8larger",
            &[Datum::Float8(f64::NAN), Datum::Float8(1.5)]
        )
        .to_string(),
        "NaN"
    );
    assert_eq!(
        call(
            &registry,
            "float8smaller",
            &[Datum::Float8(f64::NAN), Datum::Float8(1.5)]
        ),
        Datum::Float8(1.5)
    );
    assert_eq!(
        call(
            &registry,
            "float8smaller",
            &[Datum::Float8(1.5), Datum::Float8(f64::NAN)]
        ),
        Datum::Float8(1.5)
    );

    assert_eq!(
        call(&registry, "int2larger", &[Datum::Int2(1), Datum::Int2(2)]),
        Datum::Int2(2)
    );
    assert_eq!(
        call(&registry, "int2smaller", &[Datum::Int2(1), Datum::Int2(2)]),
        Datum::Int2(1)
    );
    assert_eq!(
        call(&registry, "int4larger", &[Datum::Int4(1), Datum::Int4(2)]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "int4smaller", &[Datum::Int4(1), Datum::Int4(2)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "int8larger", &[Datum::Int8(1), Datum::Int8(2)]),
        Datum::Int8(2)
    );
    assert_eq!(
        call(&registry, "int8smaller", &[Datum::Int8(1), Datum::Int8(2)]),
        Datum::Int8(1)
    );
    assert_eq!(
        call(&registry, "int2up", &[Datum::Int2(7)]),
        Datum::Int2(7)
    );
    assert_eq!(
        call(&registry, "int4up", &[Datum::Int4(7)]),
        Datum::Int4(7)
    );
    assert_eq!(
        call(&registry, "int8up", &[Datum::Int8(7)]),
        Datum::Int8(7)
    );
}

#[test]
fn money_multiplication_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "int2_mul_cash",
            &[Datum::Int2(2), money("$1.50")]
        ),
        money("$3.00")
    );
    assert_eq!(
        call(
            &registry,
            "int4_mul_cash",
            &[Datum::Int4(-2), money("$1.50")]
        ),
        money("-$3.00")
    );
    assert_eq!(
        call(
            &registry,
            "int8_mul_cash",
            &[Datum::Int8(3), money("$1.50")]
        ),
        money("$4.50")
    );
    assert_eq!(
        call(
            &registry,
            "flt4_mul_cash",
            &[Datum::Float4(2.0), money("$1.50")]
        ),
        money("$3.00")
    );
    assert_eq!(
        call(
            &registry,
            "flt8_mul_cash",
            &[Datum::Float8(2.0), money("$1.50")]
        ),
        money("$3.00")
    );
    let overflow = call_err(
        &registry,
        "int8_mul_cash",
        &[Datum::Int8(i64::MAX), money("$1.00")],
    );
    assert_eq!(overflow.sqlstate(), "22003");
}

#[test]
fn every_arithmetic_helper_name_is_registered() {
    let registry = Registry::bootstrap();
    let int2_2 = &[OID_INT2, OID_INT2];
    let int4_2 = &[OID_INT4, OID_INT4];
    let int8_2 = &[OID_INT8, OID_INT8];
    let float4_2 = &[OID_FLOAT4, OID_FLOAT4];
    let float8_2 = &[OID_FLOAT8, OID_FLOAT8];
    let numeric_2 = &[OID_NUMERIC, OID_NUMERIC];
    let expected: &[(&str, &[u32], u32)] = &[
        ("int24pl", &[OID_INT2, OID_INT4], OID_INT4),
        ("int24mi", &[OID_INT2, OID_INT4], OID_INT4),
        ("int24mul", &[OID_INT2, OID_INT4], OID_INT4),
        ("int24div", &[OID_INT2, OID_INT4], OID_INT4),
        ("int42pl", &[OID_INT4, OID_INT2], OID_INT4),
        ("int42mi", &[OID_INT4, OID_INT2], OID_INT4),
        ("int42mul", &[OID_INT4, OID_INT2], OID_INT4),
        ("int42div", &[OID_INT4, OID_INT2], OID_INT4),
        ("int28pl", &[OID_INT2, OID_INT8], OID_INT8),
        ("int28mi", &[OID_INT2, OID_INT8], OID_INT8),
        ("int28mul", &[OID_INT2, OID_INT8], OID_INT8),
        ("int28div", &[OID_INT2, OID_INT8], OID_INT8),
        ("int82pl", &[OID_INT8, OID_INT2], OID_INT8),
        ("int82mi", &[OID_INT8, OID_INT2], OID_INT8),
        ("int82mul", &[OID_INT8, OID_INT2], OID_INT8),
        ("int82div", &[OID_INT8, OID_INT2], OID_INT8),
        ("int48pl", &[OID_INT4, OID_INT8], OID_INT8),
        ("int48mi", &[OID_INT4, OID_INT8], OID_INT8),
        ("int48mul", &[OID_INT4, OID_INT8], OID_INT8),
        ("int48div", &[OID_INT4, OID_INT8], OID_INT8),
        ("int84pl", &[OID_INT8, OID_INT4], OID_INT8),
        ("int84mi", &[OID_INT8, OID_INT4], OID_INT8),
        ("int84mul", &[OID_INT8, OID_INT4], OID_INT8),
        ("int84div", &[OID_INT8, OID_INT4], OID_INT8),
        ("float48pl", &[OID_FLOAT4, OID_FLOAT8], OID_FLOAT8),
        ("float48mi", &[OID_FLOAT4, OID_FLOAT8], OID_FLOAT8),
        ("float48mul", &[OID_FLOAT4, OID_FLOAT8], OID_FLOAT8),
        ("float48div", &[OID_FLOAT4, OID_FLOAT8], OID_FLOAT8),
        ("float84pl", &[OID_FLOAT8, OID_FLOAT4], OID_FLOAT8),
        ("float84mi", &[OID_FLOAT8, OID_FLOAT4], OID_FLOAT8),
        ("float84mul", &[OID_FLOAT8, OID_FLOAT4], OID_FLOAT8),
        ("float84div", &[OID_FLOAT8, OID_FLOAT4], OID_FLOAT8),
        ("int2and", int2_2, OID_INT2),
        ("int2or", int2_2, OID_INT2),
        ("int2xor", int2_2, OID_INT2),
        ("int2not", &[OID_INT2], OID_INT2),
        ("int2shl", &[OID_INT2, OID_INT4], OID_INT2),
        ("int2shr", &[OID_INT2, OID_INT4], OID_INT2),
        ("int2abs", &[OID_INT2], OID_INT2),
        ("int4and", int4_2, OID_INT4),
        ("int4or", int4_2, OID_INT4),
        ("int4xor", int4_2, OID_INT4),
        ("int4not", &[OID_INT4], OID_INT4),
        ("int4shl", int4_2, OID_INT4),
        ("int4shr", int4_2, OID_INT4),
        ("int4abs", &[OID_INT4], OID_INT4),
        ("int4inc", &[OID_INT4], OID_INT4),
        ("int8and", int8_2, OID_INT8),
        ("int8or", int8_2, OID_INT8),
        ("int8xor", int8_2, OID_INT8),
        ("int8not", &[OID_INT8], OID_INT8),
        ("int8shl", &[OID_INT8, OID_INT4], OID_INT8),
        ("int8shr", &[OID_INT8, OID_INT4], OID_INT8),
        ("int8abs", &[OID_INT8], OID_INT8),
        ("int8inc", &[OID_INT8], OID_INT8),
        ("int8dec", &[OID_INT8], OID_INT8),
        ("int8inc_any", &[OID_INT8, OID_ANY], OID_INT8),
        ("int8dec_any", &[OID_INT8, OID_ANY], OID_INT8),
        ("numeric_abs", &[OID_NUMERIC], OID_NUMERIC),
        ("numeric_exp", &[OID_NUMERIC], OID_NUMERIC),
        ("numeric_ln", &[OID_NUMERIC], OID_NUMERIC),
        ("numeric_log", numeric_2, OID_NUMERIC),
        ("numeric_power", numeric_2, OID_NUMERIC),
        ("numeric_sqrt", &[OID_NUMERIC], OID_NUMERIC),
        ("numeric_div_trunc", numeric_2, OID_NUMERIC),
        ("numeric_cmp", numeric_2, OID_INT4),
        ("numeric_eq", numeric_2, OID_BOOL),
        ("numeric_ne", numeric_2, OID_BOOL),
        ("numeric_lt", numeric_2, OID_BOOL),
        ("numeric_le", numeric_2, OID_BOOL),
        ("numeric_gt", numeric_2, OID_BOOL),
        ("numeric_ge", numeric_2, OID_BOOL),
        ("numeric_larger", numeric_2, OID_NUMERIC),
        ("numeric_smaller", numeric_2, OID_NUMERIC),
        ("numeric_uplus", &[OID_NUMERIC], OID_NUMERIC),
        ("numeric_inc", &[OID_NUMERIC], OID_NUMERIC),
        ("float4abs", &[OID_FLOAT4], OID_FLOAT4),
        ("float4larger", float4_2, OID_FLOAT4),
        ("float4smaller", float4_2, OID_FLOAT4),
        ("float4up", &[OID_FLOAT4], OID_FLOAT4),
        ("float8abs", &[OID_FLOAT8], OID_FLOAT8),
        ("float8larger", float8_2, OID_FLOAT8),
        ("float8smaller", float8_2, OID_FLOAT8),
        ("float8up", &[OID_FLOAT8], OID_FLOAT8),
        ("int2larger", int2_2, OID_INT2),
        ("int2smaller", int2_2, OID_INT2),
        ("int4larger", int4_2, OID_INT4),
        ("int4smaller", int4_2, OID_INT4),
        ("int8larger", int8_2, OID_INT8),
        ("int8smaller", int8_2, OID_INT8),
        ("int2up", &[OID_INT2], OID_INT2),
        ("int4up", &[OID_INT4], OID_INT4),
        ("int8up", &[OID_INT8], OID_INT8),
        ("int2_mul_cash", &[OID_INT2, OID_MONEY], OID_MONEY),
        ("int4_mul_cash", &[OID_INT4, OID_MONEY], OID_MONEY),
        ("int8_mul_cash", &[OID_INT8, OID_MONEY], OID_MONEY),
        ("flt4_mul_cash", &[OID_FLOAT4, OID_MONEY], OID_MONEY),
        ("flt8_mul_cash", &[OID_FLOAT8, OID_MONEY], OID_MONEY),
    ];
    for (name, args, ret) in expected {
        let def = registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("{name} with {args:?} missing: {error}"));
        assert_eq!(def.ret, *ret, "{name} return type");
    }
    assert!(registry.lookup("int8inc_any", &[OID_INT8, OID_INT4]).is_ok());
    assert!(
        registry
            .lookup("int8dec_any", &[OID_INT8, OID_BOOL])
            .is_ok()
    );
}
