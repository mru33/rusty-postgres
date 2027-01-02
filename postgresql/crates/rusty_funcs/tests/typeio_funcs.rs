//! Integration tests for PostgreSQL type input, output and typmod functions.

use rusty_funcs::{FuncError, Registry};
use rusty_types::bitstring::BitString;
use rusty_types::datetime::{Date, Interval, Time, TimeTz, Timestamp, TimestampTz};
use rusty_types::datum::Datum;
use rusty_types::jsonb::Jsonb;
use rusty_types::jsonpath::JsonPath;
use rusty_types::money::Money;
use rusty_types::network::{Cidr, Inet, MacAddr, MacAddr8};
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BOX, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CID, OID_CIDR, OID_CIRCLE,
    OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET, OID_INT2, OID_INT2VECTOR, OID_INT4, OID_INT8,
    OID_INTERVAL, OID_JSON, OID_JSONB, OID_JSONPATH, OID_LINE, OID_LSEG, OID_MACADDR, OID_MACADDR8,
    OID_MONEY, OID_NAME, OID_NUMERIC, OID_OID, OID_OIDVECTOR, OID_PATH, OID_PG_LSN, OID_POINT,
    OID_POLYGON, OID_REGCLASS, OID_REGNAMESPACE, OID_REGPROC, OID_REGROLE, OID_REGTYPE, OID_TEXT,
    OID_TID, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSQUERY, OID_TSVECTOR,
    OID_UUID, OID_VARBIT, OID_VARCHAR, OID_XID, OID_XID8, OID_XML,
};
use rusty_types::tsquery::TsQuery;
use rusty_types::tsvector::TsVector;
use rusty_types::uuid::Uuid;
use rusty_types::xml::Xml;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Calls a function, panicking on error.
fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
}

/// Calls a function, expecting an error.
fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    registry.call(name, args).unwrap_err()
}

/// Every registered `<type>in` function with its return type OID.
const INPUTS: &[(&str, u32)] = &[
    ("boolin", OID_BOOL),
    ("int2in", OID_INT2),
    ("int4in", OID_INT4),
    ("int8in", OID_INT8),
    ("oidin", OID_OID),
    ("tidin", OID_TID),
    ("xidin", OID_XID),
    ("xid8in", OID_XID8),
    ("cidin", OID_CID),
    ("int2vectorin", OID_INT2VECTOR),
    ("oidvectorin", OID_OIDVECTOR),
    ("float4in", OID_FLOAT4),
    ("float8in", OID_FLOAT8),
    ("numeric_in", OID_NUMERIC),
    ("textin", OID_TEXT),
    ("varcharin", OID_VARCHAR),
    ("bpcharin", OID_BPCHAR),
    ("namein", OID_NAME),
    ("charin", OID_CHAR),
    ("byteain", OID_BYTEA),
    ("date_in", OID_DATE),
    ("time_in", OID_TIME),
    ("timetz_in", OID_TIMETZ),
    ("timestamp_in", OID_TIMESTAMP),
    ("timestamptz_in", OID_TIMESTAMPTZ),
    ("interval_in", OID_INTERVAL),
    ("uuid_in", OID_UUID),
    ("json_in", OID_JSON),
    ("jsonb_in", OID_JSONB),
    ("inet_in", OID_INET),
    ("cidr_in", OID_CIDR),
    ("macaddr_in", OID_MACADDR),
    ("macaddr8_in", OID_MACADDR8),
    ("bit_in", OID_BIT),
    ("varbit_in", OID_VARBIT),
    ("point_in", OID_POINT),
    ("line_in", OID_LINE),
    ("lseg_in", OID_LSEG),
    ("box_in", OID_BOX),
    ("path_in", OID_PATH),
    ("poly_in", OID_POLYGON),
    ("circle_in", OID_CIRCLE),
    ("tsvectorin", OID_TSVECTOR),
    ("tsqueryin", OID_TSQUERY),
    ("cash_in", OID_MONEY),
    ("xml_in", OID_XML),
    ("jsonpath_in", OID_JSONPATH),
    ("pg_lsn_in", OID_PG_LSN),
    ("regclassin", OID_REGCLASS),
    ("regtypein", OID_REGTYPE),
    ("regprocin", OID_REGPROC),
    ("regnamespacein", OID_REGNAMESPACE),
    ("regrolein", OID_REGROLE),
];

/// Every registered `<type>out` function with its argument type OID.
const OUTPUTS: &[(&str, u32)] = &[
    ("boolout", OID_BOOL),
    ("int2out", OID_INT2),
    ("int4out", OID_INT4),
    ("int8out", OID_INT8),
    ("oidout", OID_OID),
    ("tidout", OID_TID),
    ("xidout", OID_XID),
    ("xid8out", OID_XID8),
    ("cidout", OID_CID),
    ("int2vectorout", OID_INT2VECTOR),
    ("oidvectorout", OID_OIDVECTOR),
    ("float4out", OID_FLOAT4),
    ("float8out", OID_FLOAT8),
    ("numeric_out", OID_NUMERIC),
    ("textout", OID_TEXT),
    ("varcharout", OID_TEXT),
    ("bpcharout", OID_TEXT),
    ("nameout", OID_TEXT),
    ("charout", OID_TEXT),
    ("byteaout", OID_BYTEA),
    ("date_out", OID_DATE),
    ("time_out", OID_TIME),
    ("timetz_out", OID_TIMETZ),
    ("timestamp_out", OID_TIMESTAMP),
    ("timestamptz_out", OID_TIMESTAMPTZ),
    ("interval_out", OID_INTERVAL),
    ("uuid_out", OID_UUID),
    ("json_out", OID_JSON),
    ("jsonb_out", OID_JSONB),
    ("inet_out", OID_INET),
    ("cidr_out", OID_CIDR),
    ("macaddr_out", OID_MACADDR),
    ("macaddr8_out", OID_MACADDR8),
    ("bit_out", OID_BIT),
    ("varbit_out", OID_VARBIT),
    ("point_out", OID_POINT),
    ("line_out", OID_LINE),
    ("lseg_out", OID_LSEG),
    ("box_out", OID_BOX),
    ("path_out", OID_PATH),
    ("poly_out", OID_POLYGON),
    ("circle_out", OID_CIRCLE),
    ("tsvectorout", OID_TSVECTOR),
    ("tsqueryout", OID_TSQUERY),
    ("cash_out", OID_MONEY),
    ("xml_out", OID_XML),
    ("jsonpath_out", OID_JSONPATH),
    ("pg_lsn_out", OID_PG_LSN),
    ("regclassout", OID_REGCLASS),
    ("regtypeout", OID_REGTYPE),
    ("regprocout", OID_REGPROC),
    ("regnamespaceout", OID_REGNAMESPACE),
    ("regroleout", OID_REGROLE),
];

/// Every registered `<type>typmodin` function.
const TYPMOD_INPUTS: &[&str] = &[
    "bpchartypmodin",
    "varchartypmodin",
    "numerictypmodin",
    "intervaltypmodin",
    "bittypmodin",
    "varbittypmodin",
    "timestamptypmodin",
    "timestamptztypmodin",
    "timetypmodin",
    "timetztypmodin",
];

/// Every registered `<type>typmodout` function.
const TYPMOD_OUTPUTS: &[&str] = &[
    "bpchartypmodout",
    "varchartypmodout",
    "numerictypmodout",
    "intervaltypmodout",
    "bittypmodout",
    "varbittypmodout",
    "timestamptypmodout",
    "timestamptztypmodout",
    "timetypmodout",
    "timetztypmodout",
];

// ---------------------------------------------------------------------------
// Registry coverage
// ---------------------------------------------------------------------------

#[test]
fn every_type_io_function_is_registered_with_expected_signature() {
    let registry = Registry::bootstrap();
    for (name, ret) in INPUTS {
        let def = registry
            .lookup(name, &[OID_TEXT])
            .unwrap_or_else(|error| panic!("{name}(text) is not registered: {error}"));
        assert_eq!(def.ret, *ret, "{name} return type");
        assert_eq!(def.args, &[OID_TEXT], "{name} argument types");
        assert!(def.strict, "{name} should be strict");
    }
    for (name, arg) in OUTPUTS {
        let def = registry
            .lookup(name, &[*arg])
            .unwrap_or_else(|error| panic!("{name} is not registered for arg {arg}: {error}"));
        assert_eq!(def.ret, OID_TEXT, "{name} return type");
        assert_eq!(def.args, &[*arg], "{name} argument types");
        assert!(def.strict, "{name} should be strict");
    }
    for name in TYPMOD_INPUTS {
        let def = registry
            .lookup(name, &[rusty_types::oid::OID_TEXT_ARRAY])
            .unwrap_or_else(|error| panic!("{name}(text[]) is not registered: {error}"));
        assert_eq!(def.ret, OID_INT4, "{name} return type");
        assert_eq!(
            def.args,
            &[rusty_types::oid::OID_TEXT_ARRAY],
            "{name} argument types"
        );
    }
    for name in TYPMOD_OUTPUTS {
        let def = registry
            .lookup(name, &[OID_INT4])
            .unwrap_or_else(|error| panic!("{name}(int4) is not registered: {error}"));
        assert_eq!(def.ret, OID_TEXT, "{name} return type");
        assert_eq!(def.args, &[OID_INT4], "{name} argument types");
    }
}

// ---------------------------------------------------------------------------
// Integers and booleans
// ---------------------------------------------------------------------------

#[test]
fn integer_type_io() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "int2in", &[text("42")]), Datum::Int2(42));
    assert_eq!(call(&registry, "int2out", &[Datum::Int2(42)]), text("42"));
    assert_eq!(call(&registry, "int4in", &[text("42")]), Datum::Int4(42));
    assert_eq!(call(&registry, "int4out", &[Datum::Int4(42)]), text("42"));
    assert_eq!(
        call(&registry, "int8in", &[text("-9000000000")]),
        Datum::Int8(-9_000_000_000)
    );
    assert_eq!(
        call(&registry, "int8out", &[Datum::Int8(-9_000_000_000)]),
        text("-9000000000")
    );
    assert_eq!(call(&registry, "oidin", &[text("1259")]), Datum::Oid(1259));
    assert_eq!(call(&registry, "oidout", &[Datum::Oid(1259)]), text("1259"));
    assert_eq!(
        call(&registry, "tidin", &[text("(1,2)")]),
        Datum::Tid(rusty_types::catalog::Tid::new(1, 2))
    );
    assert_eq!(
        call(
            &registry,
            "tidout",
            &[Datum::Tid(rusty_types::catalog::Tid::new(1, 2))]
        ),
        text("(1,2)")
    );
    assert_eq!(
        call(&registry, "xidin", &[text("7")]),
        Datum::Xid(rusty_types::catalog::Xid(7))
    );
    assert_eq!(
        call(
            &registry,
            "xidout",
            &[Datum::Xid(rusty_types::catalog::Xid(7))]
        ),
        text("7")
    );
    assert_eq!(
        call(&registry, "xid8in", &[text("8")]),
        Datum::Xid8(rusty_types::catalog::Xid8(8))
    );
    assert_eq!(
        call(
            &registry,
            "xid8out",
            &[Datum::Xid8(rusty_types::catalog::Xid8(8))]
        ),
        text("8")
    );
    assert_eq!(
        call(&registry, "cidin", &[text("9")]),
        Datum::Cid(rusty_types::catalog::Cid(9))
    );
    assert_eq!(
        call(
            &registry,
            "cidout",
            &[Datum::Cid(rusty_types::catalog::Cid(9))]
        ),
        text("9")
    );
}

#[test]
fn integer_type_io_errors() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "int4in", &[text("abc")]);
    assert_eq!(error.sqlstate(), "22P02");
    assert!(matches!(error, FuncError::InvalidTextRepresentation(_)));
    let error = call_err(&registry, "int4in", &[text("99999999999999999999")]);
    assert_eq!(error.sqlstate(), "22003");
    assert!(matches!(error, FuncError::OutOfRange(_)));
    assert_eq!(call(&registry, "int4in", &[Datum::Null]), Datum::Null);
    assert_eq!(call(&registry, "int4out", &[Datum::Null]), Datum::Null);
}

#[test]
fn boolean_type_io() {
    let registry = Registry::bootstrap();
    for (input, expected) in [
        ("t", true),
        ("true", true),
        ("yes", true),
        ("1", true),
        ("f", false),
        ("false", false),
        ("no", false),
        ("0", false),
    ] {
        assert_eq!(
            call(&registry, "boolin", &[text(input)]),
            Datum::Bool(expected),
            "boolin({input})"
        );
    }
    assert_eq!(call(&registry, "boolout", &[Datum::Bool(true)]), text("t"));
    assert_eq!(call(&registry, "boolout", &[Datum::Bool(false)]), text("f"));
    let error = call_err(&registry, "boolin", &[text("maybe")]);
    assert_eq!(error.sqlstate(), "22P02");
}

// ---------------------------------------------------------------------------
// Floating point and numeric
// ---------------------------------------------------------------------------

#[test]
fn float_and_numeric_type_io() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "float4in", &[text("1.5")]),
        Datum::Float4(1.5)
    );
    assert_eq!(
        call(&registry, "float4out", &[Datum::Float4(1.5)]),
        text("1.5")
    );
    assert_eq!(
        call(&registry, "float8in", &[text("1.5")]),
        Datum::Float8(1.5)
    );
    assert_eq!(
        call(&registry, "float8out", &[Datum::Float8(1.5)]),
        text("1.5")
    );
    let expected: Numeric = "12.30".parse().unwrap();
    assert_eq!(
        call(&registry, "numeric_in", &[text("12.30")]),
        Datum::Numeric(expected.clone())
    );
    assert_eq!(
        call(&registry, "numeric_out", &[Datum::Numeric(expected)]),
        text("12.30")
    );
    let error = call_err(&registry, "float8in", &[text("abc")]);
    assert_eq!(error.sqlstate(), "22P02");
    let error = call_err(&registry, "numeric_in", &[text("abc")]);
    assert_eq!(error.sqlstate(), "22P02");
}

// ---------------------------------------------------------------------------
// Character types
// ---------------------------------------------------------------------------

#[test]
fn character_type_io() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "textin", &[text("hello")]), text("hello"));
    assert_eq!(call(&registry, "textout", &[text("hello")]), text("hello"));
    assert_eq!(
        call(&registry, "varcharin", &[text("hello")]),
        text("hello")
    );
    assert_eq!(
        call(&registry, "varcharout", &[text("hello")]),
        text("hello")
    );
    assert_eq!(call(&registry, "bpcharin", &[text("hello")]), text("hello"));
    assert_eq!(
        call(&registry, "bpcharout", &[text("hello")]),
        text("hello")
    );
    assert_eq!(call(&registry, "namein", &[text("hello")]), text("hello"));
    assert_eq!(call(&registry, "nameout", &[text("hello")]), text("hello"));
    assert_eq!(call(&registry, "charin", &[text("abc")]), text("a"));
    assert_eq!(call(&registry, "charout", &[text("a")]), text("a"));
    let error = call_err(&registry, "charin", &[text("")]);
    assert_eq!(error.sqlstate(), "22P02");

    // Output functions declared on text accept their native type through casts.
    let def = registry.lookup("varcharout", &[OID_VARCHAR]).unwrap();
    assert_eq!(def.name, "varcharout");
    let def = registry.lookup("bpcharout", &[OID_BPCHAR]).unwrap();
    assert_eq!(def.name, "bpcharout");
    let def = registry.lookup("nameout", &[OID_NAME]).unwrap();
    assert_eq!(def.name, "nameout");
    let def = registry.lookup("charout", &[OID_CHAR]).unwrap();
    assert_eq!(def.name, "charout");
    assert_eq!(
        call(&registry, "nameout", &[Datum::Text("pg_class".into())]),
        text("pg_class")
    );
}

// ---------------------------------------------------------------------------
// Binary, UUID, JSON, XML, JSONPath
// ---------------------------------------------------------------------------

#[test]
fn binary_and_uuid_type_io() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "byteain", &[text("\\x0102")]),
        Datum::Bytea(vec![1, 2])
    );
    assert_eq!(
        call(&registry, "byteaout", &[Datum::Bytea(vec![1, 2])]),
        text("\\x0102")
    );
    let error = call_err(&registry, "byteain", &[text("\\x0")]);
    assert_eq!(error.sqlstate(), "22023");
    assert_eq!(
        call(&registry, "byteain", &[text(r" \000\377\\ ")]),
        Datum::Bytea(vec![b' ', 0, 255, b'\\', b' '])
    );
    assert_eq!(
        call_err(&registry, "byteain", &[text(r"\400")]).sqlstate(),
        "22P02"
    );
    assert_eq!(
        call_err(&registry, "byteain", &[text("\0")]).sqlstate(),
        "22021"
    );

    let uuid = Uuid::parse("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11").unwrap();
    assert_eq!(
        call(
            &registry,
            "uuid_in",
            &[text("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")]
        ),
        Datum::Uuid(uuid)
    );
    assert_eq!(
        call(&registry, "uuid_out", &[Datum::Uuid(uuid)]),
        text("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")
    );
    let error = call_err(&registry, "uuid_in", &[text("not-a-uuid")]);
    assert_eq!(error.sqlstate(), "22P02");
}

#[test]
fn json_xml_and_jsonpath_type_io() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "json_in", &[text(r#"{"a":1}"#)]),
        Datum::Json(r#"{"a":1}"#.into())
    );
    assert_eq!(
        call(&registry, "json_out", &[Datum::Json(r#"{"a":1}"#.into())]),
        text(r#"{"a":1}"#)
    );
    let error = call_err(&registry, "json_in", &[text("{")]);
    assert_eq!(error.sqlstate(), "22P02");

    let parsed = Jsonb::parse(r#"{"a":1}"#).unwrap();
    let canonical = parsed.to_string();
    assert_eq!(
        call(&registry, "jsonb_in", &[text(r#"{"a":1}"#)]),
        Datum::Jsonb(canonical.clone())
    );
    assert_eq!(
        call(&registry, "jsonb_out", &[Datum::Jsonb(canonical)]),
        text(r#"{"a": 1}"#)
    );
    let error = call_err(&registry, "jsonb_in", &[text("{")]);
    assert_eq!(error.sqlstate(), "22P02");

    let xml = Xml::parse("<a>text</a>").unwrap();
    assert_eq!(
        call(&registry, "xml_in", &[text("<a>text</a>")]),
        Datum::Xml(xml.clone())
    );
    assert_eq!(
        call(&registry, "xml_out", &[Datum::Xml(xml)]),
        text("<a>text</a>")
    );
    let error = call_err(&registry, "xml_in", &[text("<a></b>")]);
    assert_eq!(error.sqlstate(), "22P02");

    let path = JsonPath::parse("$.a[0]").unwrap();
    assert_eq!(
        call(&registry, "jsonpath_in", &[text("$.a[0]")]),
        Datum::JsonPath(path.clone())
    );
    assert_eq!(
        call(&registry, "jsonpath_out", &[Datum::JsonPath(path)]),
        text("$.a[0]")
    );
    let error = call_err(&registry, "jsonpath_in", &[text("$.[")]);
    assert_eq!(error.sqlstate(), "22P02");
}

// ---------------------------------------------------------------------------
// Date/time types
// ---------------------------------------------------------------------------

#[test]
fn datetime_type_io() {
    let registry = Registry::bootstrap();
    let date = Date::from_ymd(2024, 1, 1).unwrap();
    assert_eq!(
        call(&registry, "date_in", &[text("2024-01-01")]),
        Datum::Date(date)
    );
    assert_eq!(
        call(&registry, "date_out", &[Datum::Date(date)]),
        text("2024-01-01")
    );

    let time: Time = "12:34:56".parse().unwrap();
    assert_eq!(
        call(&registry, "time_in", &[text("12:34:56")]),
        Datum::Time(time)
    );
    assert_eq!(
        call(&registry, "time_out", &[Datum::Time(time)]),
        text("12:34:56")
    );

    let timetz: TimeTz = "12:34:56+00".parse().unwrap();
    assert_eq!(
        call(&registry, "timetz_in", &[text("12:34:56+00")]),
        Datum::TimeTz(timetz)
    );
    assert_eq!(
        call(&registry, "timetz_out", &[Datum::TimeTz(timetz)]),
        text("12:34:56+00")
    );

    let timestamp: Timestamp = "2024-01-01 12:34:56".parse().unwrap();
    assert_eq!(
        call(&registry, "timestamp_in", &[text("2024-01-01 12:34:56")]),
        Datum::Timestamp(timestamp)
    );
    assert_eq!(
        call(&registry, "timestamp_out", &[Datum::Timestamp(timestamp)]),
        text("2024-01-01 12:34:56")
    );

    let timestamptz: TimestampTz = "2024-01-01 12:34:56+00".parse().unwrap();
    assert_eq!(
        call(
            &registry,
            "timestamptz_in",
            &[text("2024-01-01 12:34:56+00")]
        ),
        Datum::TimestampTz(timestamptz)
    );
    assert_eq!(
        call(
            &registry,
            "timestamptz_out",
            &[Datum::TimestampTz(timestamptz)]
        ),
        text("2024-01-01 12:34:56+00")
    );

    let interval = Interval::parse("1 day").unwrap();
    assert_eq!(
        call(&registry, "interval_in", &[text("1 day")]),
        Datum::Interval(interval)
    );
    assert_eq!(
        call(&registry, "interval_out", &[Datum::Interval(interval)]),
        text("1 day")
    );

    let error = call_err(&registry, "date_in", &[text("not-a-date")]);
    assert_eq!(error.sqlstate(), "22007");
    assert!(matches!(error, FuncError::InvalidDatetimeFormat(_)));
    let error = call_err(&registry, "timestamp_in", &[text("not-a-timestamp")]);
    assert_eq!(error.sqlstate(), "22007");
}

// ---------------------------------------------------------------------------
// Network, bit string, geometry, text search, money, catalog types
// ---------------------------------------------------------------------------

#[test]
fn network_and_bit_type_io() {
    let registry = Registry::bootstrap();
    let inet: Inet = "192.168.1.5/24".parse().unwrap();
    assert_eq!(
        call(&registry, "inet_in", &[text("192.168.1.5/24")]),
        Datum::Inet(inet)
    );
    assert_eq!(
        call(&registry, "inet_out", &[Datum::Inet(inet)]),
        text("192.168.1.5/24")
    );
    let error = call_err(&registry, "inet_in", &[text("not-an-address")]);
    assert_eq!(error.sqlstate(), "22P02");

    let cidr: Cidr = "192.168.1.0/24".parse().unwrap();
    assert_eq!(
        call(&registry, "cidr_in", &[text("192.168.1.0/24")]),
        Datum::Cidr(cidr)
    );
    assert_eq!(
        call(&registry, "cidr_out", &[Datum::Cidr(cidr)]),
        text("192.168.1.0/24")
    );

    let mac: MacAddr = "08:00:2b:01:02:03".parse().unwrap();
    assert_eq!(
        call(&registry, "macaddr_in", &[text("08:00:2b:01:02:03")]),
        Datum::MacAddr(mac)
    );
    assert_eq!(
        call(&registry, "macaddr_out", &[Datum::MacAddr(mac)]),
        text("08:00:2b:01:02:03")
    );

    let mac8: MacAddr8 = "08:00:2b:01:02:03:04:05".parse().unwrap();
    assert_eq!(
        call(&registry, "macaddr8_in", &[text("08:00:2b:01:02:03:04:05")]),
        Datum::MacAddr8(mac8)
    );
    assert_eq!(
        call(&registry, "macaddr8_out", &[Datum::MacAddr8(mac8)]),
        text("08:00:2b:01:02:03:04:05")
    );

    let bit = BitString::parse("1010").unwrap();
    assert_eq!(
        call(&registry, "bit_in", &[text("1010")]),
        Datum::Bit(bit.clone())
    );
    assert_eq!(
        call(&registry, "bit_out", &[Datum::Bit(bit.clone())]),
        text("1010")
    );
    assert_eq!(
        call(&registry, "varbit_in", &[text("1010")]),
        Datum::VarBit(bit.clone())
    );
    assert_eq!(
        call(&registry, "varbit_out", &[Datum::VarBit(bit)]),
        text("1010")
    );
    let error = call_err(&registry, "bit_in", &[text("102")]);
    assert_eq!(error.sqlstate(), "22P02");
}

#[test]
fn geometry_type_io() {
    let registry = Registry::bootstrap();
    for (in_name, out_name, input, expected_output) in [
        ("point_in", "point_out", "1,2", "(1,2)"),
        ("line_in", "line_out", "{1,-2,0.5}", "{1,-2,0.5}"),
        ("lseg_in", "lseg_out", "[(0,0),(3,4)]", "[(0,0),(3,4)]"),
        ("box_in", "box_out", "(0,0),(1,2)", "(1,2),(0,0)"),
        ("path_in", "path_out", "[(0,0),(1,1)]", "[(0,0),(1,1)]"),
        (
            "poly_in",
            "poly_out",
            "((0,0),(1,0),(0,1))",
            "((0,0),(1,0),(0,1))",
        ),
        ("circle_in", "circle_out", "<(1,2),3>", "<(1,2),3>"),
    ] {
        let value = call(&registry, in_name, &[text(input)]);
        assert_eq!(
            call(&registry, out_name, &[value]),
            text(expected_output),
            "{in_name}/{out_name}"
        );
    }
    let error = call_err(&registry, "point_in", &[text("not-a-point")]);
    assert_eq!(error.sqlstate(), "22P02");
    let error = call_err(&registry, "poly_in", &[text("((0,0)")]);
    assert_eq!(error.sqlstate(), "22P02");
}

#[test]
fn textsearch_money_and_catalog_type_io() {
    let registry = Registry::bootstrap();
    let vector = TsVector::parse("fat:1A cat:2,3B").unwrap();
    assert_eq!(
        call(&registry, "tsvectorin", &[text("fat:1A cat:2,3B")]),
        Datum::TsVector(vector.clone())
    );
    assert_eq!(
        call(&registry, "tsvectorout", &[Datum::TsVector(vector)]),
        text("'cat':2,3B 'fat':1A")
    );
    let query = TsQuery::parse("fat & cat").unwrap();
    assert_eq!(
        call(&registry, "tsqueryin", &[text("fat & cat")]),
        Datum::TsQuery(query.clone())
    );
    assert_eq!(
        call(&registry, "tsqueryout", &[Datum::TsQuery(query)]),
        text("'fat' & 'cat'")
    );

    let money = Money::parse("$1,234.56").unwrap();
    assert_eq!(
        call(&registry, "cash_in", &[text("$1,234.56")]),
        Datum::Money(money)
    );
    assert_eq!(
        call(&registry, "cash_out", &[Datum::Money(money)]),
        text("$1,234.56")
    );
    let error = call_err(&registry, "cash_in", &[text("abc")]);
    assert_eq!(error.sqlstate(), "22P02");

    assert_eq!(
        call(&registry, "pg_lsn_in", &[text("16/B374D848")]),
        Datum::PgLsn(rusty_types::catalog::PgLsn::parse("16/B374D848").unwrap())
    );
    assert_eq!(
        call(
            &registry,
            "pg_lsn_out",
            &[Datum::PgLsn(
                rusty_types::catalog::PgLsn::parse("16/B374D848").unwrap()
            )]
        ),
        text("16/B374D848")
    );

    assert_eq!(
        call(&registry, "int2vectorin", &[text("1 -2")]),
        Datum::Int2Vector(rusty_types::catalog::Int2Vector(vec![1, -2]))
    );
    assert_eq!(
        call(
            &registry,
            "int2vectorout",
            &[Datum::Int2Vector(rusty_types::catalog::Int2Vector(vec![
                1, -2
            ]))]
        ),
        text("1 -2")
    );
    assert_eq!(
        call(&registry, "oidvectorin", &[text("1 2 3")]),
        Datum::OidVector(rusty_types::catalog::OidVector(vec![1, 2, 3]))
    );
    assert_eq!(
        call(
            &registry,
            "oidvectorout",
            &[Datum::OidVector(rusty_types::catalog::OidVector(vec![
                1, 2, 3
            ]))]
        ),
        text("1 2 3")
    );

    for (in_name, out_name, input, datum) in [
        (
            "regclassin",
            "regclassout",
            "1259",
            Datum::RegClass(rusty_types::catalog::RegClass(1259)),
        ),
        (
            "regtypein",
            "regtypeout",
            "25",
            Datum::RegType(rusty_types::catalog::RegType(25)),
        ),
        (
            "regprocin",
            "regprocout",
            "1",
            Datum::RegProc(rusty_types::catalog::RegProc(1)),
        ),
        (
            "regnamespacein",
            "regnamespaceout",
            "11",
            Datum::RegNamespace(rusty_types::catalog::RegNamespace(11)),
        ),
        (
            "regrolein",
            "regroleout",
            "10",
            Datum::RegRole(rusty_types::catalog::RegRole(10)),
        ),
    ] {
        assert_eq!(call(&registry, in_name, &[text(input)]), datum, "{in_name}");
        assert_eq!(
            call(&registry, out_name, &[datum]),
            text(input),
            "{out_name}"
        );
    }
    let error = call_err(&registry, "regclassin", &[text("not-a-regclass")]);
    assert_eq!(error.sqlstate(), "22P02");
}

// ---------------------------------------------------------------------------
// Typmod functions
// ---------------------------------------------------------------------------

#[test]
fn typmod_functions() {
    let registry = Registry::bootstrap();
    let modifiers = |parts: &[&str]| Datum::Array(parts.iter().map(|part| text(part)).collect());

    assert_eq!(
        call(&registry, "bpchartypmodin", &[modifiers(&["3"])]),
        Datum::Int4(7)
    );
    assert_eq!(
        call(&registry, "bpchartypmodout", &[Datum::Int4(7)]),
        text("(3)")
    );
    assert_eq!(
        call(&registry, "varchartypmodin", &[modifiers(&["3"])]),
        Datum::Int4(7)
    );
    assert_eq!(
        call(&registry, "varchartypmodout", &[Datum::Int4(7)]),
        text("(3)")
    );
    assert_eq!(
        call(&registry, "numerictypmodin", &[modifiers(&["10", "2"])]),
        Datum::Int4(((10 << 16) | 2) + 4)
    );
    assert_eq!(
        call(
            &registry,
            "numerictypmodout",
            &[Datum::Int4(((10 << 16) | 2) + 4)]
        ),
        text("(10,2)")
    );
    assert_eq!(
        call(&registry, "numerictypmodout", &[Datum::Int4(-1)]),
        text("")
    );
    assert_eq!(
        call(&registry, "bittypmodin", &[modifiers(&["3"])]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "bittypmodout", &[Datum::Int4(3)]),
        text("(3)")
    );
    assert_eq!(
        call(&registry, "varbittypmodin", &[modifiers(&["8"])]),
        Datum::Int4(8)
    );
    assert_eq!(
        call(&registry, "varbittypmodout", &[Datum::Int4(8)]),
        text("(8)")
    );
    assert_eq!(
        call(&registry, "timestamptypmodin", &[modifiers(&["3"])]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "timestamptypmodout", &[Datum::Int4(3)]),
        text("(3)")
    );
    assert_eq!(
        call(&registry, "timestamptztypmodin", &[modifiers(&["6"])]),
        Datum::Int4(6)
    );
    assert_eq!(
        call(&registry, "timestamptztypmodout", &[Datum::Int4(6)]),
        text("(6)")
    );
    assert_eq!(
        call(&registry, "timetypmodin", &[modifiers(&["2"])]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "timetypmodout", &[Datum::Int4(2)]),
        text("(2)")
    );
    assert_eq!(
        call(&registry, "timetztypmodin", &[modifiers(&["2"])]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "timetztypmodout", &[Datum::Int4(2)]),
        text("(2)")
    );

    let interval_typmod = call(
        &registry,
        "intervaltypmodin",
        &[modifiers(&["day", "to", "second", "3"])],
    );
    assert_eq!(
        call(&registry, "intervaltypmodout", &[interval_typmod]),
        text("day to second(3)")
    );

    // A PostgreSQL array literal is also accepted through the text[] cast.
    assert_eq!(
        call(&registry, "numerictypmodin", &[text("{10,2}")]),
        Datum::Int4(((10 << 16) | 2) + 4)
    );

    let error = call_err(&registry, "numerictypmodin", &[modifiers(&["0", "2"])]);
    assert_eq!(error.sqlstate(), "22023");
    assert!(matches!(error, FuncError::InvalidArgument(_)));
    let error = call_err(&registry, "numerictypmodin", &[modifiers(&["5", "6"])]);
    assert_eq!(error.sqlstate(), "22023");
}
