//! Integration tests for enum/domain hooks, text-search extras, aggregate
//! completeness and size helpers.

use rusty_funcs::{
    AggregateKind, AggregateState, FuncError, Registry, cast_to_domain, set_domain_type_resolver,
    set_enum_type_resolver,
};
use rusty_types::catalog::{DomainType, EnumType};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_FLOAT8_ARRAY, OID_INT4};
use rusty_types::range::{Int4Multirange, RangeDatum};
use rusty_types::tsquery::TsQuery;
use rusty_types::tsvector::TsVector;
use rusty_types::xml::Xml;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Parses a tsvector datum.
fn tsvector(value: &str) -> Datum {
    Datum::TsVector(TsVector::parse(value).unwrap())
}

/// Parses a tsquery datum.
fn tsquery(value: &str) -> Datum {
    Datum::TsQuery(TsQuery::parse(value).unwrap())
}

/// Builds an int4range datum.
fn int4_range(value: &str) -> Datum {
    Datum::Range(Box::new(RangeDatum::Int4(value.parse().unwrap())))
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
// Enum and domain hooks
// ---------------------------------------------------------------------------

/// Resolves enum labels for the test hook.
fn resolve_enum(value: &Datum) -> Option<EnumType> {
    match value {
        Datum::Text(label) if ["low", "mid", "high"].contains(&label.as_str()) => Some(
            EnumType::new(
                9000,
                vec!["low".to_owned(), "mid".to_owned(), "high".to_owned()],
            )
            .unwrap(),
        ),
        _ => None,
    }
}

/// Resolves a NOT NULL int4 domain for the test hook.
fn resolve_domain(value: &Datum) -> Option<DomainType> {
    match value {
        Datum::Int4(_) | Datum::Null => Some(DomainType::new(OID_INT4).with_not_null(true)),
        _ => None,
    }
}

#[test]
fn enum_and_domain_hooks() {
    let registry = Registry::bootstrap();

    let error = call_err(&registry, "enum_first", &[text("x")]);
    assert_eq!(error.sqlstate(), "42704");
    assert!(matches!(error, FuncError::UndefinedType(_)));

    set_enum_type_resolver(Some(resolve_enum));
    assert_eq!(call(&registry, "enum_first", &[text("mid")]), text("low"));
    assert_eq!(call(&registry, "enum_last", &[text("mid")]), text("high"));
    assert_eq!(
        call(&registry, "enum_range", &[text("mid")]),
        Datum::Array(vec![text("low"), text("mid"), text("high")])
    );
    assert_eq!(
        call(&registry, "enum_range", &[text("mid"), text("high")]),
        Datum::Array(vec![text("mid"), text("high")])
    );
    assert_eq!(
        call(&registry, "enum_range", &[text("high"), text("low")]),
        Datum::Array(Vec::new())
    );

    assert_eq!(
        call(&registry, "domain_checks", &[Datum::Int4(1)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "domain_checks", &[Datum::Null]),
        Datum::Null
    );

    set_domain_type_resolver(Some(resolve_domain));
    assert_eq!(
        call(&registry, "domain_checks", &[Datum::Int4(1)]),
        Datum::Int4(1)
    );
    assert!(matches!(
        call_err(&registry, "domain_checks", &[Datum::Null]),
        FuncError::InvalidArgument(_)
    ));

    set_enum_type_resolver(None);
    set_domain_type_resolver(None);
}

#[test]
fn cast_to_domain_enforces_not_null() {
    let domain = DomainType::new(OID_INT4).with_not_null(true);
    assert_eq!(
        cast_to_domain(&Datum::Int4(1), &domain).unwrap(),
        Datum::Int4(1)
    );
    assert!(cast_to_domain(&Datum::Null, &domain).is_err());
    let nullable = DomainType::new(OID_INT4);
    assert_eq!(
        cast_to_domain(&Datum::Null, &nullable).unwrap(),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// Text-search extras
// ---------------------------------------------------------------------------

#[test]
fn tsquery_phrase_builds_phrases() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "tsquery_phrase",
            &[tsquery("'a'"), tsquery("'b'")]
        )
        .to_string(),
        "'a' <-> 'b'"
    );
    assert_eq!(
        call(
            &registry,
            "tsquery_phrase",
            &[tsquery("'a'"), tsquery("'b'"), Datum::Int4(3)]
        )
        .to_string(),
        "'a' <3> 'b'"
    );
}

#[test]
fn tsquery_phrase_rejects_non_positive_distance() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "tsquery_phrase",
        &[tsquery("'a'"), tsquery("'b'"), Datum::Int4(0)],
    );
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn tsvector_and_array_convert_both_ways() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "tsvector_to_array", &[tsvector("'a':1 'b':2")]),
        Datum::Array(vec![text("a"), text("b")])
    );
    assert_eq!(
        call(&registry, "tsvector_to_array", &[tsvector("")]),
        Datum::Array(Vec::new())
    );
    assert_eq!(
        call(
            &registry,
            "array_to_tsvector",
            &[Datum::Array(vec![text("a"), text("b")])]
        ),
        tsvector("'a' 'b'")
    );
}

#[test]
fn array_to_tsvector_rejects_nulls() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "array_to_tsvector",
        &[Datum::Array(vec![text("a"), Datum::Null])],
    );
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn setweight_applies_to_tsquery_lexemes() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "setweight", &[tsquery("'a' & 'b'"), text("A")]).to_string(),
        "'a':A & 'b':A"
    );
    assert!(matches!(
        call_err(&registry, "setweight", &[tsquery("'a'"), text("Z")]),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn ts_delete_removes_lexemes() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "ts_delete",
            &[tsvector("'a':1 'b':2"), text("a")]
        ),
        tsvector("'b':2")
    );
    assert_eq!(
        call(&registry, "ts_delete", &[tsvector("'a':1"), text("z")]),
        tsvector("'a':1")
    );
}

#[test]
fn ts_rank_cd_is_a_stub() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "ts_rank_cd",
        &[tsvector("'a':1"), tsquery("'a'")],
    );
    assert_eq!(error.sqlstate(), "0A000");
}

#[test]
fn text_search_extras_propagate_null() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "tsquery_phrase", &[Datum::Null, tsquery("'b'")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "ts_delete", &[tsvector("'a':1"), Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "array_to_tsvector", &[Datum::Null]),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// Aggregate completeness
// ---------------------------------------------------------------------------

#[test]
fn xmlagg_concatenates_and_validates() {
    let xml = Xml::parse("<a>x</a>").unwrap();
    let mut state = AggregateState::init(AggregateKind::XmlAgg);
    state.accumulate(&[Datum::Xml(xml.clone())]).unwrap();
    state.accumulate(&[Datum::Null]).unwrap();
    assert_eq!(state.finalize().unwrap(), Datum::Xml(xml));

    let mut conflict = AggregateState::init(AggregateKind::XmlAgg);
    conflict
        .accumulate(&[Datum::Xml(Xml::parse("<a/>").unwrap())])
        .unwrap();
    conflict
        .accumulate(&[Datum::Xml(Xml::parse("<b/>").unwrap())])
        .unwrap();
    assert!(matches!(
        conflict.finalize(),
        Err(FuncError::InvalidArgument(_))
    ));
}

#[test]
fn json_objectagg_builds_an_object() {
    let mut state = AggregateState::init(AggregateKind::JsonObjectAgg);
    state.accumulate(&[text("a"), Datum::Int4(1)]).unwrap();
    assert_eq!(
        state.finalize().unwrap(),
        Datum::Json(r#"{"a":1}"#.to_owned())
    );
    let empty = AggregateState::init(AggregateKind::JsonObjectAgg);
    assert_eq!(empty.finalize().unwrap(), Datum::Null);
}

#[test]
fn any_value_takes_the_first_non_null() {
    let mut state = AggregateState::init(AggregateKind::AnyValue);
    state.accumulate(&[Datum::Null]).unwrap();
    state.accumulate(&[Datum::Int4(2)]).unwrap();
    state.accumulate(&[Datum::Int4(3)]).unwrap();
    assert_eq!(state.finalize().unwrap(), Datum::Int4(2));

    let empty = AggregateState::init(AggregateKind::AnyValue);
    assert_eq!(empty.finalize().unwrap(), Datum::Null);
}

#[test]
fn multirange_agg_collects_ranges() {
    let mut state = AggregateState::init(AggregateKind::RangeAgg);
    state.accumulate(&[int4_range("[1,3)")]).unwrap();
    state.accumulate(&[int4_range("[3,5)")]).unwrap();
    let expected = Datum::Multirange(Box::new(rusty_types::range::MultirangeDatum::Int4(
        "{[1,5)}".parse::<Int4Multirange>().unwrap(),
    )));
    assert_eq!(state.finalize().unwrap(), expected);
}

#[test]
fn percentile_disc_with_array_fraction() {
    let fractions = Datum::Array(vec![Datum::Float8(0.25), Datum::Float8(0.5)]);
    let mut state = AggregateState::init(AggregateKind::PercentileDiscArray);
    for value in 1..=4 {
        state
            .accumulate(&[Datum::Int4(value), fractions.clone()])
            .unwrap();
    }
    assert_eq!(
        state.finalize().unwrap(),
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)])
    );
}

#[test]
fn percentile_disc_array_rejects_bad_fractions() {
    let mut state = AggregateState::init(AggregateKind::PercentileDiscArray);
    let error = state
        .accumulate(&[Datum::Int4(1), Datum::Array(vec![Datum::Float8(1.5)])])
        .unwrap_err();
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn percentile_disc_array_resolves_in_registry() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry
            .aggregate_kind("percentile_disc", &[OID_INT4, OID_FLOAT8_ARRAY])
            .unwrap(),
        AggregateKind::PercentileDiscArray
    );
    assert_eq!(
        registry.aggregate_kind("any_value", &[OID_INT4]).unwrap(),
        AggregateKind::AnyValue
    );
}

// ---------------------------------------------------------------------------
// Size helpers
// ---------------------------------------------------------------------------

#[test]
fn pg_size_pretty_handles_large_values() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "pg_size_pretty",
            &[Datum::Numeric("100000000000000000000".parse().unwrap())]
        ),
        text("88818 PB")
    );
    assert_eq!(
        call(&registry, "pg_size_pretty", &[Datum::Int8(i64::MAX)]),
        text("8192 PB")
    );
    assert_eq!(
        call(&registry, "pg_size_pretty", &[Datum::Int8(0)]),
        text("0 bytes")
    );
}

#[test]
fn xmlagg_empty_is_null() {
    let empty = AggregateState::init(AggregateKind::XmlAgg);
    assert_eq!(empty.finalize().unwrap(), Datum::Null);
}

#[test]
fn multirange_agg_accepts_multirange_input() {
    let mut state = AggregateState::init(AggregateKind::RangeAgg);
    state
        .accumulate(&[Datum::Multirange(Box::new(
            rusty_types::range::MultirangeDatum::Int4("{[1,3)}".parse::<Int4Multirange>().unwrap()),
        ))])
        .unwrap();
    state.accumulate(&[int4_range("[3,5)")]).unwrap();
    let expected = Datum::Multirange(Box::new(rusty_types::range::MultirangeDatum::Int4(
        "{[1,5)}".parse::<Int4Multirange>().unwrap(),
    )));
    assert_eq!(state.finalize().unwrap(), expected);
}

#[test]
fn pg_size_pretty_numeric_overflow_reports_error() {
    let registry = Registry::bootstrap();
    let huge = format!("1{}", "0".repeat(40));
    let error = call_err(
        &registry,
        "pg_size_pretty",
        &[Datum::Numeric(huge.parse().unwrap())],
    );
    assert_eq!(error.sqlstate(), "22003");
}

#[test]
fn percentile_disc_array_with_no_fractions_is_empty() {
    let mut state = AggregateState::init(AggregateKind::PercentileDiscArray);
    state
        .accumulate(&[Datum::Int4(1), Datum::Array(Vec::new())])
        .unwrap();
    assert_eq!(state.finalize().unwrap(), Datum::Array(Vec::new()));
}

#[test]
fn pg_size_bytes_supports_tb_and_pb() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_size_bytes", &[text("1 TB")]),
        Datum::Int8(1_099_511_627_776)
    );
    assert_eq!(
        call(&registry, "pg_size_bytes", &[text("2 PB")]),
        Datum::Int8(2_251_799_813_685_248)
    );
    assert_eq!(
        call(&registry, "pg_size_bytes", &[text("0.5 GB")]),
        Datum::Int8(536_870_912)
    );
}
