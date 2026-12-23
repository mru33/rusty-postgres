//! Additional TypeIo coverage for text-search, money, XML, JSONPath,
//! multiranges, arrays, empty ranges, and numeric special values.

use rusty_types::datum::Datum;
use rusty_types::jsonpath::JsonPath;
use rusty_types::money::Money;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_DATEMULTIRANGE, OID_INT4, OID_INT4MULTIRANGE, OID_INT4RANGE, OID_INT8MULTIRANGE,
    OID_JSONPATH, OID_MONEY, OID_NUMERIC, OID_NUMMULTIRANGE, OID_TSMULTIRANGE, OID_TSQUERY,
    OID_TSVECTOR, OID_XML,
};
use rusty_types::range::{Multirange, MultirangeDatum, RangeDatum};
use rusty_types::tsquery::TsQuery;
use rusty_types::tsvector::TsVector;
use rusty_types::typeio::TypeIo;
use rusty_types::xml::Xml;

/// Decodes a hex string.
fn hex(text: &str) -> Vec<u8> {
    let text: String = text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    text.as_bytes()
        .chunks_exact(2)
        .map(|chunk| {
            let chunk = std::str::from_utf8(chunk).unwrap();
            u8::from_str_radix(chunk, 16).unwrap()
        })
        .collect()
}

/// Encodes bytes as lowercase hex.
fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn tsvector_text_roundtrip() {
    let datum = Datum::TsVector(TsVector::parse("fat:1A cat:2,3B").unwrap());
    let text = TypeIo::to_text(&datum).unwrap();
    assert_eq!(TypeIo::from_text(OID_TSVECTOR, &text).unwrap(), datum);
}

#[test]
fn tsvector_binary_known_hex() {
    let datum = Datum::TsVector(TsVector::parse("cat:1").unwrap());
    assert_eq!(
        to_hex(&TypeIo::to_binary(&datum).unwrap()),
        "000000016361740000010001"
    );
    let weighted = Datum::TsVector(TsVector::parse("cat:1A").unwrap());
    assert_eq!(
        to_hex(&TypeIo::to_binary(&weighted).unwrap()),
        "00000001636174000001c001"
    );
}

#[test]
fn tsvector_binary_roundtrip() {
    let datum = Datum::TsVector(TsVector::parse("'fat cat':1A,3 b:2").unwrap());
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_TSVECTOR, &bytes).unwrap(), datum);
}

#[test]
fn tsquery_text_roundtrip() {
    let datum = Datum::TsQuery(TsQuery::parse("(fat | cat) & !dog").unwrap());
    let text = TypeIo::to_text(&datum).unwrap();
    assert_eq!(TypeIo::from_text(OID_TSQUERY, &text).unwrap(), datum);
}

#[test]
fn tsquery_binary_known_hex() {
    let simple = Datum::TsQuery(TsQuery::parse("cat").unwrap());
    assert_eq!(
        to_hex(&TypeIo::to_binary(&simple).unwrap()),
        "0000000101000063617400"
    );
    let weighted = Datum::TsQuery(TsQuery::parse("cat:A").unwrap());
    assert_eq!(
        to_hex(&TypeIo::to_binary(&weighted).unwrap()),
        "0000000101080063617400"
    );
    let conjunction = Datum::TsQuery(TsQuery::parse("cat & dog").unwrap());
    assert_eq!(
        to_hex(&TypeIo::to_binary(&conjunction).unwrap()),
        "0000000301000063617400010000646f67000202"
    );
}

#[test]
fn tsquery_binary_roundtrip_operators() {
    for text in [
        "a & b",
        "a | b",
        "!a",
        "a <-> b",
        "a <2> b",
        "a:AB* & (b | c)",
    ] {
        let datum = Datum::TsQuery(TsQuery::parse(text).unwrap());
        let bytes = TypeIo::to_binary(&datum).unwrap();
        assert_eq!(
            TypeIo::from_binary(OID_TSQUERY, &bytes).unwrap(),
            datum,
            "{text}"
        );
    }
}

#[test]
fn money_text_and_binary() {
    let datum = Datum::Money(Money::parse("$1,234.56").unwrap());
    assert_eq!(TypeIo::to_text(&datum).unwrap(), "$1,234.56");
    assert_eq!(TypeIo::from_text(OID_MONEY, "$1,234.56").unwrap(), datum);
    assert_eq!(
        to_hex(&TypeIo::to_binary(&datum).unwrap()),
        "000000000001e240"
    );
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_MONEY, &bytes).unwrap(), datum);
}

#[test]
fn xml_text_and_binary() {
    let datum = Datum::Xml(Xml::parse("<a>text</a>").unwrap());
    assert_eq!(TypeIo::to_text(&datum).unwrap(), "<a>text</a>");
    assert_eq!(
        to_hex(&TypeIo::to_binary(&datum).unwrap()),
        "3c613e746578743c2f613e"
    );
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_XML, &bytes).unwrap(), datum);
    assert!(TypeIo::from_text(OID_XML, "<a>").is_err());
}

#[test]
fn jsonpath_text_and_binary() {
    let datum = Datum::JsonPath(JsonPath::parse("$.a[0]").unwrap());
    assert_eq!(TypeIo::to_text(&datum).unwrap(), "$.a[0]");
    assert_eq!(
        to_hex(&TypeIo::to_binary(&datum).unwrap()),
        "010000020000000001610200000000"
    );
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_JSONPATH, &bytes).unwrap(), datum);
    assert!(TypeIo::from_text(OID_JSONPATH, "$.").is_err());
}

#[test]
fn jsonpath_binary_structured_roundtrip() {
    let datum = Datum::JsonPath(
        JsonPath::parse("strict $ ? (@.a[0] == 1 && @.b starts with \"x\").keyvalue()").unwrap(),
    );
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(bytes[0], 1);
    assert_eq!(bytes[1], 1);
    assert_eq!(TypeIo::from_binary(OID_JSONPATH, &bytes).unwrap(), datum);
}

#[test]
fn jsonpath_binary_rejects_invalid_version_and_truncation() {
    let datum = Datum::JsonPath(JsonPath::parse("$.a").unwrap());
    let mut bytes = TypeIo::to_binary(&datum).unwrap();
    bytes[0] = 2;
    assert!(TypeIo::from_binary(OID_JSONPATH, &bytes).is_err());
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert!(TypeIo::from_binary(OID_JSONPATH, &bytes[..bytes.len() - 1]).is_err());
}

#[test]
fn int4_multirange_binary() {
    let datum = Datum::Multirange(Box::new(MultirangeDatum::Int4("{[1,3)}".parse().unwrap())));
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(to_hex(&bytes), "0000000100000009020000000100000003");
    assert_eq!(
        TypeIo::from_binary(OID_INT4MULTIRANGE, &bytes).unwrap(),
        datum
    );
    assert_eq!(
        TypeIo::from_text(OID_INT4MULTIRANGE, &TypeIo::to_text(&datum).unwrap()).unwrap(),
        datum
    );
}

#[test]
fn multirange_binary_roundtrips() {
    let cases = [
        (
            OID_INT4MULTIRANGE,
            Datum::Multirange(Box::new(MultirangeDatum::Int4(
                "{[1,3),[5,7)}".parse().unwrap(),
            ))),
        ),
        (
            OID_INT8MULTIRANGE,
            Datum::Multirange(Box::new(MultirangeDatum::Int8(
                "{[1,3),[5,7)}".parse::<Multirange<i64>>().unwrap(),
            ))),
        ),
        (
            OID_NUMMULTIRANGE,
            Datum::Multirange(Box::new(MultirangeDatum::Numeric(
                "{[1.5,2.5),[5,7)}".parse().unwrap(),
            ))),
        ),
        (
            OID_DATEMULTIRANGE,
            Datum::Multirange(Box::new(MultirangeDatum::Date(
                "{[2024-01-01,2024-02-01)}".parse().unwrap(),
            ))),
        ),
        (
            OID_TSMULTIRANGE,
            Datum::Multirange(Box::new(MultirangeDatum::Timestamp(
                "{[\"2024-01-01 00:00:00\",\"2024-01-02 00:00:00\")}"
                    .parse()
                    .unwrap(),
            ))),
        ),
    ];
    for (oid, datum) in cases {
        let bytes = TypeIo::to_binary(&datum).unwrap();
        assert_eq!(TypeIo::from_binary(oid, &bytes).unwrap(), datum);
        let text = TypeIo::to_text(&datum).unwrap();
        assert_eq!(TypeIo::from_text(oid, &text).unwrap(), datum);
    }
}

#[test]
fn empty_multirange_binary() {
    let datum = Datum::Multirange(Box::new(MultirangeDatum::Int4(Multirange::new())));
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(to_hex(&bytes), "00000000");
    assert_eq!(
        TypeIo::from_binary(OID_INT4MULTIRANGE, &bytes).unwrap(),
        datum
    );
}

#[test]
fn array_element_oid_hint() {
    let datum = Datum::Array(vec![Datum::Null]);
    let inferred = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(&inferred[8..12], &25u32.to_be_bytes());
    let hinted = TypeIo::array_to_binary(OID_INT4, &datum).unwrap();
    assert_eq!(&hinted[8..12], &23u32.to_be_bytes());
    assert_eq!(TypeIo::array_from_binary(OID_INT4, &hinted).unwrap(), datum);
    assert!(
        TypeIo::array_to_binary(OID_INT4, &Datum::Array(vec![Datum::Text("x".to_owned())]))
            .is_err()
    );
}

#[test]
fn empty_range_equality_roundtrip() {
    let first: rusty_types::range::Int4Range = "[1,1)".parse().unwrap();
    let second: rusty_types::range::Int4Range = "empty".parse().unwrap();
    assert_eq!(first, second);
    let datum = Datum::Range(Box::new(RangeDatum::Int4(first)));
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(to_hex(&bytes), "01");
    assert_eq!(TypeIo::from_binary(OID_INT4RANGE, &bytes).unwrap(), datum);
}

#[test]
fn numeric_nan_binary() {
    let datum = Datum::Numeric(Numeric::nan());
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(to_hex(&bytes), "00000000c0000000");
    assert_eq!(TypeIo::from_binary(OID_NUMERIC, &bytes).unwrap(), datum);
    assert_eq!(TypeIo::to_text(&datum).unwrap(), "NaN");
}

#[test]
fn numeric_infinity_binary() {
    let positive = Datum::Numeric(Numeric::infinity());
    let negative = Datum::Numeric(Numeric::neg_infinity());
    assert_eq!(
        to_hex(&TypeIo::to_binary(&positive).unwrap()),
        "00000000d0000000"
    );
    assert_eq!(
        to_hex(&TypeIo::to_binary(&negative).unwrap()),
        "00000000f0000000"
    );
    assert_eq!(
        TypeIo::from_binary(OID_NUMERIC, &TypeIo::to_binary(&positive).unwrap()).unwrap(),
        positive
    );
    assert_eq!(positive.to_string(), "Infinity");
    assert_eq!(negative.to_string(), "-Infinity");
}

#[test]
fn numeric_special_text_roundtrip() {
    for value in [Numeric::nan(), Numeric::infinity(), Numeric::neg_infinity()] {
        let datum = Datum::Numeric(value);
        let text = TypeIo::to_text(&datum).unwrap();
        assert_eq!(TypeIo::from_text(OID_NUMERIC, &text).unwrap(), datum);
    }
}

#[test]
fn malformed_tsvector_binary() {
    assert!(TypeIo::from_binary(OID_TSVECTOR, &hex("00000001")).is_err());
    assert!(TypeIo::from_binary(OID_TSVECTOR, &hex("000000010000")).is_err());
}

#[test]
fn malformed_tsquery_binary() {
    assert!(TypeIo::from_binary(OID_TSQUERY, &hex("0000000109")).is_err());
    assert!(TypeIo::from_binary(OID_TSQUERY, &hex("000000010202")).is_err());
}

#[test]
fn malformed_multirange_binary() {
    assert!(TypeIo::from_binary(OID_INT4MULTIRANGE, &hex("000000010000000102")).is_err());
    assert!(TypeIo::from_binary(OID_INT4MULTIRANGE, &hex("ffffffff")).is_err());
}
