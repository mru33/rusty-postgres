//! Integration tests for text search, money, XML and the new type metadata.

use rusty_funcs::{FuncError, Registry, cast};
use rusty_types::datetime::{Date, Interval, Time, Timestamp};
use rusty_types::datum::Datum;
use rusty_types::money::Money;
use rusty_types::network::{Cidr, Inet, MacAddr};
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_DATE, OID_INT4, OID_MONEY, OID_NUMERIC, OID_TEXT, OID_TSQUERY, OID_TSVECTOR, OID_XML,
};
use rusty_types::range::{MultirangeDatum, RangeDatum};
use rusty_types::tsquery::TsQuery;
use rusty_types::tsvector::TsVector;
use rusty_types::uuid::Uuid;
use rusty_types::xml::Xml;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Parses a numeric datum.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse::<Numeric>().unwrap())
}

/// Parses a tsvector datum.
fn tsvector(value: &str) -> Datum {
    Datum::TsVector(TsVector::parse(value).unwrap())
}

/// Parses a tsquery datum.
fn tsquery(value: &str) -> Datum {
    Datum::TsQuery(TsQuery::parse(value).unwrap())
}

/// Parses a money datum.
fn money(value: &str) -> Datum {
    Datum::Money(Money::parse(value).unwrap())
}

/// Parses an XML datum.
fn xml(value: &str) -> Datum {
    Datum::Xml(Xml::parse(value).unwrap())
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
// Text search
// ---------------------------------------------------------------------------

#[test]
fn to_tsvector_records_positions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_tsvector", &[text("Fat cat sat")]),
        tsvector("'cat':2 'fat':1 'sat':3")
    );
    assert_eq!(
        call(&registry, "to_tsvector", &[text("simple"), text("Fat cat")]),
        tsvector("'cat':2 'fat':1")
    );
}

#[test]
fn tsquery_constructors() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_tsquery", &[text("fat & cat")]),
        tsquery("'fat' & 'cat'")
    );
    assert_eq!(
        call(&registry, "plainto_tsquery", &[text("fat cat")]),
        tsquery("'fat' & 'cat'")
    );
    assert_eq!(
        call(&registry, "phraseto_tsquery", &[text("fat cat")]),
        tsquery("'fat' <-> 'cat'")
    );
    assert_eq!(
        call(
            &registry,
            "to_tsquery",
            &[text("simple"), text("fat | cat")]
        ),
        tsquery("'fat' | 'cat'")
    );
}

#[test]
fn tsquery_invalid_syntax_is_reported() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "to_tsquery", &[text("fat &")]);
    assert!(matches!(error, FuncError::InvalidArgument(_)));
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn match_operator_and_its_reverse() {
    let registry = Registry::bootstrap();
    let vector = call(&registry, "to_tsvector", &[text("fat cat")]);
    assert_eq!(
        call(&registry, "@@", &[vector.clone(), tsquery("'fat' & 'cat'")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "@@", &[vector.clone(), tsquery("'fat' & 'dog'")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "@@", &[tsquery("'cat'"), vector]),
        Datum::Bool(true)
    );
}

#[test]
fn match_handles_not_and_phrase() {
    let registry = Registry::bootstrap();
    let vector = call(&registry, "to_tsvector", &[text("fat cat")]);
    assert_eq!(
        call(&registry, "@@", &[vector.clone(), tsquery("!dog")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "@@",
            &[vector.clone(), tsquery("'fat' <-> 'cat'")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "@@", &[vector, tsquery("'cat' <-> 'fat'")]),
        Datum::Bool(false)
    );
}

#[test]
fn match_respects_weights() {
    let registry = Registry::bootstrap();
    let vector = tsvector("'fat':1A 'cat':2B");
    assert_eq!(
        call(&registry, "@@", &[vector.clone(), tsquery("'fat':A")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "@@", &[vector, tsquery("'fat':B")]),
        Datum::Bool(false)
    );
}

#[test]
fn tsquery_boolean_operators() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "&&", &[tsquery("'fat'"), tsquery("'cat'")]),
        tsquery("'fat' & 'cat'")
    );
    assert_eq!(
        call(&registry, "||", &[tsquery("'fat'"), tsquery("'cat'")]),
        tsquery("'fat' | 'cat'")
    );
    assert_eq!(
        call(&registry, "!!", &[tsquery("'fat'")]),
        tsquery("!'fat'")
    );
}

#[test]
fn tsvector_concatenation_shifts_positions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "||", &[tsvector("'a':1"), tsvector("'b':1")]),
        tsvector("'a':1 'b':2")
    );
}

#[test]
fn setweight_strip_and_length() {
    let registry = Registry::bootstrap();
    let weighted = call(
        &registry,
        "setweight",
        &[tsvector("'a':1 'b':2"), text("A")],
    );
    assert_eq!(weighted, tsvector("'a':1A 'b':2A"));
    assert_eq!(
        call(&registry, "strip", &[tsvector("'a':1A 'b':2")]),
        tsvector("'a' 'b'")
    );
    assert_eq!(
        call(&registry, "length", &[tsvector("'a':1 'b':2")]),
        Datum::Int4(2)
    );
    assert!(matches!(
        call_err(&registry, "setweight", &[tsvector("'a':1"), text("Z")]),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn numnode_counts_query_lexemes() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "numnode", &[tsquery("'a' & 'b' | !'c'")]),
        Datum::Int4(3)
    );
}

#[test]
fn ts_rank_scores_weights() {
    let registry = Registry::bootstrap();
    let vector = tsvector("'fat':1A 'cat':2B");
    assert_eq!(
        call(
            &registry,
            "ts_rank",
            &[vector.clone(), tsquery("'fat' & 'cat'")]
        )
        .to_string(),
        "1.4"
    );
    assert_eq!(
        call(&registry, "ts_rank", &[vector, tsquery("'dog'")]),
        Datum::Float4(0.0)
    );
}

#[test]
fn ts_headline_is_a_stub() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        call_err(
            &registry,
            "ts_headline",
            &[text("fat cat"), tsquery("'fat'")]
        ),
        FuncError::Unsupported(_)
    ));
}

// ---------------------------------------------------------------------------
// Money
// ---------------------------------------------------------------------------

#[test]
fn money_addition_and_subtraction() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "cash_pl", &[money("$1.50"), money("$2.25")]),
        money("$3.75")
    );
    assert_eq!(
        call(&registry, "+", &[money("$1.50"), money("$2.25")]),
        money("$3.75")
    );
    assert_eq!(
        call(&registry, "-", &[money("$1.50"), money("$1.00")]),
        money("$0.50")
    );
}

#[test]
fn money_multiplication_and_division() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "*", &[money("$1.50"), Datum::Int4(2)]),
        money("$3.00")
    );
    assert_eq!(
        call(&registry, "/", &[money("$1.50"), Datum::Int4(2)]),
        money("$0.75")
    );
    assert_eq!(
        call(&registry, "*", &[money("$10.00"), numeric("0.5")]),
        money("$5.00")
    );
    assert_eq!(
        call(&registry, "/", &[money("$10.00"), numeric("4")]),
        money("$2.50")
    );
}

#[test]
fn money_division_rounds_to_cents() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "/", &[money("$1.00"), Datum::Int4(3)]),
        money("$0.33")
    );
    assert_eq!(
        call(&registry, "/", &[money("$2.00"), Datum::Int4(3)]),
        money("$0.67")
    );
}

#[test]
fn money_comparisons() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "cash_lt", &[money("$1.00"), money("$2.00")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "=", &[money("$2.00"), money("$2.00")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, ">=", &[money("$1.00"), money("$2.00")]),
        Datum::Bool(false)
    );
}

#[test]
fn money_casts() {
    assert_eq!(
        cast(&money("$1.50"), OID_NUMERIC).unwrap().to_string(),
        "1.50"
    );
    assert_eq!(cast(&numeric("1.50"), OID_MONEY).unwrap(), money("$1.50"));
    assert_eq!(cast(&Datum::Int4(2), OID_MONEY).unwrap(), money("$2.00"));
    assert_eq!(cast(&money("$1.50"), OID_TEXT).unwrap(), text("$1.50"));
    assert_eq!(cast(&text("$3.00"), OID_MONEY).unwrap(), money("$3.00"));
    assert_eq!(cast(&money("$2.50"), OID_INT4).unwrap(), Datum::Int4(3));
    assert_eq!(cast(&money("$2.00"), OID_INT4).unwrap(), Datum::Int4(2));
}

#[test]
fn money_division_by_zero() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "/", &[money("$1.00"), Datum::Int4(0)]);
    assert_eq!(error, FuncError::DivisionByZero);
    assert_eq!(error.sqlstate(), "22012");
}

#[test]
fn money_out_of_range_uses_22003() {
    let err = cast(&Datum::Int8(i64::MAX), OID_MONEY).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(err.to_string(), "money out of range");

    let err = cast(&text("999999999999999999999999"), OID_MONEY).unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "value \"999999999999999999999999\" is out of range for type money"
    );
}

#[test]
fn cash_words_is_a_stub() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        call_err(&registry, "cash_words", &[money("$1.00")]),
        FuncError::Unsupported(_)
    ));
}

// ---------------------------------------------------------------------------
// XML
// ---------------------------------------------------------------------------

#[test]
fn xmlparse_validates_documents() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "xmlparse", &[text("<a>x</a>")]),
        xml("<a>x</a>")
    );
    assert!(matches!(
        call_err(&registry, "xmlparse", &[text("<a>")]),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn xml_well_formedness_predicates() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "xml_is_well_formed", &[text("<a/>")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "xml_is_well_formed", &[text("<a>")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "xml_is_well_formed_document",
            &[text("<a/><b/>")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "xml_is_well_formed_content", &[text("<a/><b/>")]),
        Datum::Bool(true)
    );
}

#[test]
fn xml_stubs_and_casts() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        call_err(&registry, "xmlconcat", &[text("<a/>"), text("<b/>")]),
        FuncError::Unsupported(_)
    ));
    assert!(matches!(
        call_err(&registry, "xpath", &[text("/a"), xml("<a/>")]),
        FuncError::Unsupported(_)
    ));
    assert_eq!(cast(&text("<a/>"), OID_XML).unwrap(), xml("<a/>"));
    assert_eq!(cast(&xml("<a/>"), OID_TEXT).unwrap(), text("<a/>"));
    assert!(cast(&text("<a>"), OID_XML).is_err());
}

// ---------------------------------------------------------------------------
// JSON conversions and type metadata
// ---------------------------------------------------------------------------

#[test]
fn to_jsonb_for_new_types() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_jsonb", &[tsvector("'a':1")]),
        Datum::Jsonb("\"'a':1\"".to_owned())
    );
    assert_eq!(
        call(&registry, "to_jsonb", &[money("$1.50")]),
        Datum::Jsonb("1.5".to_owned())
    );
    assert_eq!(
        call(&registry, "to_jsonb", &[xml("<a/>")]),
        Datum::Jsonb("\"<a/>\"".to_owned())
    );
    assert_eq!(
        call(&registry, "to_jsonb", &[tsquery("'a' & 'b'")]),
        Datum::Jsonb("\"'a' & 'b'\"".to_owned())
    );
}

#[test]
fn casts_to_and_from_text_search_types() {
    assert_eq!(
        cast(&text("'a':1"), OID_TSVECTOR).unwrap(),
        tsvector("'a':1")
    );
    assert_eq!(cast(&tsvector("'a':1"), OID_TEXT).unwrap(), text("'a':1"));
    assert_eq!(
        cast(&text("'a' & 'b'"), OID_TSQUERY).unwrap(),
        tsquery("'a' & 'b'")
    );
    assert!(cast(&text("a &"), OID_TSQUERY).is_err());
}

#[test]
fn pg_typeof_covers_every_datum_family() {
    let registry = Registry::bootstrap();
    let cases: Vec<(Datum, &str)> = vec![
        (Datum::Oid(7), "oid"),
        (Datum::Uuid(Uuid::NIL), "uuid"),
        (Datum::Inet("127.0.0.1".parse::<Inet>().unwrap()), "inet"),
        (Datum::Cidr("10.0.0.0/8".parse::<Cidr>().unwrap()), "cidr"),
        (
            Datum::MacAddr("08:00:2b:01:02:03".parse::<MacAddr>().unwrap()),
            "macaddr",
        ),
        (
            Datum::Range(Box::new(RangeDatum::Int4("[1,2)".parse().unwrap()))),
            "int4range",
        ),
        (
            Datum::Multirange(Box::new(MultirangeDatum::Int4("{[1,2)}".parse().unwrap()))),
            "int4multirange",
        ),
        (Datum::TsVector(TsVector::from_words(&["a"])), "tsvector"),
        (Datum::TsQuery(TsQuery::parse("'a'").unwrap()), "tsquery"),
        (Datum::Money(Money::ZERO), "money"),
        (Datum::Xml(Xml::parse("<a/>").unwrap()), "xml"),
        (Datum::Date(Date::from_ymd(2024, 1, 2).unwrap()), "date"),
        (Datum::Time(Time::MIDNIGHT), "time without time zone"),
        (
            Datum::Timestamp("2000-01-01 00:00:00".parse::<Timestamp>().unwrap()),
            "timestamp without time zone",
        ),
        (
            Datum::Interval(Interval::parse("1 day").unwrap()),
            "interval",
        ),
        (Datum::Jsonb("{}".to_owned()), "jsonb"),
        (Datum::Bytea(vec![1]), "bytea"),
    ];
    for (value, expected) in cases {
        assert_eq!(call(&registry, "pg_typeof", &[value]), text(expected));
    }
}

#[test]
fn overload_resolution_across_money_and_integers() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "+", &[money("$1.50"), Datum::Int4(1)]),
        money("$2.50")
    );
    assert_eq!(
        call(&registry, "+", &[Datum::Int4(1), money("$1.00")]),
        money("$2.00")
    );
    assert_eq!(
        call(&registry, "+", &[Datum::Int4(1), Datum::Int4(2)]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "+", &[numeric("1.5"), numeric("2.25")]).to_string(),
        "3.75"
    );
}

#[test]
fn null_propagation_for_new_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "to_tsvector", &[Datum::Null]), Datum::Null);
    assert_eq!(
        call(&registry, "@@", &[Datum::Null, tsquery("'a'")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "cash_pl", &[Datum::Null, money("$1.00")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "xml_is_well_formed", &[Datum::Null]),
        Datum::Null
    );
}

#[test]
fn money_to_date_cast_is_undefined() {
    let error = cast(&money("$1.00"), OID_DATE).unwrap_err();
    assert!(matches!(error, FuncError::UndefinedCast { .. }));
    assert_eq!(error.sqlstate(), "42846");
}
