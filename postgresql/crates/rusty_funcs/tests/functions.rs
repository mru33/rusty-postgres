//! Integration tests for the built-in function registry.
//!
//! Expected values follow PostgreSQL's behavior for these functions.

use rusty_funcs::{
    AggregateKind, AggregateState, FuncError, FunctionDef, FunctionKind, Implementation, OID_ANY,
    Registry, Volatility, WindowKind, cast, type_name,
};
use rusty_types::datetime::{Date, Interval, Timestamp};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_NUMERIC, OID_TEXT,
    OID_TIME, OID_TIMESTAMP,
};

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Parses a numeric datum.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse().unwrap())
}

/// Builds a date datum.
fn date(year: i32, month: u32, day: u32) -> Datum {
    Datum::Date(Date::from_ymd(year, month, day).unwrap())
}

/// Parses a timestamp datum.
fn timestamp(value: &str) -> Datum {
    Datum::Timestamp(value.parse::<Timestamp>().unwrap())
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

#[test]
fn registry_bootstrap_contains_functions() {
    let registry = Registry::bootstrap();
    assert!(registry.len() > 80);
    assert!(!registry.is_empty());
    assert!(registry.lookup("int4pl", &[OID_INT4, OID_INT4]).is_ok());
    assert!(registry.lookup("lower", &[OID_TEXT]).is_ok());
    assert!(registry.lookup("row_number", &[]).is_ok());
}

#[test]
fn registry_reports_undefined_function_like_postgres() {
    let registry = Registry::bootstrap();
    let error = registry.lookup("foo", &[OID_INT4]).unwrap_err();
    assert_eq!(error.to_string(), "function foo(integer) does not exist");
    assert_eq!(error.sqlstate(), "42883");
    match error {
        FuncError::UndefinedFunction { name, args } => {
            assert_eq!(name, "foo");
            assert_eq!(args, vec![OID_INT4]);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(
        registry.lookup("foo", &[]).unwrap_err().to_string(),
        "function foo() does not exist"
    );
}

#[test]
fn registry_resolves_implicit_widening() {
    let registry = Registry::bootstrap();
    assert!(registry.lookup("int4pl", &[OID_INT2, OID_INT2]).is_ok());
    assert_eq!(
        call(&registry, "int4pl", &[Datum::Int2(1), Datum::Int2(2)]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "float8pl", &[Datum::Int4(1), Datum::Float4(0.5)]),
        Datum::Float8(1.5)
    );
}

/// A scalar stub returning a fixed integer.
fn returns_one(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(1))
}

/// A scalar stub returning a different fixed integer.
fn returns_two(_: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(2))
}

#[test]
fn registry_prefers_exact_match_over_any() {
    let mut registry = Registry::new();
    registry
        .register(FunctionDef {
            oid: 10,
            name: "pick",
            args: &[OID_ANY],
            ret: OID_INT4,
            kind: FunctionKind::Scalar,
            volatility: Volatility::Immutable,
            strict: true,
            implementation: Implementation::Scalar(returns_one),
        })
        .unwrap();
    registry
        .register(FunctionDef {
            oid: 11,
            name: "pick",
            args: &[OID_INT4],
            ret: OID_INT4,
            kind: FunctionKind::Scalar,
            volatility: Volatility::Immutable,
            strict: true,
            implementation: Implementation::Scalar(returns_two),
        })
        .unwrap();
    assert_eq!(call(&registry, "pick", &[Datum::Int4(0)]), Datum::Int4(2));
    assert_eq!(call(&registry, "pick", &[text("x")]), Datum::Int4(1));
}

#[test]
fn registry_lookup_by_oid() {
    let registry = Registry::bootstrap();
    let def = *registry.lookup("int4pl", &[OID_INT4, OID_INT4]).unwrap();
    assert_eq!(registry.get_by_oid(def.oid).unwrap().name, "int4pl");
    assert!(registry.get_by_oid(u32::MAX).is_none());
}

#[test]
fn registry_rejects_duplicate_registration() {
    let mut registry = Registry::bootstrap();
    let def = *registry.lookup("lower", &[OID_TEXT]).unwrap();
    assert!(matches!(
        registry.register(def),
        Err(FuncError::InvalidArgument(_))
    ));
}

#[test]
fn registry_resolves_aggregates() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry.aggregate_kind("count", &[]).unwrap(),
        AggregateKind::CountStar
    );
    assert_eq!(
        registry.aggregate_kind("count", &[OID_TEXT]).unwrap(),
        AggregateKind::Count
    );
    assert_eq!(
        registry.aggregate_kind("avg", &[OID_INT4]).unwrap(),
        AggregateKind::Avg
    );
    assert_eq!(
        registry.aggregate_kind("max", &[OID_TEXT]).unwrap(),
        AggregateKind::Max
    );
    assert!(registry.aggregate_kind("lower", &[OID_TEXT]).is_err());
}

#[test]
fn registry_rejects_calling_an_aggregate() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        registry.call("sum", &[Datum::Int4(1)]),
        Err(FuncError::Unsupported(_))
    ));
}

#[test]
fn registry_recognizes_window_functions() {
    let registry = Registry::bootstrap();
    let def = registry.lookup("row_number", &[]).unwrap();
    assert_eq!(def.kind, FunctionKind::Window);
    assert!(matches!(
        def.implementation,
        Implementation::Window(WindowKind::RowNumber)
    ));
    assert!(matches!(
        registry.call("row_number", &[]),
        Err(FuncError::Unsupported(_))
    ));
}

#[test]
fn type_names_match_postgres() {
    assert_eq!(type_name(OID_INT4), "integer");
    assert_eq!(type_name(OID_INT8), "bigint");
    assert_eq!(type_name(OID_TEXT), "text");
    assert_eq!(type_name(OID_FLOAT8), "double precision");
}

// ---------------------------------------------------------------------------
// Arithmetic
// ---------------------------------------------------------------------------

#[test]
fn integer_addition() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "int2pl", &[Datum::Int2(2), Datum::Int2(3)]),
        Datum::Int2(5)
    );
    assert_eq!(
        call(&registry, "int4pl", &[Datum::Int4(2), Datum::Int4(3)]),
        Datum::Int4(5)
    );
    assert_eq!(
        call(&registry, "int8pl", &[Datum::Int8(2), Datum::Int8(3)]),
        Datum::Int8(5)
    );
}

#[test]
fn integer_overflow_is_reported() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "int4pl",
        &[Datum::Int4(i32::MAX), Datum::Int4(1)],
    );
    assert_eq!(error, FuncError::Overflow);
    assert_eq!(error.to_string(), "integer out of range");
    assert_eq!(error.sqlstate(), "22003");
    let smallint = call_err(
        &registry,
        "int2mul",
        &[Datum::Int2(i16::MAX), Datum::Int2(2)],
    );
    assert_eq!(smallint, FuncError::SmallintOverflow);
    assert_eq!(smallint.to_string(), "smallint out of range");
    assert_eq!(smallint.sqlstate(), "22003");
    let bigint = call_err(
        &registry,
        "int8pl",
        &[Datum::Int8(i64::MAX), Datum::Int8(1)],
    );
    assert_eq!(bigint, FuncError::BigintOverflow);
    assert_eq!(bigint.to_string(), "bigint out of range");
    assert_eq!(bigint.sqlstate(), "22003");
}

#[test]
fn integer_division_by_zero() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "int4div", &[Datum::Int4(1), Datum::Int4(0)]);
    assert_eq!(error, FuncError::DivisionByZero);
    assert_eq!(error.to_string(), "division by zero");
    assert_eq!(error.sqlstate(), "22012");
    assert_eq!(
        call_err(&registry, "int8mod", &[Datum::Int8(1), Datum::Int8(0)]),
        FuncError::DivisionByZero
    );
}

#[test]
fn integer_division_truncates_toward_zero() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "int4div", &[Datum::Int4(-7), Datum::Int4(2)]),
        Datum::Int4(-3)
    );
    assert_eq!(
        call(&registry, "int4mod", &[Datum::Int4(-7), Datum::Int4(2)]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "int8div", &[Datum::Int8(7), Datum::Int8(-2)]),
        Datum::Int8(-3)
    );
}

#[test]
fn integer_min_division_edge_cases() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call_err(
            &registry,
            "int4div",
            &[Datum::Int4(i32::MIN), Datum::Int4(-1)]
        ),
        FuncError::Overflow
    );
    assert_eq!(
        call(&registry, "int4mod", &[Datum::Int4(i32::MIN), Datum::Int4(-1)]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "int2mod", &[Datum::Int2(i16::MIN), Datum::Int2(-1)]),
        Datum::Int2(0)
    );
    assert_eq!(
        call(&registry, "int8mod", &[Datum::Int8(i64::MIN), Datum::Int8(-1)]),
        Datum::Int8(0)
    );
    assert_eq!(
        call_err(&registry, "int8um", &[Datum::Int8(i64::MIN)]),
        FuncError::BigintOverflow
    );
}

#[test]
fn integer_unary_minus() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "int4um", &[Datum::Int4(5)]),
        Datum::Int4(-5)
    );
    assert_eq!(
        call_err(&registry, "int4um", &[Datum::Int4(i32::MIN)]),
        FuncError::Overflow
    );
}

#[test]
fn numeric_arithmetic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "numeric_add", &[numeric("1.5"), numeric("2.25")]).to_string(),
        "3.75"
    );
    assert_eq!(
        call(&registry, "numeric_sub", &[numeric("1.5"), numeric("2.25")]).to_string(),
        "-0.75"
    );
    assert_eq!(
        call(&registry, "numeric_mul", &[numeric("1.5"), numeric("2.00")]).to_string(),
        "3.000"
    );
    assert_eq!(
        call(&registry, "numeric_uminus", &[numeric("12.30")]).to_string(),
        "-12.30"
    );
}

#[test]
fn numeric_division_and_modulo() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "numeric_div", &[numeric("10"), numeric("4")]).to_string(),
        "2.5000000000000000"
    );
    assert_eq!(
        call(&registry, "numeric_div", &[numeric("1"), numeric("3")]).to_string(),
        "0.33333333333333333333"
    );
    assert_eq!(
        call(&registry, "numeric_mod", &[numeric("10.5"), numeric("3")]).to_string(),
        "1.5"
    );
    assert_eq!(
        call(&registry, "numeric_mod", &[numeric("-10.5"), numeric("3")]).to_string(),
        "-1.5"
    );
    assert_eq!(
        call_err(&registry, "numeric_div", &[numeric("1"), numeric("0")]),
        FuncError::DivisionByZero
    );
}

#[test]
fn int2_math_overloads_match_postgres_semantics() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "div", &[Datum::Int2(7), Datum::Int2(3)]),
        Datum::Int2(2)
    );
    assert_eq!(
        call(&registry, "mod", &[Datum::Int2(7), Datum::Int2(3)]),
        Datum::Int2(1)
    );
    assert_eq!(
        call(&registry, "gcd", &[Datum::Int2(12), Datum::Int2(8)]),
        Datum::Int2(4)
    );
    assert_eq!(
        call(&registry, "lcm", &[Datum::Int2(6), Datum::Int2(8)]),
        Datum::Int2(24)
    );
    assert_eq!(
        call(&registry, "sign", &[Datum::Int2(-5)]),
        Datum::Int2(-1)
    );

    // PG: mod/div by zero is division_by_zero; INT2_MIN / -1 overflows.
    assert_eq!(
        call_err(&registry, "div", &[Datum::Int2(1), Datum::Int2(0)]),
        FuncError::DivisionByZero
    );
    assert_eq!(
        call_err(&registry, "mod", &[Datum::Int2(1), Datum::Int2(0)]),
        FuncError::DivisionByZero
    );
    assert_eq!(
        call_err(&registry, "div", &[Datum::Int2(i16::MIN), Datum::Int2(-1)]),
        FuncError::SmallintOverflow
    );
    assert_eq!(
        call(&registry, "mod", &[Datum::Int2(i16::MIN), Datum::Int2(-1)]),
        Datum::Int2(0)
    );
}

#[test]
fn gcd_lcm_min_int_overflow_matches_postgres() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call_err(&registry, "gcd", &[Datum::Int4(i32::MIN), Datum::Int4(0)]),
        FuncError::Overflow
    );
    assert_eq!(
        call_err(&registry, "lcm", &[Datum::Int4(i32::MIN), Datum::Int4(1)]),
        FuncError::Overflow
    );
    assert_eq!(
        call_err(&registry, "gcd", &[Datum::Int8(i64::MIN), Datum::Int8(0)]),
        FuncError::BigintOverflow
    );
    assert_eq!(
        call_err(&registry, "lcm", &[Datum::Int8(i64::MIN), Datum::Int8(1)]),
        FuncError::BigintOverflow
    );
}

#[test]
fn sign_returns_zero_for_float_nan() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "sign", &[Datum::Float8(f64::NAN)]),
        Datum::Float8(0.0)
    );
    assert_eq!(
        call(&registry, "sign", &[Datum::Float4(f32::NAN)]),
        Datum::Float4(0.0)
    );
}

#[test]
fn float_division_by_zero_is_rejected() {
    let registry = Registry::bootstrap();
    for (left, right) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 0.0)] {
        assert_eq!(
            call_err(
                &registry,
                "float8div",
                &[Datum::Float8(left), Datum::Float8(right)]
            ),
            FuncError::DivisionByZero
        );
    }
    assert_eq!(
        call_err(
            &registry,
            "float4div",
            &[Datum::Float4(1.5), Datum::Float4(0.0)]
        ),
        FuncError::DivisionByZero
    );
    assert_eq!(
        call(
            &registry,
            "float8pl",
            &[Datum::Float8(f64::NAN), Datum::Float8(1.0)]
        )
        .to_string(),
        "NaN"
    );
    assert_eq!(
        call(
            &registry,
            "float8div",
            &[Datum::Float8(1.0), Datum::Float8(f64::NAN)]
        )
        .to_string(),
        "NaN"
    );
}

#[test]
fn float_overflow_reports_out_of_range() {
    let registry = Registry::bootstrap();
    let overflow = FuncError::OutOfRange("value out of range: overflow".into());

    for (name, left, right) in [
        ("float8pl", Datum::Float8(1e308), Datum::Float8(1e308)),
        ("float8mi", Datum::Float8(-1e308), Datum::Float8(1e308)),
        ("float8mul", Datum::Float8(1e308), Datum::Float8(1e308)),
        ("float8div", Datum::Float8(1e308), Datum::Float8(1e-308)),
    ] {
        let err = call_err(&registry, name, &[left, right]);
        assert_eq!(err, overflow, "{name}");
        assert_eq!(err.sqlstate(), "22003", "{name}");
    }

    for (name, left, right) in [
        ("float4pl", Datum::Float4(3.0e38), Datum::Float4(3.0e38)),
        ("float4mi", Datum::Float4(-3.0e38), Datum::Float4(3.0e38)),
        ("float4mul", Datum::Float4(3.0e38), Datum::Float4(3.0e38)),
        ("float4div", Datum::Float4(3.0e38), Datum::Float4(1.0e-38)),
    ] {
        let err = call_err(&registry, name, &[left, right]);
        assert_eq!(err, overflow, "{name}");
        assert_eq!(err.sqlstate(), "22003", "{name}");
    }

    // Infinite inputs are not overflow errors.
    assert_eq!(
        call(
            &registry,
            "float8pl",
            &[Datum::Float8(f64::INFINITY), Datum::Float8(1.0)]
        ),
        Datum::Float8(f64::INFINITY)
    );
    assert_eq!(
        call(
            &registry,
            "float8mul",
            &[Datum::Float8(f64::INFINITY), Datum::Float8(2.0)]
        ),
        Datum::Float8(f64::INFINITY)
    );
}

#[test]
fn float4_keeps_single_precision() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "float4pl",
            &[Datum::Float4(1.5), Datum::Float4(2.0)]
        ),
        Datum::Float4(3.5)
    );
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

#[test]
fn text_length_counts_characters() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "length", &[text("héllo")]), Datum::Int4(5));
    assert_eq!(
        call(&registry, "char_length", &[text("héllo")]),
        Datum::Int4(5)
    );
    assert_eq!(
        call(&registry, "octet_length", &[text("héllo")]),
        Datum::Int4(6)
    );
}

#[test]
fn text_case_conversion() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "lower", &[text("AbC")]), text("abc"));
    assert_eq!(call(&registry, "upper", &[text("AbC")]), text("ABC"));
}

#[test]
fn text_substring() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "substring",
            &[text("abcdef"), Datum::Int4(2), Datum::Int4(3)]
        ),
        text("bcd")
    );
    assert_eq!(
        call(
            &registry,
            "substring",
            &[text("abcdef"), Datum::Int4(0), Datum::Int4(3)]
        ),
        text("ab")
    );
    assert_eq!(
        call(
            &registry,
            "substring",
            &[text("abcdef"), Datum::Int4(-1), Datum::Int4(3)]
        ),
        text("a")
    );
    assert_eq!(
        call(&registry, "substring", &[text("abcdef"), Datum::Int4(3)]),
        text("cdef")
    );
}

#[test]
fn text_substring_rejects_negative_length() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "substring",
        &[text("abcdef"), Datum::Int4(1), Datum::Int4(-1)],
    );
    assert_eq!(error.to_string(), "negative substring length not allowed");
    assert_eq!(error.sqlstate(), "22011");

    let substr_error = call_err(
        &registry,
        "substr",
        &[text("abcdef"), Datum::Int4(1), Datum::Int4(-1)],
    );
    assert_eq!(
        substr_error.to_string(),
        "negative substring length not allowed"
    );
    assert_eq!(substr_error.sqlstate(), "22011");
}

#[test]
fn text_left_and_right() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "left", &[text("abcdef"), Datum::Int4(2)]),
        text("ab")
    );
    assert_eq!(
        call(&registry, "left", &[text("abcdef"), Datum::Int4(-2)]),
        text("abcd")
    );
    assert_eq!(
        call(&registry, "right", &[text("abcdef"), Datum::Int4(2)]),
        text("ef")
    );
    assert_eq!(
        call(&registry, "right", &[text("abcdef"), Datum::Int4(-2)]),
        text("cdef")
    );
}

#[test]
fn text_trim_family() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "btrim", &[text("  x  ")]), text("x"));
    assert_eq!(call(&registry, "ltrim", &[text("  x  ")]), text("x  "));
    assert_eq!(call(&registry, "rtrim", &[text("  x  ")]), text("  x"));
    assert_eq!(
        call(&registry, "btrim", &[text("xxaxx"), text("x")]),
        text("a")
    );
    assert_eq!(
        call(&registry, "ltrim", &[text("xxaxx"), text("x")]),
        text("axx")
    );
}

#[test]
fn text_replace_and_concat() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "replace",
            &[text("abcabc"), text("b"), text("x")]
        ),
        text("axcaxc")
    );
    assert_eq!(
        call(
            &registry,
            "concat",
            &[text("a"), Datum::Int4(1), Datum::Null]
        ),
        text("a1")
    );
    assert_eq!(
        call(
            &registry,
            "concat_ws",
            &[text(","), text("a"), Datum::Null, text("b")]
        ),
        text("a,b")
    );
    assert_eq!(
        call(&registry, "concat_ws", &[Datum::Null, text("a")]),
        Datum::Null
    );
}

#[test]
fn text_replace_empty_pattern_returns_original() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "replace", &[text("abc"), text(""), text("x")]),
        text("abc")
    );
    assert_eq!(
        call(&registry, "replace", &[text(""), text(""), text("x")]),
        text("")
    );
}

#[test]
fn text_position_and_strpos() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "position", &[text("om"), text("Thomas")]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "strpos", &[text("Thomas"), text("om")]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "strpos", &[text("Thomas"), text("zz")]),
        Datum::Int4(0)
    );
}

#[test]
fn text_split_part() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "split_part",
            &[text("a,b,c"), text(","), Datum::Int4(2)]
        ),
        text("b")
    );
    // PostgreSQL 14+: negative field counts from the right.
    assert_eq!(
        call(
            &registry,
            "split_part",
            &[text("a,b,c"), text(","), Datum::Int4(-1)],
        ),
        text("c")
    );
    assert_eq!(
        call(
            &registry,
            "split_part",
            &[text("abc,def,ghi,jkl"), text(","), Datum::Int4(-2)],
        ),
        text("ghi")
    );
    // Empty delimiter: only field 1 or -1 returns the whole string.
    assert_eq!(
        call(
            &registry,
            "split_part",
            &[text("abc"), text(""), Datum::Int4(-1)],
        ),
        text("abc")
    );
    assert_eq!(
        call(
            &registry,
            "split_part",
            &[text("abc"), text(""), Datum::Int4(2)],
        ),
        text("")
    );
    let err = call_err(
        &registry,
        "split_part",
        &[text("a,b,c"), text(","), Datum::Int4(0)],
    );
    assert_eq!(
        err,
        FuncError::InvalidArgument("field position must not be zero".into())
    );
    assert_eq!(err.sqlstate(), "22023");
    assert_eq!(
        call(
            &registry,
            "split_part",
            &[text("a,b,c"), text(","), Datum::Int4(9)]
        ),
        text("")
    );
}

#[test]
fn text_overlay() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[text("Txxxxas"), text("hom"), Datum::Int4(2), Datum::Int4(4)]
        ),
        text("Thomas")
    );
    // PostgreSQL's text_overlay rejects a non-positive start with the same
    // SQLSTATE as a negative substring length.
    for start in [0, -2] {
        let err = call_err(
            &registry,
            "overlay",
            &[
                text("hello"),
                text("XX"),
                Datum::Int4(start),
                Datum::Int4(3),
            ],
        );
        assert_eq!(err.sqlstate(), "22011");
        assert_eq!(err.to_string(), "negative substring length not allowed");
    }
    // A negative count is legal and shifts the suffix start backwards.
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[text("hello"), text("XX"), Datum::Int4(2), Datum::Int4(-1)]
        ),
        text("hXXhello")
    );
    // Omitted count defaults to replacement length in characters.
    assert_eq!(
        call(
            &registry,
            "overlay",
            &[text("abcde"), text("XY"), Datum::Int4(2)]
        ),
        text("aXYde")
    );
}

#[test]
fn text_repeat_and_reverse() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "repeat", &[text("ab"), Datum::Int4(3)]),
        text("ababab")
    );
    assert_eq!(
        call(&registry, "repeat", &[text("ab"), Datum::Int4(-1)]),
        text("")
    );
    assert_eq!(call(&registry, "reverse", &[text("abc")]), text("cba"));
}

#[test]
fn text_padding() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "lpad", &[text("hi"), Datum::Int4(5), text("xy")]),
        text("xyxhi")
    );
    assert_eq!(
        call(&registry, "rpad", &[text("hi"), Datum::Int4(5), text("xy")]),
        text("hixyx")
    );
    assert_eq!(
        call(&registry, "lpad", &[text("hello"), Datum::Int4(3)]),
        text("hel")
    );
}

#[test]
fn text_starts_with() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "starts_with", &[text("abc"), text("ab")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "starts_with", &[text("abc"), text("bc")]),
        Datum::Bool(false)
    );
}

#[test]
fn text_null_propagation() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "lower", &[Datum::Null]), Datum::Null);
    assert_eq!(
        call(&registry, "concat", &[Datum::Null, text("a")]),
        text("a")
    );
}

// ---------------------------------------------------------------------------
// Casts
// ---------------------------------------------------------------------------

#[test]
fn cast_widens_and_narrows_integers() {
    assert_eq!(cast(&Datum::Int2(7), OID_INT8).unwrap(), Datum::Int8(7));
    assert_eq!(cast(&Datum::Int8(7), OID_INT2).unwrap(), Datum::Int2(7));
    assert_eq!(
        cast(&Datum::Int8(40_000), OID_INT2),
        Err(FuncError::SmallintOverflow)
    );
    assert_eq!(cast(&Datum::Int4(-1), OID_BOOL).unwrap(), Datum::Bool(true));
}

#[test]
fn cast_between_integers_floats_and_numeric() {
    assert_eq!(
        cast(&Datum::Int4(2), OID_FLOAT8).unwrap(),
        Datum::Float8(2.0)
    );
    assert_eq!(
        cast(&Datum::Int4(2), rusty_types::oid::OID_NUMERIC)
            .unwrap()
            .to_string(),
        "2"
    );
    // float -> int rounds half to even, like PostgreSQL's rint().
    assert_eq!(cast(&Datum::Float8(2.5), OID_INT4).unwrap(), Datum::Int4(2));
    assert_eq!(cast(&Datum::Float8(3.5), OID_INT4).unwrap(), Datum::Int4(4));
    // numeric -> int rounds half away from zero.
    assert_eq!(cast(&numeric("2.5"), OID_INT4).unwrap(), Datum::Int4(3));
}

#[test]
fn cast_rejects_nan_to_integer() {
    // PostgreSQL reports NaN/Infinity as out of range for integer targets (22003).
    assert_eq!(
        cast(&Datum::Float8(f64::NAN), OID_INT4),
        Err(FuncError::Overflow)
    );
    assert_eq!(
        cast(&Datum::Float8(f64::NAN), OID_INT2),
        Err(FuncError::SmallintOverflow)
    );
    assert_eq!(
        cast(&Datum::Float8(f64::INFINITY), OID_INT4),
        Err(FuncError::Overflow)
    );
}

#[test]
fn cast_text_float_out_of_range_reports_pg_style_error() {
    let err = cast(&text("1e309"), OID_FLOAT8).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "\"1e309\" is out of range for type double precision"
    );

    let err = cast(&text("-1e309"), OID_FLOAT8).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "\"-1e309\" is out of range for type double precision"
    );

    let err = cast(&text("1e-400"), OID_FLOAT8).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "\"1e-400\" is out of range for type double precision"
    );

    let err = cast(&text("1e309"), OID_FLOAT4).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "\"1e309\" is out of range for type real"
    );

    let err = cast(&text("3.5e38"), OID_FLOAT4).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "\"3.5e38\" is out of range for type real"
    );

    let err = cast(&text("1e-46"), OID_FLOAT4).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "\"1e-46\" is out of range for type real"
    );

    // Special tokens and true zero remain valid.
    assert!(matches!(
        cast(&text("Infinity"), OID_FLOAT8).unwrap(),
        Datum::Float8(v) if v.is_infinite() && v.is_sign_positive()
    ));
    assert!(matches!(
        cast(&text("  -inf  "), OID_FLOAT4).unwrap(),
        Datum::Float4(v) if v.is_infinite() && v.is_sign_negative()
    ));
    assert_eq!(cast(&text("0e999"), OID_FLOAT8).unwrap(), Datum::Float8(0.0));
    assert!(matches!(
        cast(&text("-0.0"), OID_FLOAT4).unwrap(),
        Datum::Float4(v) if v == 0.0 && v.is_sign_negative()
    ));
}

#[test]
fn cast_text_to_integer() {
    assert_eq!(cast(&text(" 42 "), OID_INT4).unwrap(), Datum::Int4(42));
    let error = cast(&text("abc"), OID_INT4).unwrap_err();
    assert_eq!(
        error.to_string(),
        "invalid input syntax for type integer: \"abc\""
    );
}

#[test]
fn cast_boolean_and_text() {
    assert_eq!(cast(&text("yes"), OID_BOOL).unwrap(), Datum::Bool(true));
    assert_eq!(cast(&text("off"), OID_BOOL).unwrap(), Datum::Bool(false));
    assert_eq!(cast(&Datum::Bool(true), OID_TEXT).unwrap(), text("t"));
    assert_eq!(
        cast(&text("nope"), OID_BOOL).unwrap_err().to_string(),
        "invalid input syntax for type boolean: \"nope\""
    );
}

#[test]
fn cast_boolean_to_numeric_and_float() {
    assert_eq!(
        cast(&Datum::Bool(true), OID_NUMERIC).unwrap(),
        Datum::Numeric("1".parse().unwrap())
    );
    assert_eq!(
        cast(&Datum::Bool(false), OID_NUMERIC).unwrap(),
        Datum::Numeric("0".parse().unwrap())
    );
    assert_eq!(
        cast(&Datum::Bool(true), OID_FLOAT8).unwrap(),
        Datum::Float8(1.0)
    );
    assert_eq!(
        cast(&Datum::Bool(false), OID_FLOAT8).unwrap(),
        Datum::Float8(0.0)
    );
    assert_eq!(
        cast(&Datum::Bool(true), OID_FLOAT4).unwrap(),
        Datum::Float4(1.0)
    );
    assert_eq!(
        cast(&Datum::Bool(false), OID_FLOAT4).unwrap(),
        Datum::Float4(0.0)
    );
}

#[test]
fn cast_text_to_datetime_types() {
    assert_eq!(
        cast(&text("2024-02-29"), OID_DATE).unwrap(),
        date(2024, 2, 29)
    );
    assert_eq!(
        cast(&text("12:34:56"), OID_TIME).unwrap(),
        Datum::Time("12:34:56".parse().unwrap())
    );
    assert_eq!(
        cast(&text("2000-01-02 03:04:05"), OID_TIMESTAMP).unwrap(),
        timestamp("2000-01-02 03:04:05")
    );
    assert!(cast(&text("not a date"), OID_DATE).is_err());
}

#[test]
fn cast_anything_to_text() {
    assert_eq!(cast(&Datum::Int4(-5), OID_TEXT).unwrap(), text("-5"));
    assert_eq!(cast(&Datum::Bool(false), OID_TEXT).unwrap(), text("f"));
    assert_eq!(
        cast(&date(2024, 2, 29), OID_TEXT).unwrap(),
        text("2024-02-29")
    );
}

#[test]
fn cast_undefined_pair_is_reported() {
    let error = cast(&Datum::Int4(1), OID_DATE).unwrap_err();
    assert_eq!(
        error,
        FuncError::UndefinedCast {
            source: OID_INT4,
            target: OID_DATE
        }
    );
    assert_eq!(error.to_string(), "cannot cast type integer to date");
    assert_eq!(error.sqlstate(), "42846");
}

#[test]
fn cast_null_stays_null() {
    assert_eq!(cast(&Datum::Null, OID_DATE).unwrap(), Datum::Null);
}

// ---------------------------------------------------------------------------
// Aggregates
// ---------------------------------------------------------------------------

#[test]
fn aggregate_count_star_and_count() {
    let mut star = AggregateState::init(AggregateKind::CountStar);
    star.accumulate(&[]).unwrap();
    star.accumulate(&[Datum::Null]).unwrap();
    assert_eq!(star.finalize().unwrap(), Datum::Int8(2));

    let mut count = AggregateState::init(AggregateKind::Count);
    count.accumulate(&[Datum::Int4(1)]).unwrap();
    count.accumulate(&[Datum::Null]).unwrap();
    assert_eq!(count.finalize().unwrap(), Datum::Int8(1));
}

#[test]
fn aggregate_sum_skips_nulls() {
    let mut sum = AggregateState::init(AggregateKind::Sum);
    for value in [Datum::Int4(1), Datum::Null, Datum::Int4(2), Datum::Int4(3)] {
        sum.accumulate(&[value]).unwrap();
    }
    assert_eq!(sum.finalize().unwrap(), Datum::Int8(6));

    let mut empty = AggregateState::init(AggregateKind::Sum);
    empty.accumulate(&[Datum::Null]).unwrap();
    assert_eq!(empty.finalize().unwrap(), Datum::Null);
}

#[test]
fn aggregate_avg_integer() {
    let mut avg = AggregateState::init(AggregateKind::Avg);
    avg.accumulate(&[Datum::Int4(1)]).unwrap();
    avg.accumulate(&[Datum::Int4(2)]).unwrap();
    assert_eq!(avg.finalize().unwrap().to_string(), "1.5000000000000000");

    let empty = AggregateState::init(AggregateKind::Avg);
    assert_eq!(empty.finalize().unwrap(), Datum::Null);
}

#[test]
fn aggregate_min_max_on_mixed_numeric_types() {
    let mut min = AggregateState::init(AggregateKind::Min);
    min.accumulate(&[Datum::Int4(5)]).unwrap();
    min.accumulate(&[Datum::Int8(3)]).unwrap();
    min.accumulate(&[numeric("4.5")]).unwrap();
    assert_eq!(min.finalize().unwrap(), Datum::Int8(3));

    let mut max = AggregateState::init(AggregateKind::Max);
    max.accumulate(&[Datum::Int4(5)]).unwrap();
    max.accumulate(&[Datum::Int8(3)]).unwrap();
    max.accumulate(&[numeric("4.5")]).unwrap();
    max.accumulate(&[numeric("6.5")]).unwrap();
    assert_eq!(max.finalize().unwrap().to_string(), "6.5");
}

#[test]
fn aggregate_min_max_on_text() {
    let mut min = AggregateState::init(AggregateKind::Min);
    for value in [text("pear"), text("apple"), text("orange")] {
        min.accumulate(&[value]).unwrap();
    }
    assert_eq!(min.finalize().unwrap(), text("apple"));
}

#[test]
fn aggregate_bool_and_or() {
    let mut and = AggregateState::init(AggregateKind::BoolAnd);
    and.accumulate(&[Datum::Bool(true)]).unwrap();
    and.accumulate(&[Datum::Null]).unwrap();
    and.accumulate(&[Datum::Bool(false)]).unwrap();
    assert_eq!(and.finalize().unwrap(), Datum::Bool(false));

    let mut or = AggregateState::init(AggregateKind::BoolOr);
    or.accumulate(&[Datum::Bool(false)]).unwrap();
    or.accumulate(&[Datum::Bool(true)]).unwrap();
    assert_eq!(or.finalize().unwrap(), Datum::Bool(true));

    let mut empty = AggregateState::init(AggregateKind::BoolOr);
    empty.accumulate(&[Datum::Null]).unwrap();
    assert_eq!(empty.finalize().unwrap(), Datum::Null);
}

#[test]
fn aggregate_string_agg() {
    let mut agg = AggregateState::init(AggregateKind::StringAgg);
    agg.accumulate(&[text("a"), text(",")]).unwrap();
    agg.accumulate(&[Datum::Null, text(",")]).unwrap();
    agg.accumulate(&[text("b"), text(",")]).unwrap();
    assert_eq!(agg.finalize().unwrap(), text("a,b"));

    let mut null_delimiter = AggregateState::init(AggregateKind::StringAgg);
    null_delimiter
        .accumulate(&[text("a"), Datum::Null])
        .unwrap();
    assert_eq!(null_delimiter.finalize().unwrap(), Datum::Null);
}

#[test]
fn aggregate_numeric_sum_is_arbitrary_precision() {
    let mut sum = AggregateState::init(AggregateKind::Sum);
    sum.accumulate(&[Datum::Numeric(Numeric::new(i128::MAX, 0).unwrap())])
        .unwrap();
    sum.accumulate(&[numeric("1")]).unwrap();
    assert_eq!(
        sum.finalize().unwrap().to_string(),
        "170141183460469231731687303715884105728"
    );
}

#[test]
fn aggregate_float_sum() {
    let mut sum = AggregateState::init(AggregateKind::Sum);
    sum.accumulate(&[Datum::Float8(1.5)]).unwrap();
    sum.accumulate(&[Datum::Float8(2.5)]).unwrap();
    assert_eq!(sum.finalize().unwrap(), Datum::Float8(4.0));
}

// ---------------------------------------------------------------------------
// Comparisons and boolean logic
// ---------------------------------------------------------------------------

#[test]
fn comparison_across_numeric_types() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "eq", &[Datum::Int4(1), numeric("1.00")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "lt", &[Datum::Int2(1), Datum::Int8(2)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "gt",
            &[Datum::Float8(f64::NAN), Datum::Float8(f64::INFINITY)]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn comparison_null_propagation() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "eq", &[Datum::Null, Datum::Int4(1)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "and", &[Datum::Null, Datum::Bool(false)]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "or", &[Datum::Null, Datum::Bool(true)]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "and", &[Datum::Null, Datum::Bool(true)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "not", &[Datum::Bool(true)]),
        Datum::Bool(false)
    );
    assert_eq!(call(&registry, "not", &[Datum::Null]), Datum::Null);
}

#[test]
fn comparison_of_incompatible_types_fails() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        registry.call("eq", &[text("a"), Datum::Int4(1)]),
        Err(FuncError::InvalidArgument(_))
    ));
}

// ---------------------------------------------------------------------------
// Date and time
// ---------------------------------------------------------------------------

#[test]
fn extract_date_fields() {
    let registry = Registry::bootstrap();
    let value = date(2024, 2, 29);
    assert_eq!(
        call(&registry, "extract", &[text("year"), value.clone()]).to_string(),
        "2024"
    );
    assert_eq!(
        call(&registry, "extract", &[text("month"), value.clone()]).to_string(),
        "2"
    );
    assert_eq!(
        call(&registry, "extract", &[text("day"), value.clone()]).to_string(),
        "29"
    );
    assert_eq!(
        call(&registry, "extract", &[text("dow"), value.clone()]).to_string(),
        "4"
    );
    assert_eq!(
        call(&registry, "extract", &[text("isodow"), value.clone()]).to_string(),
        "4"
    );
    assert_eq!(
        call(&registry, "extract", &[text("doy"), value.clone()]).to_string(),
        "60"
    );
    assert_eq!(
        call(&registry, "extract", &[text("week"), value.clone()]).to_string(),
        "9"
    );
    assert_eq!(
        call(&registry, "extract", &[text("quarter"), value.clone()]).to_string(),
        "1"
    );
    assert_eq!(
        call(&registry, "extract", &[text("century"), value]).to_string(),
        "21"
    );
}

#[test]
fn extract_timestamp_fields() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "extract",
            &[text("epoch"), timestamp("2000-01-02 00:00:00")]
        )
        .to_string(),
        "946771200.000000"
    );
    assert_eq!(
        call(
            &registry,
            "extract",
            &[text("second"), timestamp("2000-01-01 00:00:06.5")]
        )
        .to_string(),
        "6.500000"
    );
    assert_eq!(
        call(
            &registry,
            "extract",
            &[text("hour"), timestamp("2000-01-01 12:34:56")]
        )
        .to_string(),
        "12"
    );
}

#[test]
fn extract_timestamp_timezone_field_from() {
    let registry = Registry::bootstrap();
    // extract(timezone FROM timestamp) returns 0 for timestamps without timezone
    assert_eq!(
        call(
            &registry,
            "extract",
            &[text("timezone"), timestamp("2000-01-01 00:00:00.000000")]
        )
        .to_string(),
        "0"
    );
}

fn extract_interval_fields() {
    let registry = Registry::bootstrap();
    let interval = Datum::Interval(Interval::parse("1 year 2 mons 3 days 04:05:06.789").unwrap());
    assert_eq!(
        call(&registry, "extract", &[text("year"), interval.clone()]).to_string(),
        "1"
    );
    assert_eq!(
        call(&registry, "extract", &[text("month"), interval.clone()]).to_string(),
        "2"
    );
    assert_eq!(
        call(&registry, "extract", &[text("day"), interval.clone()]).to_string(),
        "3"
    );
    assert_eq!(
        call(&registry, "extract", &[text("hour"), interval.clone()]).to_string(),
        "4"
    );
    assert_eq!(
        call(&registry, "extract", &[text("minute"), interval.clone()]).to_string(),
        "5"
    );
    assert_eq!(
        call(&registry, "extract", &[text("second"), interval.clone()]).to_string(),
        "6.789000"
    );
    assert_eq!(
        call(&registry, "extract", &[text("epoch"), interval]).to_string(),
        "37015506.789000"
    );
}

#[test]
fn extract_unknown_field_is_rejected() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "extract", &[text("fortnight"), date(2000, 1, 1)]);
    assert_eq!(
        error.to_string(),
        "unit \"fortnight\" not recognized for type date"
    );
}

#[test]
fn date_arithmetic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "date_pli", &[date(2000, 1, 1), Datum::Int4(31)]),
        date(2000, 2, 1)
    );
    assert_eq!(
        call(&registry, "date_mii", &[date(2000, 3, 1), Datum::Int4(1)]),
        date(2000, 2, 29)
    );
    assert_eq!(
        call(&registry, "date_mi", &[date(2000, 1, 31), date(2000, 1, 1)]),
        Datum::Int4(30)
    );
}

#[test]
fn timestamp_plus_interval_clamps_month_end() {
    let registry = Registry::bootstrap();
    let interval = Datum::Interval(Interval::parse("1 mon").unwrap());
    assert_eq!(
        call(
            &registry,
            "timestamp_pl_interval",
            &[timestamp("2000-01-31 10:00:00"), interval]
        ),
        timestamp("2000-02-29 10:00:00")
    );
}

#[test]
fn timestamp_plus_and_minus_interval() {
    let registry = Registry::bootstrap();
    let interval = Datum::Interval(Interval::parse("1 day 02:00:00").unwrap());
    assert_eq!(
        call(
            &registry,
            "timestamp_pl_interval",
            &[timestamp("2000-01-01 00:00:00"), interval]
        ),
        timestamp("2000-01-02 02:00:00")
    );
    let interval = Datum::Interval(Interval::parse("1 day 02:00:00").unwrap());
    assert_eq!(
        call(
            &registry,
            "timestamp_mi_interval",
            &[timestamp("2000-01-03 02:00:00"), interval]
        ),
        timestamp("2000-01-02 00:00:00")
    );
}

#[test]
fn timestamp_difference_is_an_interval() {
    let registry = Registry::bootstrap();
    let result = call(
        &registry,
        "timestamp_mi",
        &[
            timestamp("2000-01-02 01:00:00"),
            timestamp("2000-01-01 00:00:00"),
        ],
    );
    assert_eq!(
        result,
        Datum::Interval(Interval::parse("1 day 01:00:00").unwrap())
    );
    assert_eq!(result.to_string(), "1 day 01:00:00");
}

#[test]
fn age_between_timestamps() {
    let registry = Registry::bootstrap();
    let result = call(
        &registry,
        "age",
        &[
            timestamp("2020-03-15 00:00:00"),
            timestamp("2020-01-10 00:00:00"),
        ],
    );
    assert_eq!(result, Datum::Interval(Interval::new(2, 5, 0)));
    assert_eq!(result.to_string(), "2 mons 5 days");
}

#[test]
fn decode_reports_postgres_error_messages() {
    let registry = Registry::bootstrap();
    let err = call_err(&registry, "decode", &[text("zz"), text("hex")]);
    assert_eq!(
        err,
        FuncError::InvalidArgument("invalid hexadecimal digit: \"z\"".into())
    );
    assert_eq!(err.sqlstate(), "22023");

    let err = call_err(&registry, "decode", &[text("!"), text("base64")]);
    assert_eq!(
        err,
        FuncError::InvalidArgument(
            "invalid symbol \"!\" found while decoding base64 sequence".into()
        )
    );
    assert_eq!(err.sqlstate(), "22023");
}
