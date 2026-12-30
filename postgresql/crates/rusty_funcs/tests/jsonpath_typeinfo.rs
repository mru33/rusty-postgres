//! Integration tests for JSONPath, type-info, series, array and random
//! functions.

use rusty_funcs::{AggregateKind, AggregateState, FuncError, Registry};
use rusty_types::datum::Datum;
use rusty_types::tsquery::TsQuery;
use rusty_types::tsvector::TsVector;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Builds a JSONB datum from its text form.
fn jsonb(value: &str) -> Datum {
    Datum::Jsonb(value.to_owned())
}

/// Builds an int4 array.
fn int_array(values: &[i32]) -> Datum {
    Datum::Array(values.iter().map(|value| Datum::Int4(*value)).collect())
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
// JSONPath
// ---------------------------------------------------------------------------

#[test]
fn jsonpath_exists_operator_and_function() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "@?",
            &[jsonb(r#"{"items": [1, 2]}"#), text("$.items[*]")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "@?",
            &[jsonb(r#"{"items": []}"#), text("$.items[*]")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_exists",
            &[jsonb("3"), text("$ ? (@ > 1)")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_exists",
            &[jsonb("1"), text("$ ? (@ > 1)")]
        ),
        Datum::Bool(false)
    );
}

#[test]
fn jsonpath_match_operator_and_function() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "@@",
            &[jsonb(r#"{"flag": true}"#), text("$.flag")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "@@",
            &[jsonb(r#"{"flag": false}"#), text("$.flag")]
        ),
        Datum::Bool(false)
    );
    // A non-boolean first result yields NULL, like jsonb_path_match.
    assert_eq!(
        call(&registry, "jsonb_path_match", &[jsonb("3"), text("$")]),
        Datum::Null
    );
}

#[test]
fn jsonpath_query_returns_results() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query",
            &[jsonb(r#"{"a": [1, 2]}"#), text("$.a[*]")]
        ),
        Datum::Array(vec![
            Datum::Jsonb("1".to_owned()),
            Datum::Jsonb("2".to_owned())
        ])
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_array",
            &[jsonb(r#"{"a": [1, 2]}"#), text("$.a[*]")]
        ),
        jsonb("[1,2]")
    );
}

#[test]
fn jsonpath_invalid_and_strict_paths_are_reported() {
    let registry = Registry::bootstrap();
    let err = call_err(&registry, "@?", &[jsonb("{}"), text("[")]);
    assert!(matches!(err, FuncError::InvalidTextRepresentation(_)));
    assert_eq!(err.sqlstate(), "22P02");
    assert!(matches!(
        call_err(
            &registry,
            "@?",
            &[jsonb(r#"{"a": 1}"#), text("strict $.missing")]
        ),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn jsonpath_overloads_coexist_with_text_search() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "@@", &[jsonb("true"), text("$")]),
        Datum::Bool(true)
    );
    let vector = Datum::TsVector(TsVector::parse("'cat':1").unwrap());
    let query = Datum::TsQuery(TsQuery::parse("'cat'").unwrap());
    assert_eq!(call(&registry, "@@", &[vector, query]), Datum::Bool(true));
}

// ---------------------------------------------------------------------------
// Type information
// ---------------------------------------------------------------------------

#[test]
fn pg_input_is_valid_accepts_and_rejects_values() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "pg_input_is_valid",
            &[text("42"), text("integer")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_input_is_valid",
            &[text("abc"), text("integer")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_input_is_valid",
            &[text("2024-02-30"), text("date")]
        ),
        Datum::Bool(false)
    );
    // Types outside TypeIo fall back to the cast graph.
    assert_eq!(
        call(
            &registry,
            "pg_input_is_valid",
            &[text("$1.50"), text("money")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_input_is_valid",
            &[text("not xml"), text("xml")]
        ),
        Datum::Bool(false)
    );
}

#[test]
fn pg_input_error_info_reports_sqlstate_and_message() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "pg_input_error_info",
            &[text("42"), text("integer")]
        ),
        Datum::Null
    );
    match call(
        &registry,
        "pg_input_error_info",
        &[text("abc"), text("integer")],
    ) {
        Datum::Array(fields) => {
            assert_eq!(fields.len(), 3);
            assert!(matches!(&fields[0], Datum::Text(message) if message.contains("abc")));
            assert_eq!(fields[1], text("22P02"));
            assert_eq!(fields[2], Datum::Null);
        }
        other => panic!("expected text[] error info, got {other:?}"),
    }
}

#[test]
fn pg_input_functions_reject_unknown_type_names() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        call_err(
            &registry,
            "pg_input_is_valid",
            &[text("1"), text("nosuchtype")]
        ),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn format_type_names_each_family() {
    let registry = Registry::bootstrap();
    let format = |oid: u32, typmod: i32| {
        call(
            &registry,
            "format_type",
            &[Datum::Oid(oid), Datum::Int4(typmod)],
        )
    };
    assert_eq!(format(23, -1), text("integer"));
    assert_eq!(format(25, -1), text("text"));
    assert_eq!(format(1114, -1), text("timestamp without time zone"));
    assert_eq!(format(1700, 655_366), text("numeric(10,2)"));
    assert_eq!(format(1043, 14), text("character varying(10)"));
    assert_eq!(format(2950, -1), text("uuid"));
    assert_eq!(format(3802, -1), text("jsonb"));
    assert_eq!(format(3904, -1), text("int4range"));
    assert_eq!(format(790, -1), text("money"));
    assert_eq!(format(142, -1), text("xml"));
    assert_eq!(format(3614, -1), text("tsvector"));
    assert!(matches!(
        call_err(
            &registry,
            "format_type",
            &[Datum::Oid(99_999), Datum::Int4(-1)]
        ),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn to_regtype_resolves_names_and_aliases() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_regtype", &[text("integer")]),
        Datum::Oid(23)
    );
    assert_eq!(
        call(&registry, "to_regtype", &[text("INT4")]),
        Datum::Oid(23)
    );
    assert_eq!(
        call(&registry, "to_regtype", &[text("pg_catalog.text")]),
        Datum::Oid(25)
    );
    assert_eq!(
        call(&registry, "to_regtype", &[text("timestamp with time zone")]),
        Datum::Oid(1184)
    );
    assert_eq!(
        call(&registry, "to_regtype", &[text("numeric(10,2)")]),
        Datum::Oid(1700)
    );
    assert_eq!(
        call(&registry, "to_regtype", &[text("integer[]")]),
        Datum::Oid(1007)
    );
    assert_eq!(
        call(&registry, "to_regtype", &[text("nosuchtype")]),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// Series and array stubs
// ---------------------------------------------------------------------------

#[test]
fn generate_series_returns_an_array() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "generate_series",
            &[Datum::Int4(1), Datum::Int4(5)]
        ),
        int_array(&[1, 2, 3, 4, 5])
    );
    assert_eq!(
        call(
            &registry,
            "generate_series",
            &[Datum::Int4(1), Datum::Int4(10), Datum::Int4(3)]
        ),
        int_array(&[1, 4, 7, 10])
    );
    assert_eq!(
        call(
            &registry,
            "generate_series",
            &[Datum::Int4(5), Datum::Int4(1), Datum::Int4(-2)]
        ),
        int_array(&[5, 3, 1])
    );
    assert_eq!(
        call(
            &registry,
            "generate_series",
            &[Datum::Int4(5), Datum::Int4(1)]
        ),
        int_array(&[])
    );
    assert!(matches!(
        call_err(
            &registry,
            "generate_series",
            &[Datum::Int4(1), Datum::Int4(5), Datum::Int4(0)]
        ),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn generate_subscripts_returns_an_array() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "generate_subscripts",
            &[int_array(&[10, 20, 30]), Datum::Int4(1)]
        ),
        int_array(&[1, 2, 3])
    );
    assert_eq!(
        call(
            &registry,
            "generate_subscripts",
            &[int_array(&[10, 20, 30]), Datum::Int4(2)]
        ),
        int_array(&[])
    );
    assert_eq!(
        call(
            &registry,
            "generate_subscripts",
            &[int_array(&[10, 20, 30]), Datum::Int4(1), Datum::Bool(true)]
        ),
        int_array(&[3, 2, 1])
    );
}

#[test]
fn unnest_text_array_returns_the_array() {
    let registry = Registry::bootstrap();
    let array = Datum::Array(vec![text("a"), text("b")]);
    assert_eq!(
        call(&registry, "unnest", std::slice::from_ref(&array)),
        array
    );
}

#[test]
fn string_to_table_and_regexp_split_to_table_stubs() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "string_to_table", &[text("a,b,c"), text(",")]),
        Datum::Array(vec![text("a"), text("b"), text("c")])
    );
    assert_eq!(
        call(
            &registry,
            "regexp_split_to_table",
            &[text("a1b22c"), text("[0-9]+")]
        ),
        Datum::Array(vec![text("a"), text("b"), text("c")])
    );
}

#[test]
fn array_agg_preserves_a_pre_sorted_input() {
    let mut state = AggregateState::init(AggregateKind::ArrayAgg);
    for value in [Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)] {
        state.accumulate(&[value]).unwrap();
    }
    assert_eq!(state.finalize().unwrap(), int_array(&[1, 2, 3]));
}

// ---------------------------------------------------------------------------
// Random
// ---------------------------------------------------------------------------

#[test]
fn random_is_deterministic_after_setseed() {
    let registry = Registry::bootstrap();
    call(&registry, "setseed", &[Datum::Float8(0.5)]);
    let first = call(&registry, "random", &[]);
    let second = call(&registry, "random", &[]);
    call(&registry, "setseed", &[Datum::Float8(0.5)]);
    assert_eq!(call(&registry, "random", &[]), first);
    assert_eq!(call(&registry, "random", &[]), second);
    assert_ne!(first, second);
    if let Datum::Float8(value) = first {
        assert!((0.0..1.0).contains(&value));
    } else {
        panic!("random did not return float8");
    }

    call(&registry, "setseed", &[Datum::Float8(0.25)]);
    let normal = call(&registry, "random_normal", &[]);
    call(&registry, "setseed", &[Datum::Float8(0.25)]);
    assert_eq!(call(&registry, "random_normal", &[]), normal);
    if let Datum::Float8(value) = normal {
        assert!(value.is_finite());
    } else {
        panic!("random_normal did not return float8");
    }
}

// ---------------------------------------------------------------------------
// NULL propagation
// ---------------------------------------------------------------------------

#[test]
fn jsonpath_query_empty_results() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query",
            &[jsonb(r#"{"a": 1}"#), text("$.missing")]
        ),
        Datum::Array(Vec::new())
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_array",
            &[jsonb(r#"{"a": 1}"#), text("$.missing")]
        ),
        jsonb("[]")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_exists",
            &[jsonb(r#"{"a": 1}"#), text("$.missing")]
        ),
        Datum::Bool(false)
    );
}

#[test]
fn format_type_typmods() {
    let registry = Registry::bootstrap();
    let format = |oid: u32, typmod: i32| {
        call(
            &registry,
            "format_type",
            &[Datum::Oid(oid), Datum::Int4(typmod)],
        )
    };
    assert_eq!(format(1114, 3), text("timestamp(3) without time zone"));
    assert_eq!(format(1083, 2), text("time(2) without time zone"));
    assert_eq!(format(1042, 8), text("character(4)"));
    assert_eq!(format(25, 0), text("text"));
}

#[test]
fn pg_input_boolean_and_date_values() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "pg_input_is_valid",
            &[text("yes"), text("boolean")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "pg_input_is_valid",
            &[text("nope"), text("boolean")]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "pg_input_is_valid",
            &[text("2024-02-29"), text("date")]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn null_propagation_for_new_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "jsonb_path_exists", &[Datum::Null, text("$")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "jsonb_path_query", &[jsonb("{}"), Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "format_type", &[Datum::Null, Datum::Int4(-1)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "generate_series", &[Datum::Null, Datum::Int4(1)]),
        Datum::Null
    );
    assert_eq!(call(&registry, "setseed", &[Datum::Null]), Datum::Null);
}

#[test]
fn jsonpath_parse_errors_use_invalid_text_representation_sqlstate() {
    let registry = Registry::bootstrap();
    let err = call_err(&registry, "jsonb_path_exists", &[jsonb("1"), text("$.[")]);
    assert!(matches!(err, FuncError::InvalidTextRepresentation(_)));
    assert_eq!(err.sqlstate(), "22P02");

    let err = call_err(&registry, "@?", &[jsonb("{bad"), text("$")]);
    assert!(matches!(err, FuncError::InvalidTextRepresentation(_)));
    assert_eq!(err.sqlstate(), "22P02");
}

#[test]
fn json_query_invalid_context_uses_invalid_text_representation_sqlstate() {
    use rusty_funcs::{eval_json_function, JsonFuncKind};
    let err = eval_json_function(
        JsonFuncKind::Value,
        &Datum::Text("not json".into()),
        &Datum::Text("$".into()),
        25,
    )
    .unwrap_err();
    assert!(matches!(err, FuncError::InvalidTextRepresentation(_)));
    assert_eq!(err.sqlstate(), "22P02");

    let err = eval_json_function(
        JsonFuncKind::Exists,
        &Datum::Jsonb("1".into()),
        &Datum::Text("$.[".into()),
        16,
    )
    .unwrap_err();
    assert!(matches!(err, FuncError::InvalidTextRepresentation(_)));
    assert_eq!(err.sqlstate(), "22P02");
}

#[test]
fn jsonpath_cast_parse_error_uses_invalid_text_representation_sqlstate() {
    use rusty_funcs::cast;
    use rusty_types::oid::OID_JSONPATH;
    let err = cast(&Datum::Text("foo".into()), OID_JSONPATH).unwrap_err();
    assert!(matches!(err, FuncError::InvalidTextRepresentation(_)));
    assert_eq!(err.sqlstate(), "22P02");
}
