//! Integration tests for `bit_xor`, strict/unique JSON aggregates and
//! text-search filters.

use rusty_funcs::{AggregateKind, AggregateState, FuncError, Registry};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_CHAR_ARRAY, OID_INT2, OID_INT4, OID_INT8, OID_JSON, OID_JSONB, OID_TEXT, OID_TEXT_ARRAY,
    OID_TSVECTOR,
};
use rusty_types::tsvector::TsVector;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Builds a JSON datum.
fn json(value: &str) -> Datum {
    Datum::Json(value.to_owned())
}

/// Builds a JSONB datum.
fn jsonb(value: &str) -> Datum {
    Datum::Jsonb(value.to_owned())
}

/// Parses a tsvector datum.
fn tsvector(value: &str) -> Datum {
    Datum::TsVector(TsVector::parse(value).unwrap())
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

/// Runs a one-argument aggregate over values.
fn aggregate_values(kind: AggregateKind, values: &[Datum]) -> Datum {
    let mut state = AggregateState::init(kind);
    for value in values {
        state.accumulate(std::slice::from_ref(value)).unwrap();
    }
    state.finalize().unwrap()
}

/// Runs a two-argument aggregate over rows.
fn aggregate_rows(kind: AggregateKind, rows: &[(&str, Datum)]) -> Datum {
    let mut state = AggregateState::init(kind);
    for (key, value) in rows {
        state.accumulate(&[text(key), value.clone()]).unwrap();
    }
    state.finalize().unwrap()
}

// ---------------------------------------------------------------------------
// bit_xor
// ---------------------------------------------------------------------------

#[test]
fn bit_xor_aggregates_integers() {
    assert_eq!(
        aggregate_values(
            AggregateKind::BitXor,
            &[Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)]
        ),
        Datum::Int4(0)
    );
    assert_eq!(
        aggregate_values(AggregateKind::BitXor, &[Datum::Int4(5), Datum::Int4(3)]),
        Datum::Int4(6)
    );
    assert_eq!(
        aggregate_values(AggregateKind::BitXor, &[Datum::Null, Datum::Int4(7)]),
        Datum::Int4(7)
    );
    assert_eq!(
        AggregateState::init(AggregateKind::BitXor)
            .finalize()
            .unwrap(),
        Datum::Null
    );
}

#[test]
fn bit_xor_keeps_the_input_width() {
    assert_eq!(
        aggregate_values(
            AggregateKind::BitXor,
            &[Datum::Int2(0b1010), Datum::Int2(0b0110)]
        ),
        Datum::Int2(0b1100)
    );
    assert_eq!(
        aggregate_values(
            AggregateKind::BitXor,
            &[Datum::Int8(0x1_0000_0000), Datum::Int8(1)]
        ),
        Datum::Int8(0x1_0000_0001)
    );
}

#[test]
fn bit_xor_is_registered_with_pg_signatures() {
    let registry = Registry::bootstrap();
    for (args, ret) in [
        (&[OID_INT2][..], OID_INT2),
        (&[OID_INT4][..], OID_INT4),
        (&[OID_INT8][..], OID_INT8),
    ] {
        assert_eq!(
            registry.aggregate_kind("bit_xor", args).unwrap(),
            AggregateKind::BitXor
        );
        assert_eq!(registry.lookup("bit_xor", args).unwrap().ret, ret);
    }
}

// ---------------------------------------------------------------------------
// JSON strict and unique aggregates
// ---------------------------------------------------------------------------

#[test]
fn json_agg_strict_skips_nulls() {
    let values = [Datum::Int4(1), Datum::Null, Datum::Int4(2)];
    assert_eq!(
        aggregate_values(AggregateKind::JsonAggStrict, &values),
        json("[1,2]")
    );
    assert_eq!(
        aggregate_values(AggregateKind::JsonbAggStrict, &values),
        jsonb("[1, 2]")
    );
    assert_eq!(
        aggregate_values(AggregateKind::JsonAggStrict, &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        aggregate_values(AggregateKind::JsonbAggStrict, &[Datum::Null]),
        Datum::Null
    );
}

#[test]
fn json_object_agg_strict_skips_null_values() {
    let rows = [("a", Datum::Int4(1)), ("b", Datum::Null), ("c", text("x"))];
    assert_eq!(
        aggregate_rows(AggregateKind::JsonObjectAggStrict, &rows),
        json(r#"{"a":1,"c":"x"}"#)
    );
    assert_eq!(
        aggregate_rows(AggregateKind::JsonbObjectAggStrict, &rows),
        jsonb(r#"{"a": 1, "c": "x"}"#)
    );
    assert_eq!(
        aggregate_rows(AggregateKind::JsonObjectAggStrict, &[("a", Datum::Null)]),
        Datum::Null
    );
}

#[test]
fn json_object_agg_unique_rejects_duplicate_keys() {
    for kind in [
        AggregateKind::JsonObjectAggUnique,
        AggregateKind::JsonbObjectAggUnique,
    ] {
        let mut state = AggregateState::init(kind);
        state.accumulate(&[text("a"), Datum::Int4(1)]).unwrap();
        state.accumulate(&[text("b"), Datum::Int4(2)]).unwrap();
        let error = state.accumulate(&[text("a"), Datum::Int4(3)]).unwrap_err();
        assert_eq!(error.sqlstate(), "22033");
        assert_eq!(error.to_string(), "duplicate JSON object key value: \"a\"");
    }
}

#[test]
fn json_object_agg_unique_accepts_distinct_keys() {
    let rows = [("a", Datum::Int4(1)), ("b", Datum::Int4(2))];
    assert_eq!(
        aggregate_rows(AggregateKind::JsonObjectAggUnique, &rows),
        json(r#"{"a":1,"b":2}"#)
    );
    assert_eq!(
        aggregate_rows(AggregateKind::JsonbObjectAggUnique, &rows),
        jsonb(r#"{"a": 1, "b": 2}"#)
    );
}

#[test]
fn json_object_agg_unique_strict_skips_nulls_and_rejects_duplicates() {
    let rows = [("a", Datum::Int4(1)), ("b", Datum::Null)];
    assert_eq!(
        aggregate_rows(AggregateKind::JsonObjectAggUniqueStrict, &rows),
        json(r#"{"a":1}"#)
    );
    assert_eq!(
        aggregate_rows(AggregateKind::JsonbObjectAggUniqueStrict, &rows),
        jsonb(r#"{"a": 1}"#)
    );

    for kind in [
        AggregateKind::JsonObjectAggUniqueStrict,
        AggregateKind::JsonbObjectAggUniqueStrict,
    ] {
        let mut state = AggregateState::init(kind);
        state.accumulate(&[text("a"), Datum::Int4(1)]).unwrap();
        let error = state.accumulate(&[text("a"), Datum::Int4(2)]).unwrap_err();
        assert_eq!(error.sqlstate(), "22033");
    }
}

#[test]
fn json_strict_and_unique_aggregates_are_registered() {
    let registry = Registry::bootstrap();
    for (name, ret) in [
        ("json_agg_strict", OID_JSON),
        ("jsonb_agg_strict", OID_JSONB),
    ] {
        let def = registry.lookup(name, &[OID_INT4]).unwrap();
        assert_eq!(def.ret, ret);
    }
    for (name, ret, kind) in [
        (
            "json_object_agg_strict",
            OID_JSON,
            AggregateKind::JsonObjectAggStrict,
        ),
        (
            "jsonb_object_agg_strict",
            OID_JSONB,
            AggregateKind::JsonbObjectAggStrict,
        ),
        (
            "json_object_agg_unique",
            OID_JSON,
            AggregateKind::JsonObjectAggUnique,
        ),
        (
            "jsonb_object_agg_unique",
            OID_JSONB,
            AggregateKind::JsonbObjectAggUnique,
        ),
        (
            "json_object_agg_unique_strict",
            OID_JSON,
            AggregateKind::JsonObjectAggUniqueStrict,
        ),
        (
            "jsonb_object_agg_unique_strict",
            OID_JSONB,
            AggregateKind::JsonbObjectAggUniqueStrict,
        ),
    ] {
        assert_eq!(
            registry
                .aggregate_kind(name, &[OID_TEXT, OID_INT4])
                .unwrap(),
            kind
        );
        assert_eq!(
            registry.lookup(name, &[OID_TEXT, OID_INT4]).unwrap().ret,
            ret
        );
    }
}

// ---------------------------------------------------------------------------
// ts_filter / ts_stat
// ---------------------------------------------------------------------------

#[test]
fn ts_filter_keeps_matching_weights() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "ts_filter",
            &[tsvector("'a':1A 'b':2B"), Datum::Array(vec![text("A")])]
        ),
        tsvector("'a':1A")
    );
    assert_eq!(
        call(
            &registry,
            "ts_filter",
            &[
                tsvector("'a':1A 'b':2B"),
                Datum::Array(vec![text("A"), text("B")])
            ]
        ),
        tsvector("'a':1A 'b':2B")
    );
    assert_eq!(
        call(
            &registry,
            "ts_filter",
            &[
                tsvector("'a':1A,2B 'b':3D 'c'"),
                Datum::Array(vec![text("a")])
            ]
        ),
        tsvector("'a':1A")
    );
    assert_eq!(
        call(
            &registry,
            "ts_filter",
            &[tsvector("'a':1A 'b':2B"), Datum::Array(Vec::new())]
        ),
        tsvector("")
    );
    assert_eq!(
        call(
            &registry,
            "ts_filter",
            &[Datum::Null, Datum::Array(Vec::new())]
        ),
        Datum::Null
    );
}

#[test]
fn ts_filter_rejects_invalid_weights() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "ts_filter",
        &[tsvector("'a':1A"), Datum::Array(vec![Datum::Null])],
    );
    assert_eq!(error.sqlstate(), "23502");
    assert_eq!(error.to_string(), "weight array may not contain nulls");

    let error = call_err(
        &registry,
        "ts_filter",
        &[tsvector("'a':1A"), Datum::Array(vec![text("Z")])],
    );
    assert_eq!(error.sqlstate(), "22023");
    assert_eq!(error.to_string(), "unrecognized weight: \"Z\"");
}

#[test]
fn ts_filter_is_registered_for_char_and_text_arrays() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry
            .lookup("ts_filter", &[OID_TSVECTOR, OID_CHAR_ARRAY])
            .unwrap()
            .ret,
        OID_TSVECTOR
    );
    assert_eq!(
        registry
            .lookup("ts_filter", &[OID_TSVECTOR, OID_TEXT_ARRAY])
            .unwrap()
            .ret,
        OID_TSVECTOR
    );
}

#[test]
fn ts_stat_is_registered_as_an_unsupported_stub() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry.lookup("ts_stat", &[OID_TEXT]).unwrap().ret,
        OID_TEXT_ARRAY
    );
    assert_eq!(
        registry
            .lookup("ts_stat", &[OID_TEXT, OID_TEXT])
            .unwrap()
            .ret,
        OID_TEXT_ARRAY
    );
    let error = call_err(&registry, "ts_stat", &[text("select 1")]);
    assert_eq!(error.sqlstate(), "0A000");
}
