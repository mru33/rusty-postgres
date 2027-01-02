//! Integration tests for the type I/O registry and binary formats.

use rusty_types::datetime::{Date, Interval, Time, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::network::{Cidr, Inet, MacAddr};
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_BYTEA_ARRAY, OID_CIDR, OID_DATE, OID_FLOAT4, OID_FLOAT8,
    OID_INET, OID_INT2, OID_INT4, OID_INT4_ARRAY, OID_INT4RANGE, OID_INT8, OID_INTERVAL, OID_JSON,
    OID_JSONB, OID_MACADDR, OID_NUMERIC, OID_OID, OID_TEXT, OID_TEXT_ARRAY, OID_TIME,
    OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_UUID, OID_VARCHAR,
};
use rusty_types::range::{Int4Range, RangeDatum};
use rusty_types::typeio::{TypeIo, TypeIoError, decode_bytea_text};
use rusty_types::uuid::Uuid;

/// Decodes a hex string.
fn hex(text: &str) -> Vec<u8> {
    let text: String = text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    assert_eq!(text.len() % 2, 0);
    text.as_bytes()
        .chunks_exact(2)
        .map(|chunk| {
            let chunk = std::str::from_utf8(chunk).unwrap();
            u8::from_str_radix(chunk, 16).unwrap()
        })
        .collect()
}

/// Asserts a datum's binary encoding.
fn assert_binary(datum: &Datum, expected: &str) {
    assert_eq!(TypeIo::to_binary(datum).unwrap(), hex(expected));
}

/// Asserts an explicit-OID binary encoding.
fn assert_binary_oid(oid: u32, datum: &Datum, expected: &str) {
    assert_eq!(TypeIo::to_binary_oid(oid, datum).unwrap(), hex(expected));
}

#[test]
fn bool_binary() {
    assert_binary(&Datum::Bool(true), "01");
    assert_binary(&Datum::Bool(false), "00");
    assert_eq!(
        TypeIo::from_binary(OID_BOOL, &[1]).unwrap(),
        Datum::Bool(true)
    );
    assert!(TypeIo::from_binary(OID_BOOL, &[2]).is_err());
}

#[test]
fn integer_and_oid_binary() {
    assert_binary(&Datum::Int2(42), "002a");
    assert_binary(&Datum::Int4(1), "00000001");
    assert_binary(&Datum::Int8(-1), "ffffffffffffffff");
    assert_binary(&Datum::Oid(26), "0000001a");
    assert_eq!(
        TypeIo::from_binary(OID_INT4, &hex("fffffffe")).unwrap(),
        Datum::Int4(-2)
    );
    assert_eq!(
        TypeIo::from_binary(OID_OID, &hex("0000001a")).unwrap(),
        Datum::Oid(26)
    );
}

#[test]
fn float_binary() {
    assert_binary(&Datum::Float4(1.5), "3fc00000");
    assert_binary(&Datum::Float8(1.5), "3ff8000000000000");
    assert_eq!(
        TypeIo::from_binary(OID_FLOAT8, &hex("bff0000000000000")).unwrap(),
        Datum::Float8(-1.0)
    );
}

#[test]
fn numeric_binary_known_sequences() {
    assert_binary(
        &Datum::Numeric("123.45".parse().unwrap()),
        "0002000000000002007b1194",
    );
    assert_binary(
        &Datum::Numeric("1.5".parse().unwrap()),
        "000200000000000100011388",
    );
    assert_binary(
        &Datum::Numeric("-0.0015".parse().unwrap()),
        "0001ffff40000004000f",
    );
    assert_binary(&Datum::Numeric(Numeric::zero()), "0000000000000000");
}

#[test]
fn numeric_binary_roundtrips() {
    for text in [
        "0",
        "0.00",
        "1",
        "-1",
        "123.45",
        "0.0001",
        "10000",
        "-999999.999",
    ] {
        let value = Datum::Numeric(text.parse::<Numeric>().unwrap());
        let bytes = TypeIo::to_binary(&value).unwrap();
        let decoded = TypeIo::from_binary(OID_NUMERIC, &bytes).unwrap();
        assert_eq!(decoded, value, "roundtrip {text}");
    }
}

#[test]
fn text_binary_is_raw_utf8() {
    let datum = Datum::Text("héllo".to_owned());
    assert_binary_oid(OID_TEXT, &datum, "68c3a96c6c6f");
    assert_binary_oid(OID_VARCHAR, &datum, "68c3a96c6c6f");
    assert_binary_oid(OID_BPCHAR, &datum, "68c3a96c6c6f");
    assert_eq!(
        TypeIo::from_binary(OID_TEXT, "héllo".as_bytes()).unwrap(),
        datum
    );
}

#[test]
fn bytea_binary_is_raw() {
    assert_binary(&Datum::Bytea(vec![0xde, 0xad, 0xbe, 0xef]), "deadbeef");
    assert_eq!(
        TypeIo::from_binary(OID_BYTEA, &hex("00ff10")).unwrap(),
        Datum::Bytea(vec![0, 255, 16])
    );
}

#[test]
fn bytea_text_decoding_matches_postgres() {
    let cases: &[(&str, &[u8])] = &[
        ("", b""),
        ("\\x", b""),
        ("\\x \t\n\r", b""),
        ("\\x 00ff\t41\n42\r ", b"\0\xffAB"),
        ("  raw text  ", b"  raw text  "),
        ("é", "é".as_bytes()),
        (r"\000\377\\AB ", b"\0\xff\\AB "),
        (r"\0000\3777", b"\x000\xff7"),
    ];
    for (input, expected) in cases {
        assert_eq!(
            TypeIo::from_text(OID_BYTEA, input).unwrap(),
            Datum::Bytea(expected.to_vec()),
            "{input:?}"
        );
    }
    assert_eq!(
        decode_bytea_text(&[0xff, b'\\', b'\\', 0x80]).unwrap(),
        vec![0xff, b'\\', 0x80]
    );

    for (input, code) in [
        ("\\x0", "22023"),
        ("\\x0 0", "22023"),
        ("\\xGG", "22023"),
        ("\\x00\u{b}", "22023"),
        (r"\q", "22P02"),
        (r"\1", "22P02"),
        (r"\12", "22P02"),
        (r"\400", "22P02"),
        (r"\777", "22P02"),
        ("\\", "22P02"),
        ("bad\0text", "22021"),
    ] {
        assert_eq!(
            TypeIo::from_text(OID_BYTEA, input).unwrap_err().sqlstate(),
            code,
            "{input:?}"
        );
    }
}

#[test]
fn bytea_text_array_uses_bytea_input_parser() {
    let datum = TypeIo::from_text(OID_BYTEA_ARRAY, r#"{"\\x00ff","\\377",NULL,""}"#).unwrap();
    assert_eq!(
        datum,
        Datum::Array(vec![
            Datum::Bytea(vec![0, 255]),
            Datum::Bytea(vec![255]),
            Datum::Null,
            Datum::Bytea(vec![]),
        ])
    );
    assert_eq!(
        TypeIo::from_text(OID_BYTEA_ARRAY, r#"{"\\x0"}"#)
            .unwrap_err()
            .sqlstate(),
        "22023"
    );
}

#[test]
fn bytea_escape_accepts_exactly_the_byte_sized_octal_range() {
    let escaped: String = (0u16..=255).map(|byte| format!("\\{byte:03o}")).collect();
    assert_eq!(
        decode_bytea_text(escaped.as_bytes()).unwrap(),
        (0u8..=255).collect::<Vec<_>>()
    );
    for value in 256..=511 {
        let invalid = format!("\\{value:03o}");
        assert_eq!(
            decode_bytea_text(invalid.as_bytes())
                .unwrap_err()
                .sqlstate(),
            "22P02"
        );
    }
}

#[test]
fn date_and_time_binary() {
    assert_binary(&Datum::Date(Date::POSTGRES_EPOCH), "00000000");
    assert_binary(&Datum::Time(Time::MIDNIGHT), "0000000000000000");
    let date = Date::from_ymd(2024, 2, 29).unwrap();
    let bytes = TypeIo::to_binary(&Datum::Date(date)).unwrap();
    assert_eq!(
        TypeIo::from_binary(OID_DATE, &bytes).unwrap(),
        Datum::Date(date)
    );
    let time = Time::from_hms_micro(4, 5, 6, 789_000).unwrap();
    let bytes = TypeIo::to_binary(&Datum::Time(time)).unwrap();
    assert_eq!(
        TypeIo::from_binary(OID_TIME, &bytes).unwrap(),
        Datum::Time(time)
    );
}

#[test]
fn timestamp_binary() {
    assert_binary(
        &Datum::Timestamp(Timestamp::POSTGRES_EPOCH),
        "0000000000000000",
    );
    assert_binary(
        &Datum::Timestamp(Timestamp::from_micros(-1)),
        "ffffffffffffffff",
    );
    let value = Timestamp::from_micros(1_234_567);
    let bytes = TypeIo::to_binary(&Datum::Timestamp(value)).unwrap();
    assert_eq!(
        TypeIo::from_binary(OID_TIMESTAMP, &bytes).unwrap(),
        Datum::Timestamp(value)
    );
    let tz = TimestampTz::from_micros(1_234_567);
    let bytes = TypeIo::to_binary(&Datum::TimestampTz(tz)).unwrap();
    assert_eq!(
        TypeIo::from_binary(OID_TIMESTAMPTZ, &bytes).unwrap(),
        Datum::TimestampTz(tz)
    );
}

#[test]
fn interval_binary() {
    let value = Interval::new(0, 1, 7_384_000_000);
    assert_binary(&Datum::Interval(value), "00000001b81ee6000000000100000000");
    let bytes = TypeIo::to_binary(&Datum::Interval(value)).unwrap();
    assert_eq!(
        TypeIo::from_binary(OID_INTERVAL, &bytes).unwrap(),
        Datum::Interval(value)
    );
}

#[test]
fn uuid_binary() {
    let uuid = Uuid::parse("550e8400-e29b-41d4-a716-446655440000").unwrap();
    assert_binary(&Datum::Uuid(uuid), "550e8400e29b41d4a716446655440000");
    assert_eq!(
        TypeIo::from_binary(OID_UUID, &hex("550e8400e29b41d4a716446655440000")).unwrap(),
        Datum::Uuid(uuid)
    );
}

#[test]
fn json_binary_is_text() {
    let datum = Datum::Json(r#"{"a":1}"#.to_owned());
    assert_binary(&datum, "7b2261223a317d");
    assert_eq!(TypeIo::from_binary(OID_JSON, br#"{"a":1}"#).unwrap(), datum);
}

#[test]
fn jsonb_binary_tree() {
    let datum = Datum::Jsonb(r#"{"a": 1}"#.to_owned());
    assert_binary(&datum, "011000000120000001613000000a00010000000000000001");
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_JSONB, &bytes).unwrap(), datum);
}

#[test]
fn jsonb_binary_nested_roundtrip() {
    let text = r#"{"b":[1,true,null,"x"],"a":{"c":-2.5}}"#;
    let datum = Datum::Jsonb(text.to_owned());
    let bytes = TypeIo::to_binary(&datum).unwrap();
    let decoded = TypeIo::from_binary(OID_JSONB, &bytes).unwrap();
    assert_eq!(
        decoded,
        Datum::Jsonb(r#"{"a": {"c": -2.5}, "b": [1, true, null, "x"]}"#.to_owned())
    );
}

#[test]
fn inet_and_cidr_binary() {
    let inet: Inet = "192.168.1.5/24".parse().unwrap();
    assert_binary(&Datum::Inet(inet), "02180004c0a80105");
    let cidr: Cidr = "192.168.1.0/24".parse().unwrap();
    assert_binary(&Datum::Cidr(cidr), "02180104c0a80100");
    assert_eq!(
        TypeIo::from_binary(OID_INET, &hex("02180004c0a80105")).unwrap(),
        Datum::Inet(inet)
    );
    assert_eq!(
        TypeIo::from_binary(OID_CIDR, &hex("02180104c0a80100")).unwrap(),
        Datum::Cidr(cidr)
    );
    let v6: Inet = "2001:db8::1/64".parse().unwrap();
    let bytes = TypeIo::to_binary(&Datum::Inet(v6)).unwrap();
    assert_eq!(
        TypeIo::from_binary(OID_INET, &bytes).unwrap(),
        Datum::Inet(v6)
    );
}

#[test]
fn macaddr_binary() {
    let mac: MacAddr = "08:00:2b:01:02:03".parse().unwrap();
    assert_binary(&Datum::MacAddr(mac), "08002b010203");
    assert_eq!(
        TypeIo::from_binary(OID_MACADDR, &hex("08002b010203")).unwrap(),
        Datum::MacAddr(mac)
    );
}

#[test]
fn int4range_binary() {
    let range: Int4Range = "[1,3)".parse().unwrap();
    assert_binary(
        &Datum::Range(Box::new(RangeDatum::Int4(range))),
        "020000000100000003",
    );
}

#[test]
fn range_binary_empty_and_unbounded() {
    let empty: Int4Range = "empty".parse().unwrap();
    assert_binary(&Datum::Range(Box::new(RangeDatum::Int4(empty))), "01");
    let upper: Int4Range = "(,5]".parse().unwrap();
    assert_binary(
        &Datum::Range(Box::new(RangeDatum::Int4(upper))),
        "0c00000005",
    );
    let unbounded: Int4Range = "(,)".parse().unwrap();
    assert_binary(&Datum::Range(Box::new(RangeDatum::Int4(unbounded))), "18");
}

#[test]
fn range_binary_roundtrips() {
    let ranges = [
        Datum::Range(Box::new(RangeDatum::Int4("[1,3)".parse().unwrap()))),
        Datum::Range(Box::new(RangeDatum::Int8("[-5,10]".parse().unwrap()))),
        Datum::Range(Box::new(RangeDatum::Date(
            "[2024-01-01,2024-02-01)".parse().unwrap(),
        ))),
        Datum::Range(Box::new(RangeDatum::Timestamp(
            "[\"2024-01-01 00:00:00\",\"2024-01-02 00:00:00\")"
                .parse()
                .unwrap(),
        ))),
    ];
    for datum in ranges {
        let bytes = TypeIo::to_binary(&datum).unwrap();
        let oid = datum.type_oid();
        assert_eq!(TypeIo::from_binary(oid, &bytes).unwrap(), datum);
    }
}

#[test]
fn array_binary_with_null() {
    let datum = Datum::Array(vec![Datum::Int4(1), Datum::Null]);
    assert_binary_oid(
        OID_INT4_ARRAY,
        &datum,
        "00000001000000010000001700000002000000010000000400000001ffffffff",
    );
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_INT4_ARRAY, &bytes).unwrap(), datum);
}

#[test]
fn array_binary_multidimensional() {
    let datum = Datum::Array(vec![
        Datum::Array(vec![Datum::Int4(1), Datum::Null]),
        Datum::Array(vec![Datum::Int4(3), Datum::Int4(4)]),
    ]);
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_INT4_ARRAY, &bytes).unwrap(), datum);
    let header = &bytes[..20];
    assert_eq!(&header[..4], &2i32.to_be_bytes());
    assert_eq!(&header[4..8], &1i32.to_be_bytes());
}

#[test]
fn array_binary_empty() {
    let datum = Datum::Array(Vec::new());
    let bytes = TypeIo::to_binary(&datum).unwrap();
    assert_eq!(TypeIo::from_binary(OID_TEXT_ARRAY, &bytes).unwrap(), datum);
    assert_eq!(bytes, hex("000000000000000000000019"));
}

#[test]
fn text_array_parsing() {
    let datum = TypeIo::from_text(OID_TEXT_ARRAY, r#"{"a,b",NULL,"c\"d"}"#).unwrap();
    assert_eq!(
        datum,
        Datum::Array(vec![
            Datum::Text("a,b".to_owned()),
            Datum::Null,
            Datum::Text("c\"d".to_owned()),
        ])
    );
    assert_eq!(TypeIo::to_text(&datum).unwrap(), r#"{"a,b",NULL,"c\"d"}"#);
}

#[test]
fn binary_roundtrip_all_primitive_types() {
    let cases = vec![
        (OID_BOOL, Datum::Bool(true)),
        (OID_INT2, Datum::Int2(-7)),
        (OID_INT4, Datum::Int4(123)),
        (OID_INT8, Datum::Int8(-9_000)),
        (OID_OID, Datum::Oid(42)),
        (OID_FLOAT4, Datum::Float4(-1.25)),
        (OID_FLOAT8, Datum::Float8(2.5)),
        (OID_NUMERIC, Datum::Numeric("-12.340".parse().unwrap())),
        (OID_TEXT, Datum::Text("text".to_owned())),
        (OID_VARCHAR, Datum::Text("varchar".to_owned())),
        (OID_BPCHAR, Datum::Text("char".to_owned())),
        (OID_BYTEA, Datum::Bytea(vec![0, 1, 255])),
        (OID_DATE, Datum::Date(Date::from_ymd(1969, 12, 31).unwrap())),
        (
            OID_TIME,
            Datum::Time(Time::from_hms_micro(23, 59, 59, 999_999).unwrap()),
        ),
        (OID_TIMESTAMP, Datum::Timestamp(Timestamp::from_micros(-1))),
        (
            OID_TIMESTAMPTZ,
            Datum::TimestampTz(TimestampTz::from_micros(-1)),
        ),
        (
            OID_INTERVAL,
            Datum::Interval(Interval::new(-1, -2, -3_000_000)),
        ),
        (OID_UUID, Datum::Uuid(Uuid::NIL)),
        (OID_JSON, Datum::Json("[1,2]".to_owned())),
        (OID_JSONB, Datum::Jsonb("{\"a\": [1, 2]}".to_owned())),
        (OID_INET, Datum::Inet("10.0.0.1/8".parse().unwrap())),
        (OID_CIDR, Datum::Cidr("10.0.0.0/8".parse().unwrap())),
        (
            OID_MACADDR,
            Datum::MacAddr("08:00:2b:01:02:03".parse().unwrap()),
        ),
    ];
    for (oid, datum) in cases {
        let bytes = TypeIo::to_binary_oid(oid, &datum).unwrap();
        let decoded = TypeIo::from_binary(oid, &bytes).unwrap();
        assert_eq!(decoded, datum, "binary roundtrip for OID {oid}");
    }
}

#[test]
fn text_roundtrip_all_types() {
    let cases = vec![
        (OID_BOOL, Datum::Bool(false)),
        (OID_INT2, Datum::Int2(7)),
        (OID_INT4, Datum::Int4(7)),
        (OID_INT8, Datum::Int8(7)),
        (OID_OID, Datum::Oid(7)),
        (OID_FLOAT4, Datum::Float4(1.5)),
        (OID_FLOAT8, Datum::Float8(1.5)),
        (OID_NUMERIC, Datum::Numeric("123.45".parse().unwrap())),
        (OID_TEXT, Datum::Text("hello".to_owned())),
        (OID_VARCHAR, Datum::Text("hello".to_owned())),
        (OID_BPCHAR, Datum::Text("hello".to_owned())),
        (OID_BYTEA, Datum::Bytea(vec![0xde, 0xad])),
        (OID_DATE, Datum::Date(Date::from_ymd(2024, 2, 29).unwrap())),
        (
            OID_TIME,
            Datum::Time(Time::from_hms_micro(1, 2, 3, 400_000).unwrap()),
        ),
        (OID_TIMESTAMP, Datum::Timestamp(Timestamp::from_micros(123))),
        (
            OID_TIMESTAMPTZ,
            Datum::TimestampTz(TimestampTz::from_micros(123)),
        ),
        (
            OID_INTERVAL,
            Datum::Interval(Interval::new(1, 2, 3_000_000)),
        ),
        (OID_UUID, Datum::Uuid(Uuid::NIL)),
        (OID_JSON, Datum::Json("{\"a\":1}".to_owned())),
        (OID_JSONB, Datum::Jsonb("{\"a\": 1}".to_owned())),
        (OID_INET, Datum::Inet("192.168.1.5".parse().unwrap())),
        (OID_CIDR, Datum::Cidr("192.168.1.0/24".parse().unwrap())),
        (
            OID_MACADDR,
            Datum::MacAddr("08:00:2b:01:02:03".parse().unwrap()),
        ),
        (
            OID_INT4RANGE,
            Datum::Range(Box::new(RangeDatum::Int4("[1,3)".parse().unwrap()))),
        ),
        (
            OID_INT4_ARRAY,
            Datum::Array(vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)]),
        ),
    ];
    for (oid, datum) in cases {
        let text = TypeIo::to_text(&datum).unwrap();
        let parsed = TypeIo::from_text(oid, &text).unwrap();
        assert_eq!(parsed, datum, "text roundtrip for OID {oid}: {text}");
    }
}

#[test]
fn numeric_typmod_in_and_out() {
    let typmod = TypeIo::typmod_in(OID_NUMERIC, &["10", "2"]).unwrap();
    assert_eq!(typmod, ((10 << 16) | 2) + 4);
    assert_eq!(TypeIo::typmod_out(OID_NUMERIC, typmod).unwrap(), "(10,2)");
    assert_eq!(TypeIo::typmod_out(OID_NUMERIC, -1).unwrap(), "");
    assert!(TypeIo::typmod_in(OID_NUMERIC, &["0", "2"]).is_err());
    assert!(TypeIo::typmod_in(OID_NUMERIC, &["5", "6"]).is_err());
}

#[test]
fn numeric_typmod_rounding_and_overflow() {
    let typmod = TypeIo::typmod_in(OID_NUMERIC, &["10", "2"]).unwrap();
    let value = TypeIo::from_text_typmod(OID_NUMERIC, "123.456", Some(typmod)).unwrap();
    assert_eq!(value, Datum::Numeric("123.46".parse().unwrap()));
    let typmod = TypeIo::typmod_in(OID_NUMERIC, &["4", "2"]).unwrap();
    let error = TypeIo::from_text_typmod(OID_NUMERIC, "999.99", Some(typmod)).unwrap_err();
    assert_eq!(error.sqlstate(), "22003");
}

#[test]
fn varchar_typmod_validation_and_truncation() {
    let typmod = TypeIo::typmod_in(OID_VARCHAR, &["3"]).unwrap();
    assert_eq!(typmod, 7);
    let error = TypeIo::from_text_typmod(OID_VARCHAR, "abcd", Some(typmod)).unwrap_err();
    assert_eq!(error.sqlstate(), "22001");
    assert_eq!(
        TypeIo::coerce_typmod(OID_VARCHAR, Datum::Text("abcd".to_owned()), Some(typmod)).unwrap(),
        Datum::Text("abc".to_owned())
    );
}

#[test]
fn bpchar_typmod_padding_and_validation() {
    let typmod = TypeIo::typmod_in(OID_BPCHAR, &["3"]).unwrap();
    assert_eq!(
        TypeIo::from_text_typmod(OID_BPCHAR, "ab", Some(typmod)).unwrap(),
        Datum::Text("ab ".to_owned())
    );
    let error = TypeIo::from_text_typmod(OID_BPCHAR, "abcd", Some(typmod)).unwrap_err();
    assert_eq!(error.sqlstate(), "22001");
    assert_eq!(
        TypeIo::coerce_typmod(OID_BPCHAR, Datum::Text("abcd".to_owned()), Some(typmod)).unwrap(),
        Datum::Text("abc".to_owned())
    );
}

#[test]
fn timestamp_typmod_rounding() {
    let typmod = TypeIo::typmod_in(OID_TIMESTAMP, &["3"]).unwrap();
    let value =
        TypeIo::from_text_typmod(OID_TIMESTAMP, "2024-01-01 00:00:00.1236", Some(typmod)).unwrap();
    assert_eq!(
        value,
        Datum::Timestamp("2024-01-01 00:00:00.124".parse().unwrap())
    );
    let negative =
        TypeIo::from_text_typmod(OID_TIMESTAMP, "1999-12-31 23:59:59.9996", Some(typmod)).unwrap();
    assert_eq!(
        negative,
        Datum::Timestamp("2000-01-01 00:00:00".parse().unwrap())
    );
    assert!(TypeIo::typmod_in(OID_TIMESTAMP, &["7"]).is_err());
}

#[test]
fn interval_typmod_fields() {
    let typmod = TypeIo::typmod_in(OID_INTERVAL, &["day", "to", "second", "3"]).unwrap();
    assert_eq!(
        TypeIo::typmod_out(OID_INTERVAL, typmod).unwrap(),
        "day to second(3)"
    );
    let value =
        TypeIo::from_text_typmod(OID_INTERVAL, "1 mon 2 days 03:04:05.6789", Some(typmod)).unwrap();
    assert_eq!(value, Datum::Interval(Interval::new(0, 2, 11_045_679_000)));
}

#[test]
fn unknown_oid_errors() {
    let error = TypeIo::from_text(99_999, "x").unwrap_err();
    assert_eq!(error.sqlstate(), "42704");
    assert!(error.to_string().contains("99999"));
    let error = TypeIo::from_binary(99_999, &[]).unwrap_err();
    assert_eq!(error.sqlstate(), "42704");
}

#[test]
fn malformed_binary_errors() {
    let error = TypeIo::from_binary(OID_INT4, &hex("000000")).unwrap_err();
    assert_eq!(error.sqlstate(), "22P02");
    let error = TypeIo::from_binary(OID_INT4, &hex("0000000001")).unwrap_err();
    assert_eq!(error.sqlstate(), "22P02");
    let error = TypeIo::from_binary(OID_JSONB, &[2]).unwrap_err();
    assert_eq!(error.sqlstate(), "22P02");
}

#[test]
fn invalid_text_errors() {
    assert_eq!(
        TypeIo::from_text(OID_INT4, "abc").unwrap_err().sqlstate(),
        "22P02"
    );
    assert_eq!(
        TypeIo::from_text(OID_INT2, "99999").unwrap_err().sqlstate(),
        "22003"
    );
    assert_eq!(
        TypeIo::from_text(OID_BOOL, "maybe").unwrap_err().sqlstate(),
        "22P02"
    );
}

#[test]
fn type_io_error_is_std_error() {
    let error: Box<dyn std::error::Error> = Box::new(TypeIoError::new("22003", "overflow"));
    assert_eq!(error.to_string(), "overflow");
}

#[test]
fn integer_text_accepts_underscore_separators() {
    assert_eq!(TypeIo::from_text(OID_INT2, "1_000").unwrap(), Datum::Int2(1000));
    assert_eq!(TypeIo::from_text(OID_INT4, "1_000_000").unwrap(), Datum::Int4(1_000_000));
    assert_eq!(
        TypeIo::from_text(OID_INT8, "9_223_372_036_854_775_807").unwrap(),
        Datum::Int8(i64::MAX)
    );
    assert_eq!(TypeIo::from_text(OID_INT4, "-1_0").unwrap(), Datum::Int4(-10));
    assert_eq!(TypeIo::from_text(OID_INT4, "+1_0").unwrap(), Datum::Int4(10));
    assert_eq!(TypeIo::from_text(OID_INT4, "  1_000  ").unwrap(), Datum::Int4(1000));
}

#[test]
fn integer_text_rejects_invalid_underscore_separators() {
    for input in ["_100", "100_", "+_100", "1__000", "1_"] {
        let error = TypeIo::from_text(OID_INT4, input).unwrap_err();
        assert_eq!(error.sqlstate(), "22P02", "{input}");
    }
}

#[test]
fn numeric_text_accepts_underscore_separators() {
    assert_eq!(
        TypeIo::from_text(OID_NUMERIC, "1_234.567_89").unwrap(),
        Datum::Numeric("1234.56789".parse().unwrap())
    );
    assert_eq!(
        TypeIo::from_text(OID_NUMERIC, "-1_2.3_4").unwrap(),
        Datum::Numeric("-12.34".parse().unwrap())
    );
    assert_eq!(
        TypeIo::from_text(OID_NUMERIC, "1_2e1_0").unwrap(),
        Datum::Numeric("120000000000".parse().unwrap())
    );
}

#[test]
fn numeric_text_rejects_invalid_underscore_separators() {
    for input in ["_1.2", "1._2", "1_.2", "1.2_", "1__2", "1e_10", "1e10_"] {
        let error = TypeIo::from_text(OID_NUMERIC, input).unwrap_err();
        assert_eq!(error.sqlstate(), "22P02", "{input}");
    }
}
