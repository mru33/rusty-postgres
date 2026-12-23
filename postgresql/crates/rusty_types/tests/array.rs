//! Integration tests for PostgreSQL array text encoding.

use rusty_types::TypeError;
use rusty_types::array::{self, ArrayDimension};
use rusty_types::datum::Datum;

#[test]
fn array_parses_simple_elements() {
    let parsed = array::parse("{1,2,NULL}").unwrap();
    assert_eq!(parsed.dimensions(), [ArrayDimension { lower: 1, upper: 3 }]);
    assert_eq!(
        parsed.elements(),
        [Some("1".to_owned()), Some("2".to_owned()), None]
    );
    assert_eq!(parsed.to_string(), "{1,2,NULL}");
}

#[test]
fn array_parses_quoted_and_escaped_elements() {
    let parsed = array::parse(r#"{"a,b","c\"d","e\\f",NULL}"#).unwrap();
    assert_eq!(
        parsed.elements(),
        [
            Some("a,b".to_owned()),
            Some("c\"d".to_owned()),
            Some("e\\f".to_owned()),
            None
        ]
    );
    assert_eq!(parsed.to_string(), r#"{"a,b","c\"d","e\\f",NULL}"#);
}

#[test]
fn array_parses_empty_and_quoted_empty() {
    let empty = array::parse("{}").unwrap();
    assert!(empty.dimensions().is_empty());
    assert!(empty.elements().is_empty());
    assert_eq!(empty.to_string(), "{}");

    let quoted = array::parse(r#"{""}"#).unwrap();
    assert_eq!(quoted.elements(), [Some(String::new())]);
    assert_eq!(quoted.to_string(), r#"{""}"#);
}

#[test]
fn array_parses_nested_literals() {
    let parsed = array::parse("{{1,2},{3,4}}").unwrap();
    assert_eq!(
        parsed.dimensions(),
        [
            ArrayDimension { lower: 1, upper: 2 },
            ArrayDimension { lower: 1, upper: 2 }
        ]
    );
    assert_eq!(parsed.elements().len(), 4);
    assert_eq!(parsed.to_string(), "{{1,2},{3,4}}");
}

#[test]
fn array_parses_dimension_prefixes() {
    let parsed = array::parse("[1:2][1:2]={{1,2},{3,4}}").unwrap();
    assert_eq!(
        parsed.dimensions(),
        [
            ArrayDimension { lower: 1, upper: 2 },
            ArrayDimension { lower: 1, upper: 2 }
        ]
    );
    let zero_based = array::parse("[0:1][0:1]={{1,2},{3,4}}").unwrap();
    assert_eq!(zero_based.to_string(), "[0:1][0:1]={{1,2},{3,4}}");
}

#[test]
fn array_dimensions_reshape_flat_elements() {
    let parsed = array::parse("[1:2][1:2]={1,2,3,4}").unwrap();
    assert_eq!(parsed.to_string(), "{{1,2},{3,4}}");
    let datum = parsed.to_text_datum().unwrap();
    let Datum::Array(outer) = datum else {
        panic!("expected array");
    };
    assert_eq!(outer.len(), 2);
    assert_eq!(outer[0].to_string(), "{1,2}");
}

#[test]
fn array_rejects_ragged_and_mismatched() {
    assert!(array::parse("{{1,2},{3}}").is_err());
    assert!(array::parse("[1:2]={1,2,3}").is_err());
    assert!(array::parse("[1:2][1:2]={1,2,3}").is_err());
    assert!(array::parse("{1,2").is_err());
    assert!(array::parse(r#"{"unterminated}"#).is_err());
    assert!(array::parse("{,1}").is_err());
}

#[test]
fn array_depth_cap() {
    let allowed = format!("{}1{}", "{".repeat(257), "}".repeat(257));
    assert!(array::parse(&allowed).is_ok());
    let too_deep = format!("{}1{}", "{".repeat(258), "}".repeat(258));
    assert!(array::parse(&too_deep).is_err());
}

#[test]
fn array_parses_typed_datums() {
    let datum = array::parse_datum_with("{1,2,NULL}", |text| {
        text.parse::<i32>()
            .map(Datum::Int4)
            .map_err(|error| TypeError::InvalidInput(error.to_string()))
    })
    .unwrap();
    assert_eq!(
        datum,
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(2), Datum::Null])
    );
    assert_eq!(datum.to_string(), "{1,2,NULL}");
    assert!(array::parse_datum("{}").is_ok());
}

#[test]
fn array_datum_display() {
    let value = Datum::Array(vec![
        Datum::Text("a,b".to_owned()),
        Datum::Text("c\"d".to_owned()),
        Datum::Text("e\\f".to_owned()),
        Datum::Null,
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)]),
    ]);
    assert_eq!(value.to_string(), r#"{"a,b","c\"d","e\\f",NULL,{1,2}}"#);
    assert_eq!(Datum::Array(vec![]).to_string(), "{}");
}

#[test]
fn array_dimension_validation() {
    assert!(ArrayDimension::new(1, 3).is_ok());
    assert!(ArrayDimension::new(1, 0).is_ok());
    assert!(ArrayDimension::new(5, 3).is_err());
    assert_eq!(ArrayDimension::new(1, 3).unwrap().length(), 3);
    assert_eq!(ArrayDimension::new(1, 0).unwrap().length(), 0);
}
