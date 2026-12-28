//! Integration tests for PostgreSQL type binary receive and send functions.

use rusty_funcs::{FuncError, Registry};
use rusty_types::datetime::{Date, Interval, Time, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::network::{Inet, MacAddr};
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BOX, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CID, OID_CIDR, OID_CIRCLE,
    OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT2VECTOR, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_JSON, OID_JSONB, OID_JSONPATH, OID_LINE, OID_LSEG, OID_MACADDR, OID_MACADDR8,
    OID_MONEY, OID_NAME, OID_NUMERIC, OID_OID, OID_OIDVECTOR, OID_PATH, OID_PG_LSN, OID_POINT,
    OID_POLYGON, OID_REGCLASS, OID_REGNAMESPACE, OID_REGPROC, OID_REGROLE, OID_REGTYPE, OID_TEXT,
    OID_TID, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSQUERY, OID_TSVECTOR,
    OID_UUID, OID_VARBIT, OID_VARCHAR, OID_XID, OID_XID8, OID_XML,
};
use rusty_types::uuid::Uuid;

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

/// Every registered `(name, argument OID, result OID)` signature.
const REGISTERED: &[(&str, u32, u32)] = &[
    ("boolrecv", OID_BYTEA, OID_BOOL),
    ("boolsend", OID_BOOL, OID_BYTEA),
    ("int2recv", OID_BYTEA, OID_INT2),
    ("int2send", OID_INT2, OID_BYTEA),
    ("int4recv", OID_BYTEA, OID_INT4),
    ("int4send", OID_INT4, OID_BYTEA),
    ("int8recv", OID_BYTEA, OID_INT8),
    ("int8send", OID_INT8, OID_BYTEA),
    ("oidrecv", OID_BYTEA, OID_OID),
    ("oidsend", OID_OID, OID_BYTEA),
    ("tidrecv", OID_BYTEA, OID_TID),
    ("tidsend", OID_TID, OID_BYTEA),
    ("xidrecv", OID_BYTEA, OID_XID),
    ("xidsend", OID_XID, OID_BYTEA),
    ("xid8recv", OID_BYTEA, OID_XID8),
    ("xid8send", OID_XID8, OID_BYTEA),
    ("cidrecv", OID_BYTEA, OID_CID),
    ("cidsend", OID_CID, OID_BYTEA),
    ("int2vectorrecv", OID_BYTEA, OID_INT2VECTOR),
    ("int2vectorsend", OID_INT2VECTOR, OID_BYTEA),
    ("oidvectorrecv", OID_BYTEA, OID_OIDVECTOR),
    ("oidvectorsend", OID_OIDVECTOR, OID_BYTEA),
    ("float4recv", OID_BYTEA, OID_FLOAT4),
    ("float4send", OID_FLOAT4, OID_BYTEA),
    ("float8recv", OID_BYTEA, OID_FLOAT8),
    ("float8send", OID_FLOAT8, OID_BYTEA),
    ("numeric_recv", OID_BYTEA, OID_NUMERIC),
    ("numeric_send", OID_NUMERIC, OID_BYTEA),
    ("textrecv", OID_BYTEA, OID_TEXT),
    ("textsend", OID_TEXT, OID_BYTEA),
    ("varcharrecv", OID_BYTEA, OID_VARCHAR),
    ("varcharsend", OID_TEXT, OID_BYTEA),
    ("bpcharrecv", OID_BYTEA, OID_BPCHAR),
    ("bpcharsend", OID_TEXT, OID_BYTEA),
    ("namerecv", OID_BYTEA, OID_NAME),
    ("namesend", OID_TEXT, OID_BYTEA),
    ("charrecv", OID_BYTEA, OID_CHAR),
    ("charsend", OID_TEXT, OID_BYTEA),
    ("bytearecv", OID_BYTEA, OID_BYTEA),
    ("byteasend", OID_BYTEA, OID_BYTEA),
    ("date_recv", OID_BYTEA, OID_DATE),
    ("date_send", OID_DATE, OID_BYTEA),
    ("time_recv", OID_BYTEA, OID_TIME),
    ("time_send", OID_TIME, OID_BYTEA),
    ("timetz_recv", OID_BYTEA, OID_TIMETZ),
    ("timetz_send", OID_TIMETZ, OID_BYTEA),
    ("timestamp_recv", OID_BYTEA, OID_TIMESTAMP),
    ("timestamp_send", OID_TIMESTAMP, OID_BYTEA),
    ("timestamptz_recv", OID_BYTEA, OID_TIMESTAMPTZ),
    ("timestamptz_send", OID_TIMESTAMPTZ, OID_BYTEA),
    ("interval_recv", OID_BYTEA, OID_INTERVAL),
    ("interval_send", OID_INTERVAL, OID_BYTEA),
    ("uuid_recv", OID_BYTEA, OID_UUID),
    ("uuid_send", OID_UUID, OID_BYTEA),
    ("json_recv", OID_BYTEA, OID_JSON),
    ("json_send", OID_JSON, OID_BYTEA),
    ("jsonb_recv", OID_BYTEA, OID_JSONB),
    ("jsonb_send", OID_JSONB, OID_BYTEA),
    ("inet_recv", OID_BYTEA, OID_INET),
    ("inet_send", OID_INET, OID_BYTEA),
    ("cidr_recv", OID_BYTEA, OID_CIDR),
    ("cidr_send", OID_CIDR, OID_BYTEA),
    ("macaddr_recv", OID_BYTEA, OID_MACADDR),
    ("macaddr_send", OID_MACADDR, OID_BYTEA),
    ("macaddr8_recv", OID_BYTEA, OID_MACADDR8),
    ("macaddr8_send", OID_MACADDR8, OID_BYTEA),
    ("bit_recv", OID_BYTEA, OID_BIT),
    ("bit_send", OID_BIT, OID_BYTEA),
    ("varbit_recv", OID_BYTEA, OID_VARBIT),
    ("varbit_send", OID_VARBIT, OID_BYTEA),
    ("point_recv", OID_BYTEA, OID_POINT),
    ("point_send", OID_POINT, OID_BYTEA),
    ("line_recv", OID_BYTEA, OID_LINE),
    ("line_send", OID_LINE, OID_BYTEA),
    ("lseg_recv", OID_BYTEA, OID_LSEG),
    ("lseg_send", OID_LSEG, OID_BYTEA),
    ("box_recv", OID_BYTEA, OID_BOX),
    ("box_send", OID_BOX, OID_BYTEA),
    ("path_recv", OID_BYTEA, OID_PATH),
    ("path_send", OID_PATH, OID_BYTEA),
    ("poly_recv", OID_BYTEA, OID_POLYGON),
    ("poly_send", OID_POLYGON, OID_BYTEA),
    ("circle_recv", OID_BYTEA, OID_CIRCLE),
    ("circle_send", OID_CIRCLE, OID_BYTEA),
    ("pg_lsn_recv", OID_BYTEA, OID_PG_LSN),
    ("pg_lsn_send", OID_PG_LSN, OID_BYTEA),
    ("regclassrecv", OID_BYTEA, OID_REGCLASS),
    ("regclasssend", OID_REGCLASS, OID_BYTEA),
    ("regtyperecv", OID_BYTEA, OID_REGTYPE),
    ("regtypesend", OID_REGTYPE, OID_BYTEA),
    ("regprocrecv", OID_BYTEA, OID_REGPROC),
    ("regprocsend", OID_REGPROC, OID_BYTEA),
    ("regnamespacerecv", OID_BYTEA, OID_REGNAMESPACE),
    ("regnamespacesend", OID_REGNAMESPACE, OID_BYTEA),
    ("regrolerecv", OID_BYTEA, OID_REGROLE),
    ("regrolesend", OID_REGROLE, OID_BYTEA),
    ("tsvectorrecv", OID_BYTEA, OID_TSVECTOR),
    ("tsvectorsend", OID_TSVECTOR, OID_BYTEA),
    ("tsqueryrecv", OID_BYTEA, OID_TSQUERY),
    ("tsquerysend", OID_TSQUERY, OID_BYTEA),
    ("cash_recv", OID_BYTEA, OID_MONEY),
    ("cash_send", OID_MONEY, OID_BYTEA),
    ("xml_recv", OID_BYTEA, OID_XML),
    ("xml_send", OID_XML, OID_BYTEA),
    ("jsonpath_recv", OID_BYTEA, OID_JSONPATH),
    ("jsonpath_send", OID_JSONPATH, OID_BYTEA),
];

#[test]
fn every_typeio_function_is_registered() {
    let registry = Registry::bootstrap();
    for &(name, arg_oid, ret_oid) in REGISTERED {
        let def = registry
            .lookup(name, &[arg_oid])
            .unwrap_or_else(|error| panic!("lookup {name}: {error}"));
        assert_eq!(def.name, name, "{name}");
        assert_eq!(def.args, &[arg_oid], "{name}");
        assert_eq!(def.ret, ret_oid, "{name}");
    }
}

#[test]
fn int4_send_and_recv() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "int4send", &[Datum::Int4(258)]),
        Datum::Bytea(vec![0, 0, 1, 2])
    );
    assert_eq!(
        call(&registry, "int4recv", &[Datum::Bytea(vec![0, 0, 1, 2])]),
        Datum::Int4(258)
    );
    assert_eq!(
        call(&registry, "int4send", &[Datum::Int4(-2)]),
        Datum::Bytea(vec![0xff, 0xff, 0xff, 0xfe])
    );
    assert_eq!(
        call(
            &registry,
            "int4recv",
            &[Datum::Bytea(vec![0xff, 0xff, 0xff, 0xfe])]
        ),
        Datum::Int4(-2)
    );
}

#[test]
fn bool_send_and_recv() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "boolsend", &[Datum::Bool(true)]),
        Datum::Bytea(vec![1])
    );
    assert_eq!(
        call(&registry, "boolsend", &[Datum::Bool(false)]),
        Datum::Bytea(vec![0])
    );
    assert_eq!(
        call(&registry, "boolrecv", &[Datum::Bytea(vec![1])]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "boolrecv", &[Datum::Bytea(vec![0])]),
        Datum::Bool(false)
    );
}

#[test]
fn float4_and_float8_roundtrip() {
    let registry = Registry::bootstrap();
    for value in [1.5f32, -2.25, 0.0, f32::MAX] {
        let encoded = call(&registry, "float4send", &[Datum::Float4(value)]);
        assert!(matches!(encoded, Datum::Bytea(_)));
        assert_eq!(
            call(&registry, "float4recv", &[encoded]),
            Datum::Float4(value)
        );
    }
    for value in [1.5f64, -2.25, 0.0, f64::MAX] {
        let encoded = call(&registry, "float8send", &[Datum::Float8(value)]);
        assert!(matches!(encoded, Datum::Bytea(_)));
        assert_eq!(
            call(&registry, "float8recv", &[encoded]),
            Datum::Float8(value)
        );
    }
}

#[test]
fn timestamp_and_timestamptz_roundtrip() {
    let registry = Registry::bootstrap();
    let timestamp = Timestamp::from_micros(1_234_567);
    let encoded = call(&registry, "timestamp_send", &[Datum::Timestamp(timestamp)]);
    assert_eq!(
        call(&registry, "timestamp_recv", &[encoded]),
        Datum::Timestamp(timestamp)
    );

    let timestamptz = TimestampTz::from_micros(-9_876_543);
    let encoded = call(
        &registry,
        "timestamptz_send",
        &[Datum::TimestampTz(timestamptz)],
    );
    assert_eq!(
        call(&registry, "timestamptz_recv", &[encoded]),
        Datum::TimestampTz(timestamptz)
    );
}

#[test]
fn text_send_and_recv() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "textsend", &[Datum::Text("hello".to_owned())]),
        Datum::Bytea(b"hello".to_vec())
    );
    assert_eq!(
        call(&registry, "textrecv", &[Datum::Bytea(b"hello".to_vec())]),
        Datum::Text("hello".to_owned())
    );
    assert_eq!(
        call(
            &registry,
            "textrecv",
            &[Datum::Bytea("héllo".as_bytes().to_vec())]
        ),
        Datum::Text("héllo".to_owned())
    );
}

#[test]
fn text_backed_type_names_use_text_argument() {
    let registry = Registry::bootstrap();
    for name in ["varcharsend", "bpcharsend"] {
        let encoded = call(&registry, name, &[Datum::Text("abc".to_owned())]);
        assert_eq!(encoded, Datum::Bytea(b"abc".to_vec()), "{name}");
    }
    assert_eq!(
        call(&registry, "varcharrecv", &[Datum::Bytea(b"abc".to_vec())]),
        Datum::Text("abc".to_owned())
    );
    assert_eq!(
        call(&registry, "bpcharrecv", &[Datum::Bytea(b"abc".to_vec())]),
        Datum::Text("abc".to_owned())
    );
    assert_eq!(
        call(&registry, "namesend", &[Datum::Text("abc".to_owned())]),
        Datum::Bytea(b"abc".to_vec())
    );
    assert_eq!(
        call(&registry, "namerecv", &[Datum::Bytea(b"abc".to_vec())]),
        Datum::Text("abc".to_owned())
    );
    assert_eq!(
        call(&registry, "charsend", &[Datum::Text("abc".to_owned())]),
        Datum::Bytea(vec![b'a'])
    );
    assert_eq!(
        call(&registry, "charrecv", &[Datum::Bytea(vec![b'a'])]),
        Datum::Text("a".to_owned())
    );
}

#[test]
fn uuid_roundtrip() {
    let registry = Registry::bootstrap();
    let uuid = Uuid::parse("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let encoded = call(&registry, "uuid_send", &[Datum::Uuid(uuid)]);
    assert_eq!(encoded, Datum::Bytea(uuid.as_bytes().to_vec()));
    assert_eq!(call(&registry, "uuid_recv", &[encoded]), Datum::Uuid(uuid));
}

#[test]
fn inet_roundtrip() {
    let registry = Registry::bootstrap();
    let inet: Inet = "192.168.1.5/24".parse().unwrap();
    let encoded = call(&registry, "inet_send", &[Datum::Inet(inet)]);
    assert!(matches!(encoded, Datum::Bytea(_)));
    assert_eq!(call(&registry, "inet_recv", &[encoded]), Datum::Inet(inet));

    let v6: Inet = "2001:db8::1/64".parse().unwrap();
    let encoded = call(&registry, "inet_send", &[Datum::Inet(v6)]);
    assert_eq!(call(&registry, "inet_recv", &[encoded]), Datum::Inet(v6));
}

#[test]
fn other_types_roundtrip() {
    let registry = Registry::bootstrap();

    let numeric = Datum::Numeric("123.4500".parse().unwrap());
    let encoded = call(&registry, "numeric_send", &[numeric.clone()]);
    assert_eq!(call(&registry, "numeric_recv", &[encoded]), numeric);

    let date = Datum::Date(Date::from_ymd(2024, 2, 29).unwrap());
    let encoded = call(&registry, "date_send", &[date.clone()]);
    assert_eq!(call(&registry, "date_recv", &[encoded]), date);

    let time = Datum::Time(Time::from_hms_micro(4, 5, 6, 789_000).unwrap());
    let encoded = call(&registry, "time_send", &[time.clone()]);
    assert_eq!(call(&registry, "time_recv", &[encoded]), time);

    let interval = Datum::Interval(Interval::new(1, 2, 3_000_000));
    let encoded = call(&registry, "interval_send", &[interval.clone()]);
    assert_eq!(call(&registry, "interval_recv", &[encoded]), interval);

    let json = Datum::Json(r#"{"a":1}"#.to_owned());
    let encoded = call(&registry, "json_send", &[json.clone()]);
    assert_eq!(call(&registry, "json_recv", &[encoded]), json);

    let mac: MacAddr = "08:00:2b:01:02:03".parse().unwrap();
    let mac = Datum::MacAddr(mac);
    let encoded = call(&registry, "macaddr_send", &[mac.clone()]);
    assert_eq!(call(&registry, "macaddr_recv", &[encoded]), mac);

    let bytea = Datum::Bytea(vec![0, 255, 16]);
    let encoded = call(&registry, "byteasend", &[bytea.clone()]);
    assert_eq!(encoded, bytea.clone());
    assert_eq!(call(&registry, "bytearecv", &[encoded]), bytea);
}

#[test]
fn strict_functions_return_null_on_null() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "int4send", &[Datum::Null]), Datum::Null);
    assert_eq!(call(&registry, "int4recv", &[Datum::Null]), Datum::Null);
}

#[test]
fn invalid_binary_input_returns_an_error() {
    let registry = Registry::bootstrap();

    let error = call_err(&registry, "boolrecv", &[Datum::Bytea(vec![2])]);
    assert!(
        matches!(error, FuncError::InvalidTextRepresentation(_)),
        "{error:?}"
    );
    assert_eq!(error.sqlstate(), "22P02");
    assert_eq!(error.to_string(), "invalid boolean byte");

    let error = call_err(&registry, "int4recv", &[Datum::Bytea(vec![0, 1])]);
    assert!(
        matches!(error, FuncError::InvalidTextRepresentation(_)),
        "{error:?}"
    );
    assert_eq!(error.sqlstate(), "22P02");

    let error = call_err(&registry, "int4recv", &[Datum::Bytea(vec![0, 0, 1, 2, 3])]);
    assert!(
        matches!(error, FuncError::InvalidTextRepresentation(_)),
        "{error:?}"
    );
    assert_eq!(error.sqlstate(), "22P02");

    let error = call_err(&registry, "timestamp_recv", &[Datum::Bytea(vec![0, 1, 2])]);
    assert!(
        matches!(error, FuncError::InvalidTextRepresentation(_)),
        "{error:?}"
    );
    assert_eq!(error.sqlstate(), "22P02");
}
