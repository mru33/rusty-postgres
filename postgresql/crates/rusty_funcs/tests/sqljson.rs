//! Integration tests for the SQL/JSON constructors, JSONPath queries and
//! jsonb mutation/subscript helpers.

use rusty_funcs::{
    FuncError, JsonRecordKind, RecordField, RecordFieldType, Registry, eval_json_record,
    json_record_rows,
};
use rusty_types::datum::Datum;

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
// Constructors
// ---------------------------------------------------------------------------

#[test]
fn json_array_null_on_null() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_array",
            &[Datum::Int4(1), Datum::Null, text("x")]
        ),
        json(r#"[1,null,"x"]"#)
    );
    assert_eq!(call(&registry, "json_array", &[]), json("[]"));
}

#[test]
fn json_array_absent_on_null() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_array_absent_on_null",
            &[Datum::Int4(1), Datum::Null, text("x")]
        ),
        json(r#"[1,"x"]"#)
    );
}

#[test]
fn jsonb_array_variants() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_array",
            &[Datum::Int4(1), Datum::Null, text("x")]
        ),
        jsonb(r#"[1, null, "x"]"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_array_absent_on_null",
            &[Datum::Int4(1), Datum::Null, text("x")]
        ),
        jsonb(r#"[1, "x"]"#)
    );
}

#[test]
fn json_object_enforces_unique_keys() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_object",
            &[text("a"), Datum::Int4(1), text("b"), Datum::Int4(2)]
        ),
        json(r#"{"a":1,"b":2}"#)
    );
    assert_eq!(call(&registry, "json_object", &[]), json("{}"));
    let error = call_err(
        &registry,
        "json_object",
        &[text("a"), Datum::Int4(1), text("a"), Datum::Int4(2)],
    );
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn json_object_without_unique_keys_keeps_duplicates() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_object_without_unique_keys",
            &[text("a"), Datum::Int4(1), text("a"), Datum::Int4(2)]
        ),
        json(r#"{"a":1,"a":2}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_object_without_unique_keys",
            &[text("a"), Datum::Int4(1), text("a"), Datum::Int4(2)]
        ),
        jsonb(r#"{"a": 2}"#)
    );
}

#[test]
fn json_object_rejects_bad_arguments() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        call_err(&registry, "jsonb_object", &[text("a")]),
        FuncError::InvalidArgument(_)
    ));
    assert!(matches!(
        call_err(&registry, "json_object", &[Datum::Null, Datum::Int4(1)]),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn json_scalar_constructs_scalars() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "json_scalar", &[Datum::Int4(1)]), json("1"));
    assert_eq!(call(&registry, "json_scalar", &[text("x")]), json("\"x\""));
    assert_eq!(call(&registry, "json_scalar", &[Datum::Null]), json("null"));
    assert_eq!(
        call(&registry, "jsonb_scalar", &[Datum::Bool(true)]),
        jsonb("true")
    );
    let error = call_err(
        &registry,
        "json_scalar",
        &[Datum::Array(vec![Datum::Int4(1)])],
    );
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn json_and_jsonb_constructors() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "json", &[Datum::Int4(1)]), json("1"));
    assert_eq!(call(&registry, "json", &[text("x")]), json("\"x\""));
    assert_eq!(
        call(&registry, "json", &[jsonb(r#"{"a": 1}"#)]),
        json(r#"{"a":1}"#)
    );
    assert_eq!(
        call(&registry, "jsonb", &[json(r#"{"b":2,"a":1}"#)]),
        jsonb(r#"{"a": 1, "b": 2}"#)
    );
}

#[test]
fn json_serialize_compacts_text() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "json_serialize", &[json("{ \"a\" : 1 }")]),
        text(r#"{"a":1}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_serialize",
            &[jsonb(r#"{"b": 2, "a": 1}"#)]
        ),
        text(r#"{"a": 1, "b": 2}"#)
    );
}

// ---------------------------------------------------------------------------
// JSONPath queries
// ---------------------------------------------------------------------------

#[test]
fn path_query_first_and_last() {
    let registry = Registry::bootstrap();
    let value = jsonb(r#"{"a": [1, 2, 3]}"#);
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_first",
            &[value.clone(), text("$.a[*]")]
        ),
        jsonb("1")
    );
    assert_eq!(
        call(&registry, "jsonb_path_query_last", &[value, text("$.a[*]")]),
        jsonb("3")
    );
}

#[test]
fn path_query_first_and_last_without_match() {
    let registry = Registry::bootstrap();
    let value = jsonb(r#"{"a": 1}"#);
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_first",
            &[value.clone(), text("$.missing")]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_last",
            &[value, text("$.missing")]
        ),
        Datum::Null
    );
}

#[test]
fn timezone_variants_reuse_evaluation() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_path_exists_tz",
            &[jsonb(r#"{"a": 1}"#), text("$.a")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_match_tz",
            &[jsonb(r#"{"flag": true}"#), text("$.flag")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_tz",
            &[jsonb("[1, 2]"), text("$[*]")]
        ),
        Datum::Array(vec![
            Datum::Jsonb("1".to_owned()),
            Datum::Jsonb("2".to_owned())
        ])
    );
}

// ---------------------------------------------------------------------------
// Mutation and subscript helpers
// ---------------------------------------------------------------------------

#[test]
fn set_lax_treats_null_as_json_null() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_set_lax",
            &[jsonb(r#"{"a": 1}"#), text_array(&["a"]), Datum::Null]
        ),
        jsonb(r#"{"a": null}"#)
    );
}

#[test]
fn set_lax_null_treatments() {
    let registry = Registry::bootstrap();
    let target = jsonb(r#"{"a": 1}"#);
    let path = text_array(&["a"]);
    assert_eq!(
        call(
            &registry,
            "jsonb_set_lax",
            &[
                target.clone(),
                path.clone(),
                Datum::Null,
                Datum::Bool(true),
                text("delete_key")
            ]
        ),
        jsonb("{}")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_set_lax",
            &[
                target.clone(),
                path.clone(),
                Datum::Null,
                Datum::Bool(true),
                text("return_target")
            ]
        ),
        target
    );
    let error = call_err(
        &registry,
        "jsonb_set_lax",
        &[
            target,
            path,
            Datum::Null,
            Datum::Bool(true),
            text("raise_exception"),
        ],
    );
    assert_eq!(error.sqlstate(), "22023");
}

#[test]
fn set_lax_rejects_unknown_treatment() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        call_err(
            &registry,
            "jsonb_set_lax",
            &[
                jsonb("{}"),
                text_array(&["a"]),
                Datum::Null,
                Datum::Bool(true),
                text("nonsense")
            ]
        ),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn set_lax_respects_create_if_missing() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_set_lax",
            &[
                jsonb(r#"{"a": 1}"#),
                text_array(&["b"]),
                jsonb("2"),
                Datum::Bool(false),
                text("use_json_null")
            ]
        ),
        jsonb(r#"{"a": 1}"#)
    );
}

#[test]
fn populate_record_and_to_record_are_registered() {
    let registry = Registry::bootstrap();
    for (name, args) in [
        ("json_populate_record", vec![Datum::Int4(1), json("{}")]),
        ("jsonb_populate_record", vec![Datum::Int4(1), jsonb("{}")]),
        ("json_populate_recordset", vec![Datum::Int4(1), json("[]")]),
        ("jsonb_populate_recordset", vec![Datum::Int4(1), jsonb("[]")]),
        (
            "jsonb_populate_record_valid",
            vec![Datum::Int4(1), jsonb("{}")],
        ),
        ("json_to_record", vec![json("{}")]),
        ("jsonb_to_record", vec![jsonb("{}")]),
        ("json_to_recordset", vec![json("[]")]),
        ("jsonb_to_recordset", vec![jsonb("[]")]),
    ] {
        let oids: Vec<u32> = args.iter().map(Datum::type_oid).collect();
        assert!(registry.lookup(name, &oids).is_ok(), "{name}");
    }

    let error = call_err(
        &registry,
        "jsonb_populate_record",
        &[Datum::Int4(1), jsonb("{}")],
    );
    assert_eq!(error.sqlstate(), "42804");
    assert_eq!(
        error.to_string(),
        "first argument of jsonb_populate_record must be a row type"
    );

    let error = call_err(&registry, "jsonb_to_record", &[jsonb("{}")]);
    assert_eq!(error.sqlstate(), "42601");
    assert_eq!(
        error.to_string(),
        "a column definition list is required for functions returning \"record\""
    );

    let fields = vec![
        RecordField {
            name: "a".to_owned(),
            field_type: RecordFieldType::Scalar {
                type_oid: rusty_types::oid::OID_INT4,
            },
        },
        RecordField {
            name: "b".to_owned(),
            field_type: RecordFieldType::Scalar {
                type_oid: rusty_types::oid::OID_TEXT,
            },
        },
    ];
    let populated = eval_json_record(
        JsonRecordKind::PopulateRecord,
        true,
        &fields,
        Some(&text("(5,base)")),
        &jsonb(r#"{"b":"new","extra":1}"#),
    )
    .expect("populate_record converts fields");
    assert_eq!(populated, text("(5,new)"));

    let recordset = json_record_rows(
        JsonRecordKind::ToRecordSet,
        false,
        &fields,
        None,
        &json(r#"[{"a":1,"b":"x"},{"a":2}]"#),
    )
    .expect("to_recordset converts rows");
    assert_eq!(
        recordset,
        vec![
            vec![Datum::Int4(1), text("x")],
            vec![Datum::Int4(2), Datum::Null],
        ]
    );
}

#[test]
fn subscript_forms_match_arrow_operators() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_subscript",
            &[jsonb(r#"{"a": 1}"#), text("a")]
        ),
        jsonb("1")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_subscript_int",
            &[jsonb("[10, 20]"), Datum::Int4(0)]
        ),
        jsonb("10")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_subscript",
            &[jsonb(r#"{"a": 1}"#), text("z")]
        ),
        Datum::Null
    );
}

#[test]
fn subscript_set_replaces_and_adds() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_subscript_set",
            &[jsonb(r#"{"a": 1}"#), text("b"), jsonb("2")]
        ),
        jsonb(r#"{"a": 1, "b": 2}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_subscript_set",
            &[jsonb(r#"{"a": 1}"#), text("a"), jsonb("9")]
        ),
        jsonb(r#"{"a": 9}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_subscript_set",
            &[jsonb("[1, 2]"), Datum::Int4(0), jsonb("9")]
        ),
        jsonb("[9, 2]")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_subscript_set",
            &[jsonb("[1, 2]"), Datum::Int4(5), jsonb("9")]
        ),
        jsonb("[1, 2]")
    );
}

// ---------------------------------------------------------------------------
// Resolution, NULL propagation and errors
// ---------------------------------------------------------------------------

#[test]
fn json_object_array_forms_still_resolve() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "json_object", &[text_array(&["a", "1"])]),
        json(r#"{"a":"1"}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_object",
            &[text_array(&["a", "b"]), text_array(&["1", "2"])]
        ),
        jsonb(r#"{"a": "1", "b": "2"}"#)
    );
}

#[test]
fn null_propagation_for_sql_json_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_path_query_first",
            &[Datum::Null, text("$")]
        ),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "json_serialize", &[Datum::Null]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "jsonb_subscript", &[Datum::Null, text("a")]),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_set_lax",
            &[Datum::Null, text_array(&["a"]), jsonb("1")]
        ),
        Datum::Null
    );
}
