//! Integration tests for geometric functions and operators.
//!
//! Expected values were produced by PostgreSQL 18 for the same expressions.

use rusty_funcs::Registry;
use rusty_types::datum::Datum;
use rusty_types::geometry::{Box as GeoBox, Circle, Line, LineSegment, Path, Point};
use rusty_types::oid::{
    OID_BOOL, OID_BOX, OID_CIRCLE, OID_FLOAT8, OID_LINE, OID_LSEG, OID_PATH, OID_POINT, OID_POLYGON,
};
use rusty_types::typeio::TypeIo;

fn point(x: f64, y: f64) -> Datum {
    Datum::Point(Point::new(x, y))
}

fn parse(oid: u32, text: &str) -> Datum {
    TypeIo::from_text(oid, text).unwrap()
}

fn call(registry: &Registry, name: &str, args: &[Datum]) -> Datum {
    registry.call(name, args).unwrap()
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

#[test]
fn geometry_functions_are_registered() {
    let registry = Registry::bootstrap();
    for (name, args) in [
        ("<->", &[OID_POINT, OID_POINT][..]),
        ("<->", &[OID_POINT, OID_BOX]),
        ("<->", &[OID_BOX, OID_BOX]),
        ("<->", &[OID_LSEG, OID_LINE]),
        ("<->", &[OID_CIRCLE, OID_POLYGON]),
        ("@>", &[OID_BOX, OID_POINT]),
        ("<@", &[OID_POINT, OID_POLYGON]),
        ("&&", &[OID_BOX, OID_BOX]),
        ("#", &[OID_BOX, OID_BOX]),
        ("#", &[OID_LINE, OID_LINE]),
        ("area", &[OID_CIRCLE]),
        ("center", &[OID_BOX]),
        ("polygon", &[OID_CIRCLE]),
    ] {
        assert!(registry.lookup(name, args).is_ok(), "{name} {args:?}");
    }
}

#[test]
fn point_arithmetic_and_comparisons() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "<->", &[point(0.0, 0.0), point(3.0, 4.0)]),
        Datum::Float8(5.0)
    );
    assert_eq!(
        call(&registry, "*", &[point(3.0, 4.0), point(1.0, 2.0)]),
        point(-5.0, 10.0)
    );
    assert_eq!(
        call(&registry, "/", &[point(3.0, 4.0), point(1.0, 2.0)]),
        point(2.2, -0.4)
    );
    assert_eq!(
        call(&registry, "+", &[point(1.0, 2.0), point(3.0, 4.0)]),
        point(4.0, 6.0)
    );
    assert!(boolean(call(
        &registry,
        "<<",
        &[point(1.0, 2.0), point(1.0001, 2.0)]
    )));
    assert!(!boolean(call(
        &registry,
        "<<",
        &[point(1.0, 2.0), point(1.000000001, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "~=",
        &[point(1.0, 2.0), point(1.000000001, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "?-",
        &[point(1.0, 2.0), point(5.0, 2.0)]
    )));
    assert!(boolean(call(
        &registry,
        "?|",
        &[point(1.0, 2.0), point(1.0, 9.0)]
    )));
}

#[test]
fn point_distances_to_other_types() {
    let registry = Registry::bootstrap();
    let segment = parse(OID_LSEG, "[(0,0),(10,0)]");
    approx(
        float(call(&registry, "<->", &[point(5.0, 5.0), segment.clone()])),
        5.0,
    );
    approx(
        float(call(&registry, "<->", &[segment, point(5.0, 5.0)])),
        5.0,
    );
    let line = parse(OID_LINE, "{0,1,0}");
    approx(
        float(call(&registry, "<->", &[point(2.0, 3.0), line.clone()])),
        3.0,
    );
    approx(float(call(&registry, "<->", &[line, point(2.0, 3.0)])), 3.0);
    let rect = parse(OID_BOX, "(0,0),(1,1)");
    approx(
        float(call(&registry, "<->", &[point(2.0, 2.0), rect.clone()])),
        2f64.sqrt(),
    );
    approx(
        float(call(&registry, "<->", &[rect, point(2.0, 2.0)])),
        2f64.sqrt(),
    );
    let circle = parse(OID_CIRCLE, "<(0,0),2>");
    approx(
        float(call(&registry, "<->", &[point(5.0, 0.0), circle.clone()])),
        3.0,
    );
    approx(
        float(call(&registry, "<->", &[circle, point(5.0, 0.0)])),
        3.0,
    );
}

#[test]
fn point_containment() {
    let registry = Registry::bootstrap();
    assert!(boolean(call(
        &registry,
        "<@",
        &[point(0.5, 0.5), parse(OID_BOX, "(0,0),(1,1)")]
    )));
    assert!(boolean(call(
        &registry,
        "@>",
        &[parse(OID_BOX, "(0,0),(1,1)"), point(0.5, 0.5)]
    )));
    assert!(boolean(call(
        &registry,
        "<@",
        &[point(0.5, 0.5), parse(OID_POLYGON, "((0,0),(2,0),(0,2))")]
    )));
    assert!(boolean(call(
        &registry,
        "<@",
        &[point(1.0, 0.0), parse(OID_PATH, "[(0,0),(2,0)]")]
    )));
    assert!(!boolean(call(
        &registry,
        "<@",
        &[point(0.5, 0.5), parse(OID_PATH, "[(0,0),(2,0)]")]
    )));
    assert!(boolean(call(
        &registry,
        "<@",
        &[point(1.0, 0.0), parse(OID_CIRCLE, "<(0,0),2>")]
    )));
}

#[test]
fn box_operators() {
    let registry = Registry::bootstrap();
    let first = parse(OID_BOX, "(0,0),(1,1)");
    let second = parse(OID_BOX, "(0.5,0.5),(2,2)");
    assert_eq!(
        call(&registry, "#", &[first.clone(), second.clone()]),
        parse(OID_BOX, "(0.5,0.5),(1,1)")
    );
    assert_eq!(
        call(
            &registry,
            "#",
            &[first.clone(), parse(OID_BOX, "(5,5),(6,6)")]
        ),
        Datum::Null
    );
    assert!(boolean(call(
        &registry,
        "&&",
        &[first.clone(), second.clone()]
    )));
    let outer = parse(OID_BOX, "(0,0),(3,3)");
    assert!(boolean(call(
        &registry,
        "@>",
        &[outer.clone(), first.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "@>",
        &[outer.clone(), second.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "<@",
        &[first.clone(), outer.clone()]
    )));
    assert!(boolean(call(&registry, "<@", &[second.clone(), outer])));
    assert!(!boolean(call(&registry, "@>", &[second, first.clone()])));
    approx(
        float(call(
            &registry,
            "<->",
            &[first.clone(), parse(OID_BOX, "(1,1),(3,3)")],
        )),
        1.5f64.hypot(1.5),
    );
    assert_eq!(
        call(&registry, "+", &[first.clone(), point(1.0, 2.0)]),
        parse(OID_BOX, "(1,2),(2,3)")
    );
    assert_eq!(
        call(&registry, "center", std::slice::from_ref(&first)),
        point(0.5, 0.5)
    );
    assert_eq!(call(&registry, "@@", &[first]), point(0.5, 0.5));
}

#[test]
fn lseg_and_line_operators() {
    let registry = Registry::bootstrap();
    let first = parse(OID_LSEG, "[(0,0),(1,1)]");
    let second = parse(OID_LSEG, "[(1,1),(0,0)]");
    assert!(!boolean(call(
        &registry,
        "=",
        &[first.clone(), second.clone()]
    )));
    assert!(boolean(call(
        &registry,
        "=",
        &[first.clone(), parse(OID_LSEG, "[(0,0),(1,1)]")]
    )));
    assert!(boolean(call(
        &registry,
        "<",
        &[first.clone(), parse(OID_LSEG, "[(0,0),(2,2)]")]
    )));
    assert!(boolean(call(
        &registry,
        "?||",
        &[first.clone(), parse(OID_LSEG, "[(0,0),(2,2)]")]
    )));
    assert!(boolean(call(
        &registry,
        "?-|",
        &[first, parse(OID_LSEG, "[(0,1),(1,0)]")]
    )));
    assert_eq!(
        call(
            &registry,
            "#",
            &[parse(OID_LINE, "{1,0,-1}"), parse(OID_LINE, "{0,1,-2}")]
        ),
        point(1.0, 2.0)
    );
    assert!(boolean(call(
        &registry,
        "=",
        &[parse(OID_LINE, "{1,-1,0}"), parse(OID_LINE, "{2,-2,0}")]
    )));
}

#[test]
fn path_polygon_and_circle_operators() {
    let registry = Registry::bootstrap();
    let path = parse(OID_PATH, "[(0,0),(3,4)]");
    approx(
        float(call(&registry, "@-@", std::slice::from_ref(&path))),
        5.0,
    );
    assert_eq!(
        call(&registry, "#", std::slice::from_ref(&path)),
        Datum::Int4(2)
    );
    assert!(boolean(call(
        &registry,
        "isopen",
        std::slice::from_ref(&path)
    )));
    assert!(boolean(call(
        &registry,
        "isclosed",
        &[call(&registry, "pclose", &[path])]
    )));

    let polygon = parse(OID_POLYGON, "((0,0),(2,0),(0,2))");
    assert_eq!(
        call(&registry, "#", std::slice::from_ref(&polygon)),
        Datum::Int4(3)
    );
    assert!(boolean(call(
        &registry,
        "@>",
        &[polygon.clone(), point(0.5, 0.5)]
    )));
    assert!(boolean(call(
        &registry,
        "&&",
        &[polygon, parse(OID_POLYGON, "((1,1),(3,1),(1,3))")]
    )));

    let circle = parse(OID_CIRCLE, "<(0,0),2>");
    approx(
        float(call(&registry, "area", std::slice::from_ref(&circle))),
        4.0 * std::f64::consts::PI,
    );
    approx(
        float(call(&registry, "radius", std::slice::from_ref(&circle))),
        2.0,
    );
    approx(
        float(call(&registry, "diameter", std::slice::from_ref(&circle))),
        4.0,
    );
    approx(
        float(call(
            &registry,
            "<->",
            &[circle.clone(), parse(OID_CIRCLE, "<(5,0),1>")],
        )),
        2.0,
    );
    assert!(boolean(call(
        &registry,
        "@>",
        &[circle.clone(), parse(OID_CIRCLE, "<(1,0),1>")]
    )));
    match call(&registry, "polygon", &[circle]) {
        Datum::Polygon(polygon) => assert_eq!(polygon.npoints(), 12),
        other => panic!("expected polygon, got {other:?}"),
    }
}

#[test]
#[allow(clippy::type_complexity)]
fn postgres_differential_values() {
    let registry = Registry::bootstrap();
    let cases: &[(&str, &[(u32, &str)], &str, u32)] = &[
        (
            "<",
            &[(OID_LSEG, "[(0,0),(3,0)]"), (OID_LSEG, "[(0,0),(2,2)]")],
            "f",
            OID_BOOL,
        ),
        (
            ">",
            &[(OID_LSEG, "[(0,0),(3,0)]"), (OID_LSEG, "[(0,0),(2,2)]")],
            "t",
            OID_BOOL,
        ),
        (
            "<@",
            &[(OID_LSEG, "[(1,1),(2,2)]"), (OID_BOX, "(0,0),(3,3)")],
            "t",
            OID_BOOL,
        ),
        (
            "<@",
            &[(OID_LSEG, "[(1,1),(4,4)]"), (OID_BOX, "(0,0),(3,3)")],
            "f",
            OID_BOOL,
        ),
        (
            "<^",
            &[(OID_BOX, "(0,0),(2,2)"), (OID_BOX, "(2,2),(3,3)")],
            "t",
            OID_BOOL,
        ),
        (
            ">^",
            &[(OID_BOX, "(2,2),(4,4)"), (OID_BOX, "(0,0),(2,2)")],
            "t",
            OID_BOOL,
        ),
        (
            "+",
            &[(OID_PATH, "[(0,0),(1,1)]"), (OID_PATH, "[(2,2),(3,3)]")],
            "[(0,0),(1,1),(2,2),(3,3)]",
            OID_PATH,
        ),
        (
            "+",
            &[(OID_PATH, "[(0,0),(1,1)]"), (OID_POINT, "(1,2)")],
            "[(1,2),(2,3)]",
            OID_PATH,
        ),
        (
            "*",
            &[(OID_PATH, "[(3,4)]"), (OID_POINT, "(1,2)")],
            "[(-5,10)]",
            OID_PATH,
        ),
        (
            "<->",
            &[(OID_PATH, "[(0,0),(0,10)]"), (OID_PATH, "[(5,5),(5,6)]")],
            "5",
            OID_FLOAT8,
        ),
        (
            "@>",
            &[
                (OID_POLYGON, "((0,0),(10,0),(10,10),(0,10))"),
                (OID_POLYGON, "((1,1),(2,1),(1,2))"),
            ],
            "t",
            OID_BOOL,
        ),
        (
            "~=",
            &[
                (OID_POLYGON, "((0,0),(1,0),(0,1))"),
                (OID_POLYGON, "((0,1),(1,0),(0,0))"),
            ],
            "t",
            OID_BOOL,
        ),
        (
            "<->",
            &[(OID_POLYGON, "((0,0),(2,0),(0,2))"), (OID_POINT, "(5,0)")],
            "3",
            OID_FLOAT8,
        ),
        (
            "<->",
            &[
                (OID_POLYGON, "((0,0),(1,0),(0,1))"),
                (OID_POLYGON, "((5,0),(6,0),(5,1))"),
            ],
            "4",
            OID_FLOAT8,
        ),
        (
            "<->",
            &[
                (OID_POLYGON, "((0,0),(2,0),(0,2))"),
                (OID_CIRCLE, "<(5,0),1>"),
            ],
            "2",
            OID_FLOAT8,
        ),
        (
            "<",
            &[(OID_CIRCLE, "<(0,0),1>"), (OID_CIRCLE, "<(10,10),2>")],
            "t",
            OID_BOOL,
        ),
        (
            "=",
            &[(OID_CIRCLE, "<(0,0),1>"), (OID_CIRCLE, "<(10,10),1>")],
            "t",
            OID_BOOL,
        ),
        (
            "&&",
            &[(OID_CIRCLE, "<(0,0),1>"), (OID_CIRCLE, "<(1.5,0),1>")],
            "t",
            OID_BOOL,
        ),
        (
            "@>",
            &[(OID_CIRCLE, "<(0,0),2>"), (OID_CIRCLE, "<(1,0),1>")],
            "t",
            OID_BOOL,
        ),
        (
            "+",
            &[(OID_CIRCLE, "<(0,0),1>"), (OID_POINT, "(1,2)")],
            "<(1,2),1>",
            OID_CIRCLE,
        ),
    ];
    for (name, args, expected, oid) in cases {
        let args: Vec<Datum> = args.iter().map(|(oid, text)| parse(*oid, text)).collect();
        let actual = call(&registry, name, &args);
        let expected = parse(*oid, expected);
        match (*name, &actual) {
            ("<->", Datum::Float8(value)) => {
                approx(*value, float(expected));
            }
            _ => assert_eq!(actual, expected, "{name} {args:?}"),
        }
    }
}

#[test]
fn constructors_match_postgres() {
    let registry = Registry::bootstrap();
    assert_eq!(
        call(&registry, "box", &[point(0.0, 0.0), point(2.0, 3.0)]),
        Datum::Box(GeoBox::new(Point::new(0.0, 0.0), Point::new(2.0, 3.0)))
    );
    assert_eq!(
        call(&registry, "lseg", &[parse(OID_BOX, "(0,0),(2,3)")]),
        Datum::LineSegment(LineSegment::new(Point::new(2.0, 3.0), Point::new(0.0, 0.0)))
    );
    assert_eq!(
        call(&registry, "diagonal", &[parse(OID_BOX, "(0,0),(2,3)")]),
        Datum::LineSegment(LineSegment::new(Point::new(2.0, 3.0), Point::new(0.0, 0.0)))
    );
    assert_eq!(
        call(
            &registry,
            "point",
            &[Datum::Float8(1.5), Datum::Float8(-2.0)]
        ),
        point(1.5, -2.0)
    );
    assert_eq!(
        call(&registry, "line", &[point(1.0, 2.0), point(3.0, 4.0)]),
        Datum::Line(Line::new(1.0, -1.0, 1.0))
    );
    assert_eq!(
        call(
            &registry,
            "path",
            &[parse(OID_POLYGON, "((0,0),(1,0),(0,1))")]
        ),
        Datum::Path(Path::new(
            vec![
                Point::new(0.0, 0.0),
                Point::new(1.0, 0.0),
                Point::new(0.0, 1.0)
            ],
            true
        ))
    );
    assert_eq!(
        call(&registry, "circle", &[parse(OID_BOX, "(0,0),(2,2)")]),
        Datum::Circle(Circle::new(Point::new(1.0, 1.0), 2f64.sqrt()).unwrap())
    );
}
