//! Integration tests for ranges, UUID, network addresses, arrays and the
//! miscellaneous built-ins.

use rusty_funcs::{AggregateKind, AggregateState, FuncError, Registry, cast};
use rusty_types::datetime::{Date, Timestamp};
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{OID_INET, OID_MACADDR, OID_TEXT, OID_UUID};
use rusty_types::range::{MultirangeDatum, RangeDatum};
use rusty_types::uuid::Uuid;

/// Builds a text datum.
fn text(value: &str) -> Datum {
    Datum::Text(value.to_owned())
}

/// Parses a numeric datum.
fn numeric(value: &str) -> Datum {
    Datum::Numeric(value.parse::<Numeric>().unwrap())
}

/// Builds a date datum.
fn date(year: i32, month: u32, day: u32) -> Datum {
    Datum::Date(Date::from_ymd(year, month, day).unwrap())
}

/// Parses a timestamp datum.
fn timestamp(value: &str) -> Datum {
    Datum::Timestamp(value.parse::<Timestamp>().unwrap())
}

/// Builds an int4range datum.
fn int4_range(value: &str) -> Datum {
    Datum::Range(Box::new(RangeDatum::Int4(value.parse().unwrap())))
}

/// Builds an int4multirange datum.
fn int4_multirange(value: &str) -> Datum {
    Datum::Multirange(Box::new(MultirangeDatum::Int4(value.parse().unwrap())))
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
// Ranges and multiranges
// ---------------------------------------------------------------------------

#[test]
fn int4range_constructor_canonicalizes() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "int4range", &[Datum::Int4(1), Datum::Int4(3)]),
        int4_range("[1,3)")
    );
    assert_eq!(
        call(
            &registry,
            "int4range",
            &[Datum::Int4(1), Datum::Int4(3), text("[]")]
        ),
        int4_range("[1,4)")
    );
    assert_eq!(
        call(
            &registry,
            "int4range",
            &[Datum::Int4(1), Datum::Int4(3), text("(]")]
        ),
        int4_range("[2,4)")
    );
    assert_eq!(
        call(&registry, "int4range", &[Datum::Int4(1), Datum::Int4(1)]),
        int4_range("[1,1)")
    );
    assert_eq!(
        call(&registry, "int4range", &[Datum::Int4(1), Datum::Int4(1)]).to_string(),
        "empty"
    );
}

#[test]
fn range_constructors_accept_null_bounds() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "int4range", &[Datum::Null, Datum::Int4(5)]),
        int4_range("(,5)")
    );
    assert_eq!(
        call(&registry, "numrange", &[numeric("1.5"), numeric("2.5")]),
        Datum::Range(Box::new(RangeDatum::Numeric("[1.5,2.5)".parse().unwrap())))
    );
    assert_eq!(
        call(
            &registry,
            "daterange",
            &[date(2024, 1, 1), date(2024, 2, 1)]
        ),
        Datum::Range(Box::new(RangeDatum::Date(
            "[2024-01-01,2024-02-01)".parse().unwrap()
        )))
    );
}

#[test]
fn range_constructor_rejects_bad_flags() {
    let registry = Registry::bootstrap();
    let error = call_err(
        &registry,
        "int4range",
        &[Datum::Int4(1), Datum::Int4(3), text("xx")],
    );
    assert_eq!(error.to_string(), "invalid range bound flags");
}

#[test]
fn range_accessors() {
    let registry = Registry::bootstrap();
    let range = int4_range("[1,3)");
    assert_eq!(
        call(&registry, "lower", std::slice::from_ref(&range)),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "upper", std::slice::from_ref(&range)),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "lower_inc", std::slice::from_ref(&range)),
        Datum::Bool(true)
    );
    assert_eq!(call(&registry, "upper_inc", &[range]), Datum::Bool(false));

    let empty = int4_range("empty");
    assert_eq!(
        call(&registry, "lower", std::slice::from_ref(&empty)),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "upper", std::slice::from_ref(&empty)),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "lower_inc", std::slice::from_ref(&empty)),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "upper_inc", std::slice::from_ref(&empty)),
        Datum::Bool(false)
    );
    assert_eq!(call(&registry, "isempty", &[empty]), Datum::Bool(true));
}

#[test]
fn range_comparison_operators() {
    let registry = Registry::bootstrap();
    let left = int4_range("[1,5)");
    let right = int4_range("[3,7)");
    assert_eq!(
        call(&registry, "&&", &[left.clone(), right.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "@>", &[left.clone(), right.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "@>", &[left.clone(), int4_range("[2,4)")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "<@", &[int4_range("[2,4)"), left.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "<<", &[int4_range("[1,2)"), int4_range("[5,6)")]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, ">>", &[int4_range("[1,2)"), int4_range("[5,6)")]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "-|-",
            &[int4_range("[1,3)"), int4_range("[3,5)")]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn range_set_operators() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "+", &[int4_range("[1,3)"), int4_range("[3,5)")]),
        int4_range("[1,5)")
    );
    assert_eq!(
        call(&registry, "*", &[int4_range("[1,5)"), int4_range("[3,7)")]),
        int4_range("[3,5)")
    );
    assert_eq!(
        call(&registry, "*", &[int4_range("[1,2)"), int4_range("[5,6)")]).to_string(),
        "empty"
    );
    assert_eq!(
        call(
            &registry,
            "-",
            &[int4_range("[1,10]"), int4_range("[1,10]")]
        )
        .to_string(),
        "empty"
    );
}

#[test]
fn range_set_operator_errors() {
    let registry = Registry::bootstrap();
    let error = call_err(&registry, "+", &[int4_range("[1,2)"), int4_range("[5,6)")]);
    assert_eq!(
        error.to_string(),
        "result of range union would not be contiguous"
    );
    let error = call_err(&registry, "-", &[int4_range("[1,10]"), int4_range("[3,5]")]);
    assert_eq!(
        error.to_string(),
        "result of range difference would not be contiguous"
    );
}

#[test]
fn range_operators_reject_mixed_families() {
    let registry = Registry::bootstrap();
    let numeric = Datum::Range(Box::new(RangeDatum::Numeric("[1,2)".parse().unwrap())));
    assert!(matches!(
        call_err(&registry, "&&", &[int4_range("[1,2)"), numeric]),
        FuncError::UndefinedFunction { .. }
    ));
}

#[test]
fn multirange_operators() {
    let registry = Registry::bootstrap();
    let left = int4_multirange("{[1,5),[10,20)}");
    let right = int4_multirange("{[3,12)}");
    assert_eq!(
        call(&registry, "&&", &[left.clone(), right.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "+", &[left.clone(), right.clone()]),
        int4_multirange("{[1,20)}")
    );
    assert_eq!(
        call(&registry, "*", &[left.clone(), right.clone()]),
        int4_multirange("{[3,5),[10,12)}")
    );
    assert_eq!(
        call(&registry, "-", &[left, right]),
        int4_multirange("{[1,3),[12,20)}")
    );
}

#[test]
fn multirange_containment_and_order() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "@>",
            &[
                int4_multirange("{[1,10)}"),
                int4_multirange("{[2,3),[5,6)}")
            ]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "<<",
            &[int4_multirange("{[1,2)}"), int4_multirange("{[3,4)}")]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn range_merge_spans_a_multirange() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "range_merge",
            &[int4_multirange("{[1,3),[5,7)}")]
        ),
        int4_range("[1,7)")
    );
}

#[test]
fn range_agg_collects_ranges() {
    let registry = Registry::bootstrap();
    let oid = int4_range("[1,2)").type_oid();
    assert_eq!(
        registry.aggregate_kind("range_agg", &[oid]).unwrap(),
        AggregateKind::RangeAgg
    );
    let mut state = AggregateState::init(AggregateKind::RangeAgg);
    state.accumulate(&[int4_range("[1,3)")]).unwrap();
    state.accumulate(&[int4_range("[3,5)")]).unwrap();
    assert_eq!(state.finalize().unwrap(), int4_multirange("{[1,5)}"));

    let empty = AggregateState::init(AggregateKind::RangeAgg);
    assert_eq!(empty.finalize().unwrap(), Datum::Null);
}

#[test]
fn range_functions_propagate_null() {
    let registry = Registry::bootstrap();
    for name in [
        "lower",
        "upper",
        "lower_inc",
        "upper_inc",
        "isempty",
        "range_merge",
    ] {
        assert_eq!(call(&registry, name, &[Datum::Null]), Datum::Null, "{name}");
    }
    assert_eq!(
        call(&registry, "&&", &[Datum::Null, int4_range("[1,2)")]),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// UUID
// ---------------------------------------------------------------------------

#[test]
fn gen_random_uuid_makes_version_4_uuids() {
    let registry = Registry::bootstrap();
    match call(&registry, "gen_random_uuid", &[]) {
        Datum::Uuid(uuid) => {
            assert_eq!(uuid.version(), 4);
            assert_ne!(uuid, Uuid::NIL);
        }
        other => panic!("expected uuid, got {other:?}"),
    }
}

#[test]
fn uuid_comparisons_and_output() {
    let registry = Registry::bootstrap();
    let uuid = Uuid::parse("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11").unwrap();
    assert_eq!(
        call(&registry, "uuid_send", &[Datum::Uuid(uuid)]),
        Datum::Bytea(uuid.as_bytes().to_vec())
    );
    assert_eq!(
        call(
            &registry,
            "uuid_eq",
            &[Datum::Uuid(uuid), Datum::Uuid(uuid)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "uuid_lt",
            &[Datum::Uuid(Uuid::NIL), Datum::Uuid(uuid)]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "uuid_cmp",
            &[Datum::Uuid(uuid), Datum::Uuid(Uuid::NIL)]
        ),
        Datum::Int4(1)
    );
}

#[test]
fn uuid_casts() {
    let uuid = Uuid::parse("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11").unwrap();
    assert_eq!(
        cast(&text("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"), OID_UUID).unwrap(),
        Datum::Uuid(uuid)
    );
    assert_eq!(
        cast(&Datum::Uuid(uuid), OID_TEXT).unwrap(),
        text("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")
    );
    assert!(cast(&text("not-a-uuid"), OID_UUID).is_err());
}

// ---------------------------------------------------------------------------
// Network addresses
// ---------------------------------------------------------------------------

#[test]
fn inet_functions() {
    let registry = Registry::bootstrap();
    let inet = Datum::Inet("192.168.1.5/24".parse().unwrap());
    assert_eq!(
        call(&registry, "host", std::slice::from_ref(&inet)),
        text("192.168.1.5")
    );
    assert_eq!(
        call(&registry, "masklen", std::slice::from_ref(&inet)),
        Datum::Int4(24)
    );
    assert_eq!(
        call(&registry, "family", std::slice::from_ref(&inet)),
        Datum::Int4(4)
    );
    assert_eq!(
        call(&registry, "netmask", std::slice::from_ref(&inet)),
        Datum::Inet("255.255.255.0".parse().unwrap())
    );
    assert_eq!(
        call(&registry, "network", std::slice::from_ref(&inet)),
        Datum::Cidr("192.168.1.0/24".parse().unwrap())
    );
    assert_eq!(
        call(&registry, "broadcast", std::slice::from_ref(&inet)),
        Datum::Inet("192.168.1.255/24".parse().unwrap())
    );
    assert_eq!(
        call(&registry, "set_masklen", &[inet, Datum::Int4(16)]),
        Datum::Inet("192.168.1.5/16".parse().unwrap())
    );
    assert_eq!(
        call(
            &registry,
            "broadcast",
            &[Datum::Inet("192.168.1.5/0".parse().unwrap())]
        ),
        Datum::Inet("255.255.255.255/0".parse().unwrap())
    );
}

#[test]
fn inet_containment_operators() {
    let registry = Registry::bootstrap();
    let network = Datum::Inet("192.168.1.0/24".parse().unwrap());
    let host = Datum::Inet("192.168.1.5/32".parse().unwrap());
    assert_eq!(
        call(&registry, ">>=", &[network.clone(), host.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(&registry, "<<=", &[host, network.clone()]),
        Datum::Bool(true)
    );
    assert_eq!(
        call(
            &registry,
            "&&",
            &[network, Datum::Inet("192.168.1.128/25".parse().unwrap())]
        ),
        Datum::Bool(true)
    );
}

#[test]
fn cidr_functions_and_cast() {
    let registry = Registry::bootstrap();
    let cidr = Datum::Cidr("10.0.0.0/8".parse().unwrap());
    assert_eq!(
        call(&registry, "family", std::slice::from_ref(&cidr)),
        Datum::Int4(4)
    );
    assert_eq!(
        call(&registry, "host", std::slice::from_ref(&cidr)),
        text("10.0.0.0")
    );
    assert_eq!(
        call(
            &registry,
            ">>=",
            &[cidr.clone(), Datum::Cidr("10.1.2.0/24".parse().unwrap())]
        ),
        Datum::Bool(true)
    );
    assert_eq!(
        cast(&cidr, OID_INET).unwrap(),
        Datum::Inet("10.0.0.0/8".parse().unwrap())
    );
}

#[test]
fn macaddr_cast_and_macaddr8_stub() {
    let registry = Registry::bootstrap();
    let mac: Datum = cast(&text("08:00:2b:01:02:03"), OID_MACADDR).unwrap();
    assert_eq!(mac.to_string(), "08:00:2b:01:02:03");
    assert_eq!(
        call(&registry, "macaddr8", &[text("08:00:2b:01:02:03")]),
        Datum::MacAddr8("08:00:2b:ff:fe:01:02:03".parse().unwrap())
    );
}

// ---------------------------------------------------------------------------
// Arrays
// ---------------------------------------------------------------------------

/// Builds an int4 array.
fn int_array(values: &[i32]) -> Datum {
    Datum::Array(values.iter().map(|value| Datum::Int4(*value)).collect())
}

#[test]
fn array_length_lower_upper() {
    let registry = Registry::bootstrap();
    let array = int_array(&[1, 2, 3]);
    assert_eq!(
        call(&registry, "array_length", &[array.clone(), Datum::Int4(1)]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "array_length", &[array.clone(), Datum::Int4(2)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "array_lower", &[array.clone(), Datum::Int4(1)]),
        Datum::Int4(1)
    );
    assert_eq!(
        call(&registry, "array_upper", &[array.clone(), Datum::Int4(1)]),
        Datum::Int4(3)
    );
    assert_eq!(
        call(&registry, "cardinality", std::slice::from_ref(&array)),
        Datum::Int4(3)
    );
    assert_eq!(call(&registry, "array_ndims", &[array]), Datum::Int4(1));
}

#[test]
fn array_dimensions_for_nested_arrays() {
    let registry = Registry::bootstrap();
    let nested = Datum::Array(vec![int_array(&[1, 2]), int_array(&[3, 4])]);
    assert_eq!(
        call(&registry, "array_length", &[nested.clone(), Datum::Int4(2)]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(&registry, "cardinality", std::slice::from_ref(&nested)),
        Datum::Int4(4)
    );
    assert_eq!(call(&registry, "array_ndims", &[nested]), Datum::Int4(2));

    let empty = Datum::Array(Vec::new());
    assert_eq!(
        call(&registry, "array_length", &[empty.clone(), Datum::Int4(1)]),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "cardinality", std::slice::from_ref(&empty)),
        Datum::Int4(0)
    );
    assert_eq!(call(&registry, "array_ndims", &[empty]), Datum::Null);
}

#[test]
fn array_append_prepend_cat() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "array_append",
            &[int_array(&[1, 2]), Datum::Int4(3)]
        ),
        int_array(&[1, 2, 3])
    );
    assert_eq!(
        call(
            &registry,
            "array_prepend",
            &[Datum::Int4(0), int_array(&[1, 2])]
        ),
        int_array(&[0, 1, 2])
    );
    assert_eq!(
        call(
            &registry,
            "array_cat",
            &[int_array(&[1]), int_array(&[2, 3])]
        ),
        int_array(&[1, 2, 3])
    );
    assert_eq!(
        call(&registry, "array_cat", &[Datum::Null, int_array(&[1])]),
        int_array(&[1])
    );
}

#[test]
fn array_position_remove_replace() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "array_position",
            &[int_array(&[1, 2, 3]), Datum::Int4(2)]
        ),
        Datum::Int4(2)
    );
    assert_eq!(
        call(
            &registry,
            "array_position",
            &[int_array(&[1, 2, 3]), Datum::Int4(9)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "array_remove",
            &[int_array(&[1, 2, 1]), Datum::Int4(1)]
        ),
        int_array(&[2])
    );
    assert_eq!(
        call(
            &registry,
            "array_replace",
            &[int_array(&[1, 2, 1]), Datum::Int4(1), Datum::Int4(9)]
        ),
        int_array(&[9, 2, 9])
    );
}

#[test]
fn array_fill_builds_arrays() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "array_fill", &[Datum::Int4(7), int_array(&[2])]),
        int_array(&[7, 7])
    );
    assert_eq!(
        call(
            &registry,
            "array_fill",
            &[Datum::Int4(7), int_array(&[2, 2])]
        ),
        Datum::Array(vec![int_array(&[7, 7]), int_array(&[7, 7])])
    );
    // PostgreSQL allows zero-length dimensions.
    assert_eq!(
        call(&registry, "array_fill", &[Datum::Int4(7), int_array(&[0])]),
        Datum::Array(vec![])
    );
}

#[test]
fn array_search_functions_match_null_elements() {
    let registry = Registry::bootstrap();
    let array = Datum::Array(vec![
        Datum::Int4(1),
        Datum::Null,
        Datum::Int4(2),
        Datum::Null,
    ]);

    // A NULL search argument locates NULL elements in the array search
    // functions (unlike ordinary SQL equality).
    assert_eq!(
        call(&registry, "array_position", &[array.clone(), Datum::Null]),
        Datum::Int4(2)
    );
    assert_eq!(
        call(
            &registry,
            "array_position",
            &[array.clone(), Datum::Null, Datum::Int4(1)]
        ),
        Datum::Int4(2)
    );
    assert_eq!(
        call(
            &registry,
            "array_position",
            &[array.clone(), Datum::Null, Datum::Int4(3)]
        ),
        Datum::Int4(4)
    );
    assert_eq!(
        call(
            &registry,
            "array_position",
            &[array.clone(), Datum::Null, Datum::Int4(5)]
        ),
        Datum::Null
    );
    assert_eq!(
        call(&registry, "array_positions", &[array.clone(), Datum::Null]),
        Datum::Array(vec![Datum::Int4(2), Datum::Int4(4)])
    );
    assert_eq!(
        call(&registry, "array_remove", &[array.clone(), Datum::Null]),
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(2)])
    );
    let replaced = Datum::Array(vec![Datum::Int4(1), Datum::Null, Datum::Int4(2)]);
    assert_eq!(
        call(
            &registry,
            "array_replace",
            &[replaced, Datum::Null, Datum::Int4(9)]
        ),
        Datum::Array(vec![Datum::Int4(1), Datum::Int4(9), Datum::Int4(2)])
    );
}

#[test]
fn array_position_start_clamps_to_first_element() {
    let registry = Registry::bootstrap();
    let array = Datum::Array(vec![
        Datum::Int4(1),
        Datum::Int4(2),
        Datum::Int4(1),
        Datum::Int4(3),
    ]);

    // PostgreSQL starts at the first element for any start at or below 1 and
    // reports the element's absolute position.
    for start in [i32::MIN, -9, -1, 0, 1] {
        assert_eq!(
            call(
                &registry,
                "array_position",
                &[array.clone(), Datum::Int4(1), Datum::Int4(start)]
            ),
            Datum::Int4(1),
            "start {start}"
        );
    }
    assert_eq!(
        call(
            &registry,
            "array_position",
            &[array.clone(), Datum::Int4(1), Datum::Int4(2)]
        ),
        Datum::Int4(3)
    );
    assert_eq!(
        call(
            &registry,
            "array_position",
            &[array, Datum::Int4(1), Datum::Int4(4)]
        ),
        Datum::Null
    );
}

#[test]
fn array_containment_uses_sql_null_semantics() {
    let registry = Registry::bootstrap();
    let with_null = Datum::Array(vec![Datum::Int4(1), Datum::Null]);
    let only_null = Datum::Array(vec![Datum::Null]);

    assert_eq!(
        call(&registry, "@>", &[with_null.clone(), only_null.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(&registry, "<@", &[only_null, with_null.clone()]),
        Datum::Bool(false)
    );
    assert_eq!(
        call(
            &registry,
            "&&",
            &[with_null, Datum::Array(vec![Datum::Null])]
        ),
        Datum::Bool(false)
    );
}

#[test]
fn array_fill_rejects_invalid_dimensions() {
    let registry = Registry::bootstrap();
    let err = call_err(
        &registry,
        "array_fill",
        &[Datum::Int4(7), int_array(&[-1])],
    );
    assert_eq!(err.sqlstate(), "54000");
    assert_eq!(
        err.to_string(),
        "array size exceeds the maximum allowed (134217727)"
    );

    let err = call_err(
        &registry,
        "array_fill",
        &[Datum::Int4(7), Datum::Array(vec![Datum::Null])],
    );
    assert_eq!(err.sqlstate(), "22004");
    assert_eq!(err.to_string(), "dimension values cannot be null");

    let err = call_err(
        &registry,
        "array_fill",
        &[Datum::Int4(7), Datum::Null],
    );
    assert_eq!(err.sqlstate(), "22004");
    assert_eq!(err.to_string(), "dimension array or low bound array cannot be null");

    let err = call_err(
        &registry,
        "array_fill",
        &[Datum::Int4(7), int_array(&[2]), Datum::Null],
    );
    assert_eq!(err.sqlstate(), "22004");
    assert_eq!(err.to_string(), "dimension array or low bound array cannot be null");

    // Lower bounds may be negative in PostgreSQL.
    assert_eq!(
        call(
            &registry,
            "array_fill",
            &[Datum::Int4(1), int_array(&[2]), int_array(&[-1])]
        ),
        int_array(&[1, 1])
    );

    let err = call_err(
        &registry,
        "array_fill",
        &[Datum::Int4(7), int_array(&[1, 1, 1, 1, 1, 1, 1])],
    );
    assert_eq!(err.sqlstate(), "54000");
    assert_eq!(
        err.to_string(),
        "number of array dimensions (7) exceeds the maximum allowed (6)"
    );

    let err = call_err(
        &registry,
        "array_fill",
        &[Datum::Int4(7), int_array(&[134_217_728])],
    );
    assert_eq!(err.sqlstate(), "54000");
    assert_eq!(
        err.to_string(),
        "array size exceeds the maximum allowed (134217727)"
    );
}

#[test]
fn array_agg_collects_values_and_nulls() {
    let mut state = AggregateState::init(AggregateKind::ArrayAgg);
    state.accumulate(&[Datum::Int4(1)]).unwrap();
    state.accumulate(&[Datum::Null]).unwrap();
    assert_eq!(
        state.finalize().unwrap(),
        Datum::Array(vec![Datum::Int4(1), Datum::Null])
    );
    assert_eq!(
        AggregateState::init(AggregateKind::ArrayAgg)
            .finalize()
            .unwrap(),
        Datum::Null
    );
}

#[test]
fn unnest_returns_the_array() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "unnest", &[int_array(&[1, 2])]),
        int_array(&[1, 2])
    );
}

#[test]
fn string_to_array_and_array_to_string() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "string_to_array", &[text("a,b,c"), text(",")]),
        Datum::Array(vec![text("a"), text("b"), text("c")])
    );
    assert_eq!(
        call(
            &registry,
            "string_to_array",
            &[text("a,NULL,c"), text(","), text("NULL")]
        ),
        Datum::Array(vec![text("a"), Datum::Null, text("c")])
    );
    assert_eq!(
        call(&registry, "string_to_array", &[text("ab"), Datum::Null]),
        Datum::Array(vec![text("a"), text("b")])
    );
    assert_eq!(
        call(
            &registry,
            "array_to_string",
            &[
                Datum::Array(vec![text("a"), Datum::Null, text("b")]),
                text(",")
            ]
        ),
        text("a,b")
    );
    assert_eq!(
        call(
            &registry,
            "array_to_string",
            &[
                Datum::Array(vec![text("a"), Datum::Null, text("b")]),
                text(","),
                text("?")
            ]
        ),
        text("a,?,b")
    );
    assert_eq!(
        call(
            &registry,
            "array_to_string",
            &[Datum::Array(vec![text("a"), text("b")]), Datum::Null]
        ),
        Datum::Null
    );
    assert_eq!(
        call(
            &registry,
            "array_to_string",
            &[
                Datum::Array(vec![text("a"), text("b")]),
                Datum::Null,
                text("?")
            ]
        ),
        Datum::Null
    );
}

// ---------------------------------------------------------------------------
// Miscellaneous
// ---------------------------------------------------------------------------

#[test]
fn format_handles_placeholders() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "format",
            &[text("%s-%s"), Datum::Int4(1), text("x")]
        ),
        text("1-x")
    );
    assert_eq!(
        call(&registry, "format", &[text("%I"), text("a b")]),
        text("\"a b\"")
    );
    assert_eq!(
        call(&registry, "format", &[text("%L"), text("o'clock")]),
        text("'o''clock'")
    );
    assert_eq!(call(&registry, "format", &[text("%%")]), text("%"));
    assert!(matches!(
        call_err(&registry, "format", &[text("%q"), Datum::Int4(1)]),
        FuncError::InvalidArgument(_)
    ));
    assert_eq!(call(&registry, "format", &[Datum::Null]), Datum::Null);
}

#[test]
fn to_char_numeric_templates() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "to_char", &[numeric("42"), text("9999")]),
        text("  42")
    );
    assert_eq!(
        call(&registry, "to_char", &[numeric("42"), text("0999")]),
        text("0042")
    );
    assert_eq!(
        call(&registry, "to_char", &[numeric("4.5"), text("9.99")]),
        text("4.50")
    );
}

#[test]
fn to_char_timestamp_templates() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "to_char",
            &[
                timestamp("2024-02-29 13:05:06"),
                text("YYYY-MM-DD HH24:MI:SS")
            ]
        ),
        text("2024-02-29 13:05:06")
    );
}

#[test]
fn date_trunc_truncates_timestamps() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "date_trunc",
            &[text("month"), timestamp("2024-02-29 13:05:06")]
        ),
        timestamp("2024-02-01 00:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "date_trunc",
            &[text("week"), timestamp("2024-02-29 13:05:06")]
        ),
        timestamp("2024-02-26 00:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "date_trunc",
            &[text("hour"), timestamp("2024-02-29 13:05:06")]
        ),
        timestamp("2024-02-29 13:00:00")
    );
    assert!(matches!(
        call_err(
            &registry,
            "date_trunc",
            &[text("fortnight"), timestamp("2024-02-29 13:05:06")]
        ),
        FuncError::InvalidArgument(_)
    ));
}

#[test]
fn date_trunc_bc_decade_century_millennium() {
    let registry = Registry::bootstrap();
    let ts = |y, m, d, hh, mm, ss| {
        Datum::Timestamp(
            Timestamp::from_date_time(
                Date::from_ymd(y, m, d).unwrap(),
                rusty_types::datetime::Time::from_hms_micro(hh, mm, ss, 0).unwrap(),
            )
            .unwrap(),
        )
    };
    assert_eq!(
        call(&registry, "date_trunc", &[text("decade"), ts(-1, 1, 15, 12, 0, 0)]),
        ts(-1, 1, 1, 0, 0, 0)
    );
    assert_eq!(
        call(&registry, "date_trunc", &[text("decade"), ts(-10, 6, 15, 0, 0, 0)]),
        ts(-11, 1, 1, 0, 0, 0)
    );
    assert_eq!(
        call(&registry, "date_trunc", &[text("century"), ts(-1, 1, 15, 0, 0, 0)]),
        ts(-100, 1, 1, 0, 0, 0)
    );
    assert_eq!(
        call(&registry, "date_trunc", &[text("century"), ts(-101, 1, 15, 0, 0, 0)]),
        ts(-200, 1, 1, 0, 0, 0)
    );
    assert_eq!(
        call(&registry, "date_trunc", &[text("millennium"), ts(-1, 1, 15, 0, 0, 0)]),
        ts(-1000, 1, 1, 0, 0, 0)
    );
}

#[test]
fn date_part_is_float8_while_extract_is_numeric() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "date_part", &[text("year"), date(2024, 2, 29)]),
        Datum::Float8(2024.0)
    );
    assert_eq!(
        call(&registry, "extract", &[text("year"), date(2024, 2, 29)]),
        numeric("2024")
    );
}

#[test]
fn make_date_time_and_timestamp() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "make_date",
            &[Datum::Int4(2024), Datum::Int4(2), Datum::Int4(29)]
        ),
        date(2024, 2, 29)
    );
    assert_eq!(
        call(
            &registry,
            "make_date",
            &[Datum::Int4(-1), Datum::Int4(1), Datum::Int4(1)]
        ),
        date(-1, 1, 1)
    );
    assert_eq!(
        call(
            &registry,
            "make_date",
            &[Datum::Int4(10000), Datum::Int4(1), Datum::Int4(1)]
        ),
        date(10000, 1, 1)
    );
    assert!(matches!(
        call_err(
            &registry,
            "make_date",
            &[Datum::Int4(2024), Datum::Int4(2), Datum::Int4(30)]
        ),
        FuncError::DateTimeFieldOutOfRange(_)
    ));
    assert_eq!(
        call(
            &registry,
            "make_time",
            &[Datum::Int4(12), Datum::Int4(34), Datum::Float8(56.5)]
        ),
        Datum::Time("12:34:56.5".parse().unwrap())
    );
    assert!(matches!(
        call_err(
            &registry,
            "make_time",
            &[Datum::Int4(25), Datum::Int4(0), Datum::Float8(0.0)]
        ),
        FuncError::DateTimeFieldOutOfRange(_)
    ));
    assert_eq!(
        call(
            &registry,
            "make_timestamp",
            &[
                Datum::Int4(2024),
                Datum::Int4(2),
                Datum::Int4(29),
                Datum::Int4(12),
                Datum::Int4(34),
                Datum::Float8(56.5)
            ]
        ),
        timestamp("2024-02-29 12:34:56.5")
    );
}

#[test]
fn make_time_accepts_24_hour_and_leap_second() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "make_time",
            &[Datum::Int4(24), Datum::Int4(0), Datum::Float8(0.0)]
        ),
        Datum::Time("24:00:00".parse().unwrap())
    );
    assert_eq!(
        call(
            &registry,
            "make_timestamp",
            &[
                Datum::Int4(2024),
                Datum::Int4(1),
                Datum::Int4(1),
                Datum::Int4(24),
                Datum::Int4(0),
                Datum::Float8(0.0)
            ]
        ),
        timestamp("2024-01-02 00:00:00")
    );
    assert_eq!(
        call(
            &registry,
            "make_time",
            &[Datum::Int4(23), Datum::Int4(59), Datum::Float8(60.0)]
        ),
        Datum::Time("24:00:00".parse().unwrap())
    );
}

#[test]
fn concat_ws_flattens_arrays() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(
            &registry,
            "concat_ws",
            &[
                text(","),
                Datum::Array(vec![text("a"), text("b")]),
                text("c")
            ]
        ),
        text("a,b,c")
    );
}

#[test]
fn left_and_right_handle_multibyte_text() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "left", &[text("日本語"), Datum::Int4(2)]),
        text("日本")
    );
    assert_eq!(
        call(&registry, "right", &[text("日本語"), Datum::Int4(2)]),
        text("本語")
    );
    assert_eq!(
        call(&registry, "left", &[text("a😀b"), Datum::Int4(2)]),
        text("a😀")
    );
    assert_eq!(
        call(&registry, "right", &[text("a😀b"), Datum::Int4(2)]),
        text("😀b")
    );
}

#[test]
fn chr_and_ascii() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "chr", &[Datum::Int4(65)]), text("A"));
    assert_eq!(call(&registry, "ascii", &[text("A")]), Datum::Int4(65));
    assert_eq!(call(&registry, "ascii", &[text("é")]), Datum::Int4(233));
    assert_eq!(call(&registry, "ascii", &[text("")]), Datum::Int4(0));

    let null_err = call_err(&registry, "chr", &[Datum::Int4(0)]);
    assert_eq!(null_err.sqlstate(), "54000");
    assert_eq!(null_err.to_string(), "null character not permitted");

    let negative_err = call_err(&registry, "chr", &[Datum::Int4(-1)]);
    assert_eq!(negative_err.sqlstate(), "22023");
    assert_eq!(
        negative_err.to_string(),
        "character number must be positive"
    );

    let too_large_err = call_err(&registry, "chr", &[Datum::Int4(1_114_112)]);
    assert_eq!(too_large_err.sqlstate(), "54000");
    assert_eq!(
        too_large_err.to_string(),
        "requested character too large for encoding: 1114112"
    );

    let surrogate_err = call_err(&registry, "chr", &[Datum::Int4(55_296)]);
    assert_eq!(surrogate_err.sqlstate(), "54000");
    assert_eq!(
        surrogate_err.to_string(),
        "requested character not valid for encoding: 55296"
    );
}

#[test]
fn quoting_functions() {
    let registry = Registry::bootstrap();
    assert_eq!(call(&registry, "quote_ident", &[text("foo")]), text("foo"));
    assert_eq!(
        call(&registry, "quote_ident", &[text("Foo")]),
        text("\"Foo\"")
    );
    assert_eq!(
        call(&registry, "quote_ident", &[text("a\"b")]),
        text("\"a\"\"b\"")
    );
    assert_eq!(
        call(&registry, "quote_literal", &[text("o'clock")]),
        text("'o''clock'")
    );
    assert_eq!(
        call(&registry, "quote_literal", &[text("a\\b")]),
        text("E'a\\\\b'")
    );
    assert_eq!(
        call(&registry, "quote_nullable", &[Datum::Null]),
        text("NULL")
    );
}

#[test]
fn pg_typeof_reports_sql_type_names() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "pg_typeof", &[Datum::Int4(1)]),
        text("integer")
    );
    assert_eq!(
        call(&registry, "pg_typeof", &[Datum::Null]),
        text("unknown")
    );
    assert_eq!(
        call(&registry, "pg_typeof", &[int_array(&[1])]),
        text("integer[]")
    );
}

#[test]
fn num_nulls_and_num_nonnulls() {
    let registry = Registry::bootstrap();
    let values = [Datum::Int4(1), Datum::Null, text("x")];
    assert_eq!(call(&registry, "num_nulls", &values), Datum::Int4(1));
    assert_eq!(call(&registry, "num_nonnulls", &values), Datum::Int4(2));
}

// ---------------------------------------------------------------------------
// Numeric division scale
// ---------------------------------------------------------------------------

#[test]
fn numeric_division_uses_postgres_scale() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "numeric_div", &[numeric("1"), numeric("3")]).to_string(),
        "0.33333333333333333333"
    );
    assert_eq!(
        call(&registry, "numeric_div", &[numeric("1.0"), numeric("3")]).to_string(),
        "0.33333333333333333333"
    );
    assert_eq!(
        call(&registry, "numeric_div", &[numeric("100"), numeric("7")]).to_string(),
        "14.2857142857142857"
    );
    assert_eq!(
        call_err(&registry, "numeric_div", &[numeric("1"), numeric("0")]),
        FuncError::DivisionByZero
    );
}
