//! Integration tests for PostgreSQL's named range and multirange functions.
//!
//! These names back the range/multirange operators and comparison functions
//! in `pg_proc` (`range_eq`, `range_contains`, `range_union`,
//! `multirange_intersect`, ...). Expected values follow PostgreSQL 18.
//!
//! The worktree's `rusty_types` only models five range families
//! (`int4range`, `int8range`, `numrange`, `daterange` and `tsrange`);
//! `tstzrange` has no `Datum` variant yet.

use rusty_funcs::{AggregateKind, AggregateState, FuncError, FunctionKind, Registry};
use rusty_types::datum::Datum;
use rusty_types::oid::{
    OID_BOOL, OID_DATE, OID_DATEMULTIRANGE, OID_DATERANGE, OID_INT4, OID_INT4MULTIRANGE,
    OID_INT4RANGE, OID_INT8, OID_INT8MULTIRANGE, OID_INT8RANGE, OID_NUMERIC, OID_NUMMULTIRANGE,
    OID_NUMRANGE, OID_TIMESTAMP, OID_TSMULTIRANGE, OID_TSRANGE,
};
use rusty_types::typeio::TypeIo;

fn parse(oid: u32, text: &str) -> Datum {
    TypeIo::from_text(oid, text).unwrap_or_else(|error| panic!("parse oid {oid} {text:?}: {error}"))
}

fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}): {error}"))
}

fn call_err(registry: &Registry, name: &str, args: &[Datum]) -> FuncError {
    match registry.call(name, args) {
        Err(error) => error,
        Ok(value) => panic!("{name}({args:?}): expected error, got {value:?}"),
    }
}

fn boolean(value: Datum) -> bool {
    match value {
        Datum::Bool(value) => value,
        other => panic!("expected bool, got {other:?}"),
    }
}

fn integer(value: Datum) -> i32 {
    match value {
        Datum::Int4(value) => value,
        other => panic!("expected int4, got {other:?}"),
    }
}

struct Family {
    oid: u32,
    moid: u32,
    elem: Datum,
    elem_outside: Datum,
    left: &'static str,
    right: &'static str,
    adjacent: &'static str,
    contained: &'static str,
    union: &'static str,
    intersection: &'static str,
    difference: &'static str,
    left_multi: &'static str,
    right_multi: &'static str,
    union_multi: &'static str,
    intersection_multi: &'static str,
    difference_multi: &'static str,
}

fn families() -> Vec<Family> {
    vec![
        Family {
            oid: OID_INT4RANGE,
            moid: OID_INT4MULTIRANGE,
            elem: Datum::Int4(3),
            elem_outside: Datum::Int4(5),
            left: "[1,5)",
            right: "[3,7)",
            adjacent: "[5,10)",
            contained: "[2,4)",
            union: "[1,7)",
            intersection: "[3,5)",
            difference: "[1,3)",
            left_multi: "{[1,5),[10,20)}",
            right_multi: "{[3,7)}",
            union_multi: "{[1,7),[10,20)}",
            intersection_multi: "{[3,5)}",
            difference_multi: "{[1,3),[10,20)}",
        },
        Family {
            oid: OID_INT8RANGE,
            moid: OID_INT8MULTIRANGE,
            elem: Datum::Int8(3),
            elem_outside: Datum::Int8(5),
            left: "[1,5)",
            right: "[3,7)",
            adjacent: "[5,10)",
            contained: "[2,4)",
            union: "[1,7)",
            intersection: "[3,5)",
            difference: "[1,3)",
            left_multi: "{[1,5),[10,20)}",
            right_multi: "{[3,7)}",
            union_multi: "{[1,7),[10,20)}",
            intersection_multi: "{[3,5)}",
            difference_multi: "{[1,3),[10,20)}",
        },
        Family {
            oid: OID_NUMRANGE,
            moid: OID_NUMMULTIRANGE,
            elem: parse(OID_NUMERIC, "3"),
            elem_outside: parse(OID_NUMERIC, "5"),
            left: "[1,5)",
            right: "[3,7)",
            adjacent: "[5,10)",
            contained: "[2,4)",
            union: "[1,7)",
            intersection: "[3,5)",
            difference: "[1,3)",
            left_multi: "{[1,5),[10,20)}",
            right_multi: "{[3,7)}",
            union_multi: "{[1,7),[10,20)}",
            intersection_multi: "{[3,5)}",
            difference_multi: "{[1,3),[10,20)}",
        },
        Family {
            oid: OID_DATERANGE,
            moid: OID_DATEMULTIRANGE,
            elem: parse(OID_DATE, "2024-01-20"),
            elem_outside: parse(OID_DATE, "2024-02-01"),
            left: "[2024-01-01,2024-02-01)",
            right: "[2024-01-15,2024-03-01)",
            adjacent: "[2024-02-01,2024-03-01)",
            contained: "[2024-01-10,2024-01-20)",
            union: "[2024-01-01,2024-03-01)",
            intersection: "[2024-01-15,2024-02-01)",
            difference: "[2024-01-01,2024-01-15)",
            left_multi: "{[2024-01-01,2024-02-01),[2025-01-01,2025-02-01)}",
            right_multi: "{[2024-01-15,2024-03-01)}",
            union_multi: "{[2024-01-01,2024-03-01),[2025-01-01,2025-02-01)}",
            intersection_multi: "{[2024-01-15,2024-02-01)}",
            difference_multi: "{[2024-01-01,2024-01-15),[2025-01-01,2025-02-01)}",
        },
        Family {
            oid: OID_TSRANGE,
            moid: OID_TSMULTIRANGE,
            elem: parse(OID_TIMESTAMP, "2024-01-20 00:00:00"),
            elem_outside: parse(OID_TIMESTAMP, "2024-02-01 00:00:00"),
            left: "[2024-01-01 00:00:00,2024-02-01 00:00:00)",
            right: "[2024-01-15 00:00:00,2024-03-01 00:00:00)",
            adjacent: "[2024-02-01 00:00:00,2024-03-01 00:00:00)",
            contained: "[2024-01-10 00:00:00,2024-01-20 00:00:00)",
            union: "[2024-01-01 00:00:00,2024-03-01 00:00:00)",
            intersection: "[2024-01-15 00:00:00,2024-02-01 00:00:00)",
            difference: "[2024-01-01 00:00:00,2024-01-15 00:00:00)",
            left_multi: "{[2024-01-01 00:00:00,2024-02-01 00:00:00),[2025-01-01 00:00:00,2025-02-01 00:00:00)}",
            right_multi: "{[2024-01-15 00:00:00,2024-03-01 00:00:00)}",
            union_multi: "{[2024-01-01 00:00:00,2024-03-01 00:00:00),[2025-01-01 00:00:00,2025-02-01 00:00:00)}",
            intersection_multi: "{[2024-01-15 00:00:00,2024-02-01 00:00:00)}",
            difference_multi: "{[2024-01-01 00:00:00,2024-01-15 00:00:00),[2025-01-01 00:00:00,2025-02-01 00:00:00)}",
        },
    ]
}

#[test]
fn range_and_multirange_names_are_registered_for_every_family() {
    let registry = Registry::bootstrap();
    let range_bool = [
        "range_eq",
        "range_ne",
        "range_lt",
        "range_le",
        "range_gt",
        "range_ge",
        "range_contains",
        "range_contained_by",
        "range_overlaps",
        "range_overleft",
        "range_overright",
        "range_adjacent",
        "range_before",
        "range_after",
    ];
    let multirange_bool = [
        "multirange_eq",
        "multirange_ne",
        "multirange_lt",
        "multirange_le",
        "multirange_gt",
        "multirange_ge",
        "multirange_contains_multirange",
        "multirange_contained_by_multirange",
        "multirange_overlaps_multirange",
        "multirange_overleft_multirange",
        "multirange_overright_multirange",
        "multirange_adjacent_multirange",
        "multirange_before_multirange",
        "multirange_after_multirange",
    ];
    let multi_range_bool = [
        "multirange_contains_range",
        "multirange_overlaps_range",
        "multirange_overleft_range",
        "multirange_overright_range",
        "multirange_adjacent_range",
        "multirange_before_range",
        "multirange_after_range",
        "multirange_contained_by_range",
    ];
    let range_multi_bool = [
        "range_contained_by_multirange",
        "range_contains_multirange",
        "range_overlaps_multirange",
        "range_overleft_multirange",
        "range_overright_multirange",
        "range_adjacent_multirange",
        "range_before_multirange",
        "range_after_multirange",
    ];

    for family in families() {
        let range = family.oid;
        let multi = family.moid;
        let elem = match &family.elem {
            Datum::Int4(_) => OID_INT4,
            Datum::Int8(_) => OID_INT8,
            Datum::Numeric(_) => OID_NUMERIC,
            Datum::Date(_) => OID_DATE,
            Datum::Timestamp(_) => OID_TIMESTAMP,
            other => panic!("unexpected element {other:?}"),
        };

        for name in range_bool {
            let def = registry
                .lookup(name, &[range, range])
                .unwrap_or_else(|error| panic!("{name} for oid {range}: {error}"));
            assert_eq!(def.args, &[range, range], "{name}");
            assert_eq!(def.ret, OID_BOOL, "{name}");
            assert_eq!(def.kind, FunctionKind::Scalar, "{name}");
            assert!(def.strict, "{name}");
        }
        for name in ["range_union", "range_intersect", "range_minus"] {
            let def = registry
                .lookup(name, &[range, range])
                .unwrap_or_else(|error| panic!("{name} for oid {range}: {error}"));
            assert_eq!(def.args, &[range, range], "{name}");
            assert_eq!(def.ret, range, "{name}");
            assert_eq!(def.kind, FunctionKind::Scalar, "{name}");
            assert!(def.strict, "{name}");
        }
        assert!(
            registry.lookup("range_merge", &[range]).is_ok(),
            "range_merge for oid {range}"
        );

        let cmp = registry.lookup("range_cmp", &[range, range]).unwrap();
        assert_eq!(cmp.args, &[range, range]);
        assert_eq!(cmp.ret, OID_INT4);
        assert_eq!(cmp.kind, FunctionKind::Scalar);
        assert!(cmp.strict);

        let contains_elem = registry
            .lookup("range_contains_elem", &[range, elem])
            .unwrap();
        assert_eq!(contains_elem.args, &[range, elem]);
        assert_eq!(contains_elem.ret, OID_BOOL);
        assert!(contains_elem.strict);

        let elem_contained = registry
            .lookup("elem_contained_by_range", &[elem, range])
            .unwrap();
        assert_eq!(elem_contained.args, &[elem, range]);
        assert_eq!(elem_contained.ret, OID_BOOL);
        assert!(elem_contained.strict);

        for name in multirange_bool {
            let def = registry
                .lookup(name, &[multi, multi])
                .unwrap_or_else(|error| panic!("{name} for oid {multi}: {error}"));
            assert_eq!(def.args, &[multi, multi], "{name}");
            assert_eq!(def.ret, OID_BOOL, "{name}");
            assert_eq!(def.kind, FunctionKind::Scalar, "{name}");
            assert!(def.strict, "{name}");
        }
        for name in [
            "multirange_union",
            "multirange_intersect",
            "multirange_minus",
        ] {
            let def = registry
                .lookup(name, &[multi, multi])
                .unwrap_or_else(|error| panic!("{name} for oid {multi}: {error}"));
            assert_eq!(def.args, &[multi, multi], "{name}");
            assert_eq!(def.ret, multi, "{name}");
            assert_eq!(def.kind, FunctionKind::Scalar, "{name}");
            assert!(def.strict, "{name}");
        }

        let multi_cmp = registry.lookup("multirange_cmp", &[multi, multi]).unwrap();
        assert_eq!(multi_cmp.args, &[multi, multi]);
        assert_eq!(multi_cmp.ret, OID_INT4);
        assert!(multi_cmp.strict);

        let multi_contains_elem = registry
            .lookup("multirange_contains_elem", &[multi, elem])
            .unwrap();
        assert_eq!(multi_contains_elem.args, &[multi, elem]);
        assert_eq!(multi_contains_elem.ret, OID_BOOL);
        assert!(multi_contains_elem.strict);

        let elem_contained_multi = registry
            .lookup("elem_contained_by_multirange", &[elem, multi])
            .unwrap();
        assert_eq!(elem_contained_multi.args, &[elem, multi]);
        assert_eq!(elem_contained_multi.ret, OID_BOOL);
        assert!(elem_contained_multi.strict);

        for name in multi_range_bool {
            let def = registry
                .lookup(name, &[multi, range])
                .unwrap_or_else(|error| panic!("{name} for oids {multi}, {range}: {error}"));
            assert_eq!(def.args, &[multi, range], "{name}");
            assert_eq!(def.ret, OID_BOOL, "{name}");
            assert!(def.strict, "{name}");
        }
        for name in range_multi_bool {
            let def = registry
                .lookup(name, &[range, multi])
                .unwrap_or_else(|error| panic!("{name} for oids {range}, {multi}: {error}"));
            assert_eq!(def.args, &[range, multi], "{name}");
            assert_eq!(def.ret, OID_BOOL, "{name}");
            assert!(def.strict, "{name}");
        }

        for (input, ret) in [(range, range), (multi, multi)] {
            let def = registry
                .lookup("range_intersect_agg", &[input])
                .unwrap_or_else(|error| panic!("range_intersect_agg({input}): {error}"));
            assert_eq!(def.args, &[input]);
            assert_eq!(def.ret, ret);
            assert_eq!(def.kind, FunctionKind::Aggregate);
            assert_eq!(
                registry
                    .aggregate_kind("range_intersect_agg", &[input])
                    .unwrap(),
                AggregateKind::RangeIntersectAgg
            );
        }
    }
}

fn check_family(registry: &Registry, family: &Family) {
    let range = |text: &str| parse(family.oid, text);
    let multi = |text: &str| parse(family.moid, text);

    let left = range(family.left);
    let right = range(family.right);
    let adjacent = range(family.adjacent);
    let contained = range(family.contained);
    let unbounded = range("(,)");

    // Range comparison functions.
    assert_eq!(
        integer(call(registry, "range_cmp", &[left.clone(), left.clone()])),
        0
    );
    assert_eq!(
        integer(call(registry, "range_cmp", &[left.clone(), right.clone()])),
        -1
    );
    assert_eq!(
        integer(call(registry, "range_cmp", &[right.clone(), left.clone()])),
        1
    );
    assert_eq!(
        integer(call(registry, "range_cmp", &[range("empty"), left.clone()])),
        -1
    );
    assert_eq!(
        integer(call(registry, "range_cmp", &[left.clone(), range("empty")])),
        1
    );
    assert_eq!(
        integer(call(
            registry,
            "range_cmp",
            &[range("empty"), range("empty")]
        )),
        0
    );
    assert_eq!(
        boolean(call(registry, "range_eq", &[left.clone(), left.clone()])),
        true
    );
    assert_eq!(
        boolean(call(registry, "range_eq", &[left.clone(), right.clone()])),
        false
    );
    assert_eq!(
        boolean(call(registry, "range_ne", &[left.clone(), right.clone()])),
        true
    );
    assert_eq!(
        boolean(call(registry, "range_ne", &[left.clone(), left.clone()])),
        false
    );
    assert_eq!(
        boolean(call(registry, "range_lt", &[left.clone(), right.clone()])),
        true
    );
    assert_eq!(
        boolean(call(registry, "range_lt", &[left.clone(), left.clone()])),
        false
    );
    assert_eq!(
        boolean(call(registry, "range_le", &[left.clone(), left.clone()])),
        true
    );
    assert_eq!(
        boolean(call(registry, "range_le", &[right.clone(), left.clone()])),
        false
    );
    assert_eq!(
        boolean(call(registry, "range_gt", &[right.clone(), left.clone()])),
        true
    );
    assert_eq!(
        boolean(call(registry, "range_gt", &[left.clone(), left.clone()])),
        false
    );
    assert_eq!(
        boolean(call(registry, "range_ge", &[left.clone(), left.clone()])),
        true
    );
    assert_eq!(
        boolean(call(registry, "range_ge", &[left.clone(), right.clone()])),
        false
    );

    // Range containment, overlap and position predicates.
    assert_eq!(
        boolean(call(
            registry,
            "range_contains",
            &[left.clone(), contained.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contains",
            &[left.clone(), right.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contains",
            &[left.clone(), range("empty")]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contained_by",
            &[contained.clone(), left.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contained_by",
            &[right.clone(), left.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contains_elem",
            &[left.clone(), family.elem.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contains_elem",
            &[left.clone(), family.elem_outside.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "elem_contained_by_range",
            &[family.elem.clone(), left.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overlaps",
            &[left.clone(), right.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overlaps",
            &[left.clone(), range("empty")]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overleft",
            &[left.clone(), right.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overleft",
            &[right.clone(), left.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overleft",
            &[left.clone(), range("empty")]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overright",
            &[right.clone(), left.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overright",
            &[left.clone(), right.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overright",
            &[left.clone(), range("empty")]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_adjacent",
            &[left.clone(), adjacent.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_adjacent",
            &[left.clone(), right.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_adjacent",
            &[left.clone(), range("empty")]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_before",
            &[left.clone(), adjacent.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_before",
            &[left.clone(), right.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_before",
            &[left.clone(), range("empty")]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_after",
            &[adjacent.clone(), left.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_after",
            &[left.clone(), right.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_after",
            &[left.clone(), range("empty")]
        )),
        false
    );

    // Range set operations.
    assert_eq!(
        call(registry, "range_union", &[left.clone(), right.clone()]),
        range(family.union)
    );
    assert_eq!(
        call(registry, "range_intersect", &[left.clone(), right.clone()]),
        range(family.intersection)
    );
    assert_eq!(
        call(registry, "range_minus", &[left.clone(), right.clone()]),
        range(family.difference)
    );
    let empty_minus = call(registry, "range_minus", &[left.clone(), left.clone()]);
    assert_ne!(empty_minus, Datum::Null);
    assert_eq!(empty_minus.to_string(), "empty");
    assert_eq!(
        call(
            registry,
            "range_intersect",
            &[left.clone(), range(family.adjacent)]
        )
        .to_string(),
        "empty"
    );

    // Multirange comparisons and containment.
    let left_multi = multi(family.left_multi);
    let right_multi = multi(family.right_multi);
    let contained_multi = multi(&format!("{{{}}}", family.contained));
    let single_left_multi = multi(&format!("{{{}}}", family.left));
    let adjacent_multi = multi(&format!("{{{}}}", family.adjacent));

    assert_eq!(
        integer(call(
            registry,
            "multirange_cmp",
            &[left_multi.clone(), left_multi.clone()]
        )),
        0
    );
    assert_eq!(
        integer(call(
            registry,
            "multirange_cmp",
            &[left_multi.clone(), right_multi.clone()]
        )),
        -1
    );
    assert_eq!(
        integer(call(
            registry,
            "multirange_cmp",
            &[right_multi.clone(), left_multi.clone()]
        )),
        1
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_eq",
            &[left_multi.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_eq",
            &[left_multi.clone(), right_multi.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_ne",
            &[left_multi.clone(), right_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_lt",
            &[left_multi.clone(), right_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_le",
            &[left_multi.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_gt",
            &[right_multi.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_ge",
            &[left_multi.clone(), left_multi.clone()]
        )),
        true
    );

    assert_eq!(
        boolean(call(
            registry,
            "multirange_contains_elem",
            &[left_multi.clone(), family.elem.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_contains_elem",
            &[left_multi.clone(), family.elem_outside.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "elem_contained_by_multirange",
            &[family.elem.clone(), left_multi.clone()]
        )),
        true
    );

    assert_eq!(
        boolean(call(
            registry,
            "multirange_contains_range",
            &[left_multi.clone(), contained.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_contains_range",
            &[left_multi.clone(), right.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contained_by_multirange",
            &[contained.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contained_by_multirange",
            &[right.clone(), left_multi.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_contained_by_range",
            &[left_multi.clone(), unbounded.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_contained_by_range",
            &[left_multi.clone(), left.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contains_multirange",
            &[unbounded.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_contains_multirange",
            &[left.clone(), left_multi.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_contains_multirange",
            &[left_multi.clone(), contained_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_contains_multirange",
            &[left_multi.clone(), right_multi.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_contained_by_multirange",
            &[contained_multi.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_contained_by_multirange",
            &[right_multi.clone(), left_multi.clone()]
        )),
        false
    );

    // Multirange/range overlap and position predicates.
    assert_eq!(
        boolean(call(
            registry,
            "multirange_overlaps_range",
            &[left_multi.clone(), contained.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overlaps_multirange",
            &[contained.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_overlaps_range",
            &[left_multi.clone(), adjacent.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_overlaps_multirange",
            &[left_multi.clone(), right_multi.clone()]
        )),
        true
    );

    assert_eq!(
        boolean(call(
            registry,
            "multirange_overleft_range",
            &[left_multi.clone(), right.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overleft_multirange",
            &[left.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_overleft_multirange",
            &[right_multi.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_overleft_multirange",
            &[left_multi.clone(), right_multi.clone()]
        )),
        false
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_overright_range",
            &[left_multi.clone(), left.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_overright_multirange",
            &[left.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_overright_multirange",
            &[right_multi.clone(), left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_overright_multirange",
            &[left_multi.clone(), right_multi.clone()]
        )),
        false
    );

    assert_eq!(
        boolean(call(
            registry,
            "multirange_adjacent_range",
            &[single_left_multi.clone(), adjacent.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_adjacent_multirange",
            &[adjacent.clone(), single_left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_adjacent_multirange",
            &[single_left_multi.clone(), adjacent_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_adjacent_multirange",
            &[left_multi.clone(), adjacent_multi.clone()]
        )),
        false
    );

    assert_eq!(
        boolean(call(
            registry,
            "multirange_before_range",
            &[single_left_multi.clone(), adjacent.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_before_multirange",
            &[left.clone(), adjacent_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_before_multirange",
            &[single_left_multi.clone(), adjacent_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_after_range",
            &[adjacent_multi.clone(), left.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "range_after_multirange",
            &[adjacent.clone(), single_left_multi.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            registry,
            "multirange_after_multirange",
            &[adjacent_multi.clone(), single_left_multi.clone()]
        )),
        true
    );

    // Multirange set operations.
    assert_eq!(
        call(
            registry,
            "multirange_union",
            &[left_multi.clone(), right_multi.clone()]
        ),
        multi(family.union_multi)
    );
    assert_eq!(
        call(
            registry,
            "multirange_intersect",
            &[left_multi.clone(), right_multi.clone()]
        ),
        multi(family.intersection_multi)
    );
    assert_eq!(
        call(
            registry,
            "multirange_minus",
            &[left_multi.clone(), right_multi.clone()]
        ),
        multi(family.difference_multi)
    );
    assert_eq!(
        call(registry, "range_merge", &[single_left_multi.clone()]),
        left.clone()
    );
}

#[test]
fn range_and_multirange_functions_work_for_every_family() {
    let registry = Registry::bootstrap();
    for family in families() {
        check_family(&registry, &family);
    }
}

#[test]
fn range_cmp_orders_exclusive_before_inclusive_bounds() {
    let registry = Registry::bootstrap();
    let exclusive = parse(OID_NUMRANGE, "[1,5)");
    let inclusive = parse(OID_NUMRANGE, "[1,5]");
    assert_eq!(
        integer(call(
            &registry,
            "range_cmp",
            &[exclusive.clone(), inclusive.clone()]
        )),
        -1
    );
    assert_eq!(
        boolean(call(
            &registry,
            "range_lt",
            &[exclusive.clone(), inclusive.clone()]
        )),
        true
    );
    assert_eq!(
        boolean(call(
            &registry,
            "range_eq",
            &[exclusive.clone(), inclusive.clone()]
        )),
        false
    );
    let lower_exclusive = parse(OID_NUMRANGE, "(1,5]");
    assert_eq!(
        integer(call(&registry, "range_cmp", &[exclusive, lower_exclusive])),
        -1
    );
}

#[test]
fn range_functions_report_errors_and_propagate_null() {
    let registry = Registry::bootstrap();
    let int4_left = parse(OID_INT4RANGE, "[1,2)");
    let int4_far = parse(OID_INT4RANGE, "[5,6)");
    let int4_middle = parse(OID_INT4RANGE, "[3,5)");
    let numeric = parse(OID_NUMRANGE, "[1,2)");

    let mismatch = call_err(
        &registry,
        "range_cmp",
        &[int4_left.clone(), numeric.clone()],
    );
    assert_eq!(mismatch.sqlstate(), "42883");
    assert!(matches!(mismatch, FuncError::UndefinedFunction { .. }));

    let mismatch_eq = call_err(
        &registry,
        "multirange_eq",
        &[
            parse(OID_INT4MULTIRANGE, "{[1,2)}"),
            parse(OID_NUMMULTIRANGE, "{[1,2)}"),
        ],
    );
    assert_eq!(mismatch_eq.sqlstate(), "42883");

    let union_error = call_err(
        &registry,
        "range_union",
        &[int4_left.clone(), int4_far.clone()],
    );
    assert_eq!(
        union_error.to_string(),
        "result of range union would not be contiguous"
    );
    assert_eq!(union_error.sqlstate(), "22023");

    let diff_error = call_err(
        &registry,
        "range_minus",
        &[parse(OID_INT4RANGE, "[1,10)"), int4_middle],
    );
    assert_eq!(
        diff_error.to_string(),
        "result of range difference would not be contiguous"
    );

    // Strict functions return NULL when any argument is NULL.
    let null_calls: &[(&str, Vec<Datum>)] = &[
        ("range_eq", vec![Datum::Null, int4_left.clone()]),
        ("range_lt", vec![int4_left.clone(), Datum::Null]),
        ("range_cmp", vec![Datum::Null, int4_left.clone()]),
        ("range_contains_elem", vec![int4_left.clone(), Datum::Null]),
        ("range_union", vec![Datum::Null, int4_left.clone()]),
        (
            "multirange_eq",
            vec![Datum::Null, parse(OID_INT4MULTIRANGE, "{[1,2)}")],
        ),
        (
            "multirange_union",
            vec![parse(OID_INT4MULTIRANGE, "{[1,2)}"), Datum::Null],
        ),
        (
            "multirange_contains_range",
            vec![Datum::Null, int4_left.clone()],
        ),
    ];
    for (name, args) in null_calls {
        assert_eq!(call(&registry, name, args), Datum::Null, "{name}");
    }
}

#[test]
fn range_intersect_agg_folds_ranges_and_multiranges() {
    let registry = Registry::bootstrap();
    let range_a = parse(OID_INT4RANGE, "[1,10)");
    let range_b = parse(OID_INT4RANGE, "[3,15)");
    let range_c = parse(OID_INT4RANGE, "[5,20)");
    let range_disjoint = parse(OID_INT4RANGE, "[30,40)");

    assert_eq!(
        registry
            .aggregate_kind("range_intersect_agg", &[OID_INT4RANGE])
            .unwrap(),
        AggregateKind::RangeIntersectAgg
    );
    assert_eq!(
        registry
            .aggregate_kind("range_intersect_agg", &[OID_INT4MULTIRANGE])
            .unwrap(),
        AggregateKind::RangeIntersectAgg
    );

    let mut state = AggregateState::init(AggregateKind::RangeIntersectAgg);
    state.accumulate(&[Datum::Null]).unwrap();
    assert_eq!(state.finalize().unwrap(), Datum::Null);

    let mut state = AggregateState::init(AggregateKind::RangeIntersectAgg);
    state.accumulate(&[range_a.clone()]).unwrap();
    assert_eq!(state.finalize().unwrap(), range_a);

    let mut state = AggregateState::init(AggregateKind::RangeIntersectAgg);
    state.accumulate(&[range_a.clone()]).unwrap();
    state.accumulate(&[range_b.clone()]).unwrap();
    state.accumulate(&[range_c.clone()]).unwrap();
    assert_eq!(state.finalize().unwrap(), parse(OID_INT4RANGE, "[5,10)"));

    let mut state = AggregateState::init(AggregateKind::RangeIntersectAgg);
    state.accumulate(&[range_a.clone()]).unwrap();
    state.accumulate(&[range_disjoint.clone()]).unwrap();
    let result = state.finalize().unwrap();
    assert_ne!(result, Datum::Null);
    assert_eq!(result.to_string(), "empty");

    let multi_a = parse(OID_INT4MULTIRANGE, "{[1,10),[20,30)}");
    let multi_b = parse(OID_INT4MULTIRANGE, "{[3,15),[25,35)}");
    let mut state = AggregateState::init(AggregateKind::RangeIntersectAgg);
    state.accumulate(&[multi_a.clone()]).unwrap();
    state.accumulate(&[Datum::Null]).unwrap();
    state.accumulate(&[multi_b.clone()]).unwrap();
    assert_eq!(
        state.finalize().unwrap(),
        parse(OID_INT4MULTIRANGE, "{[3,10),[25,30)}")
    );

    let mut state = AggregateState::init(AggregateKind::RangeIntersectAgg);
    let mixed = state.accumulate(&[multi_a]);
    assert!(mixed.is_ok());
    let error = state.accumulate(&[range_a]).unwrap_err();
    assert_eq!(error.sqlstate(), "22023");
}
