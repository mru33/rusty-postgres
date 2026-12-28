//! Tests for text/bpchar/name regex backend functions, enum comparison
//! functions, bare type cast functions and cast helpers.

use std::collections::BTreeSet;

use rusty_funcs::{FuncError, OID_ANY, Registry, set_enum_type_resolver};
use rusty_types::bitstring::BitString;
use rusty_types::catalog::{EnumType, OidVector};
use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::money::Money;
use rusty_types::network::Inet;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET,
    OID_INT2, OID_INT4, OID_INT8, OID_INTERVAL, OID_JSONB, OID_MONEY, OID_NAME, OID_NUMERIC,
    OID_OID, OID_OIDVECTOR, OID_TEXT, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ,
    OID_VARCHAR, OID_XML,
};
use rusty_types::xml::Xml;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Parses a numeric datum.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse::<Numeric>().unwrap())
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

/// Builds an inet datum.
fn inet(value: &str) -> Datum {
    Datum::Inet(value.parse::<Inet>().unwrap())
}

/// Builds a jsonb datum.
fn jsonb(value: &str) -> Datum {
    Datum::Jsonb(value.to_owned())
}

/// Calls a function, panicking on error.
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

// ---------------------------------------------------------------------------
// Regex backend functions
// ---------------------------------------------------------------------------

#[test]
fn regex_backend_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "textregexeq", &[text("abc"), text("a.*")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "textregexne", &[text("abc"), text("a.*")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "textregexne", &[text("abc"), text("z.*")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "texticregexeq", &[text("abc"), text("A.*")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "texticregexne", &[text("abc"), text("A.*")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "texticregexne", &[text("abc"), text("Z.*")]),
        Datum::Bool(true)
    );

    assert_eq!(
        call(&registry, "bpcharregexeq", &[text("abc"), text("a.*")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpcharregexne", &[text("abc"), text("a.*")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "bpcharregexne", &[text("abc"), text("z.*")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpcharicregexeq", &[text("abc"), text("A.*")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bpcharicregexne", &[text("abc"), text("A.*")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "bpcharicregexne", &[text("abc"), text("Z.*")]),
        Datum::Bool(true)
    );

    assert_eq!(
        call(&registry, "nameregexeq", &[text("abc"), text("a.*")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "nameregexne", &[text("abc"), text("a.*")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "nameregexne", &[text("abc"), text("z.*")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "nameicregexeq", &[text("abc"), text("A.*")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "nameicregexne", &[text("abc"), text("A.*")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "nameicregexne", &[text("abc"), text("Z.*")]),
        Datum::Bool(true)
    );

    let error = call_err(&registry, "bpcharregexeq", &[text("abc"), text("[")]);
    assert_eq!(error.sqlstate(), "22023");
    let error = call_err(&registry, "nameregexeq", &[text("abc"), text("[")]);
    assert_eq!(error.sqlstate(), "22023");

    assert_eq!(
        call(&registry, "textregexeq", &[Datum::Null, text("a.*")]),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// Enum comparison functions
// ---------------------------------------------------------------------------

/// Resolves the test enum labels.
fn resolve_enum(value: &Datum) -> Option<EnumType> {
    match value {
        Datum::Text(label) if ["low", "mid", "high"].contains(&label.as_str()) => Some(
            EnumType::new(
                9000,
                vec!["low".to_owned(), "mid".to_owned(), "high".to_owned()],
            )
            .unwrap(),
        ),
        Datum::Enum { oid: 9000, .. } | Datum::Oid(9000) => Some(
            EnumType::new(
                9000,
                vec!["low".to_owned(), "mid".to_owned(), "high".to_owned()],
            )
            .unwrap(),
        ),
        _ => None,
    }
}

#[test]
fn enum_comparison_functions() {
    let registry = Registry::bootstrap();

    // Without a resolver, labels compare lexicographically.
    assert_eq!(
        call(&registry, "enum_cmp", &[text("a"), text("b")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "enum_cmp", &[text("b"), text("a")]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "enum_cmp", &[text("a"), text("a")]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "enum_eq", &[text("a"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_eq", &[text("a"), text("b")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "enum_ne", &[text("a"), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_lt", &[text("a"), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_lt", &[text("b"), text("a")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "enum_le", &[text("a"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_gt", &[text("b"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_ge", &[text("a"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_ge", &[text("a"), text("b")]),
        Datum::Bool(false)
    );

    // With an enum resolver, comparison follows the declared label order.
    set_enum_type_resolver(Some(resolve_enum));
    assert_eq!(
        call(&registry, "enum_cmp", &[text("high"), text("low")]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "enum_cmp", &[text("mid"), text("high")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "enum_lt", &[text("low"), text("mid")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_gt", &[text("high"), text("mid")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_eq", &[text("mid"), text("mid")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_ne", &[text("mid"), text("high")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_le", &[text("mid"), text("mid")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "enum_ge", &[text("low"), text("high")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "enum_cmp",
            &[
                Datum::Enum {
                    oid: 9000,
                    label: "high".to_owned()
                },
                Datum::Enum {
                    oid: 9000,
                    label: "low".to_owned()
                }
            ]
        ),
        Datum::Int4(1)
    );
    set_enum_type_resolver(None);

    assert_eq!(
        call(&registry, "enum_cmp", &[Datum::Null, text("a")]),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// Integer cast functions
// ---------------------------------------------------------------------------

#[test]
fn integer_cast_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(call(&registry, "int4", &[Datum::Int2(2)]), Datum::Int4(2));
    assert_eq!(call(&registry, "int2", &[Datum::Int4(-5)]), Datum::Int2(-5));
    let error = call_err(&registry, "int2", &[Datum::Int4(40_000)]);
    assert_eq!(error.sqlstate(), "22003");
    let error = call_err(&registry, "int2", &[Datum::Int8(40_000)]);
    assert_eq!(error.sqlstate(), "22003");
    assert_eq!(call(&registry, "int4", &[Datum::Int8(4)]), Datum::Int4(4));
    assert_eq!(
        call(&registry, "int4", &[Datum::Float4(2.5)]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "int4", &[Datum::Float8(3.7)]),
        Datum::Int4(4)
    );
    assert_eq!(
        call(&registry, "int2", &[Datum::Float8(3.7)]),
        Datum::Int2(4)
    );
    assert_eq!(call(&registry, "int4", &[numeric("3.5")]), Datum::Int4(4));
    assert_eq!(call(&registry, "int4", &[numeric("2.5")]), Datum::Int4(3));
    assert_eq!(
        call(&registry, "int4", &[Datum::Bool(true)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "int4", &[Datum::Bool(false)]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(
            &registry,
            "int4",
            &[Datum::Bit(BitString::from_bits(&[true, false, true]))]
        ),
        Datum::Int4(5)
    );

    assert_eq!(call(&registry, "int4", &[jsonb("42")]), Datum::Int4(42));
    assert_eq!(call(&registry, "int4", &[jsonb("3.7")]), Datum::Int4(4));
    assert_eq!(call(&registry, "int4", &[jsonb("null")]), Datum::Null);
    let error = call_err(&registry, "int4", &[jsonb("\"abc\"")]);
    assert_eq!(error.sqlstate(), "22023");

    assert_eq!(
        call(&registry, "int4", &[Datum::Bytea(vec![0x01, 0x02])]),
        Datum::Int4(258)
    );
    assert_eq!(
        call(
            &registry,
            "int4",
            &[Datum::Bytea(vec![0x00, 0x00, 0x00, 0x05])]
        ),
        Datum::Int4(5)
    );
    assert_eq!(
        call(
            &registry,
            "int4",
            &[Datum::Bytea(vec![0xff, 0xff, 0xff, 0xff])]
        ),
        Datum::Int4(-1)
    );
    let error = call_err(
        &registry,
        "int4",
        &[Datum::Bytea(vec![0x00, 0x00, 0x00, 0x00, 0x01])],
    );
    assert_eq!(error.sqlstate(), "22003");

    assert_eq!(
        call(&registry, "int2", &[Datum::Float4(1.2)]),
        Datum::Int2(1)
    );
    assert_eq!(call(&registry, "int2", &[numeric("2.6")]), Datum::Int2(3));
    assert_eq!(
        call(&registry, "int2", &[Datum::Bytea(vec![0x00, 0x7f])]),
        Datum::Int2(127)
    );
    let error = call_err(&registry, "int2", &[Datum::Bytea(vec![0, 0, 1])]);
    assert_eq!(error.sqlstate(), "22003");
    assert_eq!(call(&registry, "int2", &[jsonb("-12")]), Datum::Int2(-12));

    assert_eq!(call(&registry, "int8", &[Datum::Int2(7)]), Datum::Int8(7));
    assert_eq!(call(&registry, "int8", &[Datum::Int4(8)]), Datum::Int8(8));
    assert_eq!(
        call(&registry, "int8", &[Datum::Float4(9.0)]),
        Datum::Int8(9)
    );
    assert_eq!(
        call(&registry, "int8", &[Datum::Float8(9.6)]),
        Datum::Int8(10)
    );
    assert_eq!(call(&registry, "int8", &[numeric("10.4")]), Datum::Int8(10));
    assert_eq!(call(&registry, "int8", &[Datum::Oid(11)]), Datum::Int8(11));
    assert_eq!(call(&registry, "int8", &[jsonb("12")]), Datum::Int8(12));
    assert_eq!(
        call(
            &registry,
            "int8",
            &[Datum::Bytea(vec![0, 0, 0, 0, 0, 0, 0, 13])]
        ),
        Datum::Int8(13)
    );
    let error = call_err(
        &registry,
        "int8",
        &[Datum::Bytea(vec![0, 0, 0, 0, 0, 0, 0, 0, 0])],
    );
    assert_eq!(error.sqlstate(), "22003");
}

// ---------------------------------------------------------------------------
// Float and numeric cast functions
// ---------------------------------------------------------------------------

#[test]
fn float_and_numeric_cast_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "float4", &[Datum::Int2(2)]),
        Datum::Float4(2.0)
    );
    assert_eq!(
        call(&registry, "float4", &[Datum::Int4(3)]),
        Datum::Float4(3.0)
    );
    assert_eq!(
        call(&registry, "float4", &[Datum::Int8(4)]),
        Datum::Float4(4.0)
    );
    assert_eq!(
        call(&registry, "float4", &[Datum::Float8(2.5)]),
        Datum::Float4(2.5)
    );
    assert_eq!(
        call(&registry, "float4", &[numeric("1.25")]),
        Datum::Float4(1.25)
    );
    assert_eq!(
        call(&registry, "float4", &[jsonb("1.5")]),
        Datum::Float4(1.5)
    );

    assert_eq!(
        call(&registry, "float8", &[Datum::Int2(2)]),
        Datum::Float8(2.0)
    );
    assert_eq!(
        call(&registry, "float8", &[Datum::Int4(3)]),
        Datum::Float8(3.0)
    );
    assert_eq!(
        call(&registry, "float8", &[Datum::Int8(4)]),
        Datum::Float8(4.0)
    );
    assert_eq!(
        call(&registry, "float8", &[Datum::Float4(2.5)]),
        Datum::Float8(2.5)
    );
    assert_eq!(
        call(&registry, "float8", &[numeric("1.25")]),
        Datum::Float8(1.25)
    );
    assert_eq!(
        call(&registry, "float8", &[jsonb("1.5")]),
        Datum::Float8(1.5)
    );

    assert_eq!(call(&registry, "numeric", &[Datum::Int2(2)]), numeric("2"));
    assert_eq!(call(&registry, "numeric", &[Datum::Int4(3)]), numeric("3"));
    assert_eq!(call(&registry, "numeric", &[Datum::Int8(4)]), numeric("4"));
    assert_eq!(
        call(&registry, "numeric", &[Datum::Float4(2.5)]),
        numeric("2.5")
    );
    assert_eq!(
        call(&registry, "numeric", &[Datum::Float8(2.5)]),
        numeric("2.5")
    );
    let money = Datum::Money(Money::parse("$1.50").unwrap());
    assert_eq!(call(&registry, "numeric", &[money]), numeric("1.50"));
    assert_eq!(call(&registry, "numeric", &[jsonb("1.5")]), numeric("1.5"));
    assert_eq!(call(&registry, "numeric", &[jsonb("null")]), Datum::Null);
    let error = call_err(&registry, "numeric", &[jsonb("true")]);
    assert_eq!(error.sqlstate(), "22023");
}

// ---------------------------------------------------------------------------
// Text, name and bpchar cast functions
// ---------------------------------------------------------------------------

#[test]
fn text_name_and_bpchar_cast_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(call(&registry, "text", &[text("abc  ")]), text("abc"));
    assert_eq!(call(&registry, "text", &[text("abc")]), text("abc"));
    assert_eq!(
        call(&registry, "text", &[inet("192.168.1.1")]),
        text("192.168.1.1/32")
    );
    assert_eq!(
        call(&registry, "text", &[inet("192.168.1.5/24")]),
        text("192.168.1.5/24")
    );
    assert_eq!(call(&registry, "text", &[Datum::Bool(true)]), text("true"));
    assert_eq!(
        call(&registry, "text", &[Datum::Bool(false)]),
        text("false")
    );
    let xml = Datum::Xml(Xml::parse("<a/>").unwrap());
    assert_eq!(call(&registry, "text", &[xml]), text("<a/>"));

    assert_eq!(call(&registry, "name", &[text("abc")]), text("abc"));
    let long = "a".repeat(70);
    assert_eq!(
        call(&registry, "name", &[text(&long)]),
        text(&"a".repeat(63))
    );
    assert_eq!(call(&registry, "name", &[text("abc  ")]), text("abc  "));
    assert_eq!(call(&registry, "bpchar", &[text("abc")]), text("abc"));
}

// ---------------------------------------------------------------------------
// Date/time cast functions
// ---------------------------------------------------------------------------

#[test]
fn datetime_cast_functions() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "date", &[timestamp("2024-03-15 12:34:56")]),
        date("2024-03-15")
    );
    assert_eq!(
        call(&registry, "date", &[timestamptz("2024-03-15 23:59:59+00")]),
        date("2024-03-15")
    );
    assert_eq!(
        call(&registry, "timestamp", &[date("2024-03-15")]),
        timestamp("2024-03-15 00:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "timestamp",
            &[timestamptz("2024-03-15 12:34:56+00")]
        ),
        timestamp("2024-03-15 12:34:56")
    );
    assert_eq!(
        call(&registry, "timestamptz", &[date("2024-03-15")]),
        timestamptz("2024-03-15 00:00:00+00")
    );
    assert_eq!(
        call(
            &registry,
            "timestamptz",
            &[timestamp("2024-03-15 12:34:56")]
        ),
        timestamptz("2024-03-15 12:34:56+00")
    );
    assert_eq!(
        call(&registry, "time", &[timestamp("2024-03-15 12:34:56")]),
        time("12:34:56")
    );
    assert_eq!(
        call(&registry, "time", &[timestamptz("2024-03-15 12:34:56+00")]),
        time("12:34:56")
    );
    assert_eq!(
        call(&registry, "time", &[interval("2 hours 30 minutes")]),
        time("02:30:00")
    );
    assert_eq!(
        call(&registry, "time", &[interval("-2 hours")]),
        time("22:00:00")
    );
    assert_eq!(
        call(&registry, "interval", &[time("03:04:05")]),
        Datum::Interval(Interval::new(
            0,
            0,
            3 * 3_600_000_000 + 4 * 60_000_000 + 5_000_000
        ))
    );

    // Existing casts in the time/timetz family keep working.
    assert_eq!(
        call(&registry, "time", &[timetz("12:34:56+02")]),
        time("12:34:56")
    );
    assert_eq!(
        call(&registry, "timetz", &[timestamp("2024-03-15 12:34:56")]),
        timetz("12:34:56+00")
    );
    assert_eq!(
        call(
            &registry,
            "timetz",
            &[timestamptz("2024-03-15 12:34:56+00")]
        ),
        timetz("12:34:56+00")
    );

    let error = call_err(&registry, "time", &[interval("infinity")]);
    assert_eq!(error.sqlstate(), "22003");
    // Infinite timestamps convert to NULL, matching PostgreSQL.
    assert_eq!(
        call(&registry, "time", &[timestamp("infinity")]),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

#[test]
fn nameconcatoid_and_oidvectortypes() {
    let registry = Registry::bootstrap();

    assert_eq!(
        call(&registry, "nameconcatoid", &[text("foo"), Datum::Oid(123)]),
        text("foo_123")
    );
    let long = "a".repeat(70);
    let result = call(&registry, "nameconcatoid", &[text(&long), Datum::Oid(42)]);
    assert_eq!(result, text(&format!("{}_42", "a".repeat(60))));
    let multibyte = "é".repeat(40);
    let result = call(
        &registry,
        "nameconcatoid",
        &[text(&multibyte), Datum::Oid(42)],
    );
    assert_eq!(result, text(&format!("{}_42", "é".repeat(30))));
    assert_eq!(
        call(&registry, "nameconcatoid", &[text("foo"), Datum::Int4(7)]),
        text("foo_7")
    );

    assert_eq!(
        call(
            &registry,
            "oidvectortypes",
            &[Datum::OidVector(OidVector(vec![23, 25]))]
        ),
        text("integer, text")
    );
    assert_eq!(
        call(
            &registry,
            "oidvectortypes",
            &[Datum::OidVector(OidVector(vec![]))]
        ),
        text("")
    );
    assert_eq!(
        call(
            &registry,
            "oidvectortypes",
            &[Datum::OidVector(OidVector(vec![0, 999_999, 16]))]
        ),
        text("-, ???, boolean")
    );
    assert_eq!(
        call(
            &registry,
            "oidvectortypes",
            &[Datum::OidVector(OidVector(vec![1007]))]
        ),
        text("integer[]")
    );
}

// ---------------------------------------------------------------------------
// Lookup sweep
// ---------------------------------------------------------------------------

#[test]
fn more_funcs_lookup_sweep() {
    let registry = Registry::bootstrap();
    let signatures: &[(&str, &[u32], u32)] = &[
        ("textregexeq", &[OID_TEXT, OID_TEXT], OID_BOOL),
        ("textregexne", &[OID_TEXT, OID_TEXT], OID_BOOL),
        ("texticregexeq", &[OID_TEXT, OID_TEXT], OID_BOOL),
        ("texticregexne", &[OID_TEXT, OID_TEXT], OID_BOOL),
        ("bpcharregexeq", &[OID_BPCHAR, OID_TEXT], OID_BOOL),
        ("bpcharregexne", &[OID_BPCHAR, OID_TEXT], OID_BOOL),
        ("bpcharicregexeq", &[OID_BPCHAR, OID_TEXT], OID_BOOL),
        ("bpcharicregexne", &[OID_BPCHAR, OID_TEXT], OID_BOOL),
        ("nameregexeq", &[OID_NAME, OID_TEXT], OID_BOOL),
        ("nameregexne", &[OID_NAME, OID_TEXT], OID_BOOL),
        ("nameicregexeq", &[OID_NAME, OID_TEXT], OID_BOOL),
        ("nameicregexne", &[OID_NAME, OID_TEXT], OID_BOOL),
        ("enum_cmp", &[OID_ANY, OID_ANY], OID_INT4),
        ("enum_eq", &[OID_ANY, OID_ANY], OID_BOOL),
        ("enum_ne", &[OID_ANY, OID_ANY], OID_BOOL),
        ("enum_lt", &[OID_ANY, OID_ANY], OID_BOOL),
        ("enum_le", &[OID_ANY, OID_ANY], OID_BOOL),
        ("enum_gt", &[OID_ANY, OID_ANY], OID_BOOL),
        ("enum_ge", &[OID_ANY, OID_ANY], OID_BOOL),
        ("int2", &[OID_INT4], OID_INT2),
        ("int2", &[OID_INT8], OID_INT2),
        ("int2", &[OID_FLOAT4], OID_INT2),
        ("int2", &[OID_FLOAT8], OID_INT2),
        ("int2", &[OID_NUMERIC], OID_INT2),
        ("int2", &[OID_BYTEA], OID_INT2),
        ("int2", &[OID_JSONB], OID_INT2),
        ("int4", &[OID_INT2], OID_INT4),
        ("int4", &[OID_INT8], OID_INT4),
        ("int4", &[OID_FLOAT4], OID_INT4),
        ("int4", &[OID_FLOAT8], OID_INT4),
        ("int4", &[OID_NUMERIC], OID_INT4),
        ("int4", &[OID_BOOL], OID_INT4),
        ("int4", &[OID_JSONB], OID_INT4),
        ("int4", &[OID_BYTEA], OID_INT4),
        ("int8", &[OID_INT2], OID_INT8),
        ("int8", &[OID_INT4], OID_INT8),
        ("int8", &[OID_FLOAT4], OID_INT8),
        ("int8", &[OID_FLOAT8], OID_INT8),
        ("int8", &[OID_NUMERIC], OID_INT8),
        ("int8", &[OID_OID], OID_INT8),
        ("int8", &[OID_JSONB], OID_INT8),
        ("int8", &[OID_BYTEA], OID_INT8),
        ("float4", &[OID_INT2], OID_FLOAT4),
        ("float4", &[OID_INT4], OID_FLOAT4),
        ("float4", &[OID_INT8], OID_FLOAT4),
        ("float4", &[OID_FLOAT8], OID_FLOAT4),
        ("float4", &[OID_NUMERIC], OID_FLOAT4),
        ("float4", &[OID_JSONB], OID_FLOAT4),
        ("float8", &[OID_INT2], OID_FLOAT8),
        ("float8", &[OID_INT4], OID_FLOAT8),
        ("float8", &[OID_INT8], OID_FLOAT8),
        ("float8", &[OID_FLOAT4], OID_FLOAT8),
        ("float8", &[OID_NUMERIC], OID_FLOAT8),
        ("float8", &[OID_JSONB], OID_FLOAT8),
        ("numeric", &[OID_INT2], OID_NUMERIC),
        ("numeric", &[OID_INT4], OID_NUMERIC),
        ("numeric", &[OID_INT8], OID_NUMERIC),
        ("numeric", &[OID_FLOAT4], OID_NUMERIC),
        ("numeric", &[OID_FLOAT8], OID_NUMERIC),
        ("numeric", &[OID_MONEY], OID_NUMERIC),
        ("numeric", &[OID_JSONB], OID_NUMERIC),
        ("text", &[OID_BPCHAR], OID_TEXT),
        ("text", &[OID_NAME], OID_TEXT),
        ("text", &[OID_CHAR], OID_TEXT),
        ("text", &[OID_INET], OID_TEXT),
        ("text", &[OID_BOOL], OID_TEXT),
        ("text", &[OID_XML], OID_TEXT),
        ("name", &[OID_TEXT], OID_NAME),
        ("name", &[OID_BPCHAR], OID_NAME),
        ("name", &[OID_VARCHAR], OID_NAME),
        ("bpchar", &[OID_NAME], OID_BPCHAR),
        ("bpchar", &[OID_CHAR], OID_BPCHAR),
        ("date", &[OID_TIMESTAMP], OID_DATE),
        ("date", &[OID_TIMESTAMPTZ], OID_DATE),
        ("timestamp", &[OID_DATE], OID_TIMESTAMP),
        ("timestamp", &[OID_TIMESTAMPTZ], OID_TIMESTAMP),
        ("timestamptz", &[OID_DATE], OID_TIMESTAMPTZ),
        ("timestamptz", &[OID_TIMESTAMP], OID_TIMESTAMPTZ),
        ("time", &[OID_TIMESTAMP], OID_TIME),
        ("time", &[OID_TIMESTAMPTZ], OID_TIME),
        ("time", &[OID_INTERVAL], OID_TIME),
        ("time", &[OID_TIMETZ], OID_TIME),
        ("timetz", &[OID_TIMESTAMP], OID_TIMETZ),
        ("timetz", &[OID_TIMESTAMPTZ], OID_TIMETZ),
        ("interval", &[OID_TIME], OID_INTERVAL),
        ("nameconcatoid", &[OID_NAME, OID_OID], OID_NAME),
        ("oidvectortypes", &[OID_OIDVECTOR], OID_TEXT),
    ];
    for (name, args, ret) in signatures {
        let definition = registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("{name}({args:?}) not registered: {error}"));
        assert_eq!(definition.ret, *ret, "{name}({args:?}) return type");
        let registered: BTreeSet<&str> = registry.iter().map(|def| def.name).collect();
        assert!(registered.contains(name), "{name} missing from registry");
    }
}
