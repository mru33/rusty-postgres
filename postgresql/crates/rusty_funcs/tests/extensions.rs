//! Integration tests for pattern matching, encoding and JSONB functions.

use rusty_funcs::{
    AggregateKind, AggregateState, FuncError, OID_ANY, OID_TEXT_ARRAY, Registry, cast, type_name,
};
use rusty_types::datum::Datum;
use rusty_types::oid::{OID_BOOL, OID_JSONB, OID_TEXT};

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Builds a JSONB datum from its text form.
fn jsonb(value: &str) -> Datum {
    Datum::Jsonb(value.to_owned())
}

/// Builds a JSON datum from its text form.
fn json(value: &str) -> Datum {
    Datum::Json(value.to_owned())
}

/// Builds a text array datum.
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
// LIKE, SIMILAR TO and regular expressions
// ---------------------------------------------------------------------------

#[test]
fn like_matches_wildcards() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "like", &[text("foobar"), text("foo%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "like", &[text("foobar"), text("foo_ar")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "like", &[text("foobar"), text("bar")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "like", &[text("foobar"), text("%oob%")]),
        Datum::Bool(true)
    );
}

#[test]
fn like_is_case_sensitive_and_ilike_is_not() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "like", &[text("Foobar"), text("foo%")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "ilike", &[text("FoObAr"), text("foo%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "ilike", &[text("Éclair"), text("é%")]),
        Datum::Bool(true)
    );
}

#[test]
fn like_escape_makes_wildcards_literal() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "like", &[text("100%"), text("100\\%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "like", &[text("1000"), text("100\\%")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "like_escape",
            &[text("50%"), text("50#%"), text("#")]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn like_rejects_trailing_escape() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "like", &[text("abc"), text("abc\\")]);
    assert_eq!(
        error.to_string(),
        "LIKE pattern must not end with escape character"
    );
    assert_eq!(error.sqlstate(), "22025");
}

#[test]
fn like_escape_reports_invalid_escape_sequence_sqlstate() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "like_escape",
        &[text("abc"), text("abc"), text("xy")],
    );
    assert_eq!(error.to_string(), "invalid escape string");
    assert_eq!(error.sqlstate(), "22025");
}

#[test]
fn similar_to_rejects_trailing_escape_with_sqlstate() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "similar_to", &[text("abc"), text("abc\\")]);
    assert_eq!(
        error.to_string(),
        "SIMILAR TO pattern must not end with escape character"
    );
    assert_eq!(error.sqlstate(), "22025");
}

#[test]
fn invalid_regular_expression_reports_sqlstate_2201b() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "textregexeq", &[text("a"), text("[")]);
    assert!(error.to_string().starts_with("invalid regular expression"));
    assert_eq!(error.sqlstate(), "2201B");
}

#[test]
fn like_empty_escape_disables_escaping() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "like_escape",
            &[text("a\\b"), text("a\\b"), text("")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "like", &[text("a\\b"), text("a\\b")]),
        Datum::Bool(false)
    );
}

#[test]
fn similar_to_anchors_and_supports_regex() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "similar_to", &[text("abc"), text("a(b|c)c")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "similar_to", &[text("abd"), text("a(b|c)c")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "similar_to", &[text("abc"), text("a%")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "similar_to", &[text("abc"), text("a_c")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "similar_to_escape",
            &[text("a%b"), text("a#%b"), text("#")]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn regex_match_operators() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "textregexeq", &[text("abc"), text("b")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "~", &[text("abc"), text("^b")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "texticregexeq", &[text("ABC"), text("abc")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "~*", &[text("ABC"), text("abc")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "textregexne", &[text("abc"), text("z")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "!~", &[text("abc"), text("b")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "!~*", &[text("ABC"), text("abc")]),
        Datum::Bool(false)
    );
}

#[test]
fn regex_invalid_pattern_is_reported() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "textregexeq", &[text("abc"), text("[")]);
    assert!(matches!(error, FuncError::InvalidRegularExpression(_)));
    assert!(error.to_string().contains("invalid regular expression"));
    assert_eq!(error.sqlstate(), "2201B");
}

#[test]
fn regexp_replace_first_and_global() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "regexp_replace",
            &[text("abcabc"), text("b"), text("X")]
        ),
        text("aXcabc")
    );
    assert_eq!(
        call(
            &registry,
            "regexp_replace",
            &[text("abcabc"), text("b"), text("X"), text("g")]
        ),
        text("aXcaXc")
    );
}

#[test]
fn regexp_replace_backreferences_and_flags() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "regexp_replace",
            &[text("abc"), text("(b)(c)"), text("\\2\\1")]
        ),
        text("acb")
    );
    assert_eq!(
        call(
            &registry,
            "regexp_replace",
            &[text("ABC"), text("b"), text("X"), text("i")]
        ),
        text("AXC")
    );
}

#[test]
fn regexp_replace_rejects_bad_flags() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "regexp_replace",
        &[text("abc"), text("b"), text("X"), text("q")],
    );
    assert_eq!(
        error.to_string(),
        "invalid regular expression option: \"q\""
    );
    assert!(matches!(
        call_err(
            &registry,
            "regexp_replace",
            &[text("abc"), text("b"), text("X"), text("x")]
        ),
        FuncError::Unsupported(_)
    ));
}

#[test]
fn regexp_match_returns_capture_groups() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "regexp_match",
            &[text("foobarbequebaz"), text("bar(be)qu(e)")]
        ),
        Datum::Array(vec![text("be"), text("e")])
    );
    assert_eq!(
        call(&registry, "regexp_match", &[text("abc"), text("b")]),
        Datum::Array(vec![text("b")])
    );
    assert_eq!(
        call(
            &registry,
            "regexp_match",
            &[text("ABC"), text("abc"), text("i")]
        ),
        Datum::Array(vec![text("ABC")])
    );
}

#[test]
fn regexp_match_returns_null_without_match() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "regexp_match", &[text("abc"), text("z")]),
        Datum::Null
    );
}

#[test]
fn regexp_matches_is_a_set_returning_stub() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        call_err(&registry, "regexp_matches", &[text("abc"), text("b")]),
        FuncError::Unsupported(_)
    ));
}

#[test]
fn regexp_split_to_array() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "regexp_split_to_array",
            &[text("a,b,c"), text(",")]
        ),
        text_array(&["a", "b", "c"])
    );
    assert_eq!(
        call(
            &registry,
            "regexp_split_to_array",
            &[text("a1b22c"), text("[0-9]+")]
        ),
        text_array(&["a", "b", "c"])
    );
    assert_eq!(
        call(
            &registry,
            "regexp_split_to_array",
            &[text("a,b,"), text(",")]
        ),
        text_array(&["a", "b", ""])
    );
    assert_eq!(
        call(
            &registry,
            "regexp_split_to_array",
            &[text("aXb"), text("x"), text("i")]
        ),
        text_array(&["a", "b"])
    );
}

#[test]
fn substring_from_pattern() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "substring", &[text("foobar"), text("oo(.)")]),
        text("b")
    );
    assert_eq!(
        call(&registry, "substring", &[text("foobar"), text("o+")]),
        text("oo")
    );
    assert_eq!(
        call(&registry, "substring", &[text("foobar"), text("z")]),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// Encoding and text functions
// ---------------------------------------------------------------------------

#[test]
fn encoding_length_functions() {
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
    assert_eq!(
        call(&registry, "bit_length", &[text("héllo")]),
        Datum::Int4(48)
    );
}

#[test]
fn encoding_case_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "lower", &[text("HeLLo")]), text("hello"));
    assert_eq!(call(&registry, "upper", &[text("HeLLo")]), text("HELLO"));
    assert_eq!(
        call(&registry, "initcap", &[text("hello world")]),
        text("Hello World")
    );
}

#[test]
fn md5_matches_rfc1321_vectors() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "md5", &[text("abc")]),
        text("900150983cd24fb0d6963f7d28e17f72")
    );
    assert_eq!(
        call(&registry, "md5", &[text("")]),
        text("d41d8cd98f00b204e9800998ecf8427e")
    );
}

#[test]
fn encode_and_decode_base64() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "encode",
            &[Datum::Bytea(b"hello".to_vec()), text("base64")]
        ),
        text("aGVsbG8=")
    );
    assert_eq!(
        call(&registry, "decode", &[text("aGVsbG8="), text("base64")]),
        Datum::Bytea(b"hello".to_vec())
    );
}

#[test]
fn encode_and_decode_hex() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "encode",
            &[Datum::Bytea(vec![0, 1, 255]), text("hex")]
        ),
        text("0001ff")
    );
    assert_eq!(
        call(&registry, "decode", &[text("0001ff"), text("hex")]),
        Datum::Bytea(vec![0, 1, 255])
    );
}

#[test]
fn encode_and_decode_escape() {
    let registry = Registry::bootstrap();
    let bytes = Datum::Bytea(b"a\n\\".to_vec());
    assert_eq!(
        call(&registry, "encode", &[bytes, text("escape")]),
        text("a\\n\\\\")
    );
    assert_eq!(
        call(&registry, "decode", &[text("a\\n\\\\"), text("escape")]),
        Datum::Bytea(b"a\n\\".to_vec())
    );
}

#[test]
fn encode_rejects_unknown_format_and_bad_input() {
    let registry = Registry::bootstrap();
    assert!(matches!(
        call_err(&registry, "encode", &[Datum::Bytea(vec![1]), text("rot13")]),
        FuncError::InvalidArgument(_)
    ));
    assert!(matches!(
        call_err(&registry, "decode", &[text("a"), text("base64")]),
        FuncError::InvalidArgument(_)
    ));
    let err = call_err(&registry, "decode", &[text("zz"), text("hex")]);
    assert!(matches!(err, FuncError::InvalidArgument(_)));
    assert_eq!(err.to_string(), "invalid hexadecimal digit: \"z\"");
}

#[test]
fn convert_functions_use_encoding_names() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "convert_from",
            &[Datum::Bytea(b"caf\xe9".to_vec()), text("LATIN1")]
        ),
        text("café")
    );
    assert_eq!(
        call(&registry, "convert_to", &[text("café"), text("LATIN1")]),
        Datum::Bytea(b"caf\xe9".to_vec())
    );
    assert_eq!(
        call(
            &registry,
            "convert",
            &[
                Datum::Bytea(b"caf\xe9".to_vec()),
                text("LATIN1"),
                text("UTF8")
            ]
        ),
        Datum::Bytea("café".as_bytes().to_vec())
    );
    let err = call_err(
        &registry,
        "convert_from",
        &[Datum::Bytea(vec![0xff]), text("NOT_AN_ENCODING")],
    );
    assert!(matches!(err, FuncError::InvalidArgument(_)));
    assert_eq!(err.to_string(), "invalid source encoding name \"NOT_AN_ENCODING\"");

    let err = call_err(
        &registry,
        "convert_to",
        &[text("café"), text("NOT_AN_ENCODING")],
    );
    assert!(matches!(err, FuncError::InvalidArgument(_)));
    assert_eq!(err.to_string(), "invalid destination encoding name \"NOT_AN_ENCODING\"");

    let err = call_err(
        &registry,
        "convert",
        &[
            Datum::Bytea(b"caf\xe9".to_vec()),
            text("NOT_AN_ENCODING"),
            text("UTF8"),
        ],
    );
    assert!(matches!(err, FuncError::InvalidArgument(_)));
    assert_eq!(err.to_string(), "invalid source encoding name \"NOT_AN_ENCODING\"");

    let err = call_err(
        &registry,
        "convert",
        &[
            Datum::Bytea(b"caf\xe9".to_vec()),
            text("LATIN1"),
            text("NOT_AN_ENCODING"),
        ],
    );
    assert!(matches!(err, FuncError::InvalidArgument(_)));
    assert_eq!(err.to_string(), "invalid destination encoding name \"NOT_AN_ENCODING\"");
}

#[test]
fn collation_aware_comparisons() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "text_lt_collate",
            &[text("A"), text("a"), text("C")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "text_eq_collate",
            &[text("A"), text("a"), text("ci")]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "text_gt_collate",
            &[text("b"), text("A"), text("default")]
        ),
        Datum::Bool(true)
    );
    assert!(matches!(
        call_err(
            &registry,
            "text_lt_collate",
            &[text("a"), text("b"), text("nope")]
        ),
        FuncError::InvalidArgument(_)
    ));
}

// ---------------------------------------------------------------------------
// JSONB
// ---------------------------------------------------------------------------

#[test]
fn jsonb_arrow_object_fields() {
    let registry = Registry::bootstrap();
    let value = jsonb(r#"{"a": {"b": [1, 2]}, "c": null}"#);
    assert_eq!(
        call(&registry, "->", &[value.clone(), text("a")]),
        jsonb(r#"{"b": [1, 2]}"#)
    );
    assert_eq!(
        call(&registry, "->>", &[value.clone(), text("a")]),
        text(r#"{"b": [1, 2]}"#)
    );
    assert_eq!(
        call(&registry, "->", &[value.clone(), text("c")]),
        jsonb("null")
    );
    assert_eq!(
        call(&registry, "->>", &[value.clone(), text("c")]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "->", &[value, text("missing")]),
        Datum::Null
    );
}

#[test]
fn jsonb_arrow_array_elements() {
    let registry = Registry::bootstrap();
    let value = jsonb("[10, 20, 30]");
    assert_eq!(
        call(&registry, "->", &[value.clone(), Datum::Int4(1)]),
        jsonb("20")
    );
    assert_eq!(
        call(&registry, "->", &[value.clone(), Datum::Int4(-1)]),
        jsonb("30")
    );
    assert_eq!(
        call(&registry, "->>", &[value.clone(), Datum::Int4(0)]),
        text("10")
    );
    assert_eq!(call(&registry, "->", &[value, Datum::Int4(9)]), Datum::Null);
}

#[test]
fn jsonb_path_operators() {
    let registry = Registry::bootstrap();
    let value = jsonb(r#"{"a": {"b": [1, 2]}}"#);
    assert_eq!(
        call(&registry, "#>", &[value.clone(), text("{a,b,0}")]),
        jsonb("1")
    );
    assert_eq!(
        call(
            &registry,
            "#>>",
            &[value.clone(), text_array(&["a", "b", "1"])]
        ),
        text("2")
    );
    assert_eq!(call(&registry, "#>", &[value, text("{x}")]), Datum::Null);
}

#[test]
fn jsonb_exists_operators() {
    let registry = Registry::bootstrap();
    let value = jsonb(r#"{"a": 1, "c": null}"#);
    assert_eq!(
        call(&registry, "?", &[value.clone(), text("a")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "?", &[value.clone(), text("z")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "?|", &[value.clone(), text_array(&["z", "c"])]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "?&", &[value.clone(), text_array(&["a", "c"])]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "?&", &[value, text_array(&["a", "z"])]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "?", &[jsonb(r#"["a", "b"]"#), text("a")]),
        Datum::Bool(true)
    );
}

#[test]
fn jsonb_containment() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "@>",
            &[jsonb(r#"{"a": 1, "b": 2}"#), jsonb(r#"{"a": 1}"#)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "@>",
            &[jsonb(r#"{"a": 1}"#), jsonb(r#"{"a": 1, "b": 2}"#)]
        ),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "<@",
            &[jsonb(r#"{"a": 1}"#), jsonb(r#"{"a": 1, "b": 2}"#)]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn jsonb_concatenation() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "||",
            &[jsonb(r#"{"a": 1}"#), jsonb(r#"{"b": 2}"#)]
        ),
        jsonb(r#"{"a": 1, "b": 2}"#)
    );
    assert_eq!(
        call(&registry, "||", &[jsonb("[1]"), jsonb("[2]")]),
        jsonb("[1, 2]")
    );
}

#[test]
fn jsonb_delete_variants() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "-", &[jsonb(r#"{"a": 1, "b": 2}"#), text("a")]),
        jsonb(r#"{"b": 2}"#)
    );
    assert_eq!(
        call(&registry, "-", &[jsonb("[10, 20, 30]"), Datum::Int4(1)]),
        jsonb("[10, 30]")
    );
    assert_eq!(
        call(
            &registry,
            "#-",
            &[jsonb(r#"{"a": {"b": 1, "c": 2}}"#), text("{a,b}")]
        ),
        jsonb(r#"{"a": {"c": 2}}"#)
    );
}

#[test]
fn jsonb_typeof_and_array_length() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "jsonb_typeof", &[jsonb("1")]),
        text("number")
    );
    assert_eq!(
        call(&registry, "jsonb_typeof", &[jsonb("[1]")]),
        text("array")
    );
    assert_eq!(
        call(&registry, "jsonb_array_length", &[jsonb("[1, 2, 3]")]),
        Datum::Int4(3)
    );
    let error = call_err(&registry, "jsonb_array_length", &[jsonb(r#"{"a": 1}"#)]);
    assert_eq!(error.to_string(), "cannot get array length of a non-array");
}

#[test]
fn jsonb_object_keys_is_sorted() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_object_keys",
            &[jsonb(r#"{"b": 1, "a": 2}"#)]
        ),
        text_array(&["a", "b"])
    );
    let error = call_err(&registry, "jsonb_object_keys", &[jsonb("1")]);
    assert_eq!(
        error.to_string(),
        "cannot call jsonb_object_keys on a scalar"
    );
}

#[test]
fn jsonb_each_flattens_pairs() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "jsonb_each", &[jsonb(r#"{"a": 1}"#)]),
        Datum::Array(vec![Datum::Jsonb("[\"a\", 1]".to_owned())])
    );
}

#[test]
fn jsonb_array_elements_flattens_elements() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_array_elements",
            &[jsonb(r#"[1, {"a": 2}]"#)]
        ),
        Datum::Array(vec![
            Datum::Jsonb("1".to_owned()),
            Datum::Jsonb(r#"{"a": 2}"#.to_owned())
        ])
    );
    assert!(matches!(
        call_err(&registry, "jsonb_array_elements", &[jsonb("1")]),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn jsonb_strip_nulls_is_recursive() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_strip_nulls",
            &[jsonb(
                r#"{"a": null, "b": {"c": null, "d": 1}, "e": [null]}"#
            )]
        ),
        jsonb(r#"{"b": {"d": 1}, "e": [null]}"#)
    );
}

#[test]
fn to_jsonb_converts_core_datums() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "to_jsonb", &[Datum::Int4(1)]), jsonb("1"));
    assert_eq!(call(&registry, "to_jsonb", &[text("x")]), jsonb(r#""x""#));
    assert_eq!(
        call(&registry, "to_jsonb", &[Datum::Bool(true)]),
        jsonb("true")
    );
    assert_eq!(call(&registry, "to_jsonb", &[Datum::Null]), jsonb("null"));
}

#[test]
fn json_build_object_keeps_order() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "json_build_object",
            &[text("a"), Datum::Int4(1), text("b"), text("x")]
        ),
        json(r#"{"a":1,"b":"x"}"#)
    );
    assert!(matches!(
        call_err(&registry, "json_build_object", &[text("a")]),
        FuncError::InvalidArgument(_)
    ));
    assert!(matches!(
        call_err(
            &registry,
            "json_build_object",
            &[Datum::Null, Datum::Int4(1)]
        ),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn jsonb_build_object_is_canonical() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "jsonb_build_object",
            &[text("b"), Datum::Int4(1), text("a"), Datum::Int4(2)]
        ),
        jsonb(r#"{"a": 2, "b": 1}"#)
    );
}

#[test]
fn jsonb_agg_collects_rows() {
    let mut state = AggregateState::init(AggregateKind::JsonbAgg);
    state.accumulate(&[Datum::Int4(1)]).unwrap();
    state.accumulate(&[Datum::Null]).unwrap();
    state.accumulate(&[text("x")]).unwrap();
    assert_eq!(state.finalize().unwrap(), jsonb(r#"[1, null, "x"]"#));

    let empty = AggregateState::init(AggregateKind::JsonbAgg);
    assert_eq!(empty.finalize().unwrap(), Datum::Null);
}

#[test]
fn jsonb_agg_resolves_in_registry() {
    let registry = Registry::bootstrap();
    assert_eq!(
        registry.aggregate_kind("jsonb_agg", &[OID_ANY]).unwrap(),
        AggregateKind::JsonbAgg
    );
}

#[test]
fn jsonb_pretty_indents_nested_values() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "jsonb_pretty", &[jsonb(r#"{"a": [1, 2]}"#)]),
        text("{\n    \"a\": [\n        1,\n        2\n    ]\n}")
    );
}

#[test]
fn jsonb_null_propagation() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "->", &[Datum::Null, text("a")]),
        Datum::Null
    );
    assert_eq!(call(&registry, "jsonb_typeof", &[Datum::Null]), Datum::Null);
    assert_eq!(call(&registry, "jsonb_pretty", &[Datum::Null]), Datum::Null);
}

#[test]
fn jsonb_overload_resolution_uses_argument_types() {
    let registry = Registry::bootstrap();
    let value = jsonb("[10, 20]");
    assert_eq!(
        call(&registry, "->", &[value.clone(), Datum::Int4(0)]),
        jsonb("10")
    );
    assert_eq!(call(&registry, "->", &[value, text("0")]), Datum::Null);
}

#[test]
fn jsonb_invalid_input_is_reported() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "jsonb_typeof", &[jsonb("not json")]);
    assert_eq!(error.sqlstate(), "22P02");
    assert_eq!(
        error.to_string(),
        "invalid input syntax for type json: \"not json\""
    );
}

#[test]
fn jsonb_casts_normalize_text() {
    assert_eq!(
        cast(&text(r#"{"b": 2, "a": 1}"#), OID_JSONB).unwrap(),
        jsonb(r#"{"a": 1, "b": 2}"#)
    );
    assert_eq!(
        cast(&jsonb(r#"{"a": 1}"#), OID_TEXT).unwrap(),
        text(r#"{"a": 1}"#)
    );
    assert!(cast(&text("not json"), OID_JSONB).is_err());
}

#[test]
fn text_array_type_name_is_known() {
    assert_eq!(type_name(OID_TEXT_ARRAY), "text[]");
    assert_eq!(type_name(OID_JSONB), "jsonb");
    assert_eq!(type_name(OID_BOOL), "boolean");
}
