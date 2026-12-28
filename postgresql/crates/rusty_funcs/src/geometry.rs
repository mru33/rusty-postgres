//! Geometric operators, constructors and distance functions.
//!
//! The value types and their text I/O live in [`rusty_types::geometry`]. This
//! module maps them onto PostgreSQL's function and operator names so the
//! planner and executor can resolve expressions such as `p <-> q`,
//! `box @> point` and `area(circle)`. Relational operators use PostgreSQL's
//! fuzzy `EPSILON` comparisons, while distances are computed exactly.

use std::f64::consts::PI;

use rusty_types::datum::Datum;
use rusty_types::geometry::{Box as GeoBox, Circle, Line, LineSegment, Path, Point, Polygon};
use rusty_types::oid::{
    OID_BOOL, OID_BOX, OID_CIRCLE, OID_FLOAT8, OID_INT4, OID_LINE, OID_LSEG, OID_PATH, OID_POINT,
    OID_POLYGON,
};

use crate::error::FuncError;
use crate::registry::{Registry, scalar};

/// Registers the geometric functions and operators.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    register_constructors(registry)?;
    register_point_ops(registry)?;
    register_box_ops(registry)?;
    register_lseg_ops(registry)?;
    register_line_ops(registry)?;
    register_path_ops(registry)?;
    register_polygon_ops(registry)?;
    register_circle_ops(registry)?;
    register_named_ops(registry)?;
    register_geom_extras(registry)?;
    Ok(())
}

/// Registers one scalar function and propagates registration errors.
macro_rules! reg {
    ($registry:expr, $name:expr, [$($arg:expr),*], $ret:expr, $function:expr) => {
        scalar($registry, $name, &[$($arg),*], $ret, true, $function)?;
    };
}

fn register_constructors(registry: &mut Registry) -> Result<(), FuncError> {
    reg!(
        registry,
        "point",
        [OID_FLOAT8, OID_FLOAT8],
        OID_POINT,
        point_xy
    );
    reg!(registry, "point", [OID_BOX], OID_POINT, point_center_any);
    reg!(registry, "point", [OID_CIRCLE], OID_POINT, point_center_any);
    reg!(registry, "point", [OID_LSEG], OID_POINT, point_center_any);
    reg!(
        registry,
        "point",
        [OID_POLYGON],
        OID_POINT,
        point_center_any
    );
    reg!(
        registry,
        "box",
        [OID_POINT, OID_POINT],
        OID_BOX,
        box_from_points
    );
    reg!(registry, "box", [OID_POINT], OID_BOX, box_from_point);
    reg!(registry, "box", [OID_POLYGON], OID_BOX, box_from_polygon);
    reg!(registry, "box", [OID_CIRCLE], OID_BOX, box_from_circle);
    reg!(
        registry,
        "line",
        [OID_POINT, OID_POINT],
        OID_LINE,
        line_from_points
    );
    reg!(
        registry,
        "lseg",
        [OID_POINT, OID_POINT],
        OID_LSEG,
        lseg_from_points
    );
    reg!(registry, "lseg", [OID_BOX], OID_LSEG, lseg_from_box);
    reg!(
        registry,
        "circle",
        [OID_POINT, OID_FLOAT8],
        OID_CIRCLE,
        circle_from_point
    );
    reg!(registry, "circle", [OID_BOX], OID_CIRCLE, circle_from_box);
    reg!(
        registry,
        "circle",
        [OID_POLYGON],
        OID_CIRCLE,
        circle_from_polygon
    );
    reg!(
        registry,
        "polygon",
        [OID_BOX],
        OID_POLYGON,
        polygon_from_box
    );
    reg!(
        registry,
        "polygon",
        [OID_PATH],
        OID_POLYGON,
        polygon_from_path
    );
    reg!(registry, "path", [OID_POLYGON], OID_PATH, path_from_polygon);
    reg!(
        registry,
        "polygon",
        [OID_INT4, OID_CIRCLE],
        OID_POLYGON,
        polygon_from_circle_n
    );
    reg!(
        registry,
        "polygon",
        [OID_CIRCLE],
        OID_POLYGON,
        polygon_from_circle
    );

    reg!(registry, "center", [OID_BOX], OID_POINT, center_any);
    reg!(registry, "center", [OID_CIRCLE], OID_POINT, center_any);
    reg!(registry, "center", [OID_POLYGON], OID_POINT, center_any);
    reg!(registry, "center", [OID_LSEG], OID_POINT, center_any);
    reg!(registry, "@@", [OID_BOX], OID_POINT, center_any);
    reg!(registry, "@@", [OID_CIRCLE], OID_POINT, center_any);
    reg!(registry, "@@", [OID_POLYGON], OID_POINT, center_any);
    reg!(registry, "@@", [OID_LSEG], OID_POINT, center_any);
    reg!(registry, "radius", [OID_CIRCLE], OID_FLOAT8, circle_radius);
    reg!(
        registry,
        "diameter",
        [OID_CIRCLE],
        OID_FLOAT8,
        circle_diameter
    );
    reg!(registry, "area", [OID_BOX], OID_FLOAT8, area_any);
    reg!(registry, "area", [OID_CIRCLE], OID_FLOAT8, area_any);
    reg!(registry, "area", [OID_PATH], OID_FLOAT8, area_any);
    reg!(registry, "height", [OID_BOX], OID_FLOAT8, box_height);
    reg!(registry, "width", [OID_BOX], OID_FLOAT8, box_width);
    reg!(registry, "diagonal", [OID_BOX], OID_LSEG, box_diagonal);
    reg!(registry, "#", [OID_PATH], OID_INT4, path_npoints);
    reg!(registry, "#", [OID_POLYGON], OID_INT4, polygon_npoints);
    reg!(registry, "npoints", [OID_BOX], OID_INT4, box_npoints);
    reg!(registry, "npoints", [OID_PATH], OID_INT4, path_npoints);
    reg!(
        registry,
        "npoints",
        [OID_POLYGON],
        OID_INT4,
        polygon_npoints
    );
    reg!(registry, "npoints", [OID_CIRCLE], OID_INT4, circle_npoints);
    reg!(registry, "@-@", [OID_LSEG], OID_FLOAT8, lseg_length);
    reg!(registry, "@-@", [OID_PATH], OID_FLOAT8, path_length);
    reg!(registry, "isopen", [OID_PATH], OID_BOOL, path_isopen);
    reg!(registry, "isclosed", [OID_PATH], OID_BOOL, path_isclosed);
    reg!(registry, "pclose", [OID_PATH], OID_PATH, path_close);
    reg!(registry, "popen", [OID_PATH], OID_PATH, path_open);
    reg!(
        registry,
        "ishorizontal",
        [OID_LSEG],
        OID_BOOL,
        ishorizontal_any
    );
    reg!(
        registry,
        "ishorizontal",
        [OID_LINE],
        OID_BOOL,
        ishorizontal_any
    );
    reg!(registry, "isvertical", [OID_LSEG], OID_BOOL, isvertical_any);
    reg!(registry, "isvertical", [OID_LINE], OID_BOOL, isvertical_any);
    reg!(
        registry,
        "ishorizontal",
        [OID_POINT, OID_POINT],
        OID_BOOL,
        points_horizontal
    );
    reg!(
        registry,
        "isvertical",
        [OID_POINT, OID_POINT],
        OID_BOOL,
        points_vertical
    );
    reg!(
        registry,
        "isparallel",
        [OID_LSEG, OID_LSEG],
        OID_BOOL,
        lseg_parallel
    );
    reg!(
        registry,
        "isparallel",
        [OID_LINE, OID_LINE],
        OID_BOOL,
        line_parallel
    );
    reg!(
        registry,
        "isperp",
        [OID_LSEG, OID_LSEG],
        OID_BOOL,
        lseg_perpendicular
    );
    reg!(
        registry,
        "isperp",
        [OID_LINE, OID_LINE],
        OID_BOOL,
        line_perpendicular
    );
    Ok(())
}

fn register_point_ops(registry: &mut Registry) -> Result<(), FuncError> {
    reg!(
        registry,
        "<->",
        [OID_POINT, OID_POINT],
        OID_FLOAT8,
        point_distance
    );
    for (name, function) in [
        ("~=", point_eq as crate::function::ScalarFn),
        ("=", point_eq),
        ("<>", point_ne),
        ("<<", point_left),
        (">>", point_right),
        ("<<|", point_below),
        ("|>>", point_above),
        ("<^", point_below),
        (">^", point_above),
        ("?-", points_horizontal),
        ("?|", points_vertical),
        ("+", point_add),
        ("-", point_sub),
        ("*", point_mul),
        ("/", point_div),
    ] {
        reg!(
            registry,
            name,
            [OID_POINT, OID_POINT],
            if name == "+" || name == "-" || name == "*" || name == "/" {
                OID_POINT
            } else {
                OID_BOOL
            },
            function
        );
    }

    // Distances from a point to every other geometric type.
    reg!(
        registry,
        "<->",
        [OID_POINT, OID_LSEG],
        OID_FLOAT8,
        point_lseg_distance
    );
    reg!(
        registry,
        "<->",
        [OID_LSEG, OID_POINT],
        OID_FLOAT8,
        lseg_point_distance
    );
    reg!(
        registry,
        "<->",
        [OID_POINT, OID_LINE],
        OID_FLOAT8,
        point_line_distance
    );
    reg!(
        registry,
        "<->",
        [OID_LINE, OID_POINT],
        OID_FLOAT8,
        line_point_distance
    );
    reg!(
        registry,
        "<->",
        [OID_POINT, OID_BOX],
        OID_FLOAT8,
        point_box_distance
    );
    reg!(
        registry,
        "<->",
        [OID_BOX, OID_POINT],
        OID_FLOAT8,
        box_point_distance
    );
    reg!(
        registry,
        "<->",
        [OID_POINT, OID_PATH],
        OID_FLOAT8,
        point_path_distance
    );
    reg!(
        registry,
        "<->",
        [OID_PATH, OID_POINT],
        OID_FLOAT8,
        path_point_distance
    );
    reg!(
        registry,
        "<->",
        [OID_POINT, OID_POLYGON],
        OID_FLOAT8,
        point_polygon_distance
    );
    reg!(
        registry,
        "<->",
        [OID_POLYGON, OID_POINT],
        OID_FLOAT8,
        polygon_point_distance
    );
    reg!(
        registry,
        "<->",
        [OID_POINT, OID_CIRCLE],
        OID_FLOAT8,
        point_circle_distance
    );
    reg!(
        registry,
        "<->",
        [OID_CIRCLE, OID_POINT],
        OID_FLOAT8,
        circle_point_distance
    );

    // Containment of a point.
    reg!(
        registry,
        "on_ps",
        [OID_POINT, OID_LSEG],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "on_pl",
        [OID_POINT, OID_LINE],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "on_pb",
        [OID_POINT, OID_BOX],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "on_ppath",
        [OID_POINT, OID_PATH],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "pt_contained_poly",
        [OID_POINT, OID_POLYGON],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "pt_contained_circle",
        [OID_POINT, OID_CIRCLE],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "<@",
        [OID_POINT, OID_LSEG],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "<@",
        [OID_POINT, OID_LINE],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "<@",
        [OID_POINT, OID_BOX],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "<@",
        [OID_POINT, OID_PATH],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "<@",
        [OID_POINT, OID_POLYGON],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "<@",
        [OID_POINT, OID_CIRCLE],
        OID_BOOL,
        point_contained
    );
    reg!(
        registry,
        "@>",
        [OID_BOX, OID_POINT],
        OID_BOOL,
        shape_contains_point
    );
    reg!(
        registry,
        "@>",
        [OID_PATH, OID_POINT],
        OID_BOOL,
        shape_contains_point
    );
    reg!(
        registry,
        "@>",
        [OID_POLYGON, OID_POINT],
        OID_BOOL,
        shape_contains_point
    );
    reg!(
        registry,
        "@>",
        [OID_CIRCLE, OID_POINT],
        OID_BOOL,
        shape_contains_point
    );

    // Closest point on another object.
    reg!(
        registry,
        "##",
        [OID_POINT, OID_LSEG],
        OID_POINT,
        close_point_lseg
    );
    reg!(
        registry,
        "##",
        [OID_POINT, OID_LINE],
        OID_POINT,
        close_point_line
    );
    reg!(
        registry,
        "##",
        [OID_POINT, OID_BOX],
        OID_POINT,
        close_point_box
    );
    Ok(())
}

fn register_box_ops(registry: &mut Registry) -> Result<(), FuncError> {
    reg!(registry, "#", [OID_BOX, OID_BOX], OID_BOX, box_intersection);
    reg!(registry, "&&", [OID_BOX, OID_BOX], OID_BOOL, box_overlap);
    reg!(registry, "?#", [OID_BOX, OID_BOX], OID_BOOL, box_overlap);
    for (name, function) in [
        ("&<", box_over_left as crate::function::ScalarFn),
        ("&>", box_over_right),
        ("&<|", box_over_below),
        ("|&>", box_over_above),
        ("<<", box_left),
        (">>", box_right),
        ("<<|", box_below),
        ("|>>", box_above),
        ("<^", box_below_eq),
        (">^", box_above_eq),
        ("@>", box_contain),
        ("<@", box_contained),
        ("~=", box_same),
    ] {
        reg!(registry, name, [OID_BOX, OID_BOX], OID_BOOL, function);
    }
    for (name, function) in [
        ("<", box_lt as crate::function::ScalarFn),
        ("<=", box_le),
        ("=", box_eq),
        (">", box_gt),
        (">=", box_ge),
    ] {
        reg!(registry, name, [OID_BOX, OID_BOX], OID_BOOL, function);
    }
    reg!(
        registry,
        "<->",
        [OID_BOX, OID_BOX],
        OID_FLOAT8,
        box_box_distance
    );
    reg!(
        registry,
        "<->",
        [OID_BOX, OID_LSEG],
        OID_FLOAT8,
        box_lseg_distance
    );
    reg!(
        registry,
        "<->",
        [OID_LSEG, OID_BOX],
        OID_FLOAT8,
        lseg_box_distance
    );
    for (name, function) in [
        ("+", box_add as crate::function::ScalarFn),
        ("-", box_sub),
        ("*", box_mul),
        ("/", box_div),
    ] {
        reg!(registry, name, [OID_BOX, OID_POINT], OID_BOX, function);
    }
    Ok(())
}

fn register_lseg_ops(registry: &mut Registry) -> Result<(), FuncError> {
    reg!(
        registry,
        "#",
        [OID_LSEG, OID_LSEG],
        OID_POINT,
        lseg_intersection
    );
    reg!(
        registry,
        "?#",
        [OID_LSEG, OID_LSEG],
        OID_BOOL,
        lseg_intersects
    );
    reg!(
        registry,
        "?#",
        [OID_LSEG, OID_BOX],
        OID_BOOL,
        lseg_intersects_box
    );
    reg!(
        registry,
        "?#",
        [OID_LSEG, OID_LINE],
        OID_BOOL,
        lseg_intersects_line
    );
    reg!(
        registry,
        "<->",
        [OID_LSEG, OID_LSEG],
        OID_FLOAT8,
        lseg_lseg_distance
    );
    reg!(
        registry,
        "<->",
        [OID_LSEG, OID_LINE],
        OID_FLOAT8,
        lseg_line_distance
    );
    reg!(
        registry,
        "<->",
        [OID_LINE, OID_LSEG],
        OID_FLOAT8,
        line_lseg_distance
    );
    for (name, function) in [
        ("=", lseg_eq as crate::function::ScalarFn),
        ("<>", lseg_ne),
        ("<", lseg_lt),
        ("<=", lseg_le),
        (">", lseg_gt),
        (">=", lseg_ge),
        ("?-", lseg_horizontal),
        ("?|", lseg_vertical),
        ("?||", lseg_parallel),
        ("?-|", lseg_perpendicular),
    ] {
        reg!(registry, name, [OID_LSEG, OID_LSEG], OID_BOOL, function);
    }
    reg!(
        registry,
        "<@",
        [OID_LSEG, OID_BOX],
        OID_BOOL,
        lseg_contained_box
    );
    reg!(
        registry,
        "<@",
        [OID_LSEG, OID_LINE],
        OID_BOOL,
        lseg_contained_line
    );
    Ok(())
}

fn register_line_ops(registry: &mut Registry) -> Result<(), FuncError> {
    reg!(
        registry,
        "#",
        [OID_LINE, OID_LINE],
        OID_POINT,
        line_intersection
    );
    reg!(
        registry,
        "?#",
        [OID_LINE, OID_LINE],
        OID_BOOL,
        line_intersects
    );
    reg!(
        registry,
        "?#",
        [OID_LINE, OID_BOX],
        OID_BOOL,
        line_intersects_box
    );
    reg!(
        registry,
        "<->",
        [OID_LINE, OID_LINE],
        OID_FLOAT8,
        line_line_distance
    );
    reg!(registry, "=", [OID_LINE, OID_LINE], OID_BOOL, line_eq);
    reg!(registry, "?-", [OID_LINE], OID_BOOL, line_horizontal);
    reg!(registry, "?|", [OID_LINE], OID_BOOL, line_vertical);
    Ok(())
}

fn register_path_ops(registry: &mut Registry) -> Result<(), FuncError> {
    reg!(
        registry,
        "+",
        [OID_PATH, OID_POINT],
        OID_PATH,
        path_add_point
    );
    reg!(
        registry,
        "-",
        [OID_PATH, OID_POINT],
        OID_PATH,
        path_sub_point
    );
    reg!(
        registry,
        "*",
        [OID_PATH, OID_POINT],
        OID_PATH,
        path_mul_point
    );
    reg!(
        registry,
        "/",
        [OID_PATH, OID_POINT],
        OID_PATH,
        path_div_point
    );
    reg!(registry, "+", [OID_PATH, OID_PATH], OID_PATH, path_add_path);
    reg!(
        registry,
        "<->",
        [OID_PATH, OID_PATH],
        OID_FLOAT8,
        path_path_distance
    );
    reg!(
        registry,
        "?#",
        [OID_PATH, OID_PATH],
        OID_BOOL,
        path_intersects
    );
    for (name, function) in [
        ("<", path_lt as crate::function::ScalarFn),
        ("<=", path_le),
        ("=", path_eq),
        (">", path_gt),
        (">=", path_ge),
    ] {
        reg!(registry, name, [OID_PATH, OID_PATH], OID_BOOL, function);
    }
    Ok(())
}

fn register_polygon_ops(registry: &mut Registry) -> Result<(), FuncError> {
    reg!(
        registry,
        "<->",
        [OID_POLYGON, OID_POLYGON],
        OID_FLOAT8,
        polygon_polygon_distance
    );
    reg!(
        registry,
        "<->",
        [OID_POLYGON, OID_CIRCLE],
        OID_FLOAT8,
        polygon_circle_distance
    );
    reg!(
        registry,
        "<->",
        [OID_CIRCLE, OID_POLYGON],
        OID_FLOAT8,
        circle_polygon_distance
    );
    for (name, function) in [
        ("&&", polygon_overlap as crate::function::ScalarFn),
        ("&<", polygon_over_left),
        ("&>", polygon_over_right),
        ("&<|", polygon_over_below),
        ("|&>", polygon_over_above),
        ("<<", polygon_left),
        (">>", polygon_right),
        ("<<|", polygon_below),
        ("|>>", polygon_above),
        ("@>", polygon_contain),
        ("<@", polygon_contained),
        ("~=", polygon_same),
    ] {
        reg!(
            registry,
            name,
            [OID_POLYGON, OID_POLYGON],
            OID_BOOL,
            function
        );
    }
    Ok(())
}

fn register_circle_ops(registry: &mut Registry) -> Result<(), FuncError> {
    reg!(
        registry,
        "<->",
        [OID_CIRCLE, OID_CIRCLE],
        OID_FLOAT8,
        circle_circle_distance
    );
    reg!(
        registry,
        "&&",
        [OID_CIRCLE, OID_CIRCLE],
        OID_BOOL,
        circle_overlap
    );
    for (name, function) in [
        ("&<", circle_over_left as crate::function::ScalarFn),
        ("&>", circle_over_right),
        ("&<|", circle_over_below),
        ("|&>", circle_over_above),
        ("<<", circle_left),
        (">>", circle_right),
        ("<<|", circle_below),
        ("|>>", circle_above),
        ("@>", circle_contain),
        ("<@", circle_contained),
        ("~=", circle_same),
        ("=", circle_eq),
        ("<>", circle_ne),
        ("<", circle_lt),
        ("<=", circle_le),
        (">", circle_gt),
        (">=", circle_ge),
    ] {
        reg!(registry, name, [OID_CIRCLE, OID_CIRCLE], OID_BOOL, function);
    }
    for (name, function) in [
        ("+", circle_add as crate::function::ScalarFn),
        ("-", circle_sub),
        ("*", circle_mul),
        ("/", circle_div),
    ] {
        reg!(
            registry,
            name,
            [OID_CIRCLE, OID_POINT],
            OID_CIRCLE,
            function
        );
    }
    Ok(())
}

/// Registers the named C functions that back PostgreSQL's geometric
/// operators and predicates.
fn register_named_ops(registry: &mut Registry) -> Result<(), FuncError> {
    // Point functions.
    reg!(
        registry,
        "point_distance",
        [OID_POINT, OID_POINT],
        OID_FLOAT8,
        point_distance
    );
    for (name, function) in [
        ("point_above", point_above as crate::function::ScalarFn),
        ("point_below", point_below),
        ("point_eq", point_eq),
        ("point_horiz", points_horizontal),
        ("point_left", point_left),
        ("point_ne", point_ne),
        ("point_right", point_right),
        ("point_vert", points_vertical),
    ] {
        reg!(registry, name, [OID_POINT, OID_POINT], OID_BOOL, function);
    }
    for (name, function) in [
        ("point_add", point_add as crate::function::ScalarFn),
        ("point_sub", point_sub),
        ("point_mul", point_mul),
        ("point_div", point_div),
    ] {
        reg!(registry, name, [OID_POINT, OID_POINT], OID_POINT, function);
    }

    // Box functions.
    reg!(registry, "box_center", [OID_BOX], OID_POINT, center_any);
    reg!(
        registry,
        "box_contain_pt",
        [OID_BOX, OID_POINT],
        OID_BOOL,
        shape_contains_point
    );
    reg!(
        registry,
        "box_distance",
        [OID_BOX, OID_BOX],
        OID_FLOAT8,
        box_box_distance
    );
    reg!(
        registry,
        "box_intersect",
        [OID_BOX, OID_BOX],
        OID_BOX,
        box_intersection
    );
    for (name, function) in [
        ("box_above", box_above as crate::function::ScalarFn),
        ("box_above_eq", box_above_eq),
        ("box_below", box_below),
        ("box_below_eq", box_below_eq),
        ("box_contain", box_contain),
        ("box_contained", box_contained),
        ("box_eq", box_eq),
        ("box_ge", box_ge),
        ("box_gt", box_gt),
        ("box_le", box_le),
        ("box_left", box_left),
        ("box_lt", box_lt),
        ("box_overabove", box_over_above),
        ("box_overbelow", box_over_below),
        ("box_overlap", box_overlap),
        ("box_overleft", box_over_left),
        ("box_overright", box_over_right),
        ("box_right", box_right),
        ("box_same", box_same),
    ] {
        reg!(registry, name, [OID_BOX, OID_BOX], OID_BOOL, function);
    }
    for (name, function) in [
        ("box_add", box_add as crate::function::ScalarFn),
        ("box_sub", box_sub),
        ("box_mul", box_mul),
        ("box_div", box_div),
    ] {
        reg!(registry, name, [OID_BOX, OID_POINT], OID_BOX, function);
    }

    // Circle functions.
    reg!(
        registry,
        "circle_center",
        [OID_CIRCLE],
        OID_POINT,
        center_any
    );
    reg!(
        registry,
        "circle_contain_pt",
        [OID_CIRCLE, OID_POINT],
        OID_BOOL,
        shape_contains_point
    );
    reg!(
        registry,
        "circle_distance",
        [OID_CIRCLE, OID_CIRCLE],
        OID_FLOAT8,
        circle_circle_distance
    );
    for (name, function) in [
        ("circle_above", circle_above as crate::function::ScalarFn),
        ("circle_below", circle_below),
        ("circle_contain", circle_contain),
        ("circle_contained", circle_contained),
        ("circle_eq", circle_eq),
        ("circle_ge", circle_ge),
        ("circle_gt", circle_gt),
        ("circle_le", circle_le),
        ("circle_left", circle_left),
        ("circle_lt", circle_lt),
        ("circle_ne", circle_ne),
        ("circle_overabove", circle_over_above),
        ("circle_overbelow", circle_over_below),
        ("circle_overlap", circle_overlap),
        ("circle_overleft", circle_over_left),
        ("circle_overright", circle_over_right),
        ("circle_right", circle_right),
        ("circle_same", circle_same),
    ] {
        reg!(registry, name, [OID_CIRCLE, OID_CIRCLE], OID_BOOL, function);
    }
    for (name, function) in [
        ("circle_add_pt", circle_add as crate::function::ScalarFn),
        ("circle_sub_pt", circle_sub),
        ("circle_mul_pt", circle_mul),
        ("circle_div_pt", circle_div),
    ] {
        reg!(
            registry,
            name,
            [OID_CIRCLE, OID_POINT],
            OID_CIRCLE,
            function
        );
    }

    // Line functions.
    reg!(
        registry,
        "line_distance",
        [OID_LINE, OID_LINE],
        OID_FLOAT8,
        line_line_distance
    );
    reg!(
        registry,
        "line_interpt",
        [OID_LINE, OID_LINE],
        OID_POINT,
        line_interpt
    );
    for (name, function) in [
        ("line_eq", line_eq as crate::function::ScalarFn),
        ("line_intersect", line_intersects),
        ("line_parallel", line_parallel),
        ("line_perp", line_perpendicular),
    ] {
        reg!(registry, name, [OID_LINE, OID_LINE], OID_BOOL, function);
    }
    reg!(
        registry,
        "line_horizontal",
        [OID_LINE],
        OID_BOOL,
        line_horizontal
    );
    reg!(
        registry,
        "line_vertical",
        [OID_LINE],
        OID_BOOL,
        line_vertical
    );

    // Line-segment functions.
    reg!(registry, "lseg_center", [OID_LSEG], OID_POINT, center_any);
    reg!(
        registry,
        "lseg_distance",
        [OID_LSEG, OID_LSEG],
        OID_FLOAT8,
        lseg_lseg_distance
    );
    reg!(
        registry,
        "lseg_interpt",
        [OID_LSEG, OID_LSEG],
        OID_POINT,
        lseg_interpt
    );
    reg!(registry, "lseg_length", [OID_LSEG], OID_FLOAT8, lseg_length);
    reg!(
        registry,
        "lseg_horizontal",
        [OID_LSEG],
        OID_BOOL,
        lseg_horizontal
    );
    reg!(
        registry,
        "lseg_vertical",
        [OID_LSEG],
        OID_BOOL,
        lseg_vertical
    );
    for (name, function) in [
        ("lseg_eq", lseg_eq as crate::function::ScalarFn),
        ("lseg_ge", lseg_ge),
        ("lseg_gt", lseg_gt),
        ("lseg_intersect", lseg_intersects),
        ("lseg_le", lseg_le),
        ("lseg_lt", lseg_lt),
        ("lseg_ne", lseg_ne),
        ("lseg_parallel", lseg_parallel),
        ("lseg_perp", lseg_perpendicular),
    ] {
        reg!(registry, name, [OID_LSEG, OID_LSEG], OID_BOOL, function);
    }

    // Path functions.
    reg!(
        registry,
        "path_contain_pt",
        [OID_PATH, OID_POINT],
        OID_BOOL,
        shape_contains_point
    );
    reg!(
        registry,
        "path_distance",
        [OID_PATH, OID_PATH],
        OID_FLOAT8,
        path_path_distance
    );
    reg!(
        registry,
        "path_inter",
        [OID_PATH, OID_PATH],
        OID_BOOL,
        path_intersects
    );
    reg!(registry, "path_length", [OID_PATH], OID_FLOAT8, path_length);
    reg!(registry, "path_npoints", [OID_PATH], OID_INT4, path_npoints);
    reg!(
        registry,
        "path_add",
        [OID_PATH, OID_PATH],
        OID_PATH,
        path_add_path
    );
    for (name, function) in [
        ("path_n_eq", path_eq as crate::function::ScalarFn),
        ("path_n_ge", path_ge),
        ("path_n_gt", path_gt),
        ("path_n_le", path_le),
        ("path_n_lt", path_lt),
    ] {
        reg!(registry, name, [OID_PATH, OID_PATH], OID_BOOL, function);
    }
    for (name, function) in [
        ("path_add_pt", path_add_point as crate::function::ScalarFn),
        ("path_sub_pt", path_sub_point),
        ("path_mul_pt", path_mul_point),
        ("path_div_pt", path_div_point),
    ] {
        reg!(registry, name, [OID_PATH, OID_POINT], OID_PATH, function);
    }

    // Polygon functions.
    reg!(
        registry,
        "poly_center",
        [OID_POLYGON],
        OID_POINT,
        center_any
    );
    reg!(
        registry,
        "poly_contain_pt",
        [OID_POLYGON, OID_POINT],
        OID_BOOL,
        shape_contains_point
    );
    reg!(
        registry,
        "poly_distance",
        [OID_POLYGON, OID_POLYGON],
        OID_FLOAT8,
        polygon_polygon_distance
    );
    reg!(
        registry,
        "poly_npoints",
        [OID_POLYGON],
        OID_INT4,
        polygon_npoints
    );
    for (name, function) in [
        ("poly_above", polygon_above as crate::function::ScalarFn),
        ("poly_below", polygon_below),
        ("poly_contain", polygon_contain),
        ("poly_contained", polygon_contained),
        ("poly_left", polygon_left),
        ("poly_overabove", polygon_over_above),
        ("poly_overbelow", polygon_over_below),
        ("poly_overlap", polygon_overlap),
        ("poly_overleft", polygon_over_left),
        ("poly_overright", polygon_over_right),
        ("poly_right", polygon_right),
        ("poly_same", polygon_same),
    ] {
        reg!(
            registry,
            name,
            [OID_POLYGON, OID_POLYGON],
            OID_BOOL,
            function
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Argument extraction
// ---------------------------------------------------------------------------

fn wrong_type(expected: &str, actual: Option<&Datum>) -> FuncError {
    match actual {
        Some(value) => {
            FuncError::InvalidArgument(format!("expected {expected}, got {}", value.type_name()))
        }
        None => FuncError::InvalidArgument(format!("expected {expected}, got no argument")),
    }
}

fn point_arg(args: &[Datum], index: usize) -> Result<Point, FuncError> {
    match args.get(index) {
        Some(Datum::Point(value)) => Ok(*value),
        other => Err(wrong_type("point", other)),
    }
}

fn line_arg(args: &[Datum], index: usize) -> Result<Line, FuncError> {
    match args.get(index) {
        Some(Datum::Line(value)) => Ok(*value),
        other => Err(wrong_type("line", other)),
    }
}

fn lseg_arg(args: &[Datum], index: usize) -> Result<LineSegment, FuncError> {
    match args.get(index) {
        Some(Datum::LineSegment(value)) => Ok(*value),
        other => Err(wrong_type("lseg", other)),
    }
}

fn box_arg(args: &[Datum], index: usize) -> Result<GeoBox, FuncError> {
    match args.get(index) {
        Some(Datum::Box(value)) => Ok(*value),
        other => Err(wrong_type("box", other)),
    }
}

fn path_arg(args: &[Datum], index: usize) -> Result<Path, FuncError> {
    match args.get(index) {
        Some(Datum::Path(value)) => Ok(value.clone()),
        other => Err(wrong_type("path", other)),
    }
}

fn polygon_arg(args: &[Datum], index: usize) -> Result<Polygon, FuncError> {
    match args.get(index) {
        Some(Datum::Polygon(value)) => Ok(value.clone()),
        other => Err(wrong_type("polygon", other)),
    }
}

fn circle_arg(args: &[Datum], index: usize) -> Result<Circle, FuncError> {
    match args.get(index) {
        Some(Datum::Circle(value)) => Ok(*value),
        other => Err(wrong_type("circle", other)),
    }
}

fn float_arg(args: &[Datum], index: usize) -> Result<f64, FuncError> {
    match args.get(index) {
        Some(Datum::Float8(value)) => Ok(*value),
        Some(Datum::Float4(value)) => Ok(f64::from(*value)),
        other => Err(wrong_type("double precision", other)),
    }
}

fn int_arg(args: &[Datum], index: usize) -> Result<i32, FuncError> {
    match args.get(index) {
        Some(Datum::Int4(value)) => Ok(*value),
        other => Err(wrong_type("integer", other)),
    }
}

fn bool_datum(value: bool) -> Datum {
    Datum::Bool(value)
}

fn float_datum(value: f64) -> Datum {
    Datum::Float8(value)
}

fn point_datum(value: Point) -> Datum {
    Datum::Point(value)
}

fn fuzzy_zero(value: f64) -> bool {
    (-1.0e-8..=1.0e-8).contains(&value)
}

fn fuzzy_eq(left: f64, right: f64) -> bool {
    if left.is_nan() || right.is_nan() {
        return left == right;
    }
    (left - right).abs() <= 1.0e-8
}

fn fuzzy_lt(left: f64, right: f64) -> bool {
    right - left > 1.0e-8
}

fn fuzzy_le(left: f64, right: f64) -> bool {
    right - left >= -1.0e-8
}

fn fuzzy_gt(left: f64, right: f64) -> bool {
    left - right > 1.0e-8
}

fn fuzzy_ge(left: f64, right: f64) -> bool {
    left - right >= -1.0e-8
}

// ---------------------------------------------------------------------------
// Constructors and accessors
// ---------------------------------------------------------------------------

fn point_xy(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(point_datum(Point::new(
        float_arg(args, 0)?,
        float_arg(args, 1)?,
    )))
}

fn point_center_any(args: &[Datum]) -> Result<Datum, FuncError> {
    center_any(args)
}

fn center_any(args: &[Datum]) -> Result<Datum, FuncError> {
    let center = match args.first() {
        Some(Datum::Box(value)) => value.center(),
        Some(Datum::Circle(value)) => value.center,
        Some(Datum::Polygon(value)) => value
            .center()
            .ok_or_else(|| FuncError::InvalidArgument("polygon has no center".to_owned()))?,
        Some(Datum::LineSegment(value)) => value.center(),
        other => return Err(wrong_type("geometric type", other)),
    };
    Ok(point_datum(center))
}

fn box_from_points(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Box(GeoBox::new(
        point_arg(args, 0)?,
        point_arg(args, 1)?,
    )))
}

fn box_from_point(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    Ok(Datum::Box(GeoBox::new(point, point)))
}

fn box_from_polygon(args: &[Datum]) -> Result<Datum, FuncError> {
    let polygon = polygon_arg(args, 0)?;
    Ok(Datum::Box(polygon.bounds().unwrap_or_else(|| {
        GeoBox::new(Point::default(), Point::default())
    })))
}

fn box_from_circle(args: &[Datum]) -> Result<Datum, FuncError> {
    let circle = circle_arg(args, 0)?;
    let delta = circle.radius / 2f64.sqrt();
    Ok(Datum::Box(GeoBox::new(
        Point::new(circle.center.x + delta, circle.center.y + delta),
        Point::new(circle.center.x - delta, circle.center.y - delta),
    )))
}

fn line_from_points(args: &[Datum]) -> Result<Datum, FuncError> {
    Line::from_points(point_arg(args, 0)?, point_arg(args, 1)?)
        .map(Datum::Line)
        .ok_or_else(|| {
            FuncError::InvalidArgument(
                "invalid line specification: must be two distinct points".to_owned(),
            )
        })
}

fn lseg_from_points(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::LineSegment(LineSegment::new(
        point_arg(args, 0)?,
        point_arg(args, 1)?,
    )))
}

fn lseg_from_box(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::LineSegment(box_arg(args, 0)?.diagonal()))
}

fn circle_from_point(args: &[Datum]) -> Result<Datum, FuncError> {
    let center = point_arg(args, 0)?;
    let radius = float_arg(args, 1)?;
    Circle::new(center, radius)
        .map(Datum::Circle)
        .map_err(|_| FuncError::InvalidArgument(format!("invalid radius {radius}")))
}

fn circle_from_box(args: &[Datum]) -> Result<Datum, FuncError> {
    let rect = box_arg(args, 0)?;
    let center = rect.center();
    Circle::new(center, center.distance(rect.high))
        .map(Datum::Circle)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

fn circle_from_polygon(args: &[Datum]) -> Result<Datum, FuncError> {
    let polygon = polygon_arg(args, 0)?;
    if polygon.0.is_empty() {
        return Err(FuncError::InvalidArgument(
            "polygon has no center".to_owned(),
        ));
    }
    let center = polygon
        .center()
        .ok_or_else(|| FuncError::InvalidArgument("polygon has no center".to_owned()))?;
    let radius = polygon
        .0
        .iter()
        .map(|point| center.distance(*point))
        .sum::<f64>()
        / polygon.0.len() as f64;
    Circle::new(center, radius)
        .map(Datum::Circle)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

fn polygon_from_circle(args: &[Datum]) -> Result<Datum, FuncError> {
    let circle = circle_arg(args, 0)?;
    polygon_from_circle_n(&[Datum::Int4(12), Datum::Circle(circle)])
}

fn polygon_from_box(args: &[Datum]) -> Result<Datum, FuncError> {
    let rect = box_arg(args, 0)?;
    Ok(Datum::Polygon(Polygon(vec![
        Point::new(rect.low.x, rect.low.y),
        Point::new(rect.low.x, rect.high.y),
        rect.high,
        Point::new(rect.high.x, rect.low.y),
    ])))
}

fn path_from_polygon(args: &[Datum]) -> Result<Datum, FuncError> {
    let polygon = polygon_arg(args, 0)?;
    Ok(Datum::Path(Path::new(polygon.0, true)))
}

fn polygon_from_path(args: &[Datum]) -> Result<Datum, FuncError> {
    let path = path_arg(args, 0)?;
    if path.is_open() {
        return Err(FuncError::InvalidArgument(
            "open path cannot be converted to polygon".to_owned(),
        ));
    }
    Ok(Datum::Polygon(Polygon(path.points)))
}

fn polygon_from_circle_n(args: &[Datum]) -> Result<Datum, FuncError> {
    let npts = int_arg(args, 0)?;
    let circle = circle_arg(args, 1)?;
    if fuzzy_zero(circle.radius) {
        return Err(FuncError::Unsupported(
            "cannot convert circle with radius zero to polygon".to_owned(),
        ));
    }
    if npts < 2 {
        return Err(FuncError::InvalidArgument(
            "must request at least 2 points".to_owned(),
        ));
    }
    let step = 2.0 * PI / f64::from(npts);
    let points = (0..npts)
        .map(|index| {
            let angle = step * f64::from(index);
            Point::new(
                circle.center.x - circle.radius * angle.cos(),
                circle.center.y + circle.radius * angle.sin(),
            )
        })
        .collect();
    Ok(Datum::Polygon(Polygon(points)))
}

fn circle_radius(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(circle_arg(args, 0)?.radius))
}

fn circle_diameter(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(circle_arg(args, 0)?.diameter()))
}

fn area_any(args: &[Datum]) -> Result<Datum, FuncError> {
    let area = match args.first() {
        Some(Datum::Box(value)) => value.area(),
        Some(Datum::Circle(value)) => value.area(),
        Some(Datum::Path(value)) => value.area(),
        other => return Err(wrong_type("geometric type", other)),
    };
    Ok(float_datum(area))
}

fn box_height(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(box_arg(args, 0)?.height()))
}

fn box_width(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(box_arg(args, 0)?.width()))
}

fn box_diagonal(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::LineSegment(box_arg(args, 0)?.diagonal()))
}

fn path_npoints(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(path_arg(args, 0)?.npoints() as i32))
}

fn polygon_npoints(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(Datum::Int4(polygon_arg(args, 0)?.npoints() as i32))
}

/// `npoints(box)`: a box is represented by its two opposite corners.
fn box_npoints(args: &[Datum]) -> Result<Datum, FuncError> {
    box_arg(args, 0)?;
    Ok(Datum::Int4(2))
}

/// `npoints(circle)`: a circle is represented by its center point.
fn circle_npoints(args: &[Datum]) -> Result<Datum, FuncError> {
    circle_arg(args, 0)?;
    Ok(Datum::Int4(1))
}

fn lseg_length(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(lseg_arg(args, 0)?.length()))
}

fn path_length(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(path_arg(args, 0)?.length()))
}

fn path_isopen(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(path_arg(args, 0)?.is_open()))
}

fn path_isclosed(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(path_arg(args, 0)?.is_closed()))
}

fn path_close(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut path = path_arg(args, 0)?;
    path.closed = true;
    Ok(Datum::Path(path))
}

fn path_open(args: &[Datum]) -> Result<Datum, FuncError> {
    let mut path = path_arg(args, 0)?;
    path.closed = false;
    Ok(Datum::Path(path))
}

fn ishorizontal_any(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = match args.first() {
        Some(Datum::LineSegment(value)) => value.is_horizontal(),
        Some(Datum::Line(value)) => value.is_horizontal(),
        other => return Err(wrong_type("geometric type", other)),
    };
    Ok(bool_datum(value))
}

fn isvertical_any(args: &[Datum]) -> Result<Datum, FuncError> {
    let value = match args.first() {
        Some(Datum::LineSegment(value)) => value.is_vertical(),
        Some(Datum::Line(value)) => value.is_vertical(),
        other => return Err(wrong_type("geometric type", other)),
    };
    Ok(bool_datum(value))
}

fn points_horizontal(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        point_arg(args, 0)?.is_horizontal(point_arg(args, 1)?),
    ))
}

fn points_vertical(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        point_arg(args, 0)?.is_vertical(point_arg(args, 1)?),
    ))
}

fn lseg_parallel(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        lseg_arg(args, 0)?.is_parallel(lseg_arg(args, 1)?),
    ))
}

fn lseg_perpendicular(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        lseg_arg(args, 0)?.is_perpendicular(lseg_arg(args, 1)?),
    ))
}

fn line_parallel(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        line_arg(args, 0)?.is_parallel(line_arg(args, 1)?),
    ))
}

fn line_perpendicular(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        line_arg(args, 0)?.is_perpendicular(line_arg(args, 1)?),
    ))
}

// ---------------------------------------------------------------------------
// Point operators
// ---------------------------------------------------------------------------

fn point_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        point_arg(args, 0)?.distance(point_arg(args, 1)?),
    ))
}

fn point_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        point_arg(args, 0)?.fuzzy_eq(point_arg(args, 1)?),
    ))
}

fn point_ne(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        !point_arg(args, 0)?.fuzzy_eq(point_arg(args, 1)?),
    ))
}

fn point_left(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(point_arg(args, 0)?.left_of(point_arg(args, 1)?)))
}

fn point_right(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        point_arg(args, 0)?.right_of(point_arg(args, 1)?),
    ))
}

fn point_below(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(point_arg(args, 0)?.below(point_arg(args, 1)?)))
}

fn point_above(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(point_arg(args, 0)?.above(point_arg(args, 1)?)))
}

fn point_add(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(point_datum(
        point_arg(args, 0)?.point_add(point_arg(args, 1)?),
    ))
}

fn point_sub(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(point_datum(
        point_arg(args, 0)?.point_sub(point_arg(args, 1)?),
    ))
}

fn point_mul(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(point_datum(
        point_arg(args, 0)?.point_mul(point_arg(args, 1)?),
    ))
}

fn point_div(args: &[Datum]) -> Result<Datum, FuncError> {
    point_arg(args, 0)?
        .point_div(point_arg(args, 1)?)
        .map(point_datum)
        .ok_or(FuncError::DivisionByZero)
}

// ---------------------------------------------------------------------------
// Distances
// ---------------------------------------------------------------------------

fn point_lseg_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        lseg_arg(args, 1)?.distance_to_point(point_arg(args, 0)?),
    ))
}

fn lseg_point_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    point_lseg_distance(&[args[1].clone(), args[0].clone()])
}

fn point_line_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        line_arg(args, 1)?.distance_to_point(point_arg(args, 0)?),
    ))
}

fn line_point_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    point_line_distance(&[args[1].clone(), args[0].clone()])
}

fn point_box_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        box_arg(args, 1)?.distance_to_point(point_arg(args, 0)?),
    ))
}

fn box_point_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        box_arg(args, 0)?.distance_to_point(point_arg(args, 1)?),
    ))
}

fn point_path_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        path_arg(args, 1)?.distance_to_point(point_arg(args, 0)?),
    ))
}

fn path_point_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        path_arg(args, 0)?.distance_to_point(point_arg(args, 1)?),
    ))
}

fn point_polygon_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        polygon_arg(args, 1)?.distance_to_point(point_arg(args, 0)?),
    ))
}

fn polygon_point_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        polygon_arg(args, 0)?.distance_to_point(point_arg(args, 1)?),
    ))
}

fn point_circle_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        circle_arg(args, 1)?.distance_to_point(point_arg(args, 0)?),
    ))
}

fn circle_point_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        circle_arg(args, 0)?.distance_to_point(point_arg(args, 1)?),
    ))
}

fn box_box_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        box_arg(args, 0)?.center_distance(box_arg(args, 1)?),
    ))
}

fn box_lseg_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    lseg_box_distance(&[args[1].clone(), args[0].clone()])
}

fn lseg_box_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    if rect.intersects_lseg(segment) {
        return Ok(float_datum(0.0));
    }
    let corners = [
        Point::new(rect.low.x, rect.high.y),
        rect.high,
        Point::new(rect.high.x, rect.low.y),
        rect.low,
    ];
    let mut best = f64::INFINITY;
    for index in 0..4 {
        let edge = LineSegment::new(corners[index], corners[(index + 1) % 4]);
        best = best.min(edge.distance(segment));
    }
    Ok(float_datum(best))
}

fn lseg_lseg_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(lseg_arg(args, 0)?.distance(lseg_arg(args, 1)?)))
}

fn lseg_line_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        lseg_arg(args, 0)?.distance_to_line(line_arg(args, 1)?),
    ))
}

fn line_lseg_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        lseg_arg(args, 1)?.distance_to_line(line_arg(args, 0)?),
    ))
}

fn line_line_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(line_arg(args, 0)?.distance(line_arg(args, 1)?)))
}

fn path_path_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        path_arg(args, 0)?.distance(&path_arg(args, 1)?),
    ))
}

fn polygon_polygon_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        polygon_arg(args, 0)?.distance(&polygon_arg(args, 1)?),
    ))
}

fn polygon_circle_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    let polygon = polygon_arg(args, 0)?;
    let circle = circle_arg(args, 1)?;
    circle_polygon_distance_impl(polygon, circle)
}

fn circle_polygon_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    let circle = circle_arg(args, 0)?;
    let polygon = polygon_arg(args, 1)?;
    circle_polygon_distance_impl(polygon, circle)
}

fn circle_polygon_distance_impl(polygon: Polygon, circle: Circle) -> Result<Datum, FuncError> {
    let distance = polygon.distance_to_point(circle.center) - circle.radius;
    Ok(float_datum(distance.max(0.0)))
}

fn circle_circle_distance(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(
        circle_arg(args, 0)?.distance(circle_arg(args, 1)?),
    ))
}

// ---------------------------------------------------------------------------
// Containment, closest points and intersections
// ---------------------------------------------------------------------------

fn point_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let contained = match args.get(1) {
        Some(Datum::LineSegment(value)) => lseg_contain_point(*value, point),
        Some(Datum::Line(value)) => line_contain_point(*value, point),
        Some(Datum::Box(value)) => value.contains_point(point),
        Some(Datum::Path(value)) => value.contains_point(point),
        Some(Datum::Polygon(value)) => value.contains_point(point),
        Some(Datum::Circle(value)) => value.contains_point(point),
        other => return Err(wrong_type("geometric type", other)),
    };
    Ok(bool_datum(contained))
}

fn shape_contains_point(args: &[Datum]) -> Result<Datum, FuncError> {
    point_contained(&[args[1].clone(), args[0].clone()])
}

fn close_point_lseg(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(point_datum(
        lseg_arg(args, 1)?.closest_point(point_arg(args, 0)?),
    ))
}

fn close_point_line(args: &[Datum]) -> Result<Datum, FuncError> {
    line_arg(args, 1)?
        .closest_point(point_arg(args, 0)?)
        .map(point_datum)
        .ok_or_else(|| FuncError::InvalidArgument("invalid line".to_owned()))
}

fn close_point_box(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    Ok(point_datum(Point::new(
        point.x.clamp(rect.low.x, rect.high.x),
        point.y.clamp(rect.low.y, rect.high.y),
    )))
}

fn box_intersection(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(box_arg(args, 0)?
        .intersection(box_arg(args, 1)?)
        .map(Datum::Box)
        .unwrap_or(Datum::Null))
}

fn lseg_intersection(args: &[Datum]) -> Result<Datum, FuncError> {
    lseg_arg(args, 0)?
        .intersection(lseg_arg(args, 1)?)
        .map(point_datum)
        .ok_or_else(|| FuncError::InvalidArgument("segments do not intersect".to_owned()))
}

fn lseg_intersects(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        lseg_arg(args, 0)?.intersects(lseg_arg(args, 1)?),
    ))
}

fn lseg_intersects_box(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        box_arg(args, 1)?.intersects_lseg(lseg_arg(args, 0)?),
    ))
}

fn lseg_intersects_line(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        line_arg(args, 1)?.intersects_segment(lseg_arg(args, 0)?),
    ))
}

fn line_intersection(args: &[Datum]) -> Result<Datum, FuncError> {
    line_arg(args, 0)?
        .intersection(line_arg(args, 1)?)
        .map(point_datum)
        .ok_or_else(|| FuncError::InvalidArgument("lines do not intersect".to_owned()))
}

fn line_intersects(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        line_arg(args, 0)?.intersects(line_arg(args, 1)?),
    ))
}

fn line_intersects_box(args: &[Datum]) -> Result<Datum, FuncError> {
    let line = line_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    let corners = [
        Point::new(rect.low.x, rect.high.y),
        rect.high,
        Point::new(rect.high.x, rect.low.y),
        rect.low,
    ];
    Ok(bool_datum((0..4).any(|index| {
        line.intersects_segment(LineSegment::new(corners[index], corners[(index + 1) % 4]))
    })))
}

fn path_intersects(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        path_arg(args, 0)?.intersects(&path_arg(args, 1)?),
    ))
}

// ---------------------------------------------------------------------------
// Box operators
// ---------------------------------------------------------------------------

fn box_overlap(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.overlaps(box_arg(args, 1)?)))
}

fn box_over_left(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.over_left(box_arg(args, 1)?)))
}

fn box_over_right(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.over_right(box_arg(args, 1)?)))
}

fn box_over_below(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.over_below(box_arg(args, 1)?)))
}

fn box_over_above(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.over_above(box_arg(args, 1)?)))
}

fn box_left(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.left_of(box_arg(args, 1)?)))
}

fn box_right(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.right_of(box_arg(args, 1)?)))
}

fn box_below(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.below(box_arg(args, 1)?)))
}

fn box_above(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.above(box_arg(args, 1)?)))
}

fn box_below_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_le(
        box_arg(args, 0)?.high.y,
        box_arg(args, 1)?.low.y,
    )))
}

fn box_above_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_ge(
        box_arg(args, 0)?.low.y,
        box_arg(args, 1)?.high.y,
    )))
}

fn box_contain(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        box_arg(args, 0)?.contains_box(box_arg(args, 1)?),
    ))
}

fn box_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        box_arg(args, 1)?.contains_box(box_arg(args, 0)?),
    ))
}

fn box_same(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(box_arg(args, 0)?.is_same(box_arg(args, 1)?)))
}

fn box_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_eq(
        box_arg(args, 0)?.area(),
        box_arg(args, 1)?.area(),
    )))
}

fn box_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_lt(
        box_arg(args, 0)?.area(),
        box_arg(args, 1)?.area(),
    )))
}

fn box_le(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_le(
        box_arg(args, 0)?.area(),
        box_arg(args, 1)?.area(),
    )))
}

fn box_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_gt(
        box_arg(args, 0)?.area(),
        box_arg(args, 1)?.area(),
    )))
}

fn box_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_ge(
        box_arg(args, 0)?.area(),
        box_arg(args, 1)?.area(),
    )))
}

fn box_add(args: &[Datum]) -> Result<Datum, FuncError> {
    let rect = box_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    Ok(Datum::Box(GeoBox::new(
        rect.high.point_add(point),
        rect.low.point_add(point),
    )))
}

fn box_sub(args: &[Datum]) -> Result<Datum, FuncError> {
    let rect = box_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    Ok(Datum::Box(GeoBox::new(
        rect.high.point_sub(point),
        rect.low.point_sub(point),
    )))
}

fn box_mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let rect = box_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    Ok(Datum::Box(GeoBox::new(
        rect.high.point_mul(point),
        rect.low.point_mul(point),
    )))
}

fn box_div(args: &[Datum]) -> Result<Datum, FuncError> {
    let rect = box_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    let high = rect
        .high
        .point_div(point)
        .ok_or(FuncError::DivisionByZero)?;
    let low = rect.low.point_div(point).ok_or(FuncError::DivisionByZero)?;
    Ok(Datum::Box(GeoBox::new(high, low)))
}

// ---------------------------------------------------------------------------
// Line-segment operators
// ---------------------------------------------------------------------------

fn lseg_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = lseg_arg(args, 0)?;
    let right = lseg_arg(args, 1)?;
    Ok(bool_datum(
        left.start.fuzzy_eq(right.start) && left.end.fuzzy_eq(right.end),
    ))
}

fn lseg_ne(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(!matches!(lseg_eq(args)?, Datum::Bool(true))))
}

fn lseg_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        lseg_arg(args, 0)?.length() < lseg_arg(args, 1)?.length(),
    ))
}

fn lseg_le(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        lseg_arg(args, 0)?.length() <= lseg_arg(args, 1)?.length(),
    ))
}

fn lseg_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        lseg_arg(args, 0)?.length() > lseg_arg(args, 1)?.length(),
    ))
}

fn lseg_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        lseg_arg(args, 0)?.length() >= lseg_arg(args, 1)?.length(),
    ))
}

fn lseg_horizontal(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(lseg_arg(args, 0)?.is_horizontal()))
}

fn lseg_vertical(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(lseg_arg(args, 0)?.is_vertical()))
}

fn lseg_contained_box(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        box_arg(args, 1)?.contains_lseg(lseg_arg(args, 0)?),
    ))
}

fn lseg_contained_line(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let line = line_arg(args, 1)?;
    Ok(bool_datum(
        fuzzy_zero(line.a * segment.start.x + line.b * segment.start.y + line.c)
            && fuzzy_zero(line.a * segment.end.x + line.b * segment.end.y + line.c),
    ))
}

// ---------------------------------------------------------------------------
// Line operators
// ---------------------------------------------------------------------------

fn line_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = line_arg(args, 0)?;
    let right = line_arg(args, 1)?;
    Ok(bool_datum(
        left.is_parallel(right) && fuzzy_zero(left.distance(right)),
    ))
}

fn line_horizontal(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(line_arg(args, 0)?.is_horizontal()))
}

fn line_vertical(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(line_arg(args, 0)?.is_vertical()))
}

/// `line_interpt(line, line)`: returns the intersection point, or NULL when
/// the lines are parallel.
fn line_interpt(args: &[Datum]) -> Result<Datum, FuncError> {
    let first = line_arg(args, 0)?;
    let second = line_arg(args, 1)?;
    Ok(line_interpt_line(first, second).map_or(Datum::Null, point_datum))
}

/// `lseg_interpt(lseg, lseg)`: returns the intersection point, or NULL when
/// the segments do not intersect.
fn lseg_interpt(args: &[Datum]) -> Result<Datum, FuncError> {
    let first = lseg_arg(args, 0)?;
    let second = lseg_arg(args, 1)?;
    Ok(lseg_interpt_lseg(first, second).map_or(Datum::Null, point_datum))
}

// ---------------------------------------------------------------------------
// Path operators
// ---------------------------------------------------------------------------

fn path_add_point(args: &[Datum]) -> Result<Datum, FuncError> {
    map_path_points(args, |point, offset| point.point_add(offset))
}

fn path_sub_point(args: &[Datum]) -> Result<Datum, FuncError> {
    map_path_points(args, |point, offset| point.point_sub(offset))
}

fn path_mul_point(args: &[Datum]) -> Result<Datum, FuncError> {
    map_path_points(args, |point, offset| point.point_mul(offset))
}

fn path_div_point(args: &[Datum]) -> Result<Datum, FuncError> {
    let path = path_arg(args, 0)?;
    let offset = point_arg(args, 1)?;
    let points = path
        .points
        .iter()
        .map(|point| point.point_div(offset))
        .collect::<Option<Vec<_>>>()
        .ok_or(FuncError::DivisionByZero)?;
    Ok(Datum::Path(Path::new(points, path.closed)))
}

fn map_path_points(
    args: &[Datum],
    operation: impl Fn(Point, Point) -> Point,
) -> Result<Datum, FuncError> {
    let path = path_arg(args, 0)?;
    let offset = point_arg(args, 1)?;
    let points = path
        .points
        .iter()
        .map(|point| operation(*point, offset))
        .collect();
    Ok(Datum::Path(Path::new(points, path.closed)))
}

fn path_add_path(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = path_arg(args, 0)?;
    let right = path_arg(args, 1)?;
    let closed = left.closed;
    let mut points = left.points;
    points.extend(right.points);
    Ok(Datum::Path(Path::new(points, closed)))
}

fn path_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        path_arg(args, 0)?.npoints() == path_arg(args, 1)?.npoints(),
    ))
}

fn path_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        path_arg(args, 0)?.npoints() < path_arg(args, 1)?.npoints(),
    ))
}

fn path_le(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        path_arg(args, 0)?.npoints() <= path_arg(args, 1)?.npoints(),
    ))
}

fn path_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        path_arg(args, 0)?.npoints() > path_arg(args, 1)?.npoints(),
    ))
}

fn path_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        path_arg(args, 0)?.npoints() >= path_arg(args, 1)?.npoints(),
    ))
}

// ---------------------------------------------------------------------------
// Polygon operators
// ---------------------------------------------------------------------------

fn poly_bounds(args: &[Datum], index: usize) -> GeoBox {
    polygon_arg(args, index)
        .ok()
        .and_then(|polygon| polygon.bounds())
        .unwrap_or_else(|| GeoBox::new(Point::default(), Point::default()))
}

fn polygon_overlap(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        polygon_arg(args, 0)?.overlaps(&polygon_arg(args, 1)?),
    ))
}

fn polygon_left(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        poly_bounds(args, 0).high.x < poly_bounds(args, 1).low.x,
    ))
}

fn polygon_right(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        poly_bounds(args, 0).low.x > poly_bounds(args, 1).high.x,
    ))
}

fn polygon_below(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        poly_bounds(args, 0).high.y < poly_bounds(args, 1).low.y,
    ))
}

fn polygon_above(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        poly_bounds(args, 0).low.y > poly_bounds(args, 1).high.y,
    ))
}

fn polygon_over_left(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        poly_bounds(args, 0).high.x <= poly_bounds(args, 1).high.x,
    ))
}

fn polygon_over_right(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        poly_bounds(args, 0).low.x >= poly_bounds(args, 1).low.x,
    ))
}

fn polygon_over_below(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        poly_bounds(args, 0).high.y <= poly_bounds(args, 1).high.y,
    ))
}

fn polygon_over_above(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        poly_bounds(args, 0).low.y >= poly_bounds(args, 1).low.y,
    ))
}

fn polygon_contain(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        polygon_arg(args, 0)?.contains_polygon(&polygon_arg(args, 1)?),
    ))
}

fn polygon_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        polygon_arg(args, 1)?.contains_polygon(&polygon_arg(args, 0)?),
    ))
}

fn polygon_same(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = polygon_arg(args, 0)?;
    let right = polygon_arg(args, 1)?;
    Ok(bool_datum(polygon_same_impl(&left.0, &right.0)))
}

fn polygon_same_impl(left: &[Point], right: &[Point]) -> bool {
    if left.len() != right.len() || left.is_empty() {
        return left.is_empty() && right.is_empty();
    }
    let count = left.len();
    for start in 0..count {
        if !left[0].fuzzy_eq(right[start]) {
            continue;
        }
        let forward = (0..count).all(|index| left[index].fuzzy_eq(right[(start + index) % count]));
        let backward =
            (0..count).all(|index| left[index].fuzzy_eq(right[(start + count - index) % count]));
        if forward || backward {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Circle operators
// ---------------------------------------------------------------------------

fn circle_overlap(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 0)?.overlaps_circle(circle_arg(args, 1)?),
    ))
}

fn circle_over_left(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 0)?.over_left(circle_arg(args, 1)?),
    ))
}

fn circle_over_right(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 0)?.over_right(circle_arg(args, 1)?),
    ))
}

fn circle_over_below(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 0)?.over_below(circle_arg(args, 1)?),
    ))
}

fn circle_over_above(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 0)?.over_above(circle_arg(args, 1)?),
    ))
}

fn circle_left(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 0)?.left_of(circle_arg(args, 1)?),
    ))
}

fn circle_right(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 0)?.right_of(circle_arg(args, 1)?),
    ))
}

fn circle_below(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(circle_arg(args, 0)?.below(circle_arg(args, 1)?)))
}

fn circle_above(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(circle_arg(args, 0)?.above(circle_arg(args, 1)?)))
}

fn circle_contain(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 0)?.contains(circle_arg(args, 1)?),
    ))
}

fn circle_contained(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 1)?.contains(circle_arg(args, 0)?),
    ))
}

fn circle_same(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(
        circle_arg(args, 0)?.is_same(circle_arg(args, 1)?),
    ))
}

fn circle_eq(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_eq(
        circle_arg(args, 0)?.area(),
        circle_arg(args, 1)?.area(),
    )))
}

fn circle_ne(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(!fuzzy_eq(
        circle_arg(args, 0)?.area(),
        circle_arg(args, 1)?.area(),
    )))
}

fn circle_lt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_lt(
        circle_arg(args, 0)?.area(),
        circle_arg(args, 1)?.area(),
    )))
}

fn circle_le(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_le(
        circle_arg(args, 0)?.area(),
        circle_arg(args, 1)?.area(),
    )))
}

fn circle_gt(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_gt(
        circle_arg(args, 0)?.area(),
        circle_arg(args, 1)?.area(),
    )))
}

fn circle_ge(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(bool_datum(fuzzy_ge(
        circle_arg(args, 0)?.area(),
        circle_arg(args, 1)?.area(),
    )))
}

fn circle_add(args: &[Datum]) -> Result<Datum, FuncError> {
    let circle = circle_arg(args, 0)?;
    let offset = point_arg(args, 1)?;
    Circle::new(circle.center.point_add(offset), circle.radius)
        .map(Datum::Circle)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

fn circle_sub(args: &[Datum]) -> Result<Datum, FuncError> {
    let circle = circle_arg(args, 0)?;
    let offset = point_arg(args, 1)?;
    Circle::new(circle.center.point_sub(offset), circle.radius)
        .map(Datum::Circle)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

fn circle_mul(args: &[Datum]) -> Result<Datum, FuncError> {
    let circle = circle_arg(args, 0)?;
    let offset = point_arg(args, 1)?;
    Circle::new(
        circle.center.point_mul(offset),
        circle.radius * offset.x.hypot(offset.y),
    )
    .map(Datum::Circle)
    .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

fn circle_div(args: &[Datum]) -> Result<Datum, FuncError> {
    let circle = circle_arg(args, 0)?;
    let offset = point_arg(args, 1)?;
    let center = circle
        .center
        .point_div(offset)
        .ok_or(FuncError::DivisionByZero)?;
    let scale = offset.x.hypot(offset.y);
    if scale == 0.0 {
        return Err(FuncError::DivisionByZero);
    }
    Circle::new(center, circle.radius / scale)
        .map(Datum::Circle)
        .map_err(|error| FuncError::InvalidArgument(error.to_string()))
}

// ---------------------------------------------------------------------------
// PostgreSQL named geometric distance, closest-point and intersection helpers
// ---------------------------------------------------------------------------

fn register_geom_extras(registry: &mut Registry) -> Result<(), FuncError> {
    reg!(
        registry,
        "bound_box",
        [OID_BOX, OID_BOX],
        OID_BOX,
        boxes_bound_box
    );
    reg!(
        registry,
        "slope",
        [OID_POINT, OID_POINT],
        OID_FLOAT8,
        points_slope
    );
    reg!(registry, "npoints", [OID_LSEG], OID_INT4, lseg_npoints);

    reg!(
        registry,
        "dist_pl",
        [OID_POINT, OID_LINE],
        OID_FLOAT8,
        dist_point_line
    );
    reg!(
        registry,
        "dist_lp",
        [OID_LINE, OID_POINT],
        OID_FLOAT8,
        dist_line_point
    );
    reg!(
        registry,
        "dist_ps",
        [OID_POINT, OID_LSEG],
        OID_FLOAT8,
        dist_point_lseg
    );
    reg!(
        registry,
        "dist_sp",
        [OID_LSEG, OID_POINT],
        OID_FLOAT8,
        dist_lseg_point
    );
    reg!(
        registry,
        "dist_ppath",
        [OID_POINT, OID_PATH],
        OID_FLOAT8,
        dist_point_path
    );
    reg!(
        registry,
        "dist_pathp",
        [OID_PATH, OID_POINT],
        OID_FLOAT8,
        dist_path_point
    );
    reg!(
        registry,
        "dist_pb",
        [OID_POINT, OID_BOX],
        OID_FLOAT8,
        dist_point_box
    );
    reg!(
        registry,
        "dist_bp",
        [OID_BOX, OID_POINT],
        OID_FLOAT8,
        dist_box_point
    );
    reg!(
        registry,
        "dist_sl",
        [OID_LSEG, OID_LINE],
        OID_FLOAT8,
        dist_lseg_line
    );
    reg!(
        registry,
        "dist_ls",
        [OID_LINE, OID_LSEG],
        OID_FLOAT8,
        dist_line_lseg
    );
    reg!(
        registry,
        "dist_sb",
        [OID_LSEG, OID_BOX],
        OID_FLOAT8,
        dist_lseg_box
    );
    reg!(
        registry,
        "dist_bs",
        [OID_BOX, OID_LSEG],
        OID_FLOAT8,
        dist_box_lseg
    );
    reg!(
        registry,
        "dist_cpoly",
        [OID_CIRCLE, OID_POLYGON],
        OID_FLOAT8,
        dist_circle_polygon
    );
    reg!(
        registry,
        "dist_polyc",
        [OID_POLYGON, OID_CIRCLE],
        OID_FLOAT8,
        dist_polygon_circle
    );
    reg!(
        registry,
        "dist_ppoly",
        [OID_POINT, OID_POLYGON],
        OID_FLOAT8,
        dist_point_polygon
    );
    reg!(
        registry,
        "dist_polyp",
        [OID_POLYGON, OID_POINT],
        OID_FLOAT8,
        dist_polygon_point
    );
    reg!(
        registry,
        "dist_pc",
        [OID_POINT, OID_CIRCLE],
        OID_FLOAT8,
        dist_point_circle
    );
    reg!(
        registry,
        "dist_cpoint",
        [OID_CIRCLE, OID_POINT],
        OID_FLOAT8,
        dist_circle_point
    );

    reg!(
        registry,
        "close_pl",
        [OID_POINT, OID_LINE],
        OID_POINT,
        close_pl
    );
    reg!(
        registry,
        "close_ps",
        [OID_POINT, OID_LSEG],
        OID_POINT,
        close_ps
    );
    reg!(
        registry,
        "close_pb",
        [OID_POINT, OID_BOX],
        OID_POINT,
        close_pb
    );
    reg!(
        registry,
        "close_ls",
        [OID_LINE, OID_LSEG],
        OID_POINT,
        close_ls
    );
    reg!(
        registry,
        "close_lseg",
        [OID_LSEG, OID_LSEG],
        OID_POINT,
        close_lseg
    );
    reg!(
        registry,
        "close_sb",
        [OID_LSEG, OID_BOX],
        OID_POINT,
        close_sb
    );

    reg!(registry, "on_sl", [OID_LSEG, OID_LINE], OID_BOOL, on_sl);
    reg!(registry, "on_sb", [OID_LSEG, OID_BOX], OID_BOOL, on_sb);
    reg!(
        registry,
        "inter_sl",
        [OID_LSEG, OID_LINE],
        OID_BOOL,
        inter_sl
    );
    reg!(
        registry,
        "inter_sb",
        [OID_LSEG, OID_BOX],
        OID_BOOL,
        inter_sb
    );
    reg!(
        registry,
        "inter_lb",
        [OID_LINE, OID_BOX],
        OID_BOOL,
        inter_lb
    );
    Ok(())
}

/// Returns the smallest box containing both boxes.
fn boxes_bound_box(args: &[Datum]) -> Result<Datum, FuncError> {
    let left = box_arg(args, 0)?;
    let right = box_arg(args, 1)?;
    Ok(Datum::Box(GeoBox::new(
        Point::new(left.high.x.max(right.high.x), left.high.y.max(right.high.y)),
        Point::new(left.low.x.min(right.low.x), left.low.y.min(right.low.y)),
    )))
}

/// Returns the slope between two points, infinity for a vertical pair.
fn points_slope(args: &[Datum]) -> Result<Datum, FuncError> {
    Ok(float_datum(point_arg(args, 0)?.slope(point_arg(args, 1)?)))
}

/// `npoints(lseg)`: a line segment has two endpoints.
fn lseg_npoints(args: &[Datum]) -> Result<Datum, FuncError> {
    lseg_arg(args, 0)?;
    Ok(Datum::Int4(2))
}

// ---------------------------------------------------------------------------
// Geometric helpers mirroring PostgreSQL's geo_ops.c
// ---------------------------------------------------------------------------

/// Returns whether `point` lies on `segment` using PostgreSQL's triangle test.
fn lseg_contain_point(segment: LineSegment, point: Point) -> bool {
    fuzzy_eq(
        point.distance(segment.start) + point.distance(segment.end),
        segment.start.distance(segment.end),
    )
}

/// Returns whether `point` satisfies the line equation.
fn line_contain_point(line: Line, point: Point) -> bool {
    fuzzy_zero(line.a * point.x + line.b * point.y + line.c)
}

/// Returns the slope of a line, matching PostgreSQL's `line_sl`.
fn line_slope(line: Line) -> f64 {
    if fuzzy_zero(line.a) {
        0.0
    } else if fuzzy_zero(line.b) {
        f64::INFINITY
    } else {
        line.a / -line.b
    }
}

/// Returns the inverse slope of a line, matching PostgreSQL's `line_invsl`.
fn line_invslope(line: Line) -> f64 {
    if fuzzy_zero(line.a) {
        f64::INFINITY
    } else if fuzzy_zero(line.b) {
        0.0
    } else {
        line.b / line.a
    }
}

/// Returns the slope of a segment, matching PostgreSQL's `lseg_sl`.
fn lseg_slope(segment: LineSegment) -> f64 {
    segment.start.slope(segment.end)
}

/// Returns the intersection of two lines, or `None` when they are parallel.
///
/// Mirrors PostgreSQL's `line_interpt_line`, including its parallel test.
fn line_interpt_line(first: Line, second: Line) -> Option<Point> {
    let x;
    let y;
    if !fuzzy_zero(first.b) {
        if fuzzy_eq(second.a, first.a * (second.b / first.b)) {
            return None;
        }
        let denominator = first.a * second.b - second.a * first.b;
        x = (first.b * second.c - second.b * first.c) / denominator;
        y = -(first.a * x + first.c) / first.b;
    } else if !fuzzy_zero(second.b) {
        if fuzzy_eq(first.a, second.a * (first.b / second.b)) {
            return None;
        }
        let denominator = second.a * first.b - first.a * second.b;
        x = (second.b * first.c - first.b * second.c) / denominator;
        y = -(second.a * x + second.c) / second.b;
    } else {
        return None;
    }
    Some(Point::new(
        if x == 0.0 { 0.0 } else { x },
        if y == 0.0 { 0.0 } else { y },
    ))
}

/// Finds a line through `segment` and intersects it with `line`, checking that
/// the intersection lies on the segment.
///
/// Mirrors PostgreSQL's `lseg_interpt_line`; endpoints win over tiny rounding
/// residue.
fn lseg_interpt_line(segment: LineSegment, line: Line) -> Option<Point> {
    let segment_line = Line::from_point_slope(segment.start, lseg_slope(segment));
    let interpt = line_interpt_line(segment_line, line)?;
    if !lseg_contain_point(segment, interpt) {
        return None;
    }
    if segment.start.fuzzy_eq(interpt) {
        Some(segment.start)
    } else if segment.end.fuzzy_eq(interpt) {
        Some(segment.end)
    } else {
        Some(interpt)
    }
}

/// Returns the intersection of two segments, or `None` when they do not meet.
///
/// Mirrors PostgreSQL's `lseg_interpt_lseg`.
fn lseg_interpt_lseg(first: LineSegment, second: LineSegment) -> Option<Point> {
    let second_line = Line::from_point_slope(second.start, lseg_slope(second));
    let interpt = lseg_interpt_line(first, second_line)?;
    if !lseg_contain_point(second, interpt) {
        return None;
    }
    Some(interpt)
}

/// Returns the closest point on `line` to `point` and the distance.
///
/// Mirrors PostgreSQL's `line_closept_point`; the point is `point` with a NaN
/// distance when no perpendicular intersection can be computed.
fn line_closept_point(line: Line, point: Point) -> (Point, f64) {
    let perpendicular = Line::from_point_slope(point, line_invslope(line));
    match line_interpt_line(perpendicular, line) {
        Some(closept) => (closept, closept.distance(point)),
        None => (point, f64::NAN),
    }
}

/// Returns the closest point on `segment` to `point` and the distance.
fn lseg_closept_point(segment: LineSegment, point: Point) -> (Point, f64) {
    let closept = segment.closest_point(point);
    (closept, closept.distance(point))
}

/// Returns the closest point on `segment` to `line` and the distance.
///
/// Mirrors PostgreSQL's `lseg_closept_line`.
fn lseg_closept_line(segment: LineSegment, line: Line) -> (Point, f64) {
    if let Some(point) = lseg_interpt_line(segment, line) {
        return (point, 0.0);
    }
    let (_, dist1) = line_closept_point(line, segment.start);
    let (_, dist2) = line_closept_point(line, segment.end);
    if dist1 < dist2 {
        (segment.start, dist1)
    } else {
        (segment.end, dist2)
    }
}

/// Returns the closest point on `on_segment` to `to_segment` and the distance.
///
/// Mirrors PostgreSQL's `lseg_closept_lseg`.
fn lseg_closept_lseg(on_segment: LineSegment, to_segment: LineSegment) -> (Point, f64) {
    if let Some(point) = lseg_interpt_lseg(on_segment, to_segment) {
        return (point, 0.0);
    }
    let (mut result, mut dist) = lseg_closept_point(on_segment, to_segment.start);
    let (point, distance) = lseg_closept_point(on_segment, to_segment.end);
    if distance < dist {
        dist = distance;
        result = point;
    }
    let (_, distance) = lseg_closept_point(to_segment, on_segment.start);
    if distance < dist {
        dist = distance;
        result = on_segment.start;
    }
    let (_, distance) = lseg_closept_point(to_segment, on_segment.end);
    if distance < dist {
        dist = distance;
        result = on_segment.end;
    }
    (result, dist)
}

/// Returns the closest point in or on `rect` to `point` and the distance.
fn box_closept_point(rect: GeoBox, point: Point) -> (Point, f64) {
    if rect.contains_point(point) {
        return (point, 0.0);
    }
    let x = if point.x < rect.low.x {
        rect.low.x
    } else if point.x > rect.high.x {
        rect.high.x
    } else {
        point.x
    };
    let y = if point.y < rect.low.y {
        rect.low.y
    } else if point.y > rect.high.y {
        rect.high.y
    } else {
        point.y
    };
    let closept = Point::new(x, y);
    (closept, closept.distance(point))
}

/// Returns the four boundary segments of a box.
fn box_edges(rect: GeoBox) -> [LineSegment; 4] {
    let top_left = Point::new(rect.low.x, rect.high.y);
    let bottom_right = Point::new(rect.high.x, rect.low.y);
    [
        LineSegment::new(rect.low, top_left),
        LineSegment::new(rect.high, top_left),
        LineSegment::new(rect.low, bottom_right),
        LineSegment::new(rect.high, bottom_right),
    ]
}

/// Returns whether a segment intersects a box, including being inside it.
fn box_interpt_lseg_exists(rect: GeoBox, segment: LineSegment) -> bool {
    let segment_box = GeoBox::new(segment.start, segment.end);
    if !segment_box.overlaps(rect) {
        return false;
    }
    if rect.contains_point(segment.start) || rect.contains_point(segment.end) {
        return true;
    }
    box_edges(rect)
        .iter()
        .any(|edge| lseg_interpt_lseg(*edge, segment).is_some())
}

/// Returns the closest point in or on `rect` to `segment` and the distance.
///
/// Mirrors PostgreSQL's `box_closept_lseg`. When they intersect, the result is
/// the closest point on the segment to the box center and the distance is 0.
fn box_closept_lseg(rect: GeoBox, segment: LineSegment) -> (Point, f64) {
    if box_interpt_lseg_exists(rect, segment) {
        return (segment.closest_point(rect.center()), 0.0);
    }
    let edges = box_edges(rect);
    let (mut result, mut dist) = lseg_closept_lseg(edges[0], segment);
    for edge in &edges[1..] {
        let (point, distance) = lseg_closept_lseg(*edge, segment);
        if distance < dist {
            dist = distance;
            result = point;
        }
    }
    (result, dist)
}

/// Returns the distance from a point to a path, following PostgreSQL's
/// `dist_ppath_internal` (a single-point open path has no segments, so 0).
fn dist_ppath_internal(path: &Path, point: Point) -> f64 {
    let mut result = 0.0;
    let mut have_min = false;
    for index in 0..path.points.len() {
        let previous = if index > 0 {
            index - 1
        } else {
            if !path.closed {
                continue;
            }
            path.points.len() - 1
        };
        let segment = LineSegment::new(path.points[previous], path.points[index]);
        let tmp = lseg_closept_point(segment, point).1;
        if !have_min || tmp < result {
            result = tmp;
            have_min = true;
        }
    }
    result
}

/// Returns whether a line intersects a box.
fn line_interpt_box_exists(line: Line, rect: GeoBox) -> bool {
    box_edges(rect)
        .iter()
        .any(|edge| lseg_interpt_line(*edge, line).is_some())
}

fn dist_point_line(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let line = line_arg(args, 1)?;
    Ok(float_datum(line_closept_point(line, point).1))
}

fn dist_line_point(args: &[Datum]) -> Result<Datum, FuncError> {
    let line = line_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    Ok(float_datum(line_closept_point(line, point).1))
}

fn dist_point_lseg(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let segment = lseg_arg(args, 1)?;
    Ok(float_datum(lseg_closept_point(segment, point).1))
}

fn dist_lseg_point(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    Ok(float_datum(lseg_closept_point(segment, point).1))
}

fn dist_point_path(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let path = path_arg(args, 1)?;
    Ok(float_datum(dist_ppath_internal(&path, point)))
}

fn dist_path_point(args: &[Datum]) -> Result<Datum, FuncError> {
    let path = path_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    Ok(float_datum(dist_ppath_internal(&path, point)))
}

fn dist_point_box(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    Ok(float_datum(box_closept_point(rect, point).1))
}

fn dist_box_point(args: &[Datum]) -> Result<Datum, FuncError> {
    let rect = box_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    Ok(float_datum(box_closept_point(rect, point).1))
}

fn dist_lseg_line(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let line = line_arg(args, 1)?;
    Ok(float_datum(lseg_closept_line(segment, line).1))
}

fn dist_line_lseg(args: &[Datum]) -> Result<Datum, FuncError> {
    let line = line_arg(args, 0)?;
    let segment = lseg_arg(args, 1)?;
    Ok(float_datum(lseg_closept_line(segment, line).1))
}

fn dist_lseg_box(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    Ok(float_datum(box_closept_lseg(rect, segment).1))
}

fn dist_box_lseg(args: &[Datum]) -> Result<Datum, FuncError> {
    let rect = box_arg(args, 0)?;
    let segment = lseg_arg(args, 1)?;
    Ok(float_datum(box_closept_lseg(rect, segment).1))
}

fn dist_circle_polygon(args: &[Datum]) -> Result<Datum, FuncError> {
    let circle = circle_arg(args, 0)?;
    let polygon = polygon_arg(args, 1)?;
    Ok(float_datum(
        (polygon.distance_to_point(circle.center) - circle.radius).max(0.0),
    ))
}

fn dist_polygon_circle(args: &[Datum]) -> Result<Datum, FuncError> {
    let polygon = polygon_arg(args, 0)?;
    let circle = circle_arg(args, 1)?;
    Ok(float_datum(
        (polygon.distance_to_point(circle.center) - circle.radius).max(0.0),
    ))
}

fn dist_point_polygon(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let polygon = polygon_arg(args, 1)?;
    Ok(float_datum(polygon.distance_to_point(point)))
}

fn dist_polygon_point(args: &[Datum]) -> Result<Datum, FuncError> {
    let polygon = polygon_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    Ok(float_datum(polygon.distance_to_point(point)))
}

fn dist_point_circle(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let circle = circle_arg(args, 1)?;
    Ok(float_datum(circle.distance_to_point(point)))
}

fn dist_circle_point(args: &[Datum]) -> Result<Datum, FuncError> {
    let circle = circle_arg(args, 0)?;
    let point = point_arg(args, 1)?;
    Ok(float_datum(circle.distance_to_point(point)))
}

fn close_pl(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let line = line_arg(args, 1)?;
    let (closept, distance) = line_closept_point(line, point);
    if distance.is_nan() {
        Ok(Datum::Null)
    } else {
        Ok(point_datum(closept))
    }
}

fn close_ps(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let segment = lseg_arg(args, 1)?;
    let (closept, distance) = lseg_closept_point(segment, point);
    if distance.is_nan() {
        Ok(Datum::Null)
    } else {
        Ok(point_datum(closept))
    }
}

fn close_pb(args: &[Datum]) -> Result<Datum, FuncError> {
    let point = point_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    let (closept, distance) = box_closept_point(rect, point);
    if distance.is_nan() {
        Ok(Datum::Null)
    } else {
        Ok(point_datum(closept))
    }
}

fn close_ls(args: &[Datum]) -> Result<Datum, FuncError> {
    let line = line_arg(args, 0)?;
    let segment = lseg_arg(args, 1)?;
    if lseg_slope(segment) == line_slope(line) {
        return Ok(Datum::Null);
    }
    let (closept, distance) = lseg_closept_line(segment, line);
    if distance.is_nan() {
        Ok(Datum::Null)
    } else {
        Ok(point_datum(closept))
    }
}

fn close_lseg(args: &[Datum]) -> Result<Datum, FuncError> {
    let first = lseg_arg(args, 0)?;
    let second = lseg_arg(args, 1)?;
    if lseg_slope(first) == lseg_slope(second) {
        return Ok(Datum::Null);
    }
    let (closept, distance) = lseg_closept_lseg(second, first);
    if distance.is_nan() {
        Ok(Datum::Null)
    } else {
        Ok(point_datum(closept))
    }
}

fn close_sb(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    let (closept, distance) = box_closept_lseg(rect, segment);
    if distance.is_nan() {
        Ok(Datum::Null)
    } else {
        Ok(point_datum(closept))
    }
}

fn on_sl(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let line = line_arg(args, 1)?;
    Ok(bool_datum(
        line_contain_point(line, segment.start) && line_contain_point(line, segment.end),
    ))
}

fn on_sb(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    Ok(bool_datum(rect.contains_lseg(segment)))
}

fn inter_sl(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let line = line_arg(args, 1)?;
    Ok(bool_datum(lseg_interpt_line(segment, line).is_some()))
}

fn inter_sb(args: &[Datum]) -> Result<Datum, FuncError> {
    let segment = lseg_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    Ok(bool_datum(box_interpt_lseg_exists(rect, segment)))
}

fn inter_lb(args: &[Datum]) -> Result<Datum, FuncError> {
    let line = line_arg(args, 0)?;
    let rect = box_arg(args, 1)?;
    Ok(bool_datum(line_interpt_box_exists(line, rect)))
}
