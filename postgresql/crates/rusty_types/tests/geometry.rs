//! Integration tests for geometric types.

use std::f64::consts::PI;

use rusty_types::datum::Datum;
use rusty_types::geometry::{Box as GeoBox, Circle, Line, LineSegment, Path, Point, Polygon};
use rusty_types::oid::{OID_BOX, OID_CIRCLE, OID_LINE, OID_LSEG, OID_PATH, OID_POINT, OID_POLYGON};
use rusty_types::typeio::TypeIo;

fn point(x: f64, y: f64) -> Point {
    Point::new(x, y)
}

fn approx(left: f64, right: f64) {
    assert!((left - right).abs() < 1e-9, "{left} != {right}");
}

#[test]
fn point_parse_display() {
    let value: Point = "(1.5,-2)".parse().unwrap();
    assert_eq!(value, point(1.5, -2.0));
    assert_eq!(value.to_string(), "(1.5,-2)");
    assert_eq!(
        "(0.1,0.3333333333333333)"
            .parse::<Point>()
            .unwrap()
            .to_string(),
        "(0.1,0.3333333333333333)"
    );
}

#[test]
fn line_parse_display() {
    let value: Line = "{1,-2,0.5}".parse().unwrap();
    assert_eq!(value, Line::new(1.0, -2.0, 0.5));
    assert_eq!(value.to_string(), "{1,-2,0.5}");
}

#[test]
fn lseg_parse_display() {
    let value: LineSegment = "[(0,0),(3,4)]".parse().unwrap();
    assert_eq!(value, LineSegment::new(point(0.0, 0.0), point(3.0, 4.0)));
    assert_eq!(value.to_string(), "[(0,0),(3,4)]");
    approx(value.length(), 5.0);
}

#[test]
fn box_parse_display_and_normalization() {
    let value: GeoBox = "(0,0),(1,2)".parse().unwrap();
    assert_eq!(value.high, point(1.0, 2.0));
    assert_eq!(value.low, point(0.0, 0.0));
    assert_eq!(value.to_string(), "(1,2),(0,0)");
    let mut other = GeoBox::new(point(2.0, 3.0), point(0.0, 1.0));
    other.normalize();
    assert_eq!(other, GeoBox::new(point(0.0, 1.0), point(2.0, 3.0)));
}

#[test]
fn path_parse_display_open_and_closed() {
    let open: Path = "[(0,0),(1,1)]".parse().unwrap();
    assert!(!open.is_closed());
    assert_eq!(open.to_string(), "[(0,0),(1,1)]");
    let closed: Path = "((0,0),(1,1))".parse().unwrap();
    assert!(closed.is_closed());
    assert_eq!(closed.to_string(), "((0,0),(1,1))");
    assert_eq!(closed.npoints(), 2);
}

#[test]
fn polygon_parse_display() {
    let value: Polygon = "((0,0),(1,0),(0,1))".parse().unwrap();
    assert_eq!(value.npoints(), 3);
    assert_eq!(value.to_string(), "((0,0),(1,0),(0,1))");
}

#[test]
fn circle_parse_display() {
    let value: Circle = "<(1,2),3>".parse().unwrap();
    assert_eq!(value.center, point(1.0, 2.0));
    assert_eq!(value.radius, 3.0);
    assert_eq!(value.to_string(), "<(1,2),3>");
}

#[test]
fn postgres_input_forms_and_float_output() {
    let cases: &[(u32, &str, &str)] = &[
        (OID_POINT, "1,2", "(1,2)"),
        (OID_POINT, "(1e20,0)", "(1e+20,0)"),
        (OID_POINT, "(0.000001,0)", "(1e-06,0)"),
        (OID_POINT, "(0.0001,0)", "(0.0001,0)"),
        (
            OID_POINT,
            "(1.23456789012345678,0)",
            "(1.2345678901234567,0)",
        ),
        (OID_BOX, "(1,2,3,4)", "(3,4),(1,2)"),
        (OID_BOX, "((1,2),(3,4))", "(3,4),(1,2)"),
        (OID_LINE, "((1,2),(3,4))", "{1,-1,1}"),
        (OID_LINE, "[1,2,3,4]", "{1,-1,1}"),
        (OID_LSEG, "(0,0),(6,6)", "[(0,0),(6,6)]"),
        (OID_LSEG, "10,-10 ,-3,-4", "[(10,-10),(-3,-4)]"),
        (OID_PATH, "1,2,3,4", "((1,2),(3,4))"),
        (OID_PATH, "[1,2,3,4]", "[(1,2),(3,4)]"),
        (OID_PATH, "((10,20))", "((10,20))"),
        (OID_POLYGON, "(1,2),(3,4)", "((1,2),(3,4))"),
        (OID_CIRCLE, "1,3,5", "<(1,3),5>"),
        (OID_CIRCLE, " ( ( 1 , 2 ) , 3 ) ", "<(1,2),3>"),
    ];
    for (oid, input, expected) in cases {
        let datum = TypeIo::from_text(*oid, input).unwrap();
        assert_eq!(TypeIo::to_text(&datum).unwrap(), *expected, "{input}");
    }
}

#[test]
fn invalid_text_inputs() {
    assert_eq!("1,2".parse::<Point>().unwrap(), point(1.0, 2.0));
    assert!("{1,2}".parse::<Line>().is_err());
    assert!("[(0,0)]".parse::<LineSegment>().is_err());
    assert!("(0,0)".parse::<GeoBox>().is_err());
    assert!("{1,2}".parse::<Path>().is_err());
    assert!("((0,0)".parse::<Polygon>().is_err());
    assert!("<(0,0),-1>".parse::<Circle>().is_err());
    assert!("<(0,0),NaN>".parse::<Circle>().is_ok());
    assert!("{0,0,1}".parse::<Line>().is_err());
    assert!(TypeIo::from_text(OID_POINT, "bad").is_err());
}

#[test]
fn postgres_error_messages() {
    let error = TypeIo::from_text(OID_POINT, "bad").unwrap_err();
    assert_eq!(error.sqlstate(), "22P02");
    assert_eq!(
        error.message(),
        "invalid input syntax for type point: \"bad\""
    );

    let error = TypeIo::from_text(OID_LINE, "{0,0,1}").unwrap_err();
    assert_eq!(error.sqlstate(), "22P02");
    assert_eq!(
        error.message(),
        "invalid line specification: A and B cannot both be zero"
    );

    let error = TypeIo::from_text(OID_LINE, "((1,2),(1,2))").unwrap_err();
    assert_eq!(
        error.message(),
        "invalid line specification: must be two distinct points"
    );

    let error = TypeIo::from_text(OID_POINT, "(1e+500,0)").unwrap_err();
    assert_eq!(error.sqlstate(), "22003");
    assert_eq!(
        error.message(),
        "\"1e+500\" is out of range for type double precision"
    );

    let error = TypeIo::from_text(OID_CIRCLE, "<(1,2),-1>").unwrap_err();
    assert_eq!(
        error.message(),
        "invalid input syntax for type circle: \"<(1,2),-1>\""
    );
}

#[test]
fn point_distances() {
    approx(point(0.0, 0.0).distance(point(3.0, 4.0)), 5.0);
}

#[test]
fn point_line_distance() {
    let line = Line::new(1.0, 1.0, -1.0);
    approx(line.distance_to_point(point(0.0, 0.0)), 1.0 / 2f64.sqrt());
    let horizontal = Line::new(0.0, 1.0, 0.0);
    approx(horizontal.distance_to_point(point(2.0, 3.0)), 3.0);
    assert_eq!(
        horizontal.closest_point(point(2.0, 3.0)),
        Some(point(2.0, 0.0))
    );
}

#[test]
fn point_lseg_distance_and_closest() {
    let segment = LineSegment::new(point(0.0, 0.0), point(10.0, 0.0));
    approx(segment.distance_to_point(point(5.0, 5.0)), 5.0);
    approx(segment.distance_to_point(point(15.0, 0.0)), 5.0);
    assert_eq!(segment.closest_point(point(5.0, 5.0)), point(5.0, 0.0));
}

#[test]
fn point_box_and_box_box_distances() {
    let rect = GeoBox::new(point(0.0, 0.0), point(1.0, 1.0));
    approx(rect.distance_to_point(point(2.0, 2.0)), 2f64.sqrt());
    approx(rect.distance_to_point(point(0.5, 0.5)), 0.0);
    let other = GeoBox::new(point(2.0, 2.0), point(3.0, 3.0));
    approx(rect.distance(other), 2f64.sqrt());
    approx(
        rect.distance(GeoBox::new(point(0.5, 0.5), point(0.75, 0.75))),
        0.0,
    );
}

#[test]
fn point_circle_distance() {
    let circle = Circle::new(point(0.0, 0.0), 2.0).unwrap();
    approx(circle.distance_to_point(point(5.0, 0.0)), 3.0);
    approx(circle.distance_to_point(point(0.0, 0.0)), 0.0);
    assert_eq!(circle.closest_point(point(5.0, 0.0)), point(2.0, 0.0));
}

#[test]
fn line_line_intersection() {
    let vertical = Line::new(1.0, 0.0, -1.0);
    let horizontal = Line::new(0.0, 1.0, -2.0);
    assert_eq!(vertical.intersection(horizontal), Some(point(1.0, 2.0)));
    assert_eq!(vertical.intersection(vertical), None);
}

#[test]
fn lseg_lseg_intersection() {
    let first = LineSegment::new(point(0.0, 0.0), point(2.0, 2.0));
    let second = LineSegment::new(point(0.0, 2.0), point(2.0, 0.0));
    assert_eq!(first.intersection(second), Some(point(1.0, 1.0)));
    let missing = LineSegment::new(point(3.0, 3.0), point(4.0, 4.0));
    assert_eq!(first.intersection(missing), None);
}

#[test]
fn degenerate_lseg_intersection() {
    let point_segment = LineSegment::new(point(1.0, 1.0), point(1.0, 1.0));
    let segment = LineSegment::new(point(0.0, 0.0), point(2.0, 2.0));
    assert_eq!(point_segment.intersection(segment), Some(point(1.0, 1.0)));
}

#[test]
fn box_box_intersection() {
    let first = GeoBox::new(point(0.0, 0.0), point(2.0, 2.0));
    let second = GeoBox::new(point(1.0, 1.0), point(3.0, 3.0));
    assert_eq!(
        first.intersection(second),
        Some(GeoBox::new(point(1.0, 1.0), point(2.0, 2.0)))
    );
    assert_eq!(
        first.intersection(GeoBox::new(point(5.0, 5.0), point(6.0, 6.0))),
        None
    );
}

#[test]
fn box_containment_and_overlap() {
    let outer = GeoBox::new(point(0.0, 0.0), point(10.0, 10.0));
    let inner = GeoBox::new(point(1.0, 1.0), point(2.0, 2.0));
    assert!(outer.contains(inner));
    assert!(outer.contains_point(point(5.0, 5.0)));
    assert!(!inner.contains(outer));
    assert!(outer.overlaps(inner));
    assert!(!outer.overlaps(GeoBox::new(point(20.0, 20.0), point(21.0, 21.0))));
}

#[test]
fn polygon_contains_point_even_odd() {
    let triangle = Polygon(vec![point(0.0, 0.0), point(2.0, 0.0), point(0.0, 2.0)]);
    assert!(triangle.contains_point(point(0.5, 0.5)));
    assert!(!triangle.contains_point(point(2.0, 2.0)));
    assert!(triangle.contains_point(point(0.0, 1.0)));
    let concave = Polygon(vec![
        point(0.0, 0.0),
        point(4.0, 0.0),
        point(4.0, 4.0),
        point(2.0, 1.0),
        point(0.0, 4.0),
    ]);
    assert!(concave.contains_point(point(1.0, 1.0)));
    assert!(!concave.contains_point(point(2.0, 3.0)));
}

#[test]
fn circle_containment() {
    let outer = Circle::new(point(0.0, 0.0), 5.0).unwrap();
    let inner = Circle::new(point(1.0, 0.0), 2.0).unwrap();
    assert!(outer.contains(inner));
    assert!(!inner.contains(outer));
    assert!(outer.contains_point(point(3.0, 0.0)));
    assert!(!outer.contains_point(point(6.0, 0.0)));
    assert!(outer.overlaps(inner));
}

#[test]
fn center_and_area() {
    let rect = GeoBox::new(point(0.0, 0.0), point(1.0, 1.0));
    assert_eq!(rect.center(), point(0.5, 0.5));
    approx(rect.area(), 1.0);
    let circle = Circle::new(point(1.0, 2.0), 2.0).unwrap();
    assert_eq!(circle.center, point(1.0, 2.0));
    approx(circle.area(), 4.0 * PI);
    let triangle = Polygon(vec![point(0.0, 0.0), point(1.0, 0.0), point(0.0, 1.0)]);
    approx(triangle.area(), 0.5);
    assert_eq!(triangle.center(), Some(point(1.0 / 3.0, 1.0 / 3.0)));
    let segment = LineSegment::new(point(0.0, 0.0), point(2.0, 2.0));
    assert_eq!(segment.center(), point(1.0, 1.0));
}

#[test]
fn path_area_depends_on_closed_flag() {
    let points = vec![point(0.0, 0.0), point(1.0, 0.0), point(0.0, 1.0)];
    approx(Path::new(points.clone(), true).area(), 0.5);
    approx(Path::new(points, false).area(), 0.0);
}

#[test]
fn path_contains_point_when_closed() {
    let points = vec![point(0.0, 0.0), point(2.0, 0.0), point(0.0, 2.0)];
    assert!(Path::new(points.clone(), true).contains_point(point(0.5, 0.5)));
    assert!(!Path::new(points, false).contains_point(point(0.5, 0.5)));
}

#[test]
fn geometry_binary_known_point() {
    let datum = Datum::Point(point(1.0, 2.0));
    assert_eq!(
        TypeIo::to_binary(&datum).unwrap(),
        vec![
            0x3f, 0xf0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00
        ]
    );
}

#[test]
fn geometry_binary_roundtrips() {
    let cases = [
        (OID_POINT, Datum::Point(point(1.5, -2.0))),
        (OID_LINE, Datum::Line(Line::new(1.0, -2.0, 0.5))),
        (
            OID_LSEG,
            Datum::LineSegment(LineSegment::new(point(0.0, 0.0), point(3.0, 4.0))),
        ),
        (
            OID_BOX,
            Datum::Box(GeoBox::new(point(0.0, 0.0), point(1.0, 2.0))),
        ),
        (
            OID_PATH,
            Datum::Path(Path::new(vec![point(0.0, 0.0), point(1.0, 1.0)], true)),
        ),
        (
            OID_POLYGON,
            Datum::Polygon(Polygon(vec![
                point(0.0, 0.0),
                point(1.0, 0.0),
                point(0.0, 1.0),
            ])),
        ),
        (
            OID_CIRCLE,
            Datum::Circle(Circle::new(point(1.0, 2.0), 3.0).unwrap()),
        ),
    ];
    for (oid, datum) in cases {
        let bytes = TypeIo::to_binary_oid(oid, &datum).unwrap();
        assert_eq!(TypeIo::from_binary(oid, &bytes).unwrap(), datum);
        let text = TypeIo::to_text(&datum).unwrap();
        assert_eq!(TypeIo::from_text(oid, &text).unwrap(), datum);
    }
}

#[test]
fn geometry_binary_malformed() {
    assert!(TypeIo::from_binary(OID_POINT, &[0; 15]).is_err());
    assert!(TypeIo::from_binary(OID_PATH, &[0; 4]).is_err());
    assert!(TypeIo::from_binary(OID_POLYGON, &[0xff; 4]).is_err());
    assert!(TypeIo::from_binary(OID_CIRCLE, &[0; 23]).is_err());
}

#[test]
fn datum_metadata_and_jsonb() {
    let datum = Datum::Point(point(1.0, 2.0));
    assert_eq!(datum.type_oid(), OID_POINT);
    assert_eq!(datum.type_name(), "point");
    assert_eq!(datum.to_string(), "(1,2)");
    assert_eq!(datum.to_jsonb().unwrap().to_string(), "\"(1,2)\"");
    let circle = Datum::Circle(Circle::new(point(0.0, 0.0), 1.0).unwrap());
    assert_eq!(circle.type_oid(), OID_CIRCLE);
    assert_eq!(circle.type_name(), "circle");
}
