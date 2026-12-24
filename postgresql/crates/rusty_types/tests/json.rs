//! Integration tests for JSON and JSONB.

use rusty_types::datum::Datum;
use rusty_types::json::{JsonError, JsonValue};
use rusty_types::jsonb::{Jsonb, parse_path, to_jsonb};
use rusty_types::oid;

fn jsonb(text: &str) -> Jsonb {
    Jsonb::parse(text).unwrap()
}

#[test]
fn json_parses_and_renders() {
    let value = JsonValue::parse(r#"{"b":1,"a":[true,null,"x"]}"#).unwrap();
    assert_eq!(value.to_string(), r#"{"b":1,"a":[true,null,"x"]}"#);
    assert_eq!(
        JsonValue::parse(" [ 1 , 2 ] ").unwrap().to_string(),
        "[1,2]"
    );
    assert_eq!(JsonValue::parse("{}").unwrap().to_string(), "{}");
    assert_eq!(JsonValue::parse("[]").unwrap().to_string(), "[]");
}

#[test]
fn json_preserves_order_and_duplicates() {
    let value = JsonValue::parse(r#"{"a":1,"a":2,"b":3}"#).unwrap();
    let JsonValue::Object(entries) = &value else {
        panic!("expected an object");
    };
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].0, "a");
    assert_eq!(entries[1].0, "a");
    assert_eq!(value.to_string(), r#"{"a":1,"a":2,"b":3}"#);
}

#[test]
fn json_unicode_escapes() {
    assert_eq!(JsonValue::parse(r#""\u00e9""#).unwrap().as_str(), Some("é"));
    assert_eq!(
        JsonValue::parse(r#""\u0041\u0042""#).unwrap().as_str(),
        Some("AB")
    );
}

#[test]
fn json_surrogate_pairs() {
    assert_eq!(
        JsonValue::parse(r#""\ud83d\ude00""#).unwrap().as_str(),
        Some("😀")
    );
    assert_eq!(
        JsonValue::parse(r#""a\ud834\udd1eb""#).unwrap().as_str(),
        Some("a𝄞b")
    );
}

#[test]
fn json_rejects_lone_surrogates() {
    assert!(JsonValue::parse(r#""\ud83d""#).is_err());
    assert!(JsonValue::parse(r#""\ude00""#).is_err());
    assert!(JsonValue::parse(r#""\ud83d\u0041""#).is_err());
}

#[test]
fn json_escapes_render_roundtrip() {
    let value = JsonValue::parse(r#""quote:\" slash:\\ tab:\t""#).unwrap();
    let rendered = value.to_string();
    assert_eq!(JsonValue::parse(&rendered).unwrap(), value);
}

#[test]
fn json_error_positions() {
    match JsonValue::parse("[1,]") {
        Err(JsonError::Parse { position, .. }) => assert_eq!(position, 3),
        other => panic!("unexpected result: {other:?}"),
    }
    match JsonValue::parse("1 2") {
        Err(JsonError::Parse { position, .. }) => assert_eq!(position, 2),
        other => panic!("unexpected result: {other:?}"),
    }
    match JsonValue::parse(r#""\q""#) {
        Err(JsonError::Parse { position, .. }) => assert_eq!(position, 2),
        other => panic!("unexpected result: {other:?}"),
    }
    match JsonValue::parse("\"a\nb\"") {
        Err(JsonError::Parse { position, .. }) => assert_eq!(position, 2),
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn json_rejects_malformed_numbers() {
    assert!(JsonValue::parse("01").is_err());
    assert!(JsonValue::parse("1.").is_err());
    assert!(JsonValue::parse("-").is_err());
    assert!(JsonValue::parse("1e").is_err());
    assert!(JsonValue::parse("+1").is_err());
}

#[test]
fn json_rejects_unterminated_input() {
    assert!(JsonValue::parse("").is_err());
    assert!(JsonValue::parse("\"abc").is_err());
    assert!(JsonValue::parse("[1,2").is_err());
    assert!(JsonValue::parse(r#"{"a":1"#).is_err());
}

#[test]
fn json_depth_cap() {
    let allowed = format!("{}0{}", "[".repeat(256), "]".repeat(256));
    assert!(JsonValue::parse(&allowed).is_ok());
    let too_deep = format!("{}0{}", "[".repeat(257), "]".repeat(257));
    assert_eq!(
        JsonValue::parse(&too_deep).unwrap_err(),
        JsonError::DepthExceeded
    );
}

#[test]
fn json_type_names() {
    assert_eq!(JsonValue::parse("null").unwrap().type_name(), "null");
    assert_eq!(JsonValue::parse("true").unwrap().type_name(), "boolean");
    assert_eq!(JsonValue::parse("1").unwrap().type_name(), "number");
    assert_eq!(JsonValue::parse(r#""x""#).unwrap().type_name(), "string");
    assert_eq!(JsonValue::parse("[]").unwrap().type_name(), "array");
    assert_eq!(JsonValue::parse("{}").unwrap().type_name(), "object");
}

#[test]
fn jsonb_sorts_and_deduplicates_keys() {
    let value = jsonb(r#"{"b":1,"a":2,"b":3}"#);
    assert_eq!(value.to_string(), r#"{"a": 2, "b": 3}"#);
}

#[test]
fn jsonb_sorts_keys_by_length_then_bytes() {
    let value = jsonb(r#"{"bb":1,"a":2,"ccc":3}"#);
    assert_eq!(value.to_string(), r#"{"a": 2, "bb": 1, "ccc": 3}"#);
}

#[test]
fn jsonb_normalizes_numbers_and_whitespace() {
    let value = jsonb(r#" { "a" : 1.0 , "b" : 1e2 , "c" : -0 , "d" : 0.0015 } "#);
    assert_eq!(
        value.to_string(),
        r#"{"a": 1, "b": 100, "c": 0, "d": 0.0015}"#
    );
}

#[test]
fn jsonb_number_equality() {
    assert_eq!(jsonb("1.0"), jsonb("1.00"));
    assert_eq!(jsonb("1e2"), jsonb("100"));
    assert_eq!(jsonb("-0"), jsonb("0"));
}

#[test]
fn jsonb_type_ordering() {
    let ordered = ["null", "true", "1", "\"s\"", "[]", "{}"];
    for pair in ordered.windows(2) {
        assert!(jsonb(pair[0]) < jsonb(pair[1]), "{} < {}", pair[0], pair[1]);
    }
}

#[test]
fn jsonb_number_ordering() {
    assert!(jsonb("2") < jsonb("10"));
    assert!(jsonb("-5") < jsonb("-1"));
    assert!(jsonb("0.5") < jsonb("1"));
    assert!(jsonb("1e2") > jsonb("99"));
}

#[test]
fn jsonb_array_and_object_ordering() {
    assert!(jsonb("[1]") < jsonb("[1,2]"));
    assert!(jsonb("[1,2]") < jsonb("[2]"));
    assert!(jsonb(r#"{"a":1}"#) < jsonb(r#"{"a":2}"#));
    assert!(jsonb(r#"{"a":1}"#) < jsonb(r#"{"b":0}"#));
}

#[test]
fn jsonb_string_ordering_is_length_then_bytes() {
    assert!(jsonb(r#""z""#) < jsonb(r#""aa""#));
    assert!(jsonb(r#""aa""#) < jsonb(r#""ab""#));
}

#[test]
fn jsonb_roundtrips_through_text() {
    for text in [
        "null",
        "true",
        "123.5",
        r#""hi""#,
        "[1,2,{\"a\":null}]",
        r#"{"b":[1,2],"a":{"c":true}}"#,
    ] {
        let value = jsonb(text);
        assert_eq!(jsonb(&value.to_string()), value, "roundtrip {text}");
    }
}

#[test]
fn jsonb_get_by_key_and_index() {
    let value = jsonb(r#"{"a":[10,20,{"b":"x"}]}"#);
    let array = value.get("a").unwrap();
    assert_eq!(array.get_index(0).unwrap().to_string(), "10");
    assert_eq!(array.get_index(-1).unwrap().to_string(), r#"{"b": "x"}"#);
    assert_eq!(
        array.get_index(-1).unwrap().get_text("b").as_deref(),
        Some("x")
    );
    assert!(array.get_index(3).is_none());
    assert!(value.get("missing").is_none());
}

#[test]
fn jsonb_get_text_and_null_handling() {
    let value = jsonb(r#"{"a":null,"b":[1,2],"c":"text"}"#);
    assert_eq!(value.get("a").unwrap().to_string(), "null");
    assert!(value.get_text("a").is_none());
    assert_eq!(value.get_text("b").as_deref(), Some("[1, 2]"));
    assert_eq!(value.get_text("c").as_deref(), Some("text"));
    assert!(value.get_text("missing").is_none());
}

#[test]
fn jsonb_path_access() {
    let value = jsonb(r#"{"a":[10,20,{"b":"x"}]}"#);
    assert_eq!(
        value.get_path(&["a", "2", "b"]).unwrap().to_string(),
        r#""x""#
    );
    assert_eq!(value.get_path_text(&["a", "2", "b"]).as_deref(), Some("x"));
    assert_eq!(
        value.get_path(&["a", "-1", "b"]).unwrap().to_string(),
        r#""x""#
    );
    assert!(value.get_path(&["a", "9"]).is_none());
    assert!(value.get_path(&["missing"]).is_none());
}

#[test]
fn path_parsing() {
    assert_eq!(parse_path("{a,b,0}").unwrap(), ["a", "b", "0"]);
    assert_eq!(parse_path("{}").unwrap(), Vec::<String>::new());
    assert_eq!(parse_path(r#"{a,"b,c",0}"#).unwrap(), ["a", "b,c", "0"]);
    assert_eq!(parse_path(r#"{"a\"b"}"#).unwrap(), ["a\"b"]);
    assert!(parse_path("a,b").is_err());
    assert!(parse_path(r#"{a,"b}"#).is_err());
}

#[test]
fn jsonb_exists_operators() {
    let value = jsonb(r#"{"a":1,"b":[1,"x"],"c":null}"#);
    assert!(value.exists("a"));
    assert!(!value.exists("missing"));
    assert!(value.get("b").unwrap().exists("x"));
    assert!(!value.get("b").unwrap().exists("1"));
    assert!(value.exists_any(&["missing", "a"]));
    assert!(!value.exists_any(&["missing", "other"]));
    assert!(value.exists_all(&["a", "b"]));
    assert!(!value.exists_all(&["a", "missing"]));
    assert!(!jsonb("1").exists("a"));
}

#[test]
fn jsonb_containment_objects() {
    let left = jsonb(r#"{"a":1,"b":{"c":2,"d":3}}"#);
    assert!(left.contains(&jsonb(r#"{"a":1}"#)));
    assert!(left.contains(&jsonb(r#"{"b":{"c":2}}"#)));
    assert!(!left.contains(&jsonb(r#"{"b":{"c":9}}"#)));
    assert!(!left.contains(&jsonb(r#"{"missing":1}"#)));
}

#[test]
fn jsonb_containment_arrays() {
    let left = jsonb("[1,2,3,4]");
    assert!(left.contains(&jsonb("[1,3]")));
    assert!(left.contains(&jsonb("2")));
    assert!(!left.contains(&jsonb("[5]")));
    assert!(jsonb("2").contained_by(&left));
    assert!(jsonb(r#"{"a":1}"#).contained_by(&jsonb(r#"{"a": 1, "b": 2}"#)));
}

#[test]
fn jsonb_concat() {
    assert_eq!(
        jsonb(r#"{"a":1}"#)
            .concat(&jsonb(r#"{"a": 2, "b": 3}"#))
            .to_string(),
        r#"{"a": 2, "b": 3}"#
    );
    assert_eq!(jsonb("[1]").concat(&jsonb("[2]")).to_string(), "[1, 2]");
    assert_eq!(jsonb("[1]").concat(&jsonb("2")).to_string(), "[1, 2]");
    assert_eq!(jsonb("1").concat(&jsonb("[2]")).to_string(), "[1, 2]");
    assert_eq!(jsonb("1").concat(&jsonb("2")).to_string(), "[1, 2]");
    assert_eq!(
        jsonb(r#"{"a":1}"#).concat(&jsonb("2")).to_string(),
        r#"[{"a": 1}, 2]"#
    );
}

#[test]
fn jsonb_delete_operators() {
    let object = jsonb(r#"{"a": 1, "b": 2}"#);
    assert_eq!(object.delete_key("a").to_string(), r#"{"b": 2}"#);
    assert_eq!(object.delete_key("missing"), object);
    let array = jsonb("[1,2,3]");
    assert_eq!(array.delete_index(1).to_string(), "[1, 3]");
    assert_eq!(array.delete_index(-1).to_string(), "[1, 2]");
    assert_eq!(array.delete_index(9), array);
    assert_eq!(
        jsonb(r#"{"a":[1,2,3]}"#)
            .delete_path(&["a", "1"])
            .to_string(),
        r#"{"a": [1, 3]}"#
    );
    assert_eq!(
        jsonb(r#"{"a":{"b":1,"c":2}}"#)
            .delete_path(&["a", "b"])
            .to_string(),
        r#"{"a": {"c": 2}}"#
    );
    assert_eq!(
        jsonb(r#"{"a":1}"#).delete_path(&["missing"]).to_string(),
        r#"{"a": 1}"#
    );
}

#[test]
fn jsonb_typeof_and_array_length() {
    assert_eq!(jsonb("null").type_of(), "null");
    assert_eq!(jsonb("true").type_of(), "boolean");
    assert_eq!(jsonb("1").type_of(), "number");
    assert_eq!(jsonb(r#""x""#).type_of(), "string");
    assert_eq!(jsonb("[1,2]").type_of(), "array");
    assert_eq!(jsonb("{}").type_of(), "object");
    assert_eq!(jsonb("[1,2,3]").array_length(), Some(3));
    assert_eq!(jsonb("{}").array_length(), None);
}

#[test]
fn jsonb_object_and_array_expansion() {
    let object = jsonb(r#"{"b":2,"a":1}"#);
    assert_eq!(object.object_keys(), ["a", "b"]);
    let pairs = object.each();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].0, "a");
    assert_eq!(pairs[0].1.to_string(), "1");
    assert!(jsonb("[1]").each().is_empty());
    let mixed = jsonb("[1,\"x\",null]");
    let elements = mixed.array_elements();
    assert_eq!(elements.len(), 3);
    assert_eq!(elements[1].to_string(), r#""x""#);
    assert!(jsonb("{}").array_elements().is_empty());
}

#[test]
fn jsonb_strip_nulls() {
    let value = jsonb(r#"{"a":null,"b":{"c":null,"d":1},"e":[null,{"f":null}]}"#);
    assert_eq!(
        value.strip_nulls().to_string(),
        r#"{"b": {"d": 1}, "e": [null, {}]}"#
    );
    assert_eq!(jsonb("[null]").strip_nulls().to_string(), "[null]");
}

#[test]
fn to_jsonb_core_datums() {
    assert_eq!(to_jsonb(&Datum::Null).unwrap().to_string(), "null");
    assert_eq!(to_jsonb(&Datum::Bool(true)).unwrap().to_string(), "true");
    assert_eq!(to_jsonb(&Datum::Int4(42)).unwrap().to_string(), "42");
    assert_eq!(
        to_jsonb(&Datum::Text("x".to_owned())).unwrap().to_string(),
        r#""x""#
    );
    assert_eq!(
        to_jsonb(&Datum::Array(vec![
            Datum::Int4(1),
            Datum::Text("a".to_owned()),
            Datum::Null
        ]))
        .unwrap()
        .to_string(),
        r#"[1, "a", null]"#
    );
    assert_eq!(
        to_jsonb(&Datum::Float8(f64::NAN)).unwrap().to_string(),
        r#""NaN""#
    );
    assert_eq!(
        to_jsonb(&Datum::Bytea(vec![0xde, 0xad]))
            .unwrap()
            .to_string(),
        r#""\\xdead""#
    );
    assert_eq!(
        to_jsonb(&Datum::Json(r#"{"a": 1.0}"#.to_owned()))
            .unwrap()
            .to_string(),
        r#"{"a": 1}"#
    );
}

#[test]
fn datum_json_wiring() {
    let value = JsonValue::parse(r#"{"b":2,"a":1}"#).unwrap();
    let json = Datum::json(&value);
    assert_eq!(json.to_string(), r#"{"b":2,"a":1}"#);
    assert_eq!(json.type_oid(), oid::OID_JSON);
    assert_eq!(json.type_name(), "json");
    assert_eq!(json.as_json().unwrap(), Some(value));

    let binary = jsonb(r#"{"b":2,"a":1}"#);
    let jsonb_datum = Datum::jsonb(&binary);
    assert_eq!(jsonb_datum.to_string(), r#"{"a": 1, "b": 2}"#);
    assert_eq!(jsonb_datum.type_oid(), oid::OID_JSONB);
    assert_eq!(jsonb_datum.type_name(), "jsonb");
    assert_eq!(jsonb_datum.as_jsonb().unwrap(), Some(binary));
}

#[test]
fn datum_json_null_propagation() {
    assert_eq!(Datum::Null.as_json().unwrap(), None);
    assert_eq!(Datum::Null.as_jsonb().unwrap(), None);
    assert_eq!(Datum::Int4(1).as_json(), Err(JsonError::Unsupported));
    assert_eq!(Datum::Int4(1).as_jsonb(), Err(JsonError::Unsupported));
    assert!(Datum::Json("{".to_owned()).as_json().is_err());
    assert!(Datum::Jsonb("nope".to_owned()).as_jsonb().is_err());
}

#[test]
fn jsonb_large_array() {
    let text = format!(
        "[{}]",
        (0..10_000)
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    let value = jsonb(&text);
    assert_eq!(value.array_length(), Some(10_000));
    assert_eq!(value.get_index(0).unwrap().to_string(), "0");
    assert_eq!(value.get_index(-1).unwrap().to_string(), "9999");
    assert_eq!(value.get_index(10_000), None);
}

#[test]
fn json_error_display_and_std_error() {
    let error: Box<dyn std::error::Error> = Box::new(JsonError::Parse {
        position: 4,
        message: "bad".to_owned(),
    });
    assert_eq!(error.to_string(), "JSON parse error at byte 4: bad");
    assert_eq!(
        JsonError::DepthExceeded.to_string(),
        "JSON nesting depth exceeds 256"
    );
}
