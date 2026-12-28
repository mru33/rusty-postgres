//! Integration tests for PostgreSQL's named geometric C functions.
//!
//! These names back the geometric operators in `pg_proc` (`box_add`,
//! `point_distance`, `poly_center`, ...). Each behavior mirrors the
//! corresponding operator or helper already implemented in `geometry.rs`.
//!
//! Expected values were produced by PostgreSQL 18 for the same expressions.

use rusty_funcs::Registry;
use rusty_types::datum::Datum;
use rusty_types::geometry::Point;
use rusty_types::oid::{
    OID_BOOL, OID_BOX, OID_CIRCLE, OID_FLOAT8, OID_INT4, OID_LINE, OID_LSEG, OID_PATH, OID_POINT,
    OID_POLYGON,
};
use rusty_types::typeio::TypeIo;

fn point(x: f64, y: f64) -> Datum {
    Datum::Point(Point::new(x, y))
}

fn parse(oid: u32, text: &str) -> Datum {
    TypeIo::from_text(oid, text).unwrap()
}

fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry
        .call(name, args)
        .unwrap_or_else(|error| panic!("{name}({args:?}): {error}"))
}

fn approx(left: f64, right: f64) {
    assert!((left - right).abs() < 1e-9, "{left} != {right}");
}

fn float(value: Datum) -> f64 {
    match value {
        Datum::Float8(value) => value,
        other => panic!("expected float8, got {other:?}"),
    }
}

fn boolean(value: Datum) -> bool {
    match value {
        Datum::Bool(value) => value,
        other => panic!("expected bool, got {other:?}"),
    }
}

fn expect_point(value: Datum, x: f64, y: f64) {
    match value {
        Datum::Point(point) => {
            approx(point.x, x);
            approx(point.y, y);
        }
        other => panic!("expected point, got {other:?}"),
    }
}

fn assert_same(registry: &Registry, function: &str, operator: &str, args: &[Datum]) {
    let actual = call(registry, function, args);
    let expected = call(registry, operator, args);
    match (&actual, &expected) {
        (Datum::Float8(left), Datum::Float8(right)) => approx(*left, *right),
        (Datum::Point(left), Datum::Point(right)) => {
            approx(left.x, right.x);
            approx(left.y, right.y);
        }
        _ => assert_eq!(
            actual, expected,
            "{function} differs from {operator} for {args:?}"
        ),
    }
}

#[test]
fn geometry_names_are_registered() {
    let registry = Registry::bootstrap();
    let signatures: &[(&str, &[u32], u32)] = &[
        // point
        ("point_above", &[OID_POINT, OID_POINT], OID_BOOL),
        ("point_add", &[OID_POINT, OID_POINT], OID_POINT),
        ("point_below", &[OID_POINT, OID_POINT], OID_BOOL),
        ("point_distance", &[OID_POINT, OID_POINT], OID_FLOAT8),
        ("point_div", &[OID_POINT, OID_POINT], OID_POINT),
        ("point_eq", &[OID_POINT, OID_POINT], OID_BOOL),
        ("point_horiz", &[OID_POINT, OID_POINT], OID_BOOL),
        ("point_left", &[OID_POINT, OID_POINT], OID_BOOL),
        ("point_mul", &[OID_POINT, OID_POINT], OID_POINT),
        ("point_ne", &[OID_POINT, OID_POINT], OID_BOOL),
        ("point_right", &[OID_POINT, OID_POINT], OID_BOOL),
        ("point_sub", &[OID_POINT, OID_POINT], OID_POINT),
        ("point_vert", &[OID_POINT, OID_POINT], OID_BOOL),
        // box
        ("box_above", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_above_eq", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_add", &[OID_BOX, OID_POINT], OID_BOX),
        ("box_below", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_below_eq", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_center", &[OID_BOX], OID_POINT),
        ("box_contain", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_contain_pt", &[OID_BOX, OID_POINT], OID_BOOL),
        ("box_contained", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_distance", &[OID_BOX, OID_BOX], OID_FLOAT8),
        ("box_div", &[OID_BOX, OID_POINT], OID_BOX),
        ("box_eq", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_ge", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_gt", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_intersect", &[OID_BOX, OID_BOX], OID_BOX),
        ("box_le", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_left", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_lt", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_mul", &[OID_BOX, OID_POINT], OID_BOX),
        ("box_overabove", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_overbelow", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_overlap", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_overleft", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_overright", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_right", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_same", &[OID_BOX, OID_BOX], OID_BOOL),
        ("box_sub", &[OID_BOX, OID_POINT], OID_BOX),
        // circle
        ("circle_above", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_add_pt", &[OID_CIRCLE, OID_POINT], OID_CIRCLE),
        ("circle_below", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_center", &[OID_CIRCLE], OID_POINT),
        ("circle_contain", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_contain_pt", &[OID_CIRCLE, OID_POINT], OID_BOOL),
        ("circle_contained", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_distance", &[OID_CIRCLE, OID_CIRCLE], OID_FLOAT8),
        ("circle_div_pt", &[OID_CIRCLE, OID_POINT], OID_CIRCLE),
        ("circle_eq", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_ge", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_gt", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_le", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_left", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_lt", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_mul_pt", &[OID_CIRCLE, OID_POINT], OID_CIRCLE),
        ("circle_ne", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_overabove", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_overbelow", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_overlap", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_overleft", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_overright", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_right", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_same", &[OID_CIRCLE, OID_CIRCLE], OID_BOOL),
        ("circle_sub_pt", &[OID_CIRCLE, OID_POINT], OID_CIRCLE),
        // line
        ("line_distance", &[OID_LINE, OID_LINE], OID_FLOAT8),
        ("line_eq", &[OID_LINE, OID_LINE], OID_BOOL),
        ("line_horizontal", &[OID_LINE], OID_BOOL),
        ("line_interpt", &[OID_LINE, OID_LINE], OID_POINT),
        ("line_intersect", &[OID_LINE, OID_LINE], OID_BOOL),
        ("line_parallel", &[OID_LINE, OID_LINE], OID_BOOL),
        ("line_perp", &[OID_LINE, OID_LINE], OID_BOOL),
        ("line_vertical", &[OID_LINE], OID_BOOL),
        // lseg
        ("lseg_center", &[OID_LSEG], OID_POINT),
        ("lseg_distance", &[OID_LSEG, OID_LSEG], OID_FLOAT8),
        ("lseg_eq", &[OID_LSEG, OID_LSEG], OID_BOOL),
        ("lseg_ge", &[OID_LSEG, OID_LSEG], OID_BOOL),
        ("lseg_gt", &[OID_LSEG, OID_LSEG], OID_BOOL),
        ("lseg_horizontal", &[OID_LSEG], OID_BOOL),
        ("lseg_interpt", &[OID_LSEG, OID_LSEG], OID_POINT),
        ("lseg_intersect", &[OID_LSEG, OID_LSEG], OID_BOOL),
        ("lseg_le", &[OID_LSEG, OID_LSEG], OID_BOOL),
        ("lseg_length", &[OID_LSEG], OID_FLOAT8),
        ("lseg_lt", &[OID_LSEG, OID_LSEG], OID_BOOL),
        ("lseg_ne", &[OID_LSEG, OID_LSEG], OID_BOOL),
        ("lseg_parallel", &[OID_LSEG, OID_LSEG], OID_BOOL),
        ("lseg_perp", &[OID_LSEG, OID_LSEG], OID_BOOL),
        ("lseg_vertical", &[OID_LSEG], OID_BOOL),
        // path
        ("path_add", &[OID_PATH, OID_PATH], OID_PATH),
        ("path_add_pt", &[OID_PATH, OID_POINT], OID_PATH),
        ("path_contain_pt", &[OID_PATH, OID_POINT], OID_BOOL),
        ("path_distance", &[OID_PATH, OID_PATH], OID_FLOAT8),
        ("path_div_pt", &[OID_PATH, OID_POINT], OID_PATH),
        ("path_inter", &[OID_PATH, OID_PATH], OID_BOOL),
        ("path_length", &[OID_PATH], OID_FLOAT8),
        ("path_mul_pt", &[OID_PATH, OID_POINT], OID_PATH),
        ("path_n_eq", &[OID_PATH, OID_PATH], OID_BOOL),
        ("path_n_ge", &[OID_PATH, OID_PATH], OID_BOOL),
        ("path_n_gt", &[OID_PATH, OID_PATH], OID_BOOL),
        ("path_n_le", &[OID_PATH, OID_PATH], OID_BOOL),
        ("path_n_lt", &[OID_PATH, OID_PATH], OID_BOOL),
        ("path_npoints", &[OID_PATH], OID_INT4),
        ("path_sub_pt", &[OID_PATH, OID_POINT], OID_PATH),
        // poly
        ("poly_above", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_below", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_center", &[OID_POLYGON], OID_POINT),
        ("poly_contain", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_contain_pt", &[OID_POLYGON, OID_POINT], OID_BOOL),
        ("poly_contained", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_distance", &[OID_POLYGON, OID_POLYGON], OID_FLOAT8),
        ("poly_left", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_npoints", &[OID_POLYGON], OID_INT4),
        ("poly_overabove", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_overbelow", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_overlap", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_overleft", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_overright", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_right", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
        ("poly_same", &[OID_POLYGON, OID_POLYGON], OID_BOOL),
    ];
    for (name, args, ret) in signatures {
        let def = registry
            .lookup(name, args)
            .unwrap_or_else(|error| panic!("{name}({args:?}): {error}"));
        assert_eq!(def.ret, *ret, "{name}");
        assert_eq!(def.args, *args, "{name}");
    }
}

#[test]
fn point_function_names() {
    let registry = Registry::bootstrap();
    approx(
        float(call(
            &registry,
            "point_distance",
            &[point(0.0, 0.0), point(3.0, 4.0)],
        )),
        5.0,
    );
    assert_eq!(
        call(&registry, "point_add", &[point(1.0, 2.0), point(3.0, 4.0)]),
        point(4.0, 6.0)
    );
    assert_eq!(
        call(&registry, "point_sub", &[point(3.0, 4.0), point(1.0, 2.0)]),
        point(2.0, 2.0)
    );
    assert_eq!(
        call(&registry, "point_mul", &[point(3.0, 4.0), point(1.0, 2.0)]),
        point(-5.0, 10.0)
    );
    assert_eq!(
        call(&registry, "point_div", &[point(3.0, 4.0), point(1.0, 2.0)]),
        point(2.2, -0.4)
    );

    assert!(boolean(call(
        &registry,
        "point_eq",
        &[point(1.0, 2.0), point(1.000000001, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "point_ne",
        &[point(1.0, 2.0), point(3.0, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "point_left",
        &[point(1.0, 2.0), point(3.0, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "point_right",
        &[point(3.0, 2.0), point(1.0, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "point_above",
        &[point(1.0, 3.0), point(1.0, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "point_below",
        &[point(1.0, 2.0), point(1.0, 3.0)]
    )));
    assert!(boolean(call(
        &registry,
        "point_horiz",
        &[point(1.0, 2.0), point(5.0, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "point_vert",
        &[point(1.0, 2.0), point(1.0, 9.0)]
    )));

    for (function, operator) in [
        ("point_distance", "<->"),
        ("point_add", "+"),
        ("point_sub", "-"),
        ("point_mul", "*"),
        ("point_div", "/"),
        ("point_eq", "~="),
        ("point_ne", "<>"),
        ("point_left", "<<"),
        ("point_right", ">>"),
        ("point_above", "|>>"),
        ("point_below", "<<|"),
        ("point_horiz", "?-"),
        ("point_vert", "?|"),
    ] {
        assert_same(
            &registry,
            function,
            operator,
            &[point(1.0, 2.0), point(3.0, 4.0)],
        );
    }
}

#[test]
fn box_function_names() {
    let registry = Registry::bootstrap();
    let rect = parse(OID_BOX, "(0,0),(2,2)");
    let overlapping = parse(OID_BOX, "(1,1),(4,4)");
    let outer = parse(OID_BOX, "(0,0),(4,4)");

    assert_eq!(
        call(
            &registry,
            "box_add",
            &[parse(OID_BOX, "(0,0),(1,1)"), point(1.0, 2.0)]
        ),
        parse(OID_BOX, "(1,2),(2,3)")
    );
    assert_eq!(
        call(
            &registry,
            "box_sub",
            &[parse(OID_BOX, "(1,2),(2,3)"), point(1.0, 2.0)]
        ),
        parse(OID_BOX, "(0,0),(1,1)")
    );
    assert_eq!(
        call(
            &registry,
            "box_mul",
            &[parse(OID_BOX, "(0,0),(1,1)"), point(1.0, 1.0)]
        ),
        parse(OID_BOX, "(0,0),(0,2)")
    );
    assert_eq!(
        call(
            &registry,
            "box_div",
            &[parse(OID_BOX, "(0,0),(2,0)"), point(2.0, 0.0)]
        ),
        parse(OID_BOX, "(0,0),(1,0)")
    );

    expect_point(
        call(&registry, "box_center", std::slice::from_ref(&rect)),
        1.0,
        1.0,
    );
    approx(
        float(call(
            &registry,
            "box_distance",
            &[parse(OID_BOX, "(0,0),(1,1)"), parse(OID_BOX, "(1,1),(3,3)")],
        )),
        1.5f64.hypot(1.5),
    );
    assert_eq!(
        call(
            &registry,
            "box_intersect",
            &[rect.clone(), overlapping.clone()]
        ),
        parse(OID_BOX, "(1,1),(2,2)")
    );
    assert_eq!(
        call(
            &registry,
            "box_intersect",
            &[rect.clone(), parse(OID_BOX, "(5,5),(6,6)")]
        ),
        Datum::Null
    );
    assert!(boolean(call(
        &registry,
        "box_contain",
        &[outer.clone(), rect.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "box_contained",
        &[rect.clone(), outer.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "box_contain_pt",
        &[rect.clone(), point(1.0, 1.0)]
    )));
    assert!(!boolean(call(
        &registry,
        "box_contain_pt",
        &[rect.clone(), point(3.0, 3.0)]
    )));

    let lower = parse(OID_BOX, "(0,0),(1,1)");
    let upper = parse(OID_BOX, "(2,2),(3,3)");
    assert!(boolean(call(
        &registry,
        "box_left",
        &[lower.clone(), upper.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "box_right",
        &[upper.clone(), lower.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "box_below",
        &[lower.clone(), upper.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "box_above",
        &[upper.clone(), lower.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "box_overlap",
        &[rect.clone(), overlapping.clone()]
    )));
    assert!(!boolean(call(
        &registry,
        "box_overlap",
        &[lower.clone(), upper.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "box_same",
        &[rect.clone(), parse(OID_BOX, "(0,0),(2,2)")]
    )));

    for (function, operator, args) in [
        ("box_center", "@@", vec![rect.clone()]),
        ("box_add", "+", vec![rect.clone(), point(1.0, 2.0)]),
        ("box_sub", "-", vec![rect.clone(), point(1.0, 2.0)]),
        ("box_mul", "*", vec![rect.clone(), point(1.0, 2.0)]),
        ("box_div", "/", vec![rect.clone(), point(1.0, 2.0)]),
        ("box_distance", "<->", vec![lower.clone(), upper.clone()]),
        (
            "box_intersect",
            "#",
            vec![rect.clone(), overlapping.clone()],
        ),
        ("box_contain_pt", "@>", vec![rect.clone(), point(1.0, 1.0)]),
        ("box_contain", "@>", vec![outer.clone(), rect.clone()]),
        ("box_contained", "<@", vec![rect.clone(), outer]),
        ("box_above", "|>>", vec![upper.clone(), lower.clone()]),
        ("box_above_eq", ">^", vec![upper.clone(), lower.clone()]),
        ("box_below", "<<|", vec![lower.clone(), upper.clone()]),
        ("box_below_eq", "<^", vec![lower.clone(), upper.clone()]),
        ("box_left", "<<", vec![lower.clone(), upper.clone()]),
        ("box_right", ">>", vec![upper.clone(), lower.clone()]),
        (
            "box_overabove",
            "|&>",
            vec![rect.clone(), overlapping.clone()],
        ),
        (
            "box_overbelow",
            "&<|",
            vec![rect.clone(), overlapping.clone()],
        ),
        ("box_overlap", "&&", vec![rect.clone(), overlapping.clone()]),
        (
            "box_overleft",
            "&<",
            vec![rect.clone(), overlapping.clone()],
        ),
        (
            "box_overright",
            "&>",
            vec![rect.clone(), overlapping.clone()],
        ),
        ("box_same", "~=", vec![rect.clone(), overlapping.clone()]),
        ("box_eq", "=", vec![rect.clone(), overlapping.clone()]),
        ("box_lt", "<", vec![lower.clone(), upper.clone()]),
        ("box_le", "<=", vec![lower.clone(), upper.clone()]),
        ("box_gt", ">", vec![upper.clone(), lower.clone()]),
        ("box_ge", ">=", vec![upper.clone(), lower.clone()]),
    ] {
        assert_same(&registry, function, operator, &args);
    }
}

#[test]
fn lseg_and_line_function_names() {
    let registry = Registry::bootstrap();
    let diagonal = parse(OID_LSEG, "[(0,0),(2,2)]");
    let crossing = parse(OID_LSEG, "[(0,2),(2,0)]");
    let disjoint = parse(OID_LSEG, "[(5,5),(6,6)]");

    expect_point(
        call(&registry, "lseg_center", std::slice::from_ref(&diagonal)),
        1.0,
        1.0,
    );
    approx(
        float(call(
            &registry,
            "lseg_length",
            &[parse(OID_LSEG, "[(0,0),(3,4)]")],
        )),
        5.0,
    );
    approx(
        float(call(
            &registry,
            "lseg_distance",
            &[
                parse(OID_LSEG, "[(0,0),(1,0)]"),
                parse(OID_LSEG, "[(0,3),(1,3)]"),
            ],
        )),
        3.0,
    );
    assert!(boolean(call(
        &registry,
        "lseg_intersect",
        &[diagonal.clone(), crossing.clone()]
    )));
    assert!(!boolean(call(
        &registry,
        "lseg_intersect",
        &[diagonal.clone(), disjoint.clone()]
    )));
    expect_point(
        call(
            &registry,
            "lseg_interpt",
            &[diagonal.clone(), crossing.clone()],
        ),
        1.0,
        1.0,
    );
    assert_eq!(
        call(
            &registry,
            "lseg_interpt",
            &[diagonal.clone(), disjoint.clone()]
        ),
        Datum::Null
    );
    assert!(boolean(call(
        &registry,
        "lseg_eq",
        &[diagonal.clone(), parse(OID_LSEG, "[(0,0),(2,2)]")]
    )));
    assert!(boolean(call(
        &registry,
        "lseg_ne",
        &[diagonal.clone(), crossing.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "lseg_lt",
        &[parse(OID_LSEG, "[(0,0),(1,0)]"), diagonal.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "lseg_le",
        &[diagonal.clone(), parse(OID_LSEG, "[(0,0),(2,2)]")]
    )));
    assert!(boolean(call(
        &registry,
        "lseg_gt",
        &[diagonal.clone(), parse(OID_LSEG, "[(0,0),(1,0)]")]
    )));
    assert!(boolean(call(
        &registry,
        "lseg_ge",
        &[diagonal.clone(), parse(OID_LSEG, "[(0,0),(2,2)]")]
    )));
    assert!(boolean(call(
        &registry,
        "lseg_horizontal",
        &[parse(OID_LSEG, "[(0,0),(1,0)]")]
    )));
    assert!(boolean(call(
        &registry,
        "lseg_vertical",
        &[parse(OID_LSEG, "[(0,0),(0,1)]")]
    )));
    assert!(boolean(call(
        &registry,
        "lseg_parallel",
        &[diagonal.clone(), parse(OID_LSEG, "[(0,1),(2,3)]")]
    )));
    assert!(boolean(call(
        &registry,
        "lseg_perp",
        &[
            parse(OID_LSEG, "[(0,0),(1,0)]"),
            parse(OID_LSEG, "[(0,0),(0,1)]")
        ]
    )));

    let horizontal = parse(OID_LINE, "{0,1,-2}");
    let vertical = parse(OID_LINE, "{1,0,-1}");
    let parallel = parse(OID_LINE, "{0,2,-4}");
    let other_horizontal = parse(OID_LINE, "{0,1,-1}");

    approx(
        float(call(
            &registry,
            "line_distance",
            &[horizontal.clone(), other_horizontal.clone()],
        )),
        1.0,
    );
    assert!(boolean(call(
        &registry,
        "line_parallel",
        &[horizontal.clone(), parallel.clone()]
    )));
    assert!(!boolean(call(
        &registry,
        "line_parallel",
        &[horizontal.clone(), vertical.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "line_perp",
        &[horizontal.clone(), vertical.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "line_eq",
        &[horizontal.clone(), parse(OID_LINE, "{0,2,-4}")]
    )));
    assert!(boolean(call(
        &registry,
        "line_intersect",
        &[horizontal.clone(), vertical.clone()]
    )));
    expect_point(
        call(
            &registry,
            "line_interpt",
            &[horizontal.clone(), vertical.clone()],
        ),
        1.0,
        2.0,
    );
    assert_eq!(
        call(
            &registry,
            "line_interpt",
            &[horizontal.clone(), parallel.clone()]
        ),
        Datum::Null
    );
    assert!(boolean(call(
        &registry,
        "line_horizontal",
        std::slice::from_ref(&horizontal)
    )));
    assert!(boolean(call(
        &registry,
        "line_vertical",
        std::slice::from_ref(&vertical)
    )));

    for (function, operator, args) in [
        ("lseg_center", "@@", vec![diagonal.clone()]),
        ("lseg_length", "@-@", vec![diagonal.clone()]),
        (
            "lseg_distance",
            "<->",
            vec![
                parse(OID_LSEG, "[(0,0),(1,0)]"),
                parse(OID_LSEG, "[(0,3),(1,3)]"),
            ],
        ),
        ("lseg_eq", "=", vec![diagonal.clone(), crossing.clone()]),
        (
            "lseg_lt",
            "<",
            vec![parse(OID_LSEG, "[(0,0),(1,0)]"), diagonal.clone()],
        ),
        (
            "lseg_le",
            "<=",
            vec![parse(OID_LSEG, "[(0,0),(1,0)]"), diagonal.clone()],
        ),
        (
            "lseg_gt",
            ">",
            vec![diagonal.clone(), parse(OID_LSEG, "[(0,0),(1,0)]")],
        ),
        (
            "lseg_ge",
            ">=",
            vec![diagonal.clone(), parse(OID_LSEG, "[(0,0),(1,0)]")],
        ),
        ("lseg_ne", "<>", vec![diagonal.clone(), crossing.clone()]),
        (
            "lseg_horizontal",
            "ishorizontal",
            vec![parse(OID_LSEG, "[(0,0),(1,0)]")],
        ),
        (
            "lseg_vertical",
            "isvertical",
            vec![parse(OID_LSEG, "[(0,0),(0,1)]")],
        ),
        (
            "lseg_parallel",
            "?||",
            vec![diagonal.clone(), parse(OID_LSEG, "[(0,1),(2,3)]")],
        ),
        (
            "lseg_intersect",
            "?#",
            vec![diagonal.clone(), crossing.clone()],
        ),
        (
            "lseg_perp",
            "?-|",
            vec![
                parse(OID_LSEG, "[(0,0),(1,0)]"),
                parse(OID_LSEG, "[(0,0),(0,1)]"),
            ],
        ),
        (
            "lseg_interpt",
            "#",
            vec![diagonal.clone(), crossing.clone()],
        ),
        (
            "line_distance",
            "<->",
            vec![horizontal.clone(), other_horizontal.clone()],
        ),
        (
            "line_eq",
            "=",
            vec![horizontal.clone(), parse(OID_LINE, "{0,2,-4}")],
        ),
        ("line_horizontal", "ishorizontal", vec![horizontal.clone()]),
        ("line_vertical", "isvertical", vec![vertical.clone()]),
        (
            "line_intersect",
            "?#",
            vec![horizontal.clone(), vertical.clone()],
        ),
        (
            "line_parallel",
            "isparallel",
            vec![horizontal.clone(), parallel.clone()],
        ),
        (
            "line_perp",
            "isperp",
            vec![horizontal.clone(), vertical.clone()],
        ),
        (
            "line_interpt",
            "#",
            vec![horizontal.clone(), vertical.clone()],
        ),
    ] {
        assert_same(&registry, function, operator, &args);
    }
}

#[test]
fn path_function_names() {
    let registry = Registry::bootstrap();
    let path = parse(OID_PATH, "[(0,0),(3,4)]");
    let crossing = parse(OID_PATH, "[(0,4),(3,0)]");
    let other = parse(OID_PATH, "[(10,10),(11,11)]");

    assert_eq!(
        call(&registry, "path_npoints", std::slice::from_ref(&path)),
        Datum::Int4(2)
    );
    approx(
        float(call(&registry, "path_length", std::slice::from_ref(&path))),
        5.0,
    );
    assert_eq!(
        call(
            &registry,
            "path_add",
            &[
                parse(OID_PATH, "[(0,0),(1,1)]"),
                parse(OID_PATH, "[(2,2),(3,3)]")
            ]
        ),
        parse(OID_PATH, "[(0,0),(1,1),(2,2),(3,3)]")
    );
    assert_eq!(
        call(
            &registry,
            "path_add_pt",
            &[parse(OID_PATH, "[(0,0),(1,1)]"), point(1.0, 2.0)]
        ),
        parse(OID_PATH, "[(1,2),(2,3)]")
    );
    assert_eq!(
        call(
            &registry,
            "path_sub_pt",
            &[parse(OID_PATH, "[(1,2),(2,3)]"), point(1.0, 2.0)]
        ),
        parse(OID_PATH, "[(0,0),(1,1)]")
    );
    assert_eq!(
        call(
            &registry,
            "path_mul_pt",
            &[parse(OID_PATH, "[(3,4)]"), point(1.0, 2.0)]
        ),
        parse(OID_PATH, "[(-5,10)]")
    );
    assert_eq!(
        call(
            &registry,
            "path_div_pt",
            &[parse(OID_PATH, "[(4,8)]"), point(2.0, 2.0)]
        ),
        parse(OID_PATH, "[(3,1)]")
    );
    assert!(boolean(call(
        &registry,
        "path_contain_pt",
        &[parse(OID_PATH, "[(0,0),(2,0)]"), point(1.0, 0.0)]
    )));
    assert!(!boolean(call(
        &registry,
        "path_contain_pt",
        &[parse(OID_PATH, "[(0,0),(2,0)]"), point(0.5, 0.5)]
    )));
    approx(
        float(call(
            &registry,
            "path_distance",
            &[
                parse(OID_PATH, "[(0,0),(0,10)]"),
                parse(OID_PATH, "[(5,5),(5,6)]"),
            ],
        )),
        5.0,
    );
    assert!(boolean(call(
        &registry,
        "path_inter",
        &[path.clone(), crossing.clone()]
    )));
    assert!(!boolean(call(
        &registry,
        "path_inter",
        &[path.clone(), other.clone()]
    )));

    let short = parse(OID_PATH, "[(0,0),(1,1)]");
    let long = parse(OID_PATH, "[(0,0),(1,1),(2,2)]");
    assert!(boolean(call(
        &registry,
        "path_n_lt",
        &[short.clone(), long.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "path_n_le",
        &[short.clone(), long.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "path_n_gt",
        &[long.clone(), short.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "path_n_ge",
        &[long.clone(), short.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "path_n_eq",
        &[short.clone(), parse(OID_PATH, "[(2,2),(3,3)]")]
    )));

    for (function, operator, args) in [
        ("path_length", "@-@", vec![path.clone()]),
        ("path_npoints", "#", vec![path.clone()]),
        (
            "path_add",
            "+",
            vec![short.clone(), parse(OID_PATH, "[(2,2),(3,3)]")],
        ),
        ("path_add_pt", "+", vec![short.clone(), point(1.0, 2.0)]),
        ("path_sub_pt", "-", vec![short.clone(), point(1.0, 2.0)]),
        ("path_mul_pt", "*", vec![short.clone(), point(1.0, 2.0)]),
        ("path_div_pt", "/", vec![short.clone(), point(1.0, 2.0)]),
        (
            "path_contain_pt",
            "@>",
            vec![short.clone(), point(1.0, 1.0)],
        ),
        (
            "path_distance",
            "<->",
            vec![
                parse(OID_PATH, "[(0,0),(0,10)]"),
                parse(OID_PATH, "[(5,5),(5,6)]"),
            ],
        ),
        ("path_inter", "?#", vec![path.clone(), crossing.clone()]),
        ("path_n_eq", "=", vec![short.clone(), long.clone()]),
        ("path_n_lt", "<", vec![short.clone(), long.clone()]),
        ("path_n_le", "<=", vec![short.clone(), long.clone()]),
        ("path_n_gt", ">", vec![long.clone(), short.clone()]),
        ("path_n_ge", ">=", vec![long.clone(), short.clone()]),
    ] {
        assert_same(&registry, function, operator, &args);
    }
}

#[test]
fn polygon_function_names() {
    let registry = Registry::bootstrap();
    let triangle = parse(OID_POLYGON, "((0,0),(2,0),(0,2))");
    let inner = parse(OID_POLYGON, "((0,0),(1,0),(0,1))");
    let far = parse(OID_POLYGON, "((5,0),(6,0),(5,1))");
    let outer = parse(OID_POLYGON, "((0,0),(10,0),(10,10),(0,10))");

    expect_point(
        call(&registry, "poly_center", std::slice::from_ref(&triangle)),
        2.0 / 3.0,
        2.0 / 3.0,
    );
    assert_eq!(
        call(&registry, "poly_npoints", std::slice::from_ref(&triangle)),
        Datum::Int4(3)
    );
    assert!(boolean(call(
        &registry,
        "poly_contain_pt",
        &[triangle.clone(), point(0.5, 0.5)]
    )));
    assert!(!boolean(call(
        &registry,
        "poly_contain_pt",
        &[triangle.clone(), point(5.0, 5.0)]
    )));
    approx(
        float(call(
            &registry,
            "poly_distance",
            &[triangle.clone(), far.clone()],
        )),
        3.0,
    );
    assert!(boolean(call(
        &registry,
        "poly_contain",
        &[outer.clone(), inner.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "poly_contained",
        &[inner.clone(), outer.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "poly_overlap",
        &[triangle.clone(), inner.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "poly_same",
        &[triangle.clone(), parse(OID_POLYGON, "((0,0),(2,0),(0,2))")]
    )));
    assert!(boolean(call(
        &registry,
        "poly_left",
        &[inner.clone(), parse(OID_POLYGON, "((5,0),(6,0),(5,1))")]
    )));

    for (function, operator, args) in [
        ("poly_center", "@@", vec![triangle.clone()]),
        ("poly_npoints", "#", vec![triangle.clone()]),
        (
            "poly_contain_pt",
            "@>",
            vec![triangle.clone(), point(0.5, 0.5)],
        ),
        ("poly_distance", "<->", vec![triangle.clone(), far.clone()]),
        ("poly_contain", "@>", vec![outer.clone(), inner.clone()]),
        ("poly_contained", "<@", vec![inner.clone(), outer.clone()]),
        ("poly_overlap", "&&", vec![triangle.clone(), inner.clone()]),
        ("poly_left", "<<", vec![inner.clone(), far.clone()]),
        ("poly_right", ">>", vec![far.clone(), inner.clone()]),
        ("poly_below", "<<|", vec![inner.clone(), far.clone()]),
        ("poly_above", "|>>", vec![far.clone(), inner.clone()]),
        (
            "poly_overabove",
            "|&>",
            vec![triangle.clone(), inner.clone()],
        ),
        (
            "poly_overbelow",
            "&<|",
            vec![triangle.clone(), inner.clone()],
        ),
        ("poly_overleft", "&<", vec![triangle.clone(), inner.clone()]),
        (
            "poly_overright",
            "&>",
            vec![triangle.clone(), inner.clone()],
        ),
        ("poly_same", "~=", vec![triangle.clone(), inner.clone()]),
    ] {
        assert_same(&registry, function, operator, &args);
    }
}

#[test]
fn circle_function_names() {
    let registry = Registry::bootstrap();
    let big = parse(OID_CIRCLE, "<(0,0),2>");
    let small = parse(OID_CIRCLE, "<(1,0),1>");
    let far = parse(OID_CIRCLE, "<(5,0),1>");

    expect_point(
        call(&registry, "circle_center", std::slice::from_ref(&big)),
        0.0,
        0.0,
    );
    assert!(boolean(call(
        &registry,
        "circle_contain_pt",
        &[big.clone(), point(1.0, 1.0)]
    )));
    assert!(!boolean(call(
        &registry,
        "circle_contain_pt",
        &[big.clone(), point(2.0, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "circle_contain",
        &[big.clone(), small.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "circle_contained",
        &[small.clone(), big.clone()]
    )));
    approx(
        float(call(
            &registry,
            "circle_distance",
            &[big.clone(), far.clone()],
        )),
        2.0,
    );
    assert!(boolean(call(
        &registry,
        "circle_overlap",
        &[big.clone(), parse(OID_CIRCLE, "<(1.5,0),1>")]
    )));
    assert!(!boolean(call(
        &registry,
        "circle_overlap",
        &[big.clone(), far.clone()]
    )));
    assert_eq!(
        call(
            &registry,
            "circle_add_pt",
            &[parse(OID_CIRCLE, "<(0,0),1>"), point(1.0, 2.0)]
        ),
        parse(OID_CIRCLE, "<(1,2),1>")
    );
    assert_eq!(
        call(
            &registry,
            "circle_sub_pt",
            &[parse(OID_CIRCLE, "<(1,2),1>"), point(1.0, 2.0)]
        ),
        parse(OID_CIRCLE, "<(0,0),1>")
    );
    match call(
        &registry,
        "circle_mul_pt",
        &[parse(OID_CIRCLE, "<(1,1),1>"), point(2.0, 3.0)],
    ) {
        Datum::Circle(circle) => {
            approx(circle.center.x, -1.0);
            approx(circle.center.y, 5.0);
            approx(circle.radius, 13f64.sqrt());
        }
        other => panic!("expected circle, got {other:?}"),
    }
    assert_eq!(
        call(
            &registry,
            "circle_div_pt",
            &[parse(OID_CIRCLE, "<(2,2),2>"), point(2.0, 0.0)]
        ),
        parse(OID_CIRCLE, "<(1,1),1>")
    );

    for (function, operator, args) in [
        ("circle_center", "@@", vec![big.clone()]),
        (
            "circle_contain_pt",
            "@>",
            vec![big.clone(), point(1.0, 1.0)],
        ),
        ("circle_contain", "@>", vec![big.clone(), small.clone()]),
        ("circle_contained", "<@", vec![small.clone(), big.clone()]),
        ("circle_distance", "<->", vec![big.clone(), far.clone()]),
        ("circle_overlap", "&&", vec![big.clone(), small.clone()]),
        (
            "circle_add_pt",
            "+",
            vec![parse(OID_CIRCLE, "<(0,0),1>"), point(1.0, 2.0)],
        ),
        (
            "circle_sub_pt",
            "-",
            vec![parse(OID_CIRCLE, "<(0,0),1>"), point(1.0, 2.0)],
        ),
        (
            "circle_mul_pt",
            "*",
            vec![parse(OID_CIRCLE, "<(1,1),1>"), point(2.0, 3.0)],
        ),
        (
            "circle_div_pt",
            "/",
            vec![parse(OID_CIRCLE, "<(2,2),2>"), point(2.0, 0.0)],
        ),
        ("circle_above", "|>>", vec![big.clone(), small.clone()]),
        ("circle_below", "<<|", vec![big.clone(), small.clone()]),
        ("circle_left", "<<", vec![small.clone(), big.clone()]),
        ("circle_right", ">>", vec![small.clone(), big.clone()]),
        ("circle_overabove", "|&>", vec![big.clone(), small.clone()]),
        ("circle_overbelow", "&<|", vec![big.clone(), small.clone()]),
        ("circle_overleft", "&<", vec![big.clone(), small.clone()]),
        ("circle_overright", "&>", vec![big.clone(), small.clone()]),
        ("circle_same", "~=", vec![big.clone(), small.clone()]),
        ("circle_eq", "=", vec![big.clone(), small.clone()]),
        ("circle_ne", "<>", vec![big.clone(), small.clone()]),
        ("circle_lt", "<", vec![big.clone(), small.clone()]),
        ("circle_le", "<=", vec![big.clone(), small.clone()]),
        ("circle_gt", ">", vec![big.clone(), small.clone()]),
        ("circle_ge", ">=", vec![big.clone(), small.clone()]),
    ] {
        assert_same(&registry, function, operator, &args);
    }
}
