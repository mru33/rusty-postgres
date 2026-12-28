//! Integration tests for JSON/JSONB accessors, predicates, mutation, array
//! conversion, set-returning helpers and aggregate aliases.

use rusty_funcs::{AggregateKind, FuncError, Registry};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_FLOAT8, OID_INT4, OID_JSON, OID_JSONB, OID_NUMERIC, OID_TEXT};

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

/// Builds a text array.
fn text_array(values: &[&str]) -> Datum {
    Datum::Array(values.iter().map(|value| text(value)).collect())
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
// JSON field and array accessors
// ---------------------------------------------------------------------------

#[test]
fn json_object_field_accessors() {
    let registry = Registry::bootstrap();
    let value = json(r#"{"a":1,"b":"x","c":null,"n":{"k":2}}"#);
    assert_eq!(
        call(&registry, "json_object_field", &[value.clone(), text("a")]),
        json("1")
    );
    assert_eq!(
        call(&registry, "json_object_field", &[value.clone(), text("b")]),
        json("\"x\"")
    );
    assert_eq!(
        call(&registry, "json_object_field", &[value.clone(), text("c")]),
        json("null")
    );
    assert_eq!(
        call(
            &registry,
            "json_object_field",
            &[value.clone(), text("missing")]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "json_object_field",
            &[json("[1,2]"), text("a")]
        ),
        Datum::Null
    );

    assert_eq!(
        call(
            &registry,
            "json_object_field_text",
            &[value.clone(), text("a")]
        ),
        text("1")
    );
    assert_eq!(
        call(
            &registry,
            "json_object_field_text",
            &[value.clone(), text("b")]
        ),
        text("x")
    );
    assert_eq!(
        call(
            &registry,
            "json_object_field_text",
            &[value.clone(), text("c")]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "json_object_field_text",
            &[value.clone(), text("missing")]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "json_object_field_text",
            &[value, text("n")]
        ),
        text(r#"{"k":2}"#)
    );
}

#[test]
fn json_array_element_accessors() {
    let registry = Registry::bootstrap();
    let value = json(r#"[1,"two",null,{"a":2}]"#);
    assert_eq!(
        call(
            &registry,
            "json_array_element",
            &[value.clone(), Datum::Int4(0)]
        ),
        json("1")
    );
    assert_eq!(
        call(
            &registry,
            "json_array_element",
            &[value.clone(), Datum::Int4(2)]
        ),
        json("null")
    );
    assert_eq!(
        call(
            &registry,
            "json_array_element",
            &[value.clone(), Datum::Int4(-1)]
        ),
        json(r#"{"a":2}"#)
    );
    assert_eq!(
        call(
            &registry,
            "json_array_element",
            &[value.clone(), Datum::Int4(5)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "json_array_element",
            &[json(r#"{"a":1}"#), Datum::Int4(0)]
        ),
        Datum::Null
    );

    assert_eq!(
        call(
            &registry,
            "json_array_element_text",
            &[value.clone(), Datum::Int4(0)]
        ),
        text("1")
    );
    assert_eq!(
        call(
            &registry,
            "json_array_element_text",
            &[value.clone(), Datum::Int4(1)]
        ),
        text("two")
    );
    assert_eq!(
        call(
            &registry,
            "json_array_element_text",
            &[value.clone(), Datum::Int4(2)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "json_array_element_text",
            &[value.clone(), Datum::Int4(5)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "json_array_element_text",
            &[value, Datum::Int4(3)]
        ),
        text(r#"{"a":2}"#)
    );
}

#[test]
fn json_accessors_match_extract_path() {
    let registry = Registry::bootstrap();
    let value = json(r#"{"a":{"b":[10,20]}}"#);
    assert_eq!(
        call(&registry, "json_object_field", &[value.clone(), text("a")]),
        call(
            &registry,
            "json_extract_path",
            &[value.clone(), text("a")]
        )
    );
    assert_eq!(
        call(
            &registry,
            "json_object_field_text",
            &[value.clone(), text("a")]
        ),
        call(
            &registry,
            "json_extract_path_text",
            &[value, text("a")]
        )
    );
}

// ---------------------------------------------------------------------------
// JSONB field and array accessors
// ---------------------------------------------------------------------------

#[test]
fn jsonb_object_field_accessors() {
    let registry = Registry::bootstrap();
    let value = jsonb(r#"{"a": 1, "b": "x", "c": null}"#);
    assert_eq!(
        call(
            &registry,
            "jsonb_object_field",
            &[value.clone(), text("a")]
        ),
        jsonb("1")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_object_field",
            &[value.clone(), text("b")]
        ),
        jsonb(r#""x""#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_object_field",
            &[value.clone(), text("c")]
        ),
        jsonb("null")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_object_field",
            &[value.clone(), text("missing")]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_object_field_text",
            &[value.clone(), text("a")]
        ),
        text("1")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_object_field_text",
            &[value.clone(), text("b")]
        ),
        text("x")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_object_field_text",
            &[value.clone(), text("c")]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_object_field_text",
            &[value, text("missing")]
        ),
        Datum::Null
    );
}

#[test]
fn jsonb_array_element_accessors() {
    let registry = Registry::bootstrap();
    let value = jsonb(r#"[1, "two", null, {"a": 2}]"#);
    assert_eq!(
        call(
            &registry,
            "jsonb_array_element",
            &[value.clone(), Datum::Int4(0)]
        ),
        jsonb("1")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_array_element",
            &[value.clone(), Datum::Int4(2)]
        ),
        jsonb("null")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_array_element",
            &[value.clone(), Datum::Int4(-1)]
        ),
        jsonb(r#"{"a": 2}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_array_element",
            &[value.clone(), Datum::Int4(5)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_array_element_text",
            &[value.clone(), Datum::Int4(0)]
        ),
        text("1")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_array_element_text",
            &[value.clone(), Datum::Int4(1)]
        ),
        text("two")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_array_element_text",
            &[value.clone(), Datum::Int4(2)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_array_element_text",
            &[value.clone(), Datum::Int4(5)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_array_element_text",
            &[value, Datum::Int4(3)]
        ),
        text(r#"{"a": 2}"#)
    );
}

// ---------------------------------------------------------------------------
// JSONB predicates and comparison functions
// ---------------------------------------------------------------------------

#[test]
fn jsonb_containment_and_existence_predicates() {
    let registry = Registry::bootstrap();
    let value = jsonb(r#"{"a": 1, "b": 2}"#);
    assert_eq!(
        call(
            &registry,
            "jsonb_contains",
            &[value.clone(), jsonb(r#"{"b": 2}"#)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_contains",
            &[value.clone(), jsonb(r#"{"b": 3}"#)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_contained",
            &[jsonb(r#"{"b": 2}"#), value.clone()]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_contained",
            &[value.clone(), jsonb(r#"{"b": 2}"#)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "jsonb_exists", &[value.clone(), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "jsonb_exists", &[value.clone(), text("z")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_exists_any",
            &[value.clone(), text_array(&["z", "a"])]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_exists_any",
            &[value.clone(), text_array(&["y", "z"])]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_exists_all",
            &[value.clone(), text_array(&["a", "b"])]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_exists_all",
            &[value, text_array(&["a", "z"])]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_exists",
            &[jsonb(r#"["a", "b"]"#), text("b")]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn jsonb_comparison_functions() {
    let registry = Registry::bootstrap();
    let left = jsonb(r#"{"a": 1}"#);
    let same = jsonb(r#"{"a": 1}"#);
    let larger = jsonb(r#"{"a": 2}"#);

    assert_eq!(
        call(&registry, "jsonb_eq", &[left.clone(), same.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "jsonb_eq", &[left.clone(), larger.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "jsonb_ne", &[left.clone(), larger.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "jsonb_ne", &[left.clone(), same.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "jsonb_lt", &[left.clone(), larger.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "jsonb_lt", &[same.clone(), left.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "jsonb_le", &[left.clone(), same.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "jsonb_le", &[larger.clone(), left.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "jsonb_gt", &[larger.clone(), left.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "jsonb_gt", &[same.clone(), left.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "jsonb_ge", &[same.clone(), left.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "jsonb_ge", &[left.clone(), larger.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "jsonb_cmp", &[left.clone(), same]),
        Datum::Int4(0)
    );
    assert_eq!(
        call(&registry, "jsonb_cmp", &[left.clone(), larger.clone()]),
        Datum::Int4(-1)
    );
    assert_eq!(
        call(&registry, "jsonb_cmp", &[larger, left]),
        Datum::Int4(1)
    );
}

#[test]
fn jsonb_hash_is_deterministic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "jsonb_hash", &[jsonb(r#"{"a": 1, "b": 2}"#)]),
        Datum::Int4(-1_446_750_606)
    );
    assert_eq!(
        call(&registry, "jsonb_hash", &[jsonb(r#"{"b":2,"a":1}"#)]),
        Datum::Int4(-1_446_750_606)
    );
    assert_eq!(
        call(&registry, "jsonb_hash", &[jsonb(r#"{"a": 1}"#)]),
        Datum::Int4(1_798_265_371)
    );
}

// ---------------------------------------------------------------------------
// JSONB mutation
// ---------------------------------------------------------------------------

#[test]
fn jsonb_delete_variants() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_delete",
            &[jsonb(r#"{"a": 1, "b": 2}"#), text("a")]
        ),
        jsonb(r#"{"b": 2}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_delete",
            &[jsonb("[10, 20, 30]"), Datum::Int4(1)]
        ),
        jsonb("[10, 30]")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_delete",
            &[jsonb("[10, 20, 30]"), Datum::Int4(-1)]
        ),
        jsonb("[10, 20]")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_delete",
            &[
                jsonb(r#"{"a": 1, "b": 2, "c": 3}"#),
                text_array(&["a", "b"])
            ]
        ),
        jsonb(r#"{"c": 3}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_delete",
            &[
                jsonb(r#"["a", "b", "c", 1]"#),
                text_array(&["a", "c"])
            ]
        ),
        jsonb(r#"["b", 1]"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_delete",
            &[jsonb(r#"{"a": 1}"#), text("missing")]
        ),
        jsonb(r#"{"a": 1}"#)
    );
}

// ---------------------------------------------------------------------------
// array_to_json
// ---------------------------------------------------------------------------

#[test]
fn array_to_json_converts_arrays() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "array_to_json",
            &[Datum::Array(vec![
                Datum::Int4(1),
                Datum::Int4(2),
                Datum::Int4(3)
            ])]
        ),
        json("[1,2,3]")
    );
    assert_eq!(
        call(
            &registry,
            "array_to_json",
            &[Datum::Array(vec![
                text("a"),
                Datum::Null,
                Datum::Bool(true)
            ])]
        ),
        json(r#"["a",null,true]"#)
    );
    assert_eq!(
        call(
            &registry,
            "array_to_json",
            &[Datum::Array(vec![Datum::Array(vec![
                Datum::Int4(1),
                Datum::Int4(2)
            ])])]
        ),
        json("[[1,2]]")
    );
    assert_eq!(
        call(&registry, "array_to_json", &[Datum::Null]),
        Datum::Null
    );
    assert!(matches!(
        call_err(&registry, "array_to_json", &[Datum::Int4(1)]),
        FuncError::InvalidArgument(_)
    ));
}

// ---------------------------------------------------------------------------
// Set-returning function flattening
// ---------------------------------------------------------------------------

#[test]
fn json_each_flattens_pairs() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "json_each", &[json(r#"{"a":1,"b":"x"}"#)]),
        Datum::Array(vec![
            Datum::Json(r#"["a",1]"#.to_owned()),
            Datum::Json(r#"["b","x"]"#.to_owned()),
        ])
    );
    assert_eq!(
        call(&registry, "json_each", &[json(r#"{"a":null}"#)]),
        Datum::Array(vec![Datum::Json(r#"["a",null]"#.to_owned())])
    );
    let error = call_err(&registry, "json_each", &[json("1")]);
    assert_eq!(error.to_string(), "cannot deconstruct a scalar");
}

#[test]
fn json_each_text_flattens_text_pairs() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_each_text",
            &[json(r#"{"a":1,"b":"two","c":null}"#)]
        ),
        Datum::Array(vec![
            Datum::Json(r#"["a","1"]"#.to_owned()),
            Datum::Json(r#"["b","two"]"#.to_owned()),
            Datum::Json(r#"["c",null]"#.to_owned()),
        ])
    );
    let error = call_err(&registry, "json_each_text", &[json("[1]")]);
    assert_eq!(error.to_string(), "cannot deconstruct a array");
}

#[test]
fn jsonb_each_text_flattens_text_pairs() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_each_text",
            &[jsonb(r#"{"a": 1, "b": "two", "c": null}"#)]
        ),
        Datum::Array(vec![
            Datum::Jsonb(r#"["a", "1"]"#.to_owned()),
            Datum::Jsonb(r#"["b", "two"]"#.to_owned()),
            Datum::Jsonb(r#"["c", null]"#.to_owned()),
        ])
    );
    let error = call_err(&registry, "jsonb_each_text", &[jsonb("1")]);
    assert_eq!(error.to_string(), "cannot deconstruct a scalar");
}

#[test]
fn json_array_elements_flattens_elements() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_array_elements",
            &[json(r#"[1,{"a":2},null]"#)]
        ),
        Datum::Array(vec![
            json("1"),
            json(r#"{"a":2}"#),
            json("null"),
        ])
    );
    let error = call_err(&registry, "json_array_elements", &[json("1")]);
    assert_eq!(error.to_string(), "cannot extract elements from a scalar");
}

#[test]
fn json_array_elements_text_flattens_text() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_array_elements_text",
            &[json(r#"[1,"two",null,{"a":2}]"#)]
        ),
        Datum::Array(vec![
            text("1"),
            text("two"),
            Datum::Null,
            text(r#"{"a":2}"#),
        ])
    );
    let error = call_err(
        &registry,
        "json_array_elements_text",
        &[json(r#"{"a":1}"#)],
    );
    assert_eq!(error.to_string(), "cannot extract elements from a object");
}

#[test]
fn jsonb_array_elements_text_flattens_text() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_array_elements_text",
            &[jsonb(r#"[1, "two", null, {"a": 2}]"#)]
        ),
        Datum::Array(vec![
            text("1"),
            text("two"),
            Datum::Null,
            text(r#"{"a": 2}"#),
        ])
    );
    let error = call_err(&registry, "jsonb_array_elements_text", &[jsonb("1")]);
    assert_eq!(error.to_string(), "cannot extract elements from a scalar");
}

// ---------------------------------------------------------------------------
// Aggregate aliases
// ---------------------------------------------------------------------------

#[test]
fn json_object_agg_aliases_are_registered() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry
            .aggregate_kind("json_object_agg", &[OID_TEXT, OID_INT4])
            .unwrap(),
        AggregateKind::JsonObjectAgg
    );
    assert_eq!(
        registry
            .aggregate_kind("jsonb_object_agg", &[OID_TEXT, OID_INT4])
            .unwrap(),
        AggregateKind::JsonObjectAgg
    );
    assert_eq!(
        registry
            .aggregate_kind("json_objectagg", &[OID_TEXT, OID_INT4])
            .unwrap(),
        AggregateKind::JsonObjectAgg
    );
    assert_eq!(
        registry
            .aggregate_kind("jsonb_objectagg", &[OID_TEXT, OID_INT4])
            .unwrap(),
        AggregateKind::JsonObjectAgg
    );
    assert_eq!(
        registry
            .lookup("json_object_agg", &[OID_TEXT, OID_INT4])
            .unwrap()
            .ret,
        OID_JSON
    );
    assert_eq!(
        registry
            .lookup("jsonb_object_agg", &[OID_TEXT, OID_INT4])
            .unwrap()
            .ret,
        OID_JSONB
    );
}

#[test]
fn stddev_samp_and_var_samp_aliases_are_registered() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry
            .aggregate_kind("stddev_samp", &[OID_NUMERIC])
            .unwrap(),
        AggregateKind::Stddev
    );
    assert_eq!(
        registry
            .aggregate_kind("stddev_samp", &[OID_FLOAT8])
            .unwrap(),
        AggregateKind::Stddev
    );
    assert_eq!(
        registry
            .aggregate_kind("var_samp", &[OID_NUMERIC])
            .unwrap(),
        AggregateKind::Variance
    );
    assert_eq!(
        registry.aggregate_kind("var_samp", &[OID_FLOAT8]).unwrap(),
        AggregateKind::Variance
    );
    assert_eq!(
        registry
            .lookup("stddev_samp", &[OID_NUMERIC])
            .unwrap()
            .ret,
        OID_NUMERIC
    );
    assert_eq!(
        registry.lookup("var_samp", &[OID_FLOAT8]).unwrap().ret,
        OID_FLOAT8
    );
}
