//! Integration tests for JSON constructors, size helpers and `pg_lsn`/`xid8`.

use rusty_funcs::{FuncError, Registry, cast};
use rusty_types::catalog::{PgLsn, Xid8};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{OID_PG_LSN, OID_TEXT, OID_XID8};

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

/// Builds an integer numeric datum.
fn numeric(value: i64) -> Datum {
    Datum::Numeric(Numeric::from_i64(value))
}

/// Builds a text array.
fn text_array(values: &[&str]) -> Datum {
    Datum::Array(values.iter().map(|value| text(value)).collect())
}

/// Parses a `pg_lsn` datum.
fn lsn(value: &str) -> Datum {
    Datum::PgLsn(PgLsn::parse(value).unwrap())
}

/// Builds an `xid8` datum.
fn xid8(value: u64) -> Datum {
    Datum::Xid8(Xid8(value))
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
// JSON constructors
// ---------------------------------------------------------------------------

#[test]
fn json_build_array_from_values() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_build_array",
            &[Datum::Int4(1), text("two"), Datum::Null]
        ),
        json(r#"[1,"two",null]"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_build_array",
            &[Datum::Int4(1), text("two"), Datum::Null]
        ),
        jsonb(r#"[1, "two", null]"#)
    );
    assert_eq!(
        call(&registry, "json_build_array", &[Datum::Null]),
        json("[null]")
    );
}

#[test]
fn json_object_from_one_array() {
    let registry = Registry::bootstrap();
    let pairs = text_array(&["a", "1", "b", "2"]);
    assert_eq!(
        call(&registry, "json_object", std::slice::from_ref(&pairs)),
        json(r#"{"a":"1","b":"2"}"#)
    );
    assert_eq!(
        call(&registry, "jsonb_object", &[pairs]),
        jsonb(r#"{"a": "1", "b": "2"}"#)
    );
    assert!(matches!(
        call_err(&registry, "json_object", &[text_array(&["a", "1", "b"])]),
        FuncError::InvalidArgument(_)
    ));
    assert!(matches!(
        call_err(
            &registry,
            "json_object",
            std::slice::from_ref(&Datum::Array(vec![Datum::Null, text("1")]))
        ),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn json_object_from_key_and_value_arrays() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_object",
            &[text_array(&["a", "b"]), text_array(&["1", "2"])]
        ),
        json(r#"{"a":"1","b":"2"}"#)
    );
    assert!(matches!(
        call_err(
            &registry,
            "jsonb_object",
            &[text_array(&["a"]), text_array(&["1", "2"])]
        ),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn row_to_json_from_array_and_scalar() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "row_to_json",
            &[Datum::Array(vec![Datum::Int4(1), text("x")])]
        ),
        json(r#"[1,"x"]"#)
    );
    assert_eq!(call(&registry, "row_to_json", &[text("x")]), json("\"x\""));
}

#[test]
fn to_json_converts_every_family() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "to_json", &[Datum::Int4(1)]), json("1"));
    assert_eq!(call(&registry, "to_json", &[text("x")]), json("\"x\""));
    assert_eq!(call(&registry, "to_json", &[Datum::Null]), json("null"));
    assert_eq!(
        call(
            &registry,
            "to_json",
            &[Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)])]
        ),
        json("[1,2]")
    );
    assert_eq!(
        call(&registry, "to_json", &[Datum::Bool(true)]),
        json("true")
    );
}

#[test]
fn json_typeof_and_array_length() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "json_typeof", &[json("1")]), text("number"));
    assert_eq!(
        call(&registry, "json_typeof", &[json("null")]),
        text("null")
    );
    assert_eq!(
        call(&registry, "json_typeof", &[json(r#"{"a":1}"#)]),
        text("object")
    );
    assert_eq!(
        call(&registry, "json_typeof", &[json("[1]")]),
        text("array")
    );
    assert_eq!(
        call(&registry, "json_array_length", &[json("[1,2,3]")]),
        Datum::Int4(3)
    );
    assert!(matches!(
        call_err(&registry, "json_array_length", &[json(r#"{"a":1}"#)]),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn json_object_keys_preserves_input_order() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "json_object_keys", &[json(r#"{"b":1,"a":2}"#)]),
        text_array(&["b", "a"])
    );
}

#[test]
fn json_extract_path_variants() {
    let registry = Registry::bootstrap();
    let value = json(r#"{"a":{"b":[10,20]}}"#);
    let path = [text("a"), text("b"), text("1")];
    let mut args = vec![value.clone()];
    args.extend_from_slice(&path);
    assert_eq!(call(&registry, "json_extract_path", &args), json("20"));
    assert_eq!(call(&registry, "json_extract_path_text", &args), text("20"));

    let binary = jsonb(r#"{"a": {"b": [10, 20]}}"#);
    let mut binary_args = vec![binary];
    binary_args.extend_from_slice(&path);
    assert_eq!(
        call(&registry, "jsonb_extract_path", &binary_args),
        jsonb("20")
    );
    assert_eq!(
        call(&registry, "jsonb_extract_path_text", &binary_args),
        text("20")
    );

    assert_eq!(
        call(&registry, "json_extract_path", &[value, text("missing")]),
        Datum::Null
    );
}

#[test]
fn jsonb_set_replaces_and_creates() {
    let registry = Registry::bootstrap();
    let target = jsonb(r#"{"a": {"b": 1}}"#);
    assert_eq!(
        call(
            &registry,
            "jsonb_set",
            &[target.clone(), text_array(&["a", "b"]), jsonb("2")]
        ),
        jsonb(r#"{"a": {"b": 2}}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_set",
            &[target.clone(), text_array(&["a", "c"]), jsonb("3")]
        ),
        jsonb(r#"{"a": {"b": 1, "c": 3}}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_set",
            &[
                target.clone(),
                text_array(&["a", "c"]),
                jsonb("3"),
                Datum::Bool(false)
            ]
        ),
        target
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_set",
            &[jsonb("[1, 2, 3]"), text("{-1}"), jsonb("9")]
        ),
        jsonb("[1, 2, 9]")
    );
}

#[test]
fn jsonb_insert_positions_values() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_insert",
            &[jsonb("[1, 3]"), text_array(&["1"]), jsonb("2")]
        ),
        jsonb("[1, 2, 3]")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_insert",
            &[
                jsonb("[1, 3]"),
                text_array(&["1"]),
                jsonb("2"),
                Datum::Bool(true)
            ]
        ),
        jsonb("[1, 3, 2]")
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_insert",
            &[jsonb(r#"{"a": 1}"#), text_array(&["b"]), jsonb("2")]
        ),
        jsonb(r#"{"a": 1, "b": 2}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_insert",
            &[jsonb(r#"{"a": 1}"#), text_array(&["a"]), jsonb("2")]
        ),
        jsonb(r#"{"a": 1}"#)
    );
}

#[test]
fn jsonb_delete_path_and_concat_aliases() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_delete_path",
            &[jsonb(r#"{"a": {"b": 1, "c": 2}}"#), text_array(&["a", "b"])]
        ),
        jsonb(r#"{"a": {"c": 2}}"#)
    );
    assert_eq!(
        call(
            &registry,
            "jsonb_concat",
            &[jsonb(r#"{"a": 1}"#), jsonb(r#"{"b": 2}"#)]
        ),
        jsonb(r#"{"a": 1, "b": 2}"#)
    );
    assert_eq!(
        call(&registry, "jsonb_concat", &[jsonb("[1]"), jsonb("[2]")]),
        jsonb("[1, 2]")
    );
}

#[test]
fn json_strip_nulls_is_recursive() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_strip_nulls",
            &[json(r#"{"a":null,"b":{"c":null,"d":1},"e":[null]}"#)]
        ),
        json(r#"{"b":{"d":1},"e":[null]}"#)
    );
}

#[test]
fn json_invalid_input_is_reported() {
    let registry = Registry::bootstrap();
    let err = call_err(&registry, "json_typeof", &[json("not json")]);
    assert_eq!(err.sqlstate(), "22P02");
    assert!(matches!(err, FuncError::InvalidTextRepresentation(_)));
}

// ---------------------------------------------------------------------------
// Size helpers
// ---------------------------------------------------------------------------

#[test]
fn pg_size_pretty_formats_units() {
    let registry = Registry::bootstrap();
    for (bytes, expected) in [
        (1024_i64, "1024 bytes"),
        (10_240, "10 kB"),
        (100_000, "98 kB"),
        (10_485_760, "10 MB"),
        (1_073_741_824, "1024 MB"),
        (-10_240, "-10 kB"),
    ] {
        assert_eq!(
            call(&registry, "pg_size_pretty", &[Datum::Int8(bytes)]),
            text(expected),
            "{bytes}"
        );
    }
    assert_eq!(
        call(&registry, "pg_size_pretty", &[numeric(100_000)]),
        text("98 kB")
    );
}

#[test]
fn pg_size_bytes_parses_units() {
    let registry = Registry::bootstrap();
    for (input, expected) in [
        ("10 MB", 10_485_760_i64),
        ("1 kB", 1024),
        ("100", 100),
        ("1.5 kB", 1536),
        ("1 GB", 1_073_741_824),
        ("10 bytes", 10),
    ] {
        assert_eq!(
            call(&registry, "pg_size_bytes", &[text(input)]),
            Datum::Int8(expected),
            "{input}"
        );
    }
    assert!(matches!(
        call_err(&registry, "pg_size_bytes", &[text("10 XB")]),
        FuncError::InvalidArgument(_)
    ));
    assert!(matches!(
        call_err(&registry, "pg_size_bytes", &[text("abc")]),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn pg_column_size_estimates_widths() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_column_size", &[Datum::Int4(1)]),
        Datum::Int4(4)
    );
    assert_eq!(
        call(&registry, "pg_column_size", &[Datum::Int8(1)]),
        Datum::Int4(8)
    );
    assert_eq!(
        call(&registry, "pg_column_size", &[text("abc")]),
        Datum::Int4(7)
    );
    assert_eq!(
        call(&registry, "pg_column_size", &[Datum::Bytea(vec![1, 2])]),
        Datum::Int4(6)
    );
    assert_eq!(
        call(
            &registry,
            "pg_column_size",
            &[Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)])]
        ),
        Datum::Int4(20)
    );
    assert_eq!(
        call(&registry, "pg_column_size", &[Datum::Bool(true)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "pg_column_size", &[Datum::Null]),
        Datum::Null
    );
}

#[test]
fn storage_size_functions_return_null() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_relation_size", &[Datum::Oid(1)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "pg_tablespace_size", &[text("pg_default")]),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// pg_lsn and xid8
// ---------------------------------------------------------------------------

#[test]
fn pg_lsn_text_cast_and_display() {
    assert_eq!(lsn("1/2A").to_string(), "1/2A");
    assert_eq!(cast(&text("1/2A"), OID_PG_LSN).unwrap(), lsn("1/2A"));
    assert_eq!(cast(&lsn("1/2A"), OID_TEXT).unwrap(), text("1/2A"));
}

#[test]
fn pg_lsn_arithmetic() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "+", &[lsn("1/2A"), numeric(10)]),
        lsn("1/34")
    );
    assert_eq!(
        call(&registry, "+", &[numeric(10), lsn("1/2A")]),
        lsn("1/34")
    );
    assert_eq!(
        call(&registry, "-", &[lsn("1/34"), numeric(10)]),
        lsn("1/2A")
    );
    assert_eq!(
        call(&registry, "-", &[lsn("1/34"), lsn("1/2A")]).to_string(),
        "10"
    );
}

#[test]
fn pg_lsn_comparisons_and_underflow() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "<", &[lsn("1/2A"), lsn("1/2B")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "=", &[lsn("1/2A"), lsn("1/2A")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, ">=", &[lsn("1/2A"), lsn("1/2B")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call_err(&registry, "-", &[lsn("0/1"), numeric(5)]),
        FuncError::Overflow
    );
    assert_eq!(
        call(&registry, "+", &[lsn("1/2A"), Datum::Null]),
        Datum::Null
    );
}

#[test]
fn xid8_comparisons_and_cast() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "=", &[xid8(5), xid8(5)]), Datum::Bool(true));
    assert_eq!(call(&registry, "<", &[xid8(5), xid8(6)]), Datum::Bool(true));
    assert_eq!(
        call(&registry, ">=", &[xid8(5), xid8(6)]),
        Datum::Bool(false)
    );
    assert_eq!(cast(&text("42"), OID_XID8).unwrap(), xid8(42));
    assert_eq!(cast(&xid8(42), OID_TEXT).unwrap(), text("42"));
}

#[test]
fn pg_current_xact_id_is_server_owned() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "pg_current_xact_id", &[]), Datum::Null);
}
