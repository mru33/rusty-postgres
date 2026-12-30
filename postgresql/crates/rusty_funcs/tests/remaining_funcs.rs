//! Tests for the remaining PostgreSQL operator names, misc functions, XML
//! XPath existence checks and encoding conversion functions.

use rusty_encoding::{Encoding, convert_from_utf8};
use rusty_funcs::{FuncError, Registry};
use rusty_types::datetime::{Date, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::money::Money;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_JSONB, OID_MONEY, OID_OID,
    OID_TEXT, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_XID, OID_XID8, OID_XML,
};
use rusty_types::xml::Xml;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Builds a jsonb datum.
fn jsonb(value: &str) -> Datum {
    Datum::Jsonb(value.to_owned())
}

/// Parses a numeric datum.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse::<Numeric>().unwrap())
}

/// Parses a money datum.
fn money(value: &str) -> Datum {
    Datum::Money(Money::parse(value).unwrap())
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

/// Builds an XML datum.
fn xml(value: &str) -> Datum {
    Datum::Xml(Xml::parse(value).unwrap())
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

/// Views raw bytes as Latin-1 characters, the byte-preserving text form used
/// by the encoding conversion functions.
fn bytes_text(bytes: &[u8]) -> Datum {
    Datum::Text(bytes.iter().map(|&byte| char::from(byte)).collect())
}

// ---------------------------------------------------------------------------
// Operators
// ---------------------------------------------------------------------------

#[test]
fn like_operators_match_their_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "~~", &[text("abc"), text("a%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "~~", &[text("abc"), text("b%")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "~~*", &[text("abc"), text("A%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "!~~", &[text("abc"), text("b%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "!~~", &[text("abc"), text("a%")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "!~~*", &[text("abc"), text("A%")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "!~~*", &[text("abc"), text("B%")]),
        Datum::Bool(true)
    );
    // The named functions behind the operators.
    assert_eq!(
        call(&registry, "textlike", &[text("abc"), text("a%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "texticlike", &[text("abc"), text("A%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "notlike", &[text("abc"), text("b%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "textnlike", &[text("abc"), text("a%")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "texticnlike", &[text("abc"), text("A%")]),
        Datum::Bool(false)
    );
}

#[test]
fn like_operators_report_trailing_escape() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "~~", &[text("abc"), text("a\\")]);
    assert!(matches!(error, FuncError::InvalidEscapeSequence(_)));
    assert_eq!(error.sqlstate(), "22025");
}

#[test]
fn modulo_operator_matches_integer_and_numeric_mod() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "%", &[Datum::Int2(7), Datum::Int2(3)]),
        Datum::Int2(1)
    );
    assert_eq!(
        call(&registry, "%", &[Datum::Int4(7), Datum::Int4(3)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "%", &[Datum::Int8(7), Datum::Int8(3)]),
        Datum::Int8(1)
    );
    assert_eq!(
        call(&registry, "%", &[numeric("7.5"), numeric("2")]),
        numeric("1.5")
    );
    let error = call_err(&registry, "%", &[Datum::Int4(7), Datum::Int4(0)]);
    assert_eq!(error, FuncError::DivisionByZero);
    assert_eq!(error.sqlstate(), "22012");
}

#[test]
fn starts_with_operator_alias() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "^@", &[text("abcdef"), text("abc")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "^@", &[text("abcdef"), text("bcd")]),
        Datum::Bool(false)
    );
}

#[test]
fn deprecated_tsvector_match_operator_alias() {
    let registry = Registry::bootstrap();
    let vector = call(&registry, "to_tsvector", &[text("fat cat")]);
    let query = call(&registry, "to_tsquery", &[text("fat & cat")]);
    let missing = call(&registry, "to_tsquery", &[text("dog")]);
    assert_eq!(
        call(&registry, "@@@", &[vector.clone(), query.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "@@@", &[query, vector.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "@@@", &[vector, missing]),
        Datum::Bool(false)
    );
}

#[test]
fn text_pattern_comparison_operators_and_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "~<~", &[text("abc"), text("abd")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "~<=~", &[text("abc"), text("abc")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "~>~", &[text("abd"), text("abc")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "~>=~", &[text("abc"), text("abc")]),
        Datum::Bool(true)
    );
    // Bytewise ordering: uppercase sorts before lowercase, and UTF-8 bytes
    // sort after ASCII.
    assert_eq!(
        call(&registry, "~<~", &[text("Z"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "~>~", &[text("é"), text("z")]),
        Datum::Bool(true)
    );

    assert_eq!(
        call(&registry, "text_pattern_lt", &[text("a"), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "text_pattern_le", &[text("a"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "text_pattern_ge", &[text("b"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "text_pattern_gt", &[text("b"), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "bttext_pattern_cmp", &[text("a"), text("b")]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "bttext_pattern_cmp", &[text("a"), text("a")]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "bttext_pattern_cmp", &[text("b"), text("a")]),
        Datum::Int4(1)
    );
}

#[test]
fn similar_escape_converts_to_anchored_posix_regex() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "similar_escape", &[text("abc%"), Datum::Null]),
        text("^(?:abc.*)$")
    );
    assert_eq!(
        call(&registry, "similar_escape", &[text("a_b"), text("\\")]),
        text("^(?:a.b)$")
    );
    assert_eq!(
        call(&registry, "similar_escape", &[Datum::Null, Datum::Null]),
        Datum::Null
    );
    let error = call_err(&registry, "similar_escape", &[text("abc"), text("!!")]);
    assert!(matches!(error, FuncError::InvalidEscapeSequence(_)));
    assert_eq!(error.sqlstate(), "22025");
}

// ---------------------------------------------------------------------------
// OVERLAPS
// ---------------------------------------------------------------------------

#[test]
fn overlaps_date_and_timestamp() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                date("2024-01-01"),
                date("2024-01-10"),
                date("2024-01-05"),
                date("2024-01-15"),
            ]
        ),
        Datum::Bool(true)
    );
    // PostgreSQL's SQL OVERLAPS is half-open: touching endpoints do not
    // overlap.
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                date("2024-01-01"),
                date("2024-01-05"),
                date("2024-01-05"),
                date("2024-01-10"),
            ]
        ),
        Datum::Bool(false)
    );
    // Endpoints are swapped when start > end.
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                date("2024-01-10"),
                date("2024-01-01"),
                date("2024-01-05"),
                date("2024-01-15"),
            ]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                timestamp("2024-01-01 10:00:00"),
                timestamp("2024-01-01 12:00:00"),
                timestamp("2024-01-01 11:00:00"),
                timestamp("2024-01-01 13:00:00"),
            ]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                timestamp("2024-01-01 10:00:00"),
                timestamp("2024-01-01 11:00:00"),
                timestamp("2024-01-01 11:00:00"),
                timestamp("2024-01-01 12:00:00"),
            ]
        ),
        Datum::Bool(false)
    );
}

#[test]
fn overlaps_time_timetz_and_timestamptz() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                time("10:00:00"),
                time("12:00:00"),
                time("11:00:00"),
                time("13:00:00"),
            ]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                time("10:00:00"),
                time("11:00:00"),
                time("11:00:00"),
                time("12:00:00"),
            ]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                timetz("10:00:00+00"),
                timetz("12:00:00+00"),
                timetz("11:00:00+01"),
                timetz("13:00:00+01"),
            ]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                timestamptz("2024-01-01 10:00:00+00"),
                timestamptz("2024-01-01 12:00:00+00"),
                timestamptz("2024-01-01 13:00:00+00"),
                timestamptz("2024-01-01 14:00:00+00"),
            ]
        ),
        Datum::Bool(false)
    );
}

#[test]
fn overlaps_null_handling() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                Datum::Null,
                Datum::Null,
                date("2024-01-01"),
                date("2024-01-10"),
            ]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "overlaps",
            &[
                date("2024-01-01"),
                date("2024-01-10"),
                Datum::Null,
                Datum::Null,
            ]
        ),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// Money helpers
// ---------------------------------------------------------------------------

#[test]
fn cash_larger_and_smaller() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "cashlarger", &[money("$1.50"), money("$2.25")]),
        money("$2.25")
    );
    assert_eq!(
        call(&registry, "cashlarger", &[money("$2.25"), money("$1.50")]),
        money("$2.25")
    );
    assert_eq!(
        call(&registry, "cashsmaller", &[money("$1.50"), money("$2.25")]),
        money("$1.50")
    );
    assert_eq!(
        call(&registry, "cashsmaller", &[money("-$2.25"), money("$1.50")]),
        money("-$2.25")
    );
}

#[test]
fn cash_multiplication_by_float_rounds_like_rint() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "flt8_mul_cash",
            &[Datum::Float8(2.0), money("$1.50")]
        ),
        money("$3.00")
    );
    assert_eq!(
        call(
            &registry,
            "flt4_mul_cash",
            &[Datum::Float4(2.0), money("$1.50")]
        ),
        money("$3.00")
    );
    // Round half to even: 1 * 0.5 -> 0 cents, 1 * 1.5 -> 2 cents.
    assert_eq!(
        call(
            &registry,
            "flt8_mul_cash",
            &[Datum::Float8(0.5), money("$0.01")]
        ),
        money("$0.00")
    );
    assert_eq!(
        call(
            &registry,
            "flt8_mul_cash",
            &[Datum::Float8(1.5), money("$0.01")]
        ),
        money("$0.02")
    );
    assert_eq!(
        call(
            &registry,
            "cash_mul_flt4",
            &[money("$0.03"), Datum::Float4(0.5)]
        ),
        money("$0.02")
    );
    let error = call_err(
        &registry,
        "flt8_mul_cash",
        &[Datum::Float8(f64::INFINITY), money("$1.00")],
    );
    assert_eq!(error, FuncError::OutOfRange("money out of range".into()));
    assert_eq!(error.sqlstate(), "22003");
}

// ---------------------------------------------------------------------------
// makeaclitem and mxid_age
// ---------------------------------------------------------------------------

#[test]
fn makeaclitem_formats_acl_entries() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "makeaclitem",
            &[
                Datum::Oid(10),
                Datum::Oid(20),
                text("SELECT"),
                Datum::Bool(false),
            ]
        ),
        text("10=r/20")
    );
    assert_eq!(
        call(
            &registry,
            "makeaclitem",
            &[
                Datum::Oid(10),
                Datum::Oid(20),
                text("SELECT, INSERT"),
                Datum::Bool(true),
            ]
        ),
        text("10=a*r*/20")
    );
    // PUBLIC grantee (OID 0) has an empty name.
    assert_eq!(
        call(
            &registry,
            "makeaclitem",
            &[
                Datum::Oid(0),
                Datum::Oid(20),
                text("SELECT"),
                Datum::Bool(true),
            ]
        ),
        text("=r*/20")
    );
    let error = call_err(
        &registry,
        "makeaclitem",
        &[
            Datum::Oid(10),
            Datum::Oid(20),
            text("BOGUS"),
            Datum::Bool(false),
        ],
    );
    assert!(matches!(error, FuncError::InvalidArgument(_)));
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn mxid_age_is_deterministic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "mxid_age", &[Datum::Xid(rusty_types::Xid(42))]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "mxid_age", &[Datum::Xid8(rusty_types::Xid8(42))]),
        Datum::Int4(0)
    );
    assert_eq!(call(&registry, "mxid_age", &[Datum::Null]), Datum::Null);
    let error = call_err(&registry, "mxid_age", &[Datum::Int4(1)]);
    assert_eq!(error.sqlstate(), "42883");
    assert_eq!(
        registry.lookup("mxid_age", &[OID_XID]).unwrap().ret,
        OID_INT4
    );
    assert_eq!(
        registry.lookup("mxid_age", &[OID_XID8]).unwrap().ret,
        OID_INT4
    );
}

// ---------------------------------------------------------------------------
// JSONPath aliases and timezone variants
// ---------------------------------------------------------------------------

#[test]
fn jsonb_path_operator_and_tz_aliases() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_path_match_opr",
            &[jsonb(r#"{"flag": true}"#), text("$.flag")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_match_opr",
            &[jsonb(r#"{"flag": false}"#), text("$.flag")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "@@@",
            &[jsonb(r#"{"flag": true}"#), text("$.flag")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_exists_opr",
            &[jsonb(r#"{"a": 1}"#), text("$.a")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_first_tz",
            &[jsonb(r#"{"a": 1}"#), text("$.a")]
        ),
        jsonb("1")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_first_tz",
            &[jsonb(r#"{"a": 1}"#), text("$.missing")]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_array_tz",
            &[jsonb(r#"{"a": [1, 2]}"#), text("$.a[*]")]
        ),
        jsonb("[1,2]")
    );
}

#[test]
fn jsonb_path_tz_four_argument_variants() {
    let registry = Registry::bootstrap();
    let target = jsonb(r#"{"a": [1, 2], "flag": true}"#);
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_array_tz",
            &[
                target.clone(),
                text("$.a[*]"),
                jsonb("{}"),
                Datum::Bool(false),
            ]
        ),
        jsonb("[1,2]")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_first_tz",
            &[
                target.clone(),
                text("$.a[*]"),
                jsonb("{}"),
                Datum::Bool(false)
            ]
        ),
        jsonb("1")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_exists_tz",
            &[target.clone(), text("$.a"), jsonb("{}"), Datum::Bool(false)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_match_tz",
            &[
                target.clone(),
                text("$.flag"),
                jsonb("{}"),
                Datum::Bool(false)
            ]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_tz",
            &[
                target.clone(),
                text("$.a[*]"),
                jsonb("{}"),
                Datum::Bool(false)
            ]
        ),
        Datum::Array(vec![jsonb("1"), jsonb("2")])
    );
    // silent = true suppresses a path parse error.
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_array_tz",
            &[target.clone(), text("["), jsonb("{}"), Datum::Bool(true)]
        ),
        jsonb("[]")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_first_tz",
            &[target.clone(), text("["), jsonb("{}"), Datum::Bool(true)]
        ),
        Datum::Null
    );
    let error = call_err(
        &registry,
        "jsonb_path_query_array_tz",
        &[
            target,
            text("$.a"),
            jsonb(r#"{"x": 1}"#),
            Datum::Bool(false),
        ],
    );
    assert!(matches!(error, FuncError::Unsupported(_)));
    assert_eq!(error.sqlstate(), "0A000");
}

// ---------------------------------------------------------------------------
// xpath_exists
// ---------------------------------------------------------------------------

#[test]
fn xpath_exists_supports_simple_location_paths() {
    let registry = Registry::bootstrap();
    let document = xml("<root><a id=\"1\"><b/></a><c/></root>");
    assert_eq!(
        call(
            &registry,
            "xpath_exists",
            &[text("/root/a"), document.clone()]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "xpath_exists", &[text("//b"), document.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "xpath_exists",
            &[text("//missing"), document.clone()]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "xpath_exists",
            &[document.clone(), text("/root/a")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "xpath_exists",
            &[text("/root/*"), document.clone()]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "xpath_exists",
            &[text("//a/@id"), document.clone()]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "xpath_exists",
            &[text("//a/@missing"), document.clone()]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "xpath_exists",
            &[
                text("//b"),
                document,
                Datum::Array(vec![text("p=http://example.com")]),
            ]
        ),
        Datum::Bool(true)
    );
    let error = call_err(
        &registry,
        "xpath_exists",
        &[text("//a[@id='1']"), xml("<a id=\"1\"/>")],
    );
    assert!(matches!(error, FuncError::Unsupported(_)));
    assert_eq!(error.sqlstate(), "0A000");
}

// ---------------------------------------------------------------------------
// Encoding conversion functions
// ---------------------------------------------------------------------------

const ENCODING_CONVERSIONS: &[&str] = &[
    "utf8_to_koi8r",
    "koi8r_to_utf8",
    "utf8_to_koi8u",
    "koi8u_to_utf8",
    "utf8_to_win",
    "win_to_utf8",
    "iso_to_koi8r",
    "koi8r_to_iso",
    "iso_to_win1251",
    "win1251_to_iso",
    "win1250_to_latin2",
    "latin2_to_win1250",
    "win1251_to_koi8r",
    "koi8r_to_win1251",
    "iso8859_1_to_utf8",
    "utf8_to_iso8859_1",
];

#[test]
fn encoding_conversion_functions_are_registered_as_text_functions() {
    let registry = Registry::bootstrap();
    for name in ENCODING_CONVERSIONS {
        let definition = registry
            .lookup(name, &[OID_TEXT])
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(definition.args, &[OID_TEXT], "{name}");
        assert_eq!(definition.ret, OID_TEXT, "{name}");
    }
}

#[test]
fn utf8_and_koi8r_roundtrip() {
    let registry = Registry::bootstrap();
    let koi8r = call(&registry, "utf8_to_koi8r", &[text("Привет")]);
    // KOI8-R bytes for "Привет" are F0 D2 C9 D7 C5 D4.
    assert_eq!(koi8r, bytes_text(&[0xF0, 0xD2, 0xC9, 0xD7, 0xC5, 0xD4]));
    assert_eq!(call(&registry, "koi8r_to_utf8", &[koi8r]), text("Привет"));

    let koi8u = call(&registry, "utf8_to_koi8u", &[text("Привіт")]);
    assert_ne!(koi8u, text("Привіт"));
    assert_eq!(call(&registry, "koi8u_to_utf8", &[koi8u]), text("Привіт"));
}

#[test]
fn utf8_and_windows_1251_roundtrip() {
    let registry = Registry::bootstrap();
    let win = call(&registry, "utf8_to_win", &[text("Привет")]);
    assert_ne!(win, text("Привет"));
    assert_eq!(call(&registry, "win_to_utf8", &[win]), text("Привет"));
}

#[test]
fn utf8_and_latin1_roundtrip() {
    let registry = Registry::bootstrap();
    let latin1 = call(&registry, "utf8_to_iso8859_1", &[text("café")]);
    assert_eq!(latin1, bytes_text(&[b'c', b'a', b'f', 0xE9]));
    assert_eq!(
        call(&registry, "iso8859_1_to_utf8", &[latin1]),
        text("café")
    );
}

#[test]
fn cyrillic_encoding_conversions_roundtrip() {
    let registry = Registry::bootstrap();
    let koi8r = call(&registry, "utf8_to_koi8r", &[text("Привет")]);

    // KOI8R <-> ISO-8859-5
    let iso = call(&registry, "koi8r_to_iso", &[koi8r.clone()]);
    assert_ne!(iso, koi8r);
    assert_eq!(call(&registry, "iso_to_koi8r", &[iso.clone()]), koi8r);
    assert_eq!(call(&registry, "koi8r_to_iso", &[koi8r.clone()]), iso);

    // KOI8R <-> WIN1251
    let win = call(&registry, "koi8r_to_win1251", &[koi8r.clone()]);
    assert_eq!(call(&registry, "win1251_to_koi8r", &[win.clone()]), koi8r);

    // ISO-8859-5 <-> WIN1251
    let win_from_iso = call(&registry, "iso_to_win1251", &[iso.clone()]);
    assert_eq!(
        call(&registry, "win1251_to_iso", &[win_from_iso.clone()]),
        iso
    );
    assert_eq!(win_from_iso, win);
}

#[test]
fn win1250_and_latin2_roundtrip() {
    let registry = Registry::bootstrap();
    let source = "Łódź";
    let win1250_bytes = convert_from_utf8(source, Encoding::Win1250).unwrap();
    let win1250 = bytes_text(&win1250_bytes);
    let latin2 = call(&registry, "win1250_to_latin2", &[win1250.clone()]);
    assert_ne!(latin2, win1250);
    assert_eq!(
        call(&registry, "latin2_to_win1250", &[latin2.clone()]),
        win1250
    );
    assert_eq!(
        call(&registry, "latin2_to_win1250", &[latin2]),
        bytes_text(&convert_from_utf8(source, Encoding::Win1250).unwrap())
    );
}

#[test]
fn encoding_conversions_report_unrepresentable_input() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "utf8_to_koi8r", &[text("😀")]);
    assert!(matches!(error, FuncError::InvalidArgument(_)));
    assert_eq!(error.sqlstate(), "22023");

    let error = call_err(&registry, "koi8r_to_utf8", &[text("😀")]);
    assert!(matches!(error, FuncError::InvalidArgument(_)));
    assert_eq!(error.sqlstate(), "22023");
}

// ---------------------------------------------------------------------------
// Type lookup metadata
// ---------------------------------------------------------------------------

#[test]
fn added_functions_have_expected_result_types() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry.lookup("^@", &[OID_TEXT, OID_TEXT]).unwrap().ret,
        OID_BOOL
    );
    assert_eq!(
        registry.lookup("%", &[OID_INT4, OID_INT4]).unwrap().ret,
        OID_INT4
    );
    assert_eq!(
        registry
            .lookup("flt4_mul_cash", &[OID_FLOAT4, OID_MONEY])
            .unwrap()
            .ret,
        OID_MONEY
    );
    assert_eq!(
        registry
            .lookup("flt8_mul_cash", &[OID_FLOAT8, OID_MONEY])
            .unwrap()
            .ret,
        OID_MONEY
    );
    assert_eq!(
        registry
            .lookup("cashlarger", &[OID_MONEY, OID_MONEY])
            .unwrap()
            .ret,
        OID_MONEY
    );
    assert_eq!(
        registry
            .lookup("similar_escape", &[OID_TEXT, OID_TEXT])
            .unwrap()
            .ret,
        OID_TEXT
    );
    assert_eq!(
        registry
            .lookup("makeaclitem", &[OID_OID, OID_OID, OID_TEXT, OID_BOOL])
            .unwrap()
            .ret,
        OID_TEXT
    );
    assert_eq!(
        registry
            .lookup(
                "overlaps",
                &[OID_TIMESTAMP, OID_TIMESTAMP, OID_TIMESTAMP, OID_TIMESTAMP]
            )
            .unwrap()
            .ret,
        OID_BOOL
    );
    assert_eq!(
        registry
            .lookup(
                "overlaps",
                &[OID_TIMETZ, OID_TIMETZ, OID_TIMETZ, OID_TIMETZ]
            )
            .unwrap()
            .ret,
        OID_BOOL
    );
    assert_eq!(
        registry
            .lookup(
                "overlaps",
                &[
                    OID_TIMESTAMPTZ,
                    OID_TIMESTAMPTZ,
                    OID_TIMESTAMPTZ,
                    OID_TIMESTAMPTZ
                ]
            )
            .unwrap()
            .ret,
        OID_BOOL
    );
    assert_eq!(
        registry
            .lookup("overlaps", &[OID_INT2, OID_INT2, OID_INT2, OID_INT2])
            .is_err(),
        true
    );
    assert_eq!(
        registry
            .lookup("jsonb_path_match_opr", &[OID_JSONB, OID_TEXT])
            .unwrap()
            .ret,
        OID_BOOL
    );
    assert_eq!(
        registry
            .lookup("jsonb_path_query_first_tz", &[OID_JSONB, OID_TEXT])
            .unwrap()
            .ret,
        OID_JSONB
    );
    assert_eq!(
        registry
            .lookup("jsonb_path_query_array_tz", &[OID_JSONB, OID_TEXT])
            .unwrap()
            .ret,
        OID_JSONB
    );
    assert_eq!(
        registry
            .lookup("xpath_exists", &[OID_TEXT, OID_XML])
            .unwrap()
            .ret,
        OID_BOOL
    );
    assert_eq!(
        registry
            .lookup("xpath_exists", &[OID_TEXT, OID_XML, 1009])
            .unwrap()
            .ret,
        OID_BOOL
    );
    assert_eq!(registry.lookup("mxid_age", &[OID_INT8]).is_err(), true);
}
