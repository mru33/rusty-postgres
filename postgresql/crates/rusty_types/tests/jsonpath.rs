//! Integration tests for JSONPath parsing and evaluation.

use rusty_types::datum::Datum;
use rusty_types::jsonb::Jsonb;
use rusty_types::jsonpath::{JsonPath, JsonPathError, JsonPathMode};
use rusty_types::oid;

fn json(text: &str) -> Jsonb {
    Jsonb::parse(text).unwrap()
}

fn path(text: &str) -> JsonPath {
    JsonPath::parse(text).unwrap()
}

fn eval(target: &str, expression: &str) -> Vec<String> {
    path(expression)
        .evaluate(&json(target))
        .unwrap()
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn jsonpath_parse_display_roundtrip() {
    for text in [
        "$",
        "$.a",
        "$.\"a b\"",
        "$[0]",
        "$[1,3]",
        "$[*]",
        "$.**.a",
        "$.type()",
        "$?(@.a == 1)",
        "$?(@.a > 1 && @.b)",
        "strict $.a",
    ] {
        let parsed = path(text);
        assert_eq!(
            JsonPath::parse(&parsed.to_string()).unwrap(),
            parsed,
            "{text}"
        );
    }
}

#[test]
fn jsonpath_strict_mode() {
    let parsed = path("strict $.a");
    assert_eq!(parsed.mode(), JsonPathMode::Strict);
    assert_eq!(parsed.to_string(), "strict $.a");
    assert_eq!(path("lax $.a").mode(), JsonPathMode::Lax);
}

#[test]
fn jsonpath_member_and_array_access() {
    let target = r#"{"a":[10,20,30]}"#;
    assert_eq!(eval(target, "$.a[0]"), ["10"]);
    assert_eq!(eval(target, "$.a[1,0]"), ["20", "10"]);
    assert_eq!(eval(target, "$.a[-1]"), ["30"]);
    assert_eq!(eval(target, "$.a[*]"), ["10", "20", "30"]);
}

#[test]
fn jsonpath_wildcards_and_recursive() {
    let target = r#"{"a":{"b":1},"b":2}"#;
    assert_eq!(eval(target, "$.a.*"), ["1"]);
    let mut recursive = eval(target, "$.**.b");
    recursive.sort();
    assert_eq!(recursive, ["1", "2"]);
}

#[test]
fn jsonpath_methods() {
    let target = r#"{"a":[1,2,{"x":3}],"b":{"c":4,"d":5},"s":"hello","num":1.5}"#;
    assert_eq!(eval(target, "$.a.type()"), ["\"array\""]);
    assert_eq!(eval(target, "$.b.type()"), ["\"object\""]);
    assert_eq!(eval(target, "$.a.size()"), ["3"]);
    assert_eq!(eval(target, "$.s.size()"), ["5"]);
    assert_eq!(eval(target, "$.num.double()"), ["1.5"]);
    assert_eq!(
        eval(target, "$.b.keyvalue()"),
        [r#"{"key":"c","value":4}"#, r#"{"key":"d","value":5}"#]
    );
}

#[test]
fn jsonpath_filters_comparisons() {
    let target = r#"[{"price":5,"name":"apple"},{"price":15,"name":"banana"},{"price":10,"name":"apricot"}]"#;
    assert_eq!(eval(target, "$[*] ? (@.price < 10).name"), ["\"apple\""]);
    assert_eq!(
        eval(target, "$[*] ? (@.price >= 10).name"),
        ["\"banana\"", "\"apricot\""]
    );
    assert_eq!(
        eval(target, "$[*] ? (@.price == 10 || @.price == 5).name"),
        ["\"apple\"", "\"apricot\""]
    );
    assert_eq!(
        eval(target, "$[*] ? (@.price != 10).name"),
        ["\"apple\"", "\"banana\""]
    );
}

#[test]
fn jsonpath_filters_and_or_not() {
    let target = r#"[{"price":5,"name":"apple"},{"price":15,"name":"banana"}]"#;
    assert_eq!(
        eval(
            target,
            "$[*] ? (@.price >= 10 && @.name starts with \"ban\").name"
        ),
        ["\"banana\""]
    );
    assert_eq!(
        eval(target, "$[*] ? (!(@.price == 5)).name"),
        ["\"banana\""]
    );
}

#[test]
fn jsonpath_filter_starts_with() {
    let target = r#"[{"name":"apple"},{"name":"apricot"},{"name":"banana"}]"#;
    assert_eq!(
        eval(target, "$[*] ? (@.name starts with \"ap\").name"),
        ["\"apple\"", "\"apricot\""]
    );
}

#[test]
fn jsonpath_filter_like_regex() {
    let target = r#"[{"name":"apple"},{"name":"Apricot"},{"name":"banana"}]"#;
    assert_eq!(
        eval(target, "$[*] ? (@.name like_regex \"^a.*e$\").name"),
        ["\"apple\""]
    );
    assert_eq!(
        eval(
            target,
            "$[*] ? (@.name like_regex \"^app\" flag \"i\").name"
        ),
        ["\"apple\""]
    );
    assert_eq!(
        eval(target, "$[*] ? (@.name like_regex \"an\").name"),
        ["\"banana\""]
    );
}

#[test]
fn jsonpath_filter_root_reference() {
    let target = r#"{"items":[{"price":5},{"price":15}],"max":10}"#;
    assert_eq!(
        eval(target, "$.items[*] ? (@.price < $.max)"),
        [r#"{"price":5}"#]
    );
}

#[test]
fn jsonpath_filter_existence() {
    let target = r#"[{"a":1},{"b":2},{"a":null}]"#;
    assert_eq!(
        eval(target, "$[*] ? (@.a)"),
        [r#"{"a":1}"#, r#"{"a":null}"#]
    );
}

#[test]
fn jsonpath_filter_on_array_values() {
    let target = r#"[1,2,3]"#;
    assert_eq!(eval(target, "$ ? (@ > 1)"), ["2", "3"]);
}

#[test]
fn jsonpath_strict_structural_errors() {
    let target = json(r#"{"a":1}"#);
    assert!(matches!(
        path("strict $.missing").evaluate(&target),
        Err(JsonPathError::Structural { .. })
    ));
    assert!(matches!(
        path("strict $[0]").evaluate(&target),
        Err(JsonPathError::Structural { .. })
    ));
    assert!(matches!(
        path("strict $[*]").evaluate(&json("1")),
        Err(JsonPathError::Structural { .. })
    ));
}

#[test]
fn jsonpath_lax_skips_and_unwraps() {
    let target = json(r#"{"a":1}"#);
    assert_eq!(path("$.missing").evaluate(&target).unwrap(), []);
    assert_eq!(
        path("$[0]").evaluate(&json("5")).unwrap(),
        [json_number("5")]
    );
    assert_eq!(eval(r#"[{"a":1},{"a":2}]"#, "$.a"), ["1", "2"]);
}

/// Helper to build a JSON number for equality assertions.
fn json_number(text: &str) -> rusty_types::json::JsonValue {
    rusty_types::json::JsonValue::Number(text.to_owned())
}

#[test]
fn jsonpath_array_wildcard_on_scalar() {
    assert_eq!(eval("5", "$[*]"), ["5"]);
}

#[test]
fn jsonpath_parse_errors() {
    for text in ["a", "$[", "$..a", "$.foo()", "$ ? (@.a == )", "$ ? (@.a"] {
        assert!(JsonPath::parse(text).is_err(), "{text} should fail");
    }
}

#[test]
fn jsonpath_regex_unsupported_groups() {
    let target = json(r#"["abc"]"#);
    let error = path("$[*] ? (@ like_regex \"(a|b)\")")
        .evaluate(&target)
        .unwrap_err();
    assert!(matches!(error, JsonPathError::Unsupported(_)));
}

#[test]
fn datum_jsonpath() {
    let value = Datum::JsonPath(path("$.a[0]"));
    assert_eq!(value.to_string(), "$.a[0]");
    assert_eq!(value.type_oid(), oid::OID_JSONPATH);
    assert_eq!(value.type_name(), "jsonpath");
    assert_eq!(value.to_jsonb().unwrap().to_string(), "\"$.a[0]\"");
}
