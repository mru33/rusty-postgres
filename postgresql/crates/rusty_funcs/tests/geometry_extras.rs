//! Integration tests for PostgreSQL's named geometric distance,
//! closest-point, containment and intersection functions.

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

#[test]
fn geometry_extra_functions_are_registered() {
    let registry = Registry::bootstrap();
    let signatures: &[(&str, &[u32], u32)] = &[
        ("bound_box", &[OID_BOX, OID_BOX], OID_BOX),
        ("close_ls", &[OID_LINE, OID_LSEG], OID_POINT),
        ("close_lseg", &[OID_LSEG, OID_LSEG], OID_POINT),
        ("close_pb", &[OID_POINT, OID_BOX], OID_POINT),
        ("close_pl", &[OID_POINT, OID_LINE], OID_POINT),
        ("close_ps", &[OID_POINT, OID_LSEG], OID_POINT),
        ("close_sb", &[OID_LSEG, OID_BOX], OID_POINT),
        ("dist_bp", &[OID_BOX, OID_POINT], OID_FLOAT8),
        ("dist_bs", &[OID_BOX, OID_LSEG], OID_FLOAT8),
        ("dist_cpoint", &[OID_CIRCLE, OID_POINT], OID_FLOAT8),
        ("dist_cpoly", &[OID_CIRCLE, OID_POLYGON], OID_FLOAT8),
        ("dist_lp", &[OID_LINE, OID_POINT], OID_FLOAT8),
        ("dist_ls", &[OID_LINE, OID_LSEG], OID_FLOAT8),
        ("dist_pathp", &[OID_PATH, OID_POINT], OID_FLOAT8),
        ("dist_pb", &[OID_POINT, OID_BOX], OID_FLOAT8),
        ("dist_pc", &[OID_POINT, OID_CIRCLE], OID_FLOAT8),
        ("dist_pl", &[OID_POINT, OID_LINE], OID_FLOAT8),
        ("dist_polyc", &[OID_POLYGON, OID_CIRCLE], OID_FLOAT8),
        ("dist_polyp", &[OID_POLYGON, OID_POINT], OID_FLOAT8),
        ("dist_ppath", &[OID_POINT, OID_PATH], OID_FLOAT8),
        ("dist_ppoly", &[OID_POINT, OID_POLYGON], OID_FLOAT8),
        ("dist_ps", &[OID_POINT, OID_LSEG], OID_FLOAT8),
        ("dist_sb", &[OID_LSEG, OID_BOX], OID_FLOAT8),
        ("dist_sl", &[OID_LSEG, OID_LINE], OID_FLOAT8),
        ("dist_sp", &[OID_LSEG, OID_POINT], OID_FLOAT8),
        ("inter_lb", &[OID_LINE, OID_BOX], OID_BOOL),
        ("inter_sb", &[OID_LSEG, OID_BOX], OID_BOOL),
        ("inter_sl", &[OID_LSEG, OID_LINE], OID_BOOL),
        ("npoints", &[OID_LSEG], OID_INT4),
        ("on_sb", &[OID_LSEG, OID_BOX], OID_BOOL),
        ("on_sl", &[OID_LSEG, OID_LINE], OID_BOOL),
        ("on_ps", &[OID_POINT, OID_LSEG], OID_BOOL),
        ("slope", &[OID_POINT, OID_POINT], OID_FLOAT8),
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
fn bound_box_and_slope_and_lseg_npoints() {
    let registry = Registry::bootstrap();
    let first = parse(OID_BOX, "(0,0),(1,1)");
    let second = parse(OID_BOX, "(2,2),(3,3)");
    assert_eq!(
        call(&registry, "bound_box", &[first, second]),
        parse(OID_BOX, "(0,0),(3,3)")
    );
    let overlapping = parse(OID_BOX, "(0.5,0.5),(2,2)");
    assert_eq!(
        call(
            &registry,
            "bound_box",
            &[parse(OID_BOX, "(0,0),(1,1)"), overlapping]
        ),
        parse(OID_BOX, "(0,0),(2,2)")
    );

    approx(
        float(call(
            &registry,
            "slope",
            &[point(0.0, 0.0), point(2.0, 1.0)],
        )),
        0.5,
    );
    approx(
        float(call(
            &registry,
            "slope",
            &[point(0.0, 0.0), point(5.0, 0.0)],
        )),
        0.0,
    );
    assert_eq!(
        float(call(
            &registry,
            "slope",
            &[point(0.0, 0.0), point(0.0, 5.0)]
        ))
        .is_infinite(),
        true
    );

    assert_eq!(
        call(&registry, "npoints", &[parse(OID_LSEG, "[(0,0),(1,1)]")]),
        Datum::Int4(2)
    );
}

#[test]
fn distances_from_points() {
    let registry = Registry::bootstrap();
    let horizontal_line = parse(OID_LINE, "{0,-1,1}");
    approx(
        float(call(
            &registry,
            "dist_pl",
            &[point(0.0, 0.0), horizontal_line.clone()],
        )),
        1.0,
    );
    approx(
        float(call(
            &registry,
            "dist_lp",
            &[horizontal_line.clone(), point(0.0, 0.0)],
        )),
        1.0,
    );
    approx(
        float(call(
            &registry,
            "dist_pl",
            &[point(0.0, 3.0), horizontal_line],
        )),
        2.0,
    );

    let segment = parse(OID_LSEG, "[(1,-1),(1,1)]");
    approx(
        float(call(
            &registry,
            "dist_ps",
            &[point(0.0, 0.0), segment.clone()],
        )),
        1.0,
    );
    approx(
        float(call(
            &registry,
            "dist_sp",
            &[segment.clone(), point(0.0, 0.0)],
        )),
        1.0,
    );
    approx(
        float(call(&registry, "dist_ps", &[point(1.0, 0.0), segment])),
        0.0,
    );

    let rect = parse(OID_BOX, "(0,0),(1,1)");
    approx(
        float(call(&registry, "dist_pb", &[point(2.0, 2.0), rect.clone()])),
        2f64.sqrt(),
    );
    approx(
        float(call(&registry, "dist_bp", &[rect.clone(), point(2.0, 2.0)])),
        2f64.sqrt(),
    );
    approx(
        float(call(&registry, "dist_pb", &[point(0.5, 0.5), rect])),
        0.0,
    );

    let circle = parse(OID_CIRCLE, "<(0,0),2>");
    approx(
        float(call(
            &registry,
            "dist_pc",
            &[point(5.0, 0.0), circle.clone()],
        )),
        3.0,
    );
    approx(
        float(call(
            &registry,
            "dist_cpoint",
            &[circle.clone(), point(5.0, 0.0)],
        )),
        3.0,
    );
    approx(
        float(call(&registry, "dist_pc", &[point(1.0, 0.0), circle])),
        0.0,
    );

    let path = parse(OID_PATH, "[(0,0),(10,0)]");
    approx(
        float(call(
            &registry,
            "dist_ppath",
            &[point(5.0, 5.0), path.clone()],
        )),
        5.0,
    );
    approx(
        float(call(&registry, "dist_pathp", &[path, point(5.0, 5.0)])),
        5.0,
    );

    let polygon = parse(OID_POLYGON, "((0,0),(2,0),(0,2))");
    approx(
        float(call(
            &registry,
            "dist_ppoly",
            &[point(5.0, 0.0), polygon.clone()],
        )),
        3.0,
    );
    approx(
        float(call(
            &registry,
            "dist_polyp",
            &[polygon.clone(), point(5.0, 0.0)],
        )),
        3.0,
    );
    approx(
        float(call(&registry, "dist_ppoly", &[point(0.5, 0.5), polygon])),
        0.0,
    );
}

#[test]
fn distances_between_shapes() {
    let registry = Registry::bootstrap();
    let line = parse(OID_LINE, "{0,-1,3}");
    let segment = parse(OID_LSEG, "[(0,0),(2,0)]");
    approx(
        float(call(&registry, "dist_sl", &[segment.clone(), line.clone()])),
        3.0,
    );
    approx(
        float(call(&registry, "dist_ls", &[line, segment.clone()])),
        3.0,
    );
    let crossing_line = parse(OID_LINE, "{1,0,-1}");
    approx(
        float(call(&registry, "dist_sl", &[segment, crossing_line])),
        0.0,
    );

    let rect = parse(OID_BOX, "(0,1),(2,2)");
    let lower_segment = parse(OID_LSEG, "[(0,0),(1,0)]");
    approx(
        float(call(
            &registry,
            "dist_sb",
            &[lower_segment.clone(), rect.clone()],
        )),
        1.0,
    );
    approx(
        float(call(&registry, "dist_bs", &[rect.clone(), lower_segment])),
        1.0,
    );
    let crossing_segment = parse(OID_LSEG, "[(0.5,-1),(0.5,3)]");
    approx(
        float(call(&registry, "dist_sb", &[crossing_segment, rect])),
        0.0,
    );

    let polygon = parse(OID_POLYGON, "((0,0),(2,0),(0,2))");
    let circle = parse(OID_CIRCLE, "<(5,0),1>");
    approx(
        float(call(
            &registry,
            "dist_cpoly",
            &[circle.clone(), polygon.clone()],
        )),
        2.0,
    );
    approx(
        float(call(&registry, "dist_polyc", &[polygon.clone(), circle])),
        2.0,
    );
    let overlapping_circle = parse(OID_CIRCLE, "<(0.5,0.5),2>");
    approx(
        float(call(
            &registry,
            "dist_cpoly",
            &[overlapping_circle, polygon],
        )),
        0.0,
    );
}

#[test]
fn closest_points() {
    let registry = Registry::bootstrap();
    let horizontal_line = parse(OID_LINE, "{0,-1,1}");

    expect_point(
        call(
            &registry,
            "close_pl",
            &[point(0.0, 0.0), horizontal_line.clone()],
        ),
        0.0,
        1.0,
    );

    expect_point(
        call(
            &registry,
            "close_ps",
            &[point(0.0, 0.0), parse(OID_LSEG, "[(1,-1),(1,1)]")],
        ),
        1.0,
        0.0,
    );
    expect_point(
        call(
            &registry,
            "close_ps",
            &[point(0.0, 0.0), parse(OID_LSEG, "[(2,0),(4,0)]")],
        ),
        2.0,
        0.0,
    );

    let rect = parse(OID_BOX, "(0,0),(1,1)");
    expect_point(
        call(&registry, "close_pb", &[point(2.0, 2.0), rect.clone()]),
        1.0,
        1.0,
    );
    expect_point(
        call(&registry, "close_pb", &[point(0.5, 0.5), rect]),
        0.5,
        0.5,
    );

    expect_point(
        call(
            &registry,
            "close_ls",
            &[horizontal_line.clone(), parse(OID_LSEG, "[(0,0),(2,2)]")],
        ),
        1.0,
        1.0,
    );
    expect_point(
        call(
            &registry,
            "close_ls",
            &[horizontal_line.clone(), parse(OID_LSEG, "[(0,0),(1,0.5)]")],
        ),
        1.0,
        0.5,
    );
    assert_eq!(
        call(
            &registry,
            "close_ls",
            &[horizontal_line, parse(OID_LSEG, "[(0,0),(2,0)]")]
        ),
        Datum::Null
    );

    expect_point(
        call(
            &registry,
            "close_lseg",
            &[
                parse(OID_LSEG, "[(0,0),(1,0)]"),
                parse(OID_LSEG, "[(2,-1),(2,1)]"),
            ],
        ),
        2.0,
        0.0,
    );
    expect_point(
        call(
            &registry,
            "close_lseg",
            &[
                parse(OID_LSEG, "[(0,0),(2,2)]"),
                parse(OID_LSEG, "[(0,2),(2,0)]"),
            ],
        ),
        1.0,
        1.0,
    );
    assert_eq!(
        call(
            &registry,
            "close_lseg",
            &[
                parse(OID_LSEG, "[(0,0),(1,0)]"),
                parse(OID_LSEG, "[(0,1),(1,1)]"),
            ],
        ),
        Datum::Null
    );

    let target_box = parse(OID_BOX, "(0,1),(2,2)");
    expect_point(
        call(
            &registry,
            "close_sb",
            &[parse(OID_LSEG, "[(0,0),(1,0)]"), target_box.clone()],
        ),
        0.0,
        1.0,
    );
    expect_point(
        call(
            &registry,
            "close_sb",
            &[parse(OID_LSEG, "[(0.5,-1),(0.5,3)]"), target_box],
        ),
        0.5,
        1.5,
    );
}

#[test]
fn containment_and_intersection_predicates() {
    let registry = Registry::bootstrap();

    let line = parse(OID_LINE, "{0,-1,1}");
    assert!(boolean(call(
        &registry,
        "on_sl",
        &[parse(OID_LSEG, "[(0,1),(2,1)]"), line.clone()],
    )));
    assert!(!boolean(call(
        &registry,
        "on_sl",
        &[parse(OID_LSEG, "[(0,0),(2,1)]"), line.clone()],
    )));

    let rect = parse(OID_BOX, "(0,1),(2,2)");
    assert!(boolean(call(
        &registry,
        "on_sb",
        &[parse(OID_LSEG, "[(0.5,1.5),(1.5,1.5)]"), rect.clone()],
    )));
    assert!(!boolean(call(
        &registry,
        "on_sb",
        &[parse(OID_LSEG, "[(0.5,1.5),(3,1.5)]"), rect.clone()],
    )));

    let segment = parse(OID_LSEG, "[(0,0),(2,0)]");
    assert!(boolean(call(
        &registry,
        "on_ps",
        &[point(1.0, 0.0), segment],
    )));
    assert!(boolean(call(
        &registry,
        "on_ps",
        &[point(0.0, 0.0), parse(OID_LSEG, "[(0,0),(2,0)]")],
    )));
    assert!(!boolean(call(
        &registry,
        "on_ps",
        &[point(1.0, 1.0), parse(OID_LSEG, "[(0,0),(2,0)]")],
    )));

    assert!(boolean(call(
        &registry,
        "inter_sl",
        &[parse(OID_LSEG, "[(0,0),(2,2)]"), line.clone()],
    )));
    assert!(!boolean(call(
        &registry,
        "inter_sl",
        &[parse(OID_LSEG, "[(0,0),(1,0)]"), line.clone()],
    )));

    assert!(boolean(call(
        &registry,
        "inter_sb",
        &[parse(OID_LSEG, "[(0,0),(0,2)]"), rect.clone()],
    )));
    assert!(boolean(call(
        &registry,
        "inter_sb",
        &[parse(OID_LSEG, "[(0.5,1.5),(1.5,1.5)]"), rect.clone()],
    )));
    assert!(!boolean(call(
        &registry,
        "inter_sb",
        &[parse(OID_LSEG, "[(3,0),(4,0)]"), rect.clone()],
    )));

    assert!(boolean(call(
        &registry,
        "inter_lb",
        &[line.clone(), rect.clone()],
    )));
    assert!(!boolean(call(
        &registry,
        "inter_lb",
        &[parse(OID_LINE, "{0,-1,3}"), rect.clone()],
    )));
    assert!(boolean(call(
        &registry,
        "inter_lb",
        &[parse(OID_LINE, "{1,0,-1}"), rect],
    )));
}
