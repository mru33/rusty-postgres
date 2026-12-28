//! Tests for PostgreSQL hash functions (`hashint4`, `hashtext`, `hash_array`,
//! and their extended variants).

use rusty_funcs::{OID_ANY, Registry};
use rusty_types::catalog::{Cid, OidVector, Tid, Xid, Xid8};
use rusty_types::datetime::Date;
use rusty_types::datum::Datum;
use rusty_types::network::{Inet, MacAddr, MacAddr8};
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_BPCHAR, OID_BYTEA, OID_CHAR, OID_CID, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INET,
    OID_INT2, OID_INT4, OID_INT4_ARRAY, OID_INT4MULTIRANGE, OID_INT4RANGE, OID_INT8, OID_MACADDR,
    OID_MACADDR8, OID_NAME, OID_NUMERIC, OID_OID, OID_OIDVECTOR, OID_TEXT, OID_TID, OID_XID,
    OID_XID8,
};
use rusty_types::range::{Bound, Multirange, MultirangeDatum, Range, RangeDatum};

fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}) failed: {error}"))
}

fn call_i32(registry: &Registry, name: &str, args: &[Datum]) -> i32 {
    match call(registry, name, args) {
        Datum::Int4(value) => value,
        other => panic!("{name} returned {other:?}, expected int4"),
    }
}

fn call_i64(registry: &Registry, name: &str, args: &[Datum]) -> i64 {
    match call(registry, name, args) {
        Datum::Int8(value) => value,
        other => panic!("{name} returned {other:?}, expected int8"),
    }
}

fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

fn numeric(value: &str) -> Datum {
    Datum::Numeric(Numeric::parse(value).expect("valid numeric"))
}

fn int4_range(lower: Bound<i32>, upper: Bound<i32>) -> Datum {
    Datum::Range(Box::new(RangeDatum::Int4(Range::new(lower, upper))))
}

#[test]
fn integer_and_string_hashes_match_postgres() {
    let registry = Registry::bootstrap();

    // hashint2 / hashint4 / hashint8 / hashoid / hashbool / hashchar.
    assert_eq!(
        call_i32(&registry, "hashint2", &[Datum::Int2(0)]),
        -272711505
    );
    assert_eq!(
        call_i32(&registry, "hashint2", &[Datum::Int2(1)]),
        -1905060026
    );
    assert_eq!(
        call_i32(&registry, "hashint2", &[Datum::Int2(-1)]),
        385747274
    );
    assert_eq!(
        call_i32(&registry, "hashint4", &[Datum::Int4(0)]),
        -272711505
    );
    assert_eq!(
        call_i32(&registry, "hashint4", &[Datum::Int4(1)]),
        -1905060026
    );
    assert_eq!(
        call_i32(&registry, "hashint4", &[Datum::Int4(-1)]),
        385747274
    );
    assert_eq!(
        call_i32(&registry, "hashint8", &[Datum::Int8(0)]),
        -272711505
    );
    assert_eq!(
        call_i32(&registry, "hashint8", &[Datum::Int8(1)]),
        -1905060026
    );
    assert_eq!(
        call_i32(&registry, "hashint8", &[Datum::Int8(-1)]),
        385747274
    );
    assert_eq!(
        call_i32(&registry, "hashint8", &[Datum::Int8(4_294_967_296)]),
        -1905060026
    );
    assert_eq!(
        call_i32(&registry, "hashoid", &[Datum::Oid(42)]),
        1509752520
    );
    assert_eq!(
        call_i32(&registry, "hashbool", &[Datum::Bool(false)]),
        -272711505
    );
    assert_eq!(
        call_i32(&registry, "hashbool", &[Datum::Bool(true)]),
        -1905060026
    );
    assert_eq!(call_i32(&registry, "hashchar", &[text("a")]), 463612535);

    // Text, name, bpchar (trailing spaces ignored), bytea and varlena.
    assert_eq!(call_i32(&registry, "hashtext", &[text("abc")]), -785388649);
    assert_eq!(call_i32(&registry, "hashname", &[text("abc")]), -785388649);
    assert_eq!(
        call_i32(&registry, "hashbpchar", &[text("abc   ")]),
        -785388649
    );
    assert_eq!(
        call_i32(&registry, "hashbpchar", &[text("abc")]),
        -785388649
    );
    assert_eq!(
        call_i32(&registry, "hashbytea", &[Datum::Bytea(b"abc".to_vec())]),
        -785388649
    );
    assert_eq!(
        call_i32(&registry, "hashvarlena", &[text("abc")]),
        -785388649
    );

    // Extended variants with seed 42.
    assert_eq!(
        call_i64(
            &registry,
            "hashint2extended",
            &[Datum::Int2(-1), Datum::Int8(42)]
        ),
        -2218543911767281624
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashint4extended",
            &[Datum::Int4(1), Datum::Int8(42)]
        ),
        2207685931686633351
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashint8extended",
            &[Datum::Int8(-1), Datum::Int8(42)]
        ),
        -2218543911767281624
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashoidextended",
            &[Datum::Oid(42), Datum::Int8(42)]
        ),
        826591455424871831
    );
    assert_eq!(
        call_i64(&registry, "hashcharextended", &[text("a"), Datum::Int8(42)]),
        -7671394058743251830
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashboolextended",
            &[Datum::Bool(true), Datum::Int8(42)]
        ),
        2207685931686633351
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashtextextended",
            &[text("abc"), Datum::Int8(42)]
        ),
        4423357919252764502
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashnameextended",
            &[text("abc"), Datum::Int8(42)]
        ),
        4423357919252764502
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashbpcharextended",
            &[text("abc   "), Datum::Int8(42)]
        ),
        4423357919252764502
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashbyteaextended",
            &[Datum::Bytea(b"abc".to_vec()), Datum::Int8(42)]
        ),
        4423357919252764502
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashvarlenaextended",
            &[text("abc"), Datum::Int8(42)]
        ),
        4423357919252764502
    );

    // A zero seed keeps the low 32 bits equal to the non-extended hash.
    let unseeded = call_i64(
        &registry,
        "hashtextextended",
        &[text("abc"), Datum::Int8(0)],
    );
    assert_eq!(
        unseeded as u32,
        call_i32(&registry, "hashtext", &[text("abc")]) as u32
    );
    assert_ne!(
        call_i64(
            &registry,
            "hashtextextended",
            &[text("abc"), Datum::Int8(42)]
        ),
        unseeded
    );
}

#[test]
fn float_numeric_date_and_identifier_hashes() {
    let registry = Registry::bootstrap();

    // Float hashing treats -0.0 as 0.0 and canonicalizes NaNs.
    assert_eq!(call_i32(&registry, "hashfloat4", &[Datum::Float4(0.0)]), 0);
    assert_eq!(call_i32(&registry, "hashfloat4", &[Datum::Float4(-0.0)]), 0);
    assert_eq!(call_i32(&registry, "hashfloat8", &[Datum::Float8(0.0)]), 0);
    assert_eq!(call_i32(&registry, "hashfloat8", &[Datum::Float8(-0.0)]), 0);
    assert_eq!(
        call_i32(&registry, "hashfloat4", &[Datum::Float4(1.5)]),
        630860146
    );
    assert_eq!(
        call_i32(&registry, "hashfloat8", &[Datum::Float8(1.5)]),
        630860146
    );
    assert_eq!(
        call_i32(&registry, "hashfloat4", &[Datum::Float4(f32::NAN)]),
        -1275764840
    );
    assert_eq!(
        call_i32(&registry, "hashfloat8", &[Datum::Float8(f64::NAN)]),
        -1275764840
    );
    assert_eq!(
        call_i32(
            &registry,
            "hashfloat8",
            &[Datum::Float8(f64::from_bits(0x7ff8_0000_0000_0001))]
        ),
        -1275764840
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashfloat4extended",
            &[Datum::Float4(-0.0), Datum::Int8(42)]
        ),
        42
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashfloat8extended",
            &[Datum::Float8(0.0), Datum::Int8(42)]
        ),
        42
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashfloat4extended",
            &[Datum::Float4(1.5), Datum::Int8(42)]
        ),
        -5832320990282095783
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashfloat8extended",
            &[Datum::Float8(1.5), Datum::Int8(42)]
        ),
        -5832320990282095783
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashfloat8extended",
            &[Datum::Float8(f64::NAN), Datum::Int8(42)]
        ),
        -4570345281452345396
    );

    // Numeric hashing hashes normalized base-10000 digits plus weight.
    assert_eq!(
        call_i32(&registry, "hash_numeric", &[numeric("1.5")]),
        692967894
    );
    assert_eq!(
        call_i32(&registry, "hash_numeric", &[numeric("-1.5")]),
        692967894
    );
    assert_eq!(
        call_i32(&registry, "hash_numeric", &[numeric("12345")]),
        1564532200
    );
    assert_eq!(
        call_i32(&registry, "hash_numeric", &[numeric("0.5")]),
        -1968164085
    );
    assert_eq!(call_i32(&registry, "hash_numeric", &[numeric("0")]), -1);
    assert_eq!(call_i32(&registry, "hash_numeric", &[numeric("NaN")]), 0);
    assert_eq!(
        call_i32(&registry, "hash_numeric", &[numeric("Infinity")]),
        0
    );
    assert_eq!(
        call_i64(
            &registry,
            "hash_numeric_extended",
            &[numeric("1.5"), Datum::Int8(42)]
        ),
        -4021664855446081778
    );
    assert_eq!(
        call_i64(
            &registry,
            "hash_numeric_extended",
            &[numeric("0.5"), Datum::Int8(42)]
        ),
        5132967137608766943
    );
    assert_eq!(
        call_i64(
            &registry,
            "hash_numeric_extended",
            &[numeric("0"), Datum::Int8(42)]
        ),
        41
    );
    assert_eq!(
        call_i64(
            &registry,
            "hash_numeric_extended",
            &[numeric("NaN"), Datum::Int8(42)]
        ),
        42
    );

    // Date and transaction/command/tuple identifiers.
    assert_eq!(
        call_i32(&registry, "hashdate", &[Datum::Date(Date::from_days(0))]),
        -272711505
    );
    assert_eq!(
        call_i32(&registry, "hashdate", &[Datum::Date(Date::from_days(8766))]),
        -1661621463
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashdateextended",
            &[Datum::Date(Date::from_days(0)), Datum::Int8(42)]
        ),
        -8162688053457160230
    );
    assert_eq!(
        call_i32(&registry, "hashxid", &[Datum::Xid(Xid(42))]),
        1509752520
    );
    assert_eq!(
        call_i32(&registry, "hashcid", &[Datum::Cid(Cid(42))]),
        1509752520
    );
    assert_eq!(
        call_i32(&registry, "hashxid8", &[Datum::Xid8(Xid8(42))]),
        1509752520
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashxidextended",
            &[Datum::Xid(Xid(42)), Datum::Int8(42)]
        ),
        826591455424871831
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashcidextended",
            &[Datum::Cid(Cid(42)), Datum::Int8(42)]
        ),
        826591455424871831
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashxid8extended",
            &[Datum::Xid8(Xid8(42)), Datum::Int8(42)]
        ),
        826591455424871831
    );
    assert_eq!(
        call_i32(&registry, "hashtid", &[Datum::Tid(Tid::new(42, 7))]),
        -1679732970
    );
    assert_eq!(
        call_i32(
            &registry,
            "hashtid",
            &[Datum::Tid(Tid::new(0x1234_5678, 9))]
        ),
        521149364
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashtidextended",
            &[Datum::Tid(Tid::new(42, 7)), Datum::Int8(42)]
        ),
        -8926101199403771706
    );
}

#[test]
fn network_and_oidvector_hashes() {
    let registry = Registry::bootstrap();

    let mac = MacAddr::from_bytes([0x08, 0x00, 0x2b, 0x01, 0x02, 0x03]);
    assert_eq!(
        call_i32(&registry, "hashmacaddr", &[Datum::MacAddr(mac)]),
        294987870
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashmacaddrextended",
            &[Datum::MacAddr(mac), Datum::Int8(42)]
        ),
        1555844910508197383
    );

    let mac8 = MacAddr8::from_bytes([0x08, 0x00, 0x2b, 0x01, 0x02, 0x03, 0x04, 0x05]);
    assert_eq!(
        call_i32(&registry, "hashmacaddr8", &[Datum::MacAddr8(mac8)]),
        -445665214
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashmacaddr8extended",
            &[Datum::MacAddr8(mac8), Datum::Int8(42)]
        ),
        8634656933364565039
    );

    let v4: Inet = "192.168.1.5/24".parse().expect("inet");
    assert_eq!(
        call_i32(&registry, "hashinet", &[Datum::Inet(v4)]),
        -121925536
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashinetextended",
            &[Datum::Inet(v4), Datum::Int8(42)]
        ),
        4694030574250942032
    );
    let v6: Inet = "2001:db8::1/64".parse().expect("inet");
    assert_eq!(
        call_i32(&registry, "hashinet", &[Datum::Inet(v6)]),
        1717432752
    );

    let oidvector = OidVector(vec![10, 20, 30]);
    assert_eq!(
        call_i32(
            &registry,
            "hashoidvector",
            &[Datum::OidVector(oidvector.clone())]
        ),
        -1004138664
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashoidvectorextended",
            &[Datum::OidVector(oidvector), Datum::Int8(42)]
        ),
        3833445835413649923
    );
}

#[test]
fn array_range_multirange_and_enum_hashes() {
    let registry = Registry::bootstrap();

    // hash_array over int4[].
    let int_array = Datum::Array(vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)]);
    assert_eq!(
        call_i32(&registry, "hash_array", &[int_array.clone()]),
        -325393530
    );
    assert_eq!(
        call_i64(
            &registry,
            "hash_array_extended",
            &[int_array, Datum::Int8(42)]
        ),
        8820475475926064787
    );
    assert_eq!(
        call_i32(&registry, "hash_array", &[Datum::Array(vec![])]),
        1
    );

    // hash_array over text[].
    let text_array = Datum::Array(vec![text("a"), text("b")]);
    assert_eq!(
        call_i32(&registry, "hash_array", &[text_array.clone()]),
        -1103066928
    );
    assert_eq!(
        call_i64(
            &registry,
            "hash_array_extended",
            &[text_array, Datum::Int8(42)]
        ),
        2295324228900264871
    );

    // hash_range over int4range.
    let range = int4_range(Bound::Included(1), Bound::Excluded(4));
    assert_eq!(
        call_i32(&registry, "hash_range", &[range.clone()]),
        1483192394
    );
    assert_eq!(
        call_i64(&registry, "hash_range_extended", &[range, Datum::Int8(42)]),
        3888301422618505861
    );
    assert_eq!(
        call_i32(
            &registry,
            "hash_range",
            &[int4_range(Bound::Included(1), Bound::Included(4))]
        ),
        -1675369402
    );
    assert_eq!(
        call_i32(
            &registry,
            "hash_range",
            &[int4_range(Bound::Included(1), Bound::Excluded(1))]
        ),
        484847245
    );
    assert_eq!(
        call_i32(
            &registry,
            "hash_range",
            &[int4_range(Bound::Unbounded, Bound::Unbounded)]
        ),
        1061745599
    );

    // hash_multirange over int4multirange.
    let multirange = Multirange::from_ranges([
        Range::new(Bound::Included(1), Bound::Excluded(4)),
        Range::new(Bound::Included(5), Bound::Excluded(7)),
    ]);
    let multirange_datum = Datum::Multirange(Box::new(MultirangeDatum::Int4(multirange)));
    assert_eq!(
        call_i32(&registry, "hash_multirange", &[multirange_datum]),
        -661762655
    );
    let empty_multirange: Multirange<i32> = Multirange::new();
    assert_eq!(
        call_i32(
            &registry,
            "hash_multirange",
            &[Datum::Multirange(Box::new(MultirangeDatum::Int4(
                empty_multirange
            )))]
        ),
        1
    );

    // hashenum hashes the enum type's OID like hashoid.
    let enum_value = Datum::Enum {
        oid: 42,
        label: "label".to_owned(),
    };
    assert_eq!(
        call_i32(&registry, "hashenum", &[enum_value.clone()]),
        1509752520
    );
    assert_eq!(
        call_i64(
            &registry,
            "hashenumextended",
            &[enum_value, Datum::Int8(42)]
        ),
        826591455424871831
    );

    // Strict functions propagate NULL.
    assert_eq!(call(&registry, "hashint4", &[Datum::Null]), Datum::Null);
    assert_eq!(call(&registry, "hash_array", &[Datum::Null]), Datum::Null);
}

#[test]
fn hash_function_lookup_sweep() {
    let registry = Registry::bootstrap();
    let signatures: &[(&str, &[u32])] = &[
        ("hashint2", &[OID_INT2]),
        ("hashint2extended", &[OID_INT2, OID_INT8]),
        ("hashint4", &[OID_INT4]),
        ("hashint4extended", &[OID_INT4, OID_INT8]),
        ("hashint8", &[OID_INT8]),
        ("hashint8extended", &[OID_INT8, OID_INT8]),
        ("hashoid", &[OID_OID]),
        ("hashoidextended", &[OID_OID, OID_INT8]),
        ("hashchar", &[OID_CHAR]),
        ("hashcharextended", &[OID_CHAR, OID_INT8]),
        ("hashbool", &[OID_BOOL]),
        ("hashboolextended", &[OID_BOOL, OID_INT8]),
        ("hashxid", &[OID_XID]),
        ("hashxidextended", &[OID_XID, OID_INT8]),
        ("hashxid8", &[OID_XID8]),
        ("hashxid8extended", &[OID_XID8, OID_INT8]),
        ("hashtid", &[OID_TID]),
        ("hashtidextended", &[OID_TID, OID_INT8]),
        ("hashcid", &[OID_CID]),
        ("hashcidextended", &[OID_CID, OID_INT8]),
        ("hashoidvector", &[OID_OIDVECTOR]),
        ("hashoidvectorextended", &[OID_OIDVECTOR, OID_INT8]),
        ("hashfloat4", &[OID_FLOAT4]),
        ("hashfloat4extended", &[OID_FLOAT4, OID_INT8]),
        ("hashfloat8", &[OID_FLOAT8]),
        ("hashfloat8extended", &[OID_FLOAT8, OID_INT8]),
        ("hash_numeric", &[OID_NUMERIC]),
        ("hash_numeric_extended", &[OID_NUMERIC, OID_INT8]),
        ("hashtext", &[OID_TEXT]),
        ("hashtextextended", &[OID_TEXT, OID_INT8]),
        ("hashname", &[OID_NAME]),
        ("hashnameextended", &[OID_NAME, OID_INT8]),
        ("hashbpchar", &[OID_BPCHAR]),
        ("hashbpcharextended", &[OID_BPCHAR, OID_INT8]),
        ("hashbytea", &[OID_BYTEA]),
        ("hashbyteaextended", &[OID_BYTEA, OID_INT8]),
        ("hashvarlena", &[OID_TEXT]),
        ("hashvarlenaextended", &[OID_TEXT, OID_INT8]),
        ("hashdate", &[OID_DATE]),
        ("hashdateextended", &[OID_DATE, OID_INT8]),
        ("hashinet", &[OID_INET]),
        ("hashinetextended", &[OID_INET, OID_INT8]),
        ("hashmacaddr", &[OID_MACADDR]),
        ("hashmacaddrextended", &[OID_MACADDR, OID_INT8]),
        ("hashmacaddr8", &[OID_MACADDR8]),
        ("hashmacaddr8extended", &[OID_MACADDR8, OID_INT8]),
        ("hash_array", &[OID_INT4_ARRAY]),
        ("hash_array_extended", &[OID_INT4_ARRAY, OID_INT8]),
        ("hash_range", &[OID_INT4RANGE]),
        ("hash_range_extended", &[OID_INT4RANGE, OID_INT8]),
        ("hash_multirange", &[OID_INT4MULTIRANGE]),
        ("hash_multirange_extended", &[OID_INT4MULTIRANGE, OID_INT8]),
        ("hashenum", &[OID_ANY]),
        ("hashenumextended", &[OID_ANY, OID_INT8]),
    ];
    assert_eq!(signatures.len(), 54);
    for (name, args) in signatures {
        registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("lookup({name}, {args:?}) failed: {error}"));
        assert!(
            registry.iter().any(|definition| definition.name == *name),
            "{name} is not registered"
        );
    }
}
