//! PostgreSQL geometric types.
//!
//! These are the plain `f64` objects behind `point`, `line`, `lseg`, `box`,
//! `path`, `polygon`, and `circle`. Text output uses the shortest round-trip
//! float representation.

use std::cmp::Ordering;
use std::f64::consts::PI;
use std::fmt;
use std::str::FromStr;

use crate::error::TypeError;

/// A two-dimensional point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: f64,
    /// Vertical coordinate.
    pub y: f64,
}

impl Point {
    /// Creates a point.
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    /// Returns the Euclidean distance to `other`.
    pub fn distance(self, other: Self) -> f64 {
        (self.x - other.x).hypot(self.y - other.y)
    }
}

impl fmt::Display for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({},{})", number(self.x), number(self.y))
    }
}

impl FromStr for Point {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (point, rest) = take_pair(s, s)?;
        if rest.trim().is_empty() {
            Ok(point)
        } else {
            Err(invalid(s))
        }
    }
}

/// An infinite line `a*x + b*y + c = 0`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Line {
    /// Coefficient of x.
    pub a: f64,
    /// Coefficient of y.
    pub b: f64,
    /// Constant term.
    pub c: f64,
}

impl Line {
    /// Creates a line.
    pub const fn new(a: f64, b: f64, c: f64) -> Self {
        Self { a, b, c }
    }

    /// Builds the line through two distinct points.
    ///
    /// The coefficients follow PostgreSQL's `line_construct`: a vertical line
    /// is `-x + px = 0`, a horizontal line is `-y + py = 0`, and otherwise the
    /// line is `m*x - y + (py - m*px) = 0`.
    pub fn from_points(first: Point, second: Point) -> Option<Self> {
        if first == second {
            return None;
        }
        let slope = (second.y - first.y) / (second.x - first.x);
        Some(Self::from_point_slope(first, slope))
    }

    /// Builds a line through `point` with the given slope.
    pub fn from_point_slope(point: Point, slope: f64) -> Self {
        if slope.is_infinite() {
            Self::new(-1.0, 0.0, point.x)
        } else if slope == 0.0 {
            Self::new(0.0, -1.0, point.y)
        } else {
            let c = point.y - slope * point.x;
            Self::new(slope, -1.0, if c == 0.0 { 0.0 } else { c })
        }
    }

    /// Returns whether the line is horizontal (`A` is zero).
    pub fn is_horizontal(self) -> bool {
        fuzzy_zero(self.a)
    }

    /// Returns whether the line is vertical (`B` is zero).
    pub fn is_vertical(self) -> bool {
        fuzzy_zero(self.b)
    }

    /// Returns whether two lines are parallel.
    pub fn is_parallel(self, other: Self) -> bool {
        fuzzy_zero(self.a * other.b - other.a * self.b)
    }

    /// Returns whether two lines are perpendicular.
    pub fn is_perpendicular(self, other: Self) -> bool {
        fuzzy_zero(self.a * other.a + self.b * other.b)
    }

    /// Returns the perpendicular distance from `point`.
    pub fn distance_to_point(self, point: Point) -> f64 {
        (self.a * point.x + self.b * point.y + self.c).abs() / self.a.hypot(self.b)
    }

    /// Returns the closest point on the line.
    pub fn closest_point(self, point: Point) -> Option<Point> {
        let denominator = self.a * self.a + self.b * self.b;
        if denominator == 0.0 {
            return None;
        }
        let offset = (self.a * point.x + self.b * point.y + self.c) / denominator;
        Some(Point::new(
            point.x - self.a * offset,
            point.y - self.b * offset,
        ))
    }

    /// Returns the intersection with another line.
    pub fn intersection(self, other: Self) -> Option<Point> {
        let determinant = self.a * other.b - other.a * self.b;
        if determinant.abs() <= f64::EPSILON {
            return None;
        }
        Some(Point::new(
            (self.b * other.c - other.b * self.c) / determinant,
            (self.c * other.a - other.c * self.a) / determinant,
        ))
    }
}

impl fmt::Display for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{{{},{},{}}}",
            number(self.a),
            number(self.b),
            number(self.c)
        )
    }
}

impl FromStr for Line {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim_start();
        if let Some(rest) = text.strip_prefix('{') {
            let (a, rest) = take_number(rest, s)?;
            let rest = rest.strip_prefix(',').ok_or_else(|| invalid(s))?;
            let (b, rest) = take_number(rest, s)?;
            let rest = rest.strip_prefix(',').ok_or_else(|| invalid(s))?;
            let (c, rest) = take_number(rest, s)?;
            let rest = rest.strip_prefix('}').ok_or_else(|| invalid(s))?;
            if !rest.trim().is_empty() {
                return Err(invalid(s));
            }
            if fuzzy_zero(a) && fuzzy_zero(b) {
                return Err(TypeError::InvalidInput(
                    "invalid line specification: A and B cannot both be zero".to_owned(),
                ));
            }
            return Ok(Self::new(a, b, c));
        }
        let (points, _, rest) = path_decode(text, true, 2)?;
        if !rest.trim().is_empty() {
            return Err(invalid(s));
        }
        if points[0] == points[1] {
            return Err(TypeError::InvalidInput(
                "invalid line specification: must be two distinct points".to_owned(),
            ));
        }
        Self::from_points(points[0], points[1]).ok_or_else(|| invalid(s))
    }
}

/// A line segment.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LineSegment {
    /// First endpoint.
    pub start: Point,
    /// Second endpoint.
    pub end: Point,
}

impl LineSegment {
    /// Creates a segment.
    pub const fn new(start: Point, end: Point) -> Self {
        Self { start, end }
    }

    /// Returns the segment length.
    pub fn length(self) -> f64 {
        self.start.distance(self.end)
    }

    /// Returns the midpoint.
    pub fn center(self) -> Point {
        Point::new(
            (self.start.x + self.end.x) / 2.0,
            (self.start.y + self.end.y) / 2.0,
        )
    }

    /// Returns `true` when both endpoints coincide.
    pub fn is_degenerate(self) -> bool {
        self.start == self.end
    }

    /// Returns the closest point on the segment.
    pub fn closest_point(self, point: Point) -> Point {
        let dx = self.end.x - self.start.x;
        let dy = self.end.y - self.start.y;
        let length_squared = dx * dx + dy * dy;
        if length_squared == 0.0 {
            return self.start;
        }
        let t = (((point.x - self.start.x) * dx + (point.y - self.start.y) * dy) / length_squared)
            .clamp(0.0, 1.0);
        Point::new(self.start.x + t * dx, self.start.y + t * dy)
    }

    /// Returns the distance from `point` to the segment.
    pub fn distance_to_point(self, point: Point) -> f64 {
        self.closest_point(point).distance(point)
    }

    /// Returns the intersection with another segment.
    pub fn intersection(self, other: Self) -> Option<Point> {
        let p = self.start;
        let r = Point::new(self.end.x - p.x, self.end.y - p.y);
        let q = other.start;
        let s = Point::new(other.end.x - q.x, other.end.y - q.y);
        let denominator = cross(r, s);
        let q_minus_p = Point::new(q.x - p.x, q.y - p.y);
        if denominator.abs() <= f64::EPSILON {
            if cross(q_minus_p, r).abs() > f64::EPSILON {
                return None;
            }
            let rr = dot(r, r);
            let ss = dot(s, s);
            if rr == 0.0 && ss == 0.0 {
                return if p == q { Some(p) } else { None };
            }
            if rr == 0.0 {
                return if on_segment(p, other.start, other.end) {
                    Some(p)
                } else {
                    None
                };
            }
            if ss == 0.0 {
                return if on_segment(q, self.start, self.end) {
                    Some(q)
                } else {
                    None
                };
            }
            let t0 = dot(q_minus_p, r) / rr;
            let t1 = t0 + dot(s, r) / rr;
            let low = t0.min(t1).max(0.0);
            let high = t0.max(t1).min(1.0);
            if low > high {
                None
            } else {
                Some(Point::new(p.x + low * r.x, p.y + low * r.y))
            }
        } else {
            let t = cross(q_minus_p, s) / denominator;
            let u = cross(q_minus_p, r) / denominator;
            if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
                Some(Point::new(p.x + t * r.x, p.y + t * r.y))
            } else {
                None
            }
        }
    }
}

impl fmt::Display for LineSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{},{}]", self.start, self.end)
    }
}

impl FromStr for LineSegment {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (points, _, rest) = path_decode(s, true, 2)?;
        if !rest.trim().is_empty() {
            return Err(invalid(s));
        }
        Ok(Self::new(points[0], points[1]))
    }
}

/// An axis-aligned rectangle, normalized so `high >= low`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Box {
    /// Upper-right corner.
    pub high: Point,
    /// Lower-left corner.
    pub low: Point,
}

impl Box {
    /// Creates a normalized box from two corners.
    pub fn new(first: Point, second: Point) -> Self {
        Self {
            high: Point::new(first.x.max(second.x), first.y.max(second.y)),
            low: Point::new(first.x.min(second.x), first.y.min(second.y)),
        }
    }

    /// Recomputes the high and low corners.
    pub fn normalize(&mut self) {
        *self = Self::new(self.high, self.low);
    }

    /// Returns a normalized copy.
    pub fn normalized(self) -> Self {
        Self::new(self.high, self.low)
    }

    /// Returns the box center.
    pub fn center(self) -> Point {
        Point::new(
            (self.high.x + self.low.x) / 2.0,
            (self.high.y + self.low.y) / 2.0,
        )
    }

    /// Returns the width.
    pub fn width(self) -> f64 {
        self.high.x - self.low.x
    }

    /// Returns the height.
    pub fn height(self) -> f64 {
        self.high.y - self.low.y
    }

    /// Returns the area.
    pub fn area(self) -> f64 {
        self.width() * self.height()
    }

    /// Returns `true` when `point` is inside or on the boundary.
    pub fn contains_point(self, point: Point) -> bool {
        self.low.x <= point.x
            && point.x <= self.high.x
            && self.low.y <= point.y
            && point.y <= self.high.y
    }

    /// Returns `true` when `other` is fully contained.
    pub fn contains(self, other: Self) -> bool {
        self.contains_point(other.high) && self.contains_point(other.low)
    }

    /// Returns `true` when the rectangles overlap (`&&`).
    pub fn overlaps(self, other: Self) -> bool {
        fuzzy_le(self.low.x, other.high.x)
            && fuzzy_le(other.low.x, self.high.x)
            && fuzzy_le(self.low.y, other.high.y)
            && fuzzy_le(other.low.y, self.high.y)
    }

    /// Returns the intersection rectangle.
    pub fn intersection(self, other: Self) -> Option<Self> {
        if !self.overlaps(other) {
            return None;
        }
        Some(Self::new(
            Point::new(self.high.x.min(other.high.x), self.high.y.min(other.high.y)),
            Point::new(self.low.x.max(other.low.x), self.low.y.max(other.low.y)),
        ))
    }

    /// Returns the distance from `point` to the box.
    pub fn distance_to_point(self, point: Point) -> f64 {
        let dx = (self.low.x - point.x).max(0.0).max(point.x - self.high.x);
        let dy = (self.low.y - point.y).max(0.0).max(point.y - self.high.y);
        dx.hypot(dy)
    }

    /// Returns the distance between two boxes.
    pub fn distance(self, other: Self) -> f64 {
        if self.overlaps(other) {
            return 0.0;
        }
        let dx = (other.low.x - self.high.x)
            .max(self.low.x - other.high.x)
            .max(0.0);
        let dy = (other.low.y - self.high.y)
            .max(self.low.y - other.high.y)
            .max(0.0);
        dx.hypot(dy)
    }
}

impl fmt::Display for Box {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{}", self.high, self.low)
    }
}

impl FromStr for Box {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (points, _, rest) = path_decode(s, false, 2)?;
        if !rest.trim().is_empty() {
            return Err(invalid(s));
        }
        Ok(Self::new(points[0], points[1]))
    }
}

/// A path: an open or closed polyline.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Path {
    /// Whether the last point connects to the first.
    pub closed: bool,
    /// Path vertices.
    pub points: Vec<Point>,
}

impl Path {
    /// Creates a path.
    pub fn new(points: Vec<Point>, closed: bool) -> Self {
        Self { closed, points }
    }

    /// Returns the number of points.
    pub fn npoints(&self) -> usize {
        self.points.len()
    }

    /// Returns whether the path is closed.
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns the bounding box, or `None` for an empty path.
    pub fn bounds(&self) -> Option<Box> {
        bounds(&self.points)
    }

    /// Returns the average of the vertices.
    pub fn center(&self) -> Option<Point> {
        centroid(&self.points)
    }

    /// Returns the enclosed area for a closed path, or zero.
    pub fn area(&self) -> f64 {
        if self.closed {
            polygon_area(&self.points)
        } else {
            0.0
        }
    }

    /// Returns whether the path contains `point`.
    ///
    /// A closed path uses the even-odd interior test; an open path contains
    /// only points that lie on one of its segments, matching PostgreSQL.
    pub fn contains_point(&self, point: Point) -> bool {
        if self.closed {
            polygon_contains(&self.points, point)
        } else {
            segments(&self.points, false)
                .iter()
                .any(|segment| segment.contains_point(point))
        }
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (open, close) = if self.closed { ('(', ')') } else { ('[', ']') };
        f.write_str(&open.to_string())?;
        for (index, point) in self.points.iter().enumerate() {
            if index != 0 {
                f.write_str(",")?;
            }
            write!(f, "{point}")?;
        }
        f.write_str(&close.to_string())
    }
}

impl FromStr for Path {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let npts = pair_count(s).ok_or_else(|| invalid(s))?;
        if npts == 0 {
            return Err(invalid(s));
        }
        let mut text = s.trim_start();
        let mut depth = 0usize;
        if text.starts_with('(') && text.rfind('(') == Some(0) {
            text = &text[1..];
            depth += 1;
        }
        let (points, isopen, rest) = path_decode(text, true, npts)?;
        let mut rest = rest;
        if depth >= 1 {
            rest = rest.strip_prefix(')').ok_or_else(|| invalid(s))?;
            rest = rest.trim_start();
        }
        if !rest.is_empty() {
            return Err(invalid(s));
        }
        Ok(Self::new(points, !isopen))
    }
}

/// A closed polygon.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Polygon(
    /// Polygon vertices in order.
    pub Vec<Point>,
);

impl Polygon {
    /// Returns the number of points.
    pub fn npoints(&self) -> usize {
        self.0.len()
    }

    /// Returns the bounding box, or `None` when empty.
    pub fn bounds(&self) -> Option<Box> {
        bounds(&self.0)
    }

    /// Returns the average of the vertices.
    pub fn center(&self) -> Option<Point> {
        centroid(&self.0)
    }

    /// Returns the shoelace area.
    pub fn area(&self) -> f64 {
        polygon_area(&self.0)
    }

    /// Returns whether `point` is inside or on the boundary, using the
    /// even-odd rule.
    pub fn contains_point(&self, point: Point) -> bool {
        polygon_contains(&self.0, point)
    }

    /// Returns whether the polygons overlap.
    ///
    /// Boundaries that cross overlap, as does a polygon with any vertex or
    /// the first point inside the other; the bounding-box test is only a
    /// cheap rejection.
    pub fn overlaps(&self, other: &Self) -> bool {
        match (self.bounds(), other.bounds()) {
            (Some(left), Some(right)) if !left.overlaps(right) => return false,
            (Some(_), Some(_)) => {}
            _ => return false,
        }
        if poly_overlap_edges(&self.0, &other.0) {
            return true;
        }
        self.0
            .first()
            .is_some_and(|point| other.contains_point(*point))
            || other
                .0
                .first()
                .is_some_and(|point| self.contains_point(*point))
    }
}

impl fmt::Display for Polygon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(")?;
        for (index, point) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str(",")?;
            }
            write!(f, "{point}")?;
        }
        f.write_str(")")
    }
}

impl FromStr for Polygon {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let npts = pair_count(s).ok_or_else(|| invalid(s))?;
        if npts == 0 {
            return Err(invalid(s));
        }
        let (points, _, rest) = path_decode(s, false, npts)?;
        if !rest.trim().is_empty() {
            return Err(invalid(s));
        }
        Ok(Self(points))
    }
}

/// A circle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Circle {
    /// Center point.
    pub center: Point,
    /// Non-negative radius.
    pub radius: f64,
}

impl Circle {
    /// Creates a circle.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::OutOfRange`] for a negative radius. `NaN` and
    /// infinite radii are accepted, matching PostgreSQL.
    pub fn new(center: Point, radius: f64) -> Result<Self, TypeError> {
        if radius < 0.0 {
            return Err(TypeError::OutOfRange(format!("circle radius {radius}")));
        }
        Ok(Self { center, radius })
    }

    /// Returns the area.
    pub fn area(self) -> f64 {
        PI * self.radius * self.radius
    }

    /// Returns whether `point` is inside or on the circle.
    pub fn contains_point(self, point: Point) -> bool {
        self.center.distance(point) <= self.radius
    }

    /// Returns whether `other` is fully inside this circle.
    pub fn contains(self, other: Self) -> bool {
        self.center.distance(other.center) + other.radius <= self.radius
    }

    /// Returns the distance from `point` to the circle (zero inside).
    pub fn distance_to_point(self, point: Point) -> f64 {
        (self.center.distance(point) - self.radius).max(0.0)
    }

    /// Returns the closest point on the circumference.
    pub fn closest_point(self, point: Point) -> Point {
        let dx = point.x - self.center.x;
        let dy = point.y - self.center.y;
        let length = dx.hypot(dy);
        if length == 0.0 {
            Point::new(self.center.x + self.radius, self.center.y)
        } else {
            Point::new(
                self.center.x + dx / length * self.radius,
                self.center.y + dy / length * self.radius,
            )
        }
    }

    /// Returns the bounding box.
    pub fn bounds(self) -> Box {
        Box::new(
            Point::new(self.center.x + self.radius, self.center.y + self.radius),
            Point::new(self.center.x - self.radius, self.center.y - self.radius),
        )
    }

    /// Returns whether the bounding boxes overlap.
    pub fn overlaps(self, other: Self) -> bool {
        self.bounds().overlaps(other.bounds())
    }
}

impl fmt::Display for Circle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{},{}>", self.center, number(self.radius))
    }
}

impl FromStr for Circle {
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut text = s.trim_start();
        let mut depth = 0usize;
        if let Some(rest) = text.strip_prefix('<') {
            depth += 1;
            text = rest;
        } else if text.starts_with('(') {
            let after = text[1..].trim_start();
            if after.starts_with('(') {
                depth += 1;
                text = after;
            }
        }
        let (center, rest) = take_pair(text, s)?;
        let rest = rest.strip_prefix(',').unwrap_or(rest);
        let (radius, mut rest) = take_number(rest, s)?;
        if radius < 0.0 {
            return Err(invalid(s));
        }
        while depth > 0 {
            if let Some(after) = rest.strip_prefix(')') {
                depth -= 1;
                rest = after.trim_start();
            } else if depth == 1 {
                if let Some(after) = rest.strip_prefix('>') {
                    depth -= 1;
                    rest = after.trim_start();
                } else {
                    return Err(invalid(s));
                }
            } else {
                return Err(invalid(s));
            }
        }
        if !rest.is_empty() {
            return Err(invalid(s));
        }
        Self::new(center, radius)
    }
}

/// Returns the bounding box of a point list.
fn bounds(points: &[Point]) -> Option<Box> {
    let first = *points.first()?;
    let mut high = first;
    let mut low = first;
    for point in points {
        high.x = high.x.max(point.x);
        high.y = high.y.max(point.y);
        low.x = low.x.min(point.x);
        low.y = low.y.min(point.y);
    }
    Some(Box::new(high, low))
}

/// Returns the average of the points.
fn centroid(points: &[Point]) -> Option<Point> {
    if points.is_empty() {
        return None;
    }
    let count = points.len() as f64;
    Some(Point::new(
        points.iter().map(|point| point.x).sum::<f64>() / count,
        points.iter().map(|point| point.y).sum::<f64>() / count,
    ))
}

/// Returns the absolute shoelace area.
fn polygon_area(points: &[Point]) -> f64 {
    if points.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for index in 0..points.len() {
        let current = points[index];
        let next = points[(index + 1) % points.len()];
        sum += current.x * next.y - next.x * current.y;
    }
    (sum / 2.0).abs()
}

/// Tests point-in-polygon with the even-odd rule.
fn polygon_contains(points: &[Point], point: Point) -> bool {
    if points.len() < 3 {
        return false;
    }
    let mut inside = false;
    for index in 0..points.len() {
        let current = points[index];
        let next = points[(index + 1) % points.len()];
        if on_segment(point, current, next) {
            return true;
        }
        if (current.y > point.y) != (next.y > point.y) {
            let x = (next.x - current.x) * (point.y - current.y) / (next.y - current.y) + current.x;
            if point.x < x {
                inside = !inside;
            }
        }
    }
    inside
}

/// Returns whether `point` lies on the segment `start..end`.
fn on_segment(point: Point, start: Point, end: Point) -> bool {
    let cross = (end.x - start.x) * (point.y - start.y) - (end.y - start.y) * (point.x - start.x);
    if cross.abs() > 1e-9 {
        return false;
    }
    point.x >= start.x.min(end.x) - 1e-9
        && point.x <= start.x.max(end.x) + 1e-9
        && point.y >= start.y.min(end.y) - 1e-9
        && point.y <= start.y.max(end.y) + 1e-9
}

/// Dot product of two vectors.
fn dot(left: Point, right: Point) -> f64 {
    left.x * right.x + left.y * right.y
}

/// Two-dimensional cross product.
fn cross(left: Point, right: Point) -> f64 {
    left.x * right.y - left.y * right.x
}

/// Returns whether a float counts as zero, using PostgreSQL's `EPSILON`.
fn fuzzy_zero(value: f64) -> bool {
    (-1.0e-8..=1.0e-8).contains(&value)
}

/// Reads one float from the front of `input` and returns the remaining text.
///
/// A number ends at the next geometric delimiter (`,` `)` `]` `}` `>`), so
/// `take_number` never consumes structure belonging to the caller.
fn take_number<'a>(input: &'a str, original: &str) -> Result<(f64, &'a str), TypeError> {
    let text = input.trim_start();
    let end = text
        .find(|character: char| [',', ')', ']', '}', '>'].contains(&character))
        .unwrap_or(text.len());
    let token = text[..end].trim();
    if token.is_empty() {
        return Err(invalid(original));
    }
    let value: f64 = token.parse().map_err(|_| invalid(original))?;
    if value.is_infinite() && !token.to_ascii_lowercase().contains("inf") {
        return Err(TypeError::OutOfRange(format!(
            "{token:?} is out of range for type double precision"
        )));
    }
    Ok((value, &text[end..]))
}

/// Reads one point, with optional surrounding parentheses, and returns the
/// remaining text.
fn take_pair<'a>(input: &'a str, original: &str) -> Result<(Point, &'a str), TypeError> {
    let mut rest = input.trim_start();
    let has_delimiter = rest.starts_with('(');
    if has_delimiter {
        rest = &rest[1..];
    }
    let (x, after) = take_number(rest, original)?;
    let after = after.strip_prefix(',').ok_or_else(|| invalid(original))?;
    let (y, after) = take_number(after, original)?;
    let mut rest = after;
    if has_delimiter {
        rest = rest.strip_prefix(')').ok_or_else(|| invalid(original))?;
        rest = rest.trim_start();
    }
    Ok((Point::new(x, y), rest))
}

/// Parses `npts` points with PostgreSQL's shared geometric syntax.
///
/// The leading delimiter rules mirror `path_decode` in `geo_ops.c`: `[` opens
/// an open path, a single leading `(` is consumed when it is the only one, and
/// a nested `((` starts a closed path.
fn path_decode(
    input: &str,
    opentype: bool,
    npts: usize,
) -> Result<(Vec<Point>, bool, &str), TypeError> {
    let mut rest = input.trim_start();
    let mut depth = 0usize;
    let mut isopen = false;
    if rest.starts_with('[') {
        if !opentype {
            return Err(invalid(input));
        }
        isopen = true;
        depth += 1;
        rest = &rest[1..];
    } else if rest.starts_with('(') {
        let after = rest[1..].trim_start();
        if after.starts_with('(') || rest.rfind('(') == Some(0) {
            depth += 1;
            rest = after;
        }
    }
    let mut points = Vec::with_capacity(npts);
    for _ in 0..npts {
        let (point, after) = take_pair(rest, input)?;
        rest = after;
        if let Some(after) = rest.strip_prefix(',') {
            rest = after;
        }
        points.push(point);
    }
    while depth > 0 {
        if let Some(after) = rest.strip_prefix(')') {
            depth -= 1;
            rest = after.trim_start();
        } else if depth == 1 && isopen {
            if let Some(after) = rest.strip_prefix(']') {
                depth -= 1;
                rest = after.trim_start();
            } else {
                return Err(invalid(input));
            }
        } else {
            return Err(invalid(input));
        }
    }
    Ok((points, isopen, rest))
}

/// Counts points from the number of commas: an odd count means
/// `(count + 1) / 2` points, an even count is invalid.
fn pair_count(input: &str) -> Option<usize> {
    let commas = input.chars().filter(|character| *character == ',').count();
    if commas % 2 == 1 {
        Some(commas.div_ceil(2))
    } else {
        None
    }
}

/// Formats a float like PostgreSQL's `float8out`.
fn number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value == f64::INFINITY {
        return "Infinity".to_owned();
    }
    if value == f64::NEG_INFINITY {
        return "-Infinity".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    // Rust's LowerExp prints the shortest round-trip mantissa.
    let scientific = format!("{value:e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let Ok(exponent) = exponent.parse::<i32>() else {
        return scientific;
    };
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa
        .trim_start_matches('-')
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if (-4..15).contains(&exponent) {
        let point = exponent + 1;
        if point <= 0 {
            out.push_str("0.");
            out.push_str(&"0".repeat((-point) as usize));
            out.push_str(digits);
        } else if point as usize >= digits.len() {
            out.push_str(digits);
            out.push_str(&"0".repeat(point as usize - digits.len()));
        } else {
            let point = point as usize;
            out.push_str(&digits[..point]);
            out.push('.');
            out.push_str(&digits[point..]);
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exponent < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exponent.abs()));
    }
    out
}

/// Builds an invalid geometric-input error.
///
/// `TypeIo` prefixes this with `invalid input syntax for type <name>:`, so the
/// message is only the offending input in PostgreSQL's double-quoted form.
fn invalid(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?}"))
}

// ---------------------------------------------------------------------------
// Geometric operators and distances used by the built-in function layer.
// ---------------------------------------------------------------------------

/// Fuzzy equality for coordinates, matching PostgreSQL's `FPeq`.
fn fuzzy_eq(left: f64, right: f64) -> bool {
    if left.is_nan() || right.is_nan() {
        return left == right;
    }
    (left - right).abs() <= 1.0e-8
}

/// Fuzzy less-than, matching PostgreSQL's `FPlt`.
fn fuzzy_lt(left: f64, right: f64) -> bool {
    right - left > 1.0e-8
}

/// Fuzzy less-than-or-equal, matching PostgreSQL's `FPle`.
fn fuzzy_le(left: f64, right: f64) -> bool {
    right - left >= -1.0e-8
}

/// Fuzzy greater-than, matching PostgreSQL's `FPgt`.
fn fuzzy_gt(left: f64, right: f64) -> bool {
    left - right > 1.0e-8
}

/// Fuzzy greater-than-or-equal, matching PostgreSQL's `FPge`.
fn fuzzy_ge(left: f64, right: f64) -> bool {
    left - right >= -1.0e-8
}

impl Point {
    /// Adds two points coordinate-wise.
    pub fn point_add(self, other: Self) -> Self {
        Self::new(self.x + other.x, self.y + other.y)
    }

    /// Subtracts two points coordinate-wise.
    pub fn point_sub(self, other: Self) -> Self {
        Self::new(self.x - other.x, self.y - other.y)
    }

    /// Multiplies two points as complex numbers.
    pub fn point_mul(self, other: Self) -> Self {
        Self::new(
            self.x * other.x - self.y * other.y,
            self.x * other.y + self.y * other.x,
        )
    }

    /// Divides two points as complex numbers, or `None` when the divisor is
    /// zero.
    pub fn point_div(self, other: Self) -> Option<Self> {
        let denominator = other.x * other.x + other.y * other.y;
        if denominator == 0.0 {
            return None;
        }
        Some(Self::new(
            (self.x * other.x + self.y * other.y) / denominator,
            (self.y * other.x - self.x * other.y) / denominator,
        ))
    }

    /// Returns whether two points are equal within PostgreSQL's tolerance.
    pub fn fuzzy_eq(self, other: Self) -> bool {
        if self.x.is_nan() || self.y.is_nan() || other.x.is_nan() || other.y.is_nan() {
            return self.x == other.x && self.y == other.y;
        }
        fuzzy_eq(self.x, other.x) && fuzzy_eq(self.y, other.y)
    }

    /// Returns whether `self` is strictly left of `other`.
    pub fn left_of(self, other: Self) -> bool {
        fuzzy_lt(self.x, other.x)
    }

    /// Returns whether `self` is strictly right of `other`.
    pub fn right_of(self, other: Self) -> bool {
        fuzzy_gt(self.x, other.x)
    }

    /// Returns whether `self` is strictly below `other`.
    pub fn below(self, other: Self) -> bool {
        fuzzy_lt(self.y, other.y)
    }

    /// Returns whether `self` is strictly above `other`.
    pub fn above(self, other: Self) -> bool {
        fuzzy_gt(self.y, other.y)
    }

    /// Returns whether the two points share a y coordinate.
    pub fn is_horizontal(self, other: Self) -> bool {
        fuzzy_eq(self.y, other.y)
    }

    /// Returns whether the two points share an x coordinate.
    pub fn is_vertical(self, other: Self) -> bool {
        fuzzy_eq(self.x, other.x)
    }

    /// Returns the slope between two points, infinity when they share x.
    pub fn slope(self, other: Self) -> f64 {
        if fuzzy_eq(self.x, other.x) {
            return f64::INFINITY;
        }
        if fuzzy_eq(self.y, other.y) {
            return 0.0;
        }
        (self.y - other.y) / (self.x - other.x)
    }
}

impl LineSegment {
    /// Returns whether `point` lies on the segment.
    pub fn contains_point(self, point: Point) -> bool {
        on_segment(point, self.start, self.end)
    }

    /// Returns whether two segments intersect.
    pub fn intersects(self, other: Self) -> bool {
        self.intersection(other).is_some()
    }

    /// Returns the distance to another segment, zero when they intersect.
    pub fn distance(self, other: Self) -> f64 {
        if self.intersects(other) {
            return 0.0;
        }
        self.distance_to_point(other.start)
            .min(self.distance_to_point(other.end))
            .min(other.distance_to_point(self.start))
            .min(other.distance_to_point(self.end))
    }

    /// Returns the distance to a line, zero when they intersect.
    pub fn distance_to_line(self, line: Line) -> f64 {
        if line.intersects_segment(self) {
            return 0.0;
        }
        line.distance_to_point(self.start)
            .min(line.distance_to_point(self.end))
    }

    /// Returns the segment slope, infinity when vertical.
    pub fn slope(self) -> f64 {
        self.start.slope(self.end)
    }

    /// Returns whether the segment is horizontal.
    pub fn is_horizontal(self) -> bool {
        fuzzy_eq(self.start.y, self.end.y)
    }

    /// Returns whether the segment is vertical.
    pub fn is_vertical(self) -> bool {
        fuzzy_eq(self.start.x, self.end.x)
    }

    /// Returns whether two segments are parallel.
    pub fn is_parallel(self, other: Self) -> bool {
        fuzzy_zero(cross(
            Point::new(self.end.x - self.start.x, self.end.y - self.start.y),
            Point::new(other.end.x - other.start.x, other.end.y - other.start.y),
        ))
    }

    /// Returns whether two segments are perpendicular.
    pub fn is_perpendicular(self, other: Self) -> bool {
        fuzzy_zero(dot(
            Point::new(self.end.x - self.start.x, self.end.y - self.start.y),
            Point::new(other.end.x - other.start.x, other.end.y - other.start.y),
        ))
    }
}

impl Line {
    /// Returns whether the line intersects a segment.
    pub fn intersects_segment(self, segment: LineSegment) -> bool {
        let start = self.a * segment.start.x + self.b * segment.start.y + self.c;
        let end = self.a * segment.end.x + self.b * segment.end.y + self.c;
        start == 0.0 || end == 0.0 || (start < 0.0) != (end < 0.0)
    }

    /// Returns whether two lines intersect.
    pub fn intersects(self, other: Self) -> bool {
        !fuzzy_zero(self.a * other.b - other.a * self.b)
    }

    /// Returns the distance to a segment, zero when they intersect.
    pub fn distance_to_lseg(self, segment: LineSegment) -> f64 {
        segment.distance_to_line(self)
    }

    /// Returns the distance between two lines, zero when they intersect.
    pub fn distance(self, other: Self) -> f64 {
        if self.intersects(other) {
            return 0.0;
        }
        let ratio = if !fuzzy_zero(self.a) && !fuzzy_zero(other.a) {
            self.a / other.a
        } else if !fuzzy_zero(self.b) && !fuzzy_zero(other.b) {
            self.b / other.b
        } else {
            1.0
        };
        (self.c - ratio * other.c).abs() / self.a.hypot(self.b)
    }
}

impl Box {
    /// Returns the diagonal from the high corner to the low corner.
    pub fn diagonal(self) -> LineSegment {
        LineSegment::new(self.high, self.low)
    }

    /// Returns the distance between the box centers, PostgreSQL's `box <-> box`.
    pub fn center_distance(self, other: Self) -> f64 {
        self.center().distance(other.center())
    }

    /// Returns whether `other` is contained within this box.
    pub fn contains_box(self, other: Self) -> bool {
        fuzzy_ge(self.high.x, other.high.x)
            && fuzzy_le(self.low.x, other.low.x)
            && fuzzy_ge(self.high.y, other.high.y)
            && fuzzy_le(self.low.y, other.low.y)
    }

    /// Returns whether a segment is fully inside the box.
    pub fn contains_lseg(self, segment: LineSegment) -> bool {
        self.contains_point(segment.start) && self.contains_point(segment.end)
    }

    /// Returns whether a segment intersects the box.
    pub fn intersects_lseg(self, segment: LineSegment) -> bool {
        if self.contains_point(segment.start) || self.contains_point(segment.end) {
            return true;
        }
        let corners = [
            Point::new(self.low.x, self.high.y),
            self.high,
            Point::new(self.high.x, self.low.y),
            self.low,
        ];
        (0..4).any(|index| {
            let edge = LineSegment::new(corners[index], corners[(index + 1) % 4]);
            edge.intersects(segment)
        })
    }

    /// Returns whether this box is strictly left of `other`.
    pub fn left_of(self, other: Self) -> bool {
        fuzzy_lt(self.high.x, other.low.x)
    }

    /// Returns whether this box is strictly right of `other`.
    pub fn right_of(self, other: Self) -> bool {
        fuzzy_gt(self.low.x, other.high.x)
    }

    /// Returns whether this box is strictly below `other`.
    pub fn below(self, other: Self) -> bool {
        fuzzy_lt(self.high.y, other.low.y)
    }

    /// Returns whether this box is strictly above `other`.
    pub fn above(self, other: Self) -> bool {
        fuzzy_gt(self.low.y, other.high.y)
    }

    /// Returns whether the right edge of this box is at or left of `other`'s.
    pub fn over_left(self, other: Self) -> bool {
        fuzzy_le(self.high.x, other.high.x)
    }

    /// Returns whether the left edge of this box is at or right of `other`'s.
    pub fn over_right(self, other: Self) -> bool {
        fuzzy_ge(self.low.x, other.low.x)
    }

    /// Returns whether the upper edge of this box is at or below `other`'s.
    pub fn over_below(self, other: Self) -> bool {
        fuzzy_le(self.high.y, other.high.y)
    }

    /// Returns whether the lower edge of this box is at or above `other`'s.
    pub fn over_above(self, other: Self) -> bool {
        fuzzy_ge(self.low.y, other.low.y)
    }

    /// Returns whether two boxes have the same corners within tolerance.
    pub fn is_same(self, other: Self) -> bool {
        self.high.fuzzy_eq(other.high) && self.low.fuzzy_eq(other.low)
    }
}

impl Path {
    /// Returns whether the path is open.
    pub fn is_open(&self) -> bool {
        !self.closed
    }

    /// Returns the segments that make up the path.
    pub fn segments(&self) -> Vec<LineSegment> {
        segments(&self.points, self.closed)
    }

    /// Returns the total length of the path.
    pub fn length(&self) -> f64 {
        self.segments().iter().map(|segment| segment.length()).sum()
    }

    /// Returns the distance from a point to the path.
    pub fn distance_to_point(&self, point: Point) -> f64 {
        if self.points.len() == 1 {
            return self.points[0].distance(point);
        }
        self.segments()
            .iter()
            .map(|segment| segment.distance_to_point(point))
            .fold(f64::INFINITY, f64::min)
    }

    /// Returns the minimum distance between two paths.
    pub fn distance(&self, other: &Self) -> f64 {
        let mut result = f64::INFINITY;
        for left in self.segments() {
            for right in other.segments() {
                result = result.min(left.distance(right));
            }
        }
        result
    }

    /// Returns whether two paths have any segment intersection.
    pub fn intersects(&self, other: &Self) -> bool {
        self.segments()
            .iter()
            .any(|left| other.segments().iter().any(|right| left.intersects(*right)))
    }
}

impl Polygon {
    /// Returns the segments that make up the polygon boundary.
    pub fn segments(&self) -> Vec<LineSegment> {
        segments(&self.0, true)
    }

    /// Returns whether `other` is fully inside this polygon.
    ///
    /// Every vertex of `other` must be inside or on the boundary, and no two
    /// edges may properly cross; edges that only touch do not disqualify
    /// containment, so identical polygons contain each other.
    pub fn contains_polygon(&self, other: &Self) -> bool {
        !other.0.is_empty()
            && other.0.iter().all(|point| self.contains_point(*point))
            && !poly_proper_cross(&self.0, &other.0)
    }

    /// Returns the distance from a point to the polygon, zero when inside.
    pub fn distance_to_point(&self, point: Point) -> f64 {
        if self.contains_point(point) {
            return 0.0;
        }
        self.segments()
            .iter()
            .map(|segment| segment.distance_to_point(point))
            .fold(f64::INFINITY, f64::min)
    }

    /// Returns the minimum distance between two polygons, zero when they
    /// overlap.
    pub fn distance(&self, other: &Self) -> f64 {
        if self.overlaps(other) {
            return 0.0;
        }
        let mut result = f64::INFINITY;
        for left in self.segments() {
            for right in other.segments() {
                result = result.min(left.distance(right));
            }
        }
        result
    }
}

impl Circle {
    /// Returns the diameter.
    pub fn diameter(self) -> f64 {
        self.radius * 2.0
    }

    /// Returns the distance to another circle, zero when they touch or
    /// overlap.
    pub fn distance(self, other: Self) -> f64 {
        (self.center.distance(other.center) - (self.radius + other.radius)).max(0.0)
    }

    /// Returns whether two circles overlap, matching PostgreSQL.
    pub fn overlaps_circle(self, other: Self) -> bool {
        fuzzy_le(
            self.center.distance(other.center),
            self.radius + other.radius,
        )
    }

    /// Returns whether this circle is strictly left of `other`.
    pub fn left_of(self, other: Self) -> bool {
        fuzzy_lt(self.center.x + self.radius, other.center.x - other.radius)
    }

    /// Returns whether this circle is strictly right of `other`.
    pub fn right_of(self, other: Self) -> bool {
        fuzzy_gt(self.center.x - self.radius, other.center.x + other.radius)
    }

    /// Returns whether this circle is strictly below `other`.
    pub fn below(self, other: Self) -> bool {
        fuzzy_lt(self.center.y + self.radius, other.center.y - other.radius)
    }

    /// Returns whether this circle is strictly above `other`.
    pub fn above(self, other: Self) -> bool {
        fuzzy_gt(self.center.y - self.radius, other.center.y + other.radius)
    }

    /// Returns whether the right edge is at or left of `other`'s right edge.
    pub fn over_left(self, other: Self) -> bool {
        fuzzy_le(self.center.x + self.radius, other.center.x + other.radius)
    }

    /// Returns whether the left edge is at or right of `other`'s left edge.
    pub fn over_right(self, other: Self) -> bool {
        fuzzy_ge(self.center.x - self.radius, other.center.x - other.radius)
    }

    /// Returns whether the upper edge is at or below `other`'s upper edge.
    pub fn over_below(self, other: Self) -> bool {
        fuzzy_le(self.center.y + self.radius, other.center.y + other.radius)
    }

    /// Returns whether the lower edge is at or above `other`'s lower edge.
    pub fn over_above(self, other: Self) -> bool {
        fuzzy_ge(self.center.y - self.radius, other.center.y - other.radius)
    }

    /// Returns whether two circles are the same within tolerance.
    pub fn is_same(self, other: Self) -> bool {
        (self.radius.is_nan() && other.radius.is_nan() || fuzzy_eq(self.radius, other.radius))
            && self.center.fuzzy_eq(other.center)
    }
}

/// Returns the segments of a point list, optionally closing the loop.
fn segments(points: &[Point], closed: bool) -> Vec<LineSegment> {
    let mut result = Vec::new();
    for index in 1..points.len() {
        result.push(LineSegment::new(points[index - 1], points[index]));
    }
    if closed && points.len() > 1 {
        result.push(LineSegment::new(points[points.len() - 1], points[0]));
    }
    result
}

/// Returns whether two segments cross at interior points.
fn segments_properly_cross(first: LineSegment, second: LineSegment) -> bool {
    let orient = |a: Point, b: Point, c: Point| {
        cross(
            Point::new(b.x - a.x, b.y - a.y),
            Point::new(c.x - a.x, c.y - a.y),
        )
    };
    let first_side = orient(first.start, first.end, second.start);
    let second_side = orient(first.start, first.end, second.end);
    let third_side = orient(second.start, second.end, first.start);
    let fourth_side = orient(second.start, second.end, first.end);
    first_side * second_side < 0.0 && third_side * fourth_side < 0.0
}

/// Returns whether two polygon boundaries properly cross.
fn poly_proper_cross(left: &[Point], right: &[Point]) -> bool {
    for a in segments(left, true) {
        for b in segments(right, true) {
            if segments_properly_cross(a, b) {
                return true;
            }
        }
    }
    false
}

/// Returns whether two polygon boundaries cross.
fn poly_overlap_edges(left: &[Point], right: &[Point]) -> bool {
    for a in segments(left, true) {
        for b in segments(right, true) {
            if a.intersects(b) {
                return true;
            }
        }
    }
    false
}

impl PartialOrd for Point {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        match self.x.partial_cmp(&other.x) {
            Some(Ordering::Equal) => self.y.partial_cmp(&other.y),
            ordering => ordering,
        }
    }
}
