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
        let (point, rest) = take_point(s)?;
        if rest.trim().is_empty() {
            Ok(point)
        } else {
            Err(invalid("point", s))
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
        let text = s.trim();
        let inner = text
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
            .ok_or_else(|| invalid("line", s))?;
        let values = parse_number_list(inner, 3).map_err(|_| invalid("line", s))?;
        Ok(Self::new(values[0], values[1], values[2]))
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
        let text = s.trim();
        let inner = text
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .ok_or_else(|| invalid("lseg", s))?;
        let (start, rest) = take_point(inner)?;
        let rest = rest
            .trim_start()
            .strip_prefix(',')
            .ok_or_else(|| invalid("lseg", s))?;
        let (end, rest) = take_point(rest)?;
        if rest.trim().is_empty() {
            Ok(Self::new(start, end))
        } else {
            Err(invalid("lseg", s))
        }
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
        self.low.x <= other.high.x
            && other.low.x <= self.high.x
            && self.low.y <= other.high.y
            && other.low.y <= self.high.y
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
        let (first, rest) = take_point(s)?;
        let rest = rest
            .trim_start()
            .strip_prefix(',')
            .ok_or_else(|| invalid("box", s))?;
        let (second, rest) = take_point(rest)?;
        if rest.trim().is_empty() {
            Ok(Self::new(first, second))
        } else {
            Err(invalid("box", s))
        }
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

    /// Returns whether a closed path contains `point`.
    pub fn contains_point(&self, point: Point) -> bool {
        self.closed && polygon_contains(&self.points, point)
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
        let text = s.trim();
        let (closed, inner) = if let Some(inner) = text
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            (false, inner)
        } else if let Some(inner) = text
            .strip_prefix('(')
            .and_then(|rest| rest.strip_suffix(')'))
        {
            (true, inner)
        } else {
            return Err(invalid("path", s));
        };
        Ok(Self::new(parse_point_list(inner)?, closed))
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

    /// Returns whether the bounding boxes overlap.
    pub fn overlaps(&self, other: &Self) -> bool {
        match (self.bounds(), other.bounds()) {
            (Some(left), Some(right)) => left.overlaps(right),
            _ => false,
        }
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
        let text = s.trim();
        let inner = text
            .strip_prefix('(')
            .and_then(|rest| rest.strip_suffix(')'))
            .ok_or_else(|| invalid("polygon", s))?;
        Ok(Self(parse_point_list(inner)?))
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
    /// Returns [`TypeError::OutOfRange`] for a negative or non-finite radius.
    pub fn new(center: Point, radius: f64) -> Result<Self, TypeError> {
        if !radius.is_finite() || radius < 0.0 {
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
        let text = s.trim();
        let inner = text
            .strip_prefix('<')
            .and_then(|rest| rest.strip_suffix('>'))
            .ok_or_else(|| invalid("circle", s))?;
        let (center, rest) = take_point(inner)?;
        let rest = rest
            .trim_start()
            .strip_prefix(',')
            .ok_or_else(|| invalid("circle", s))?;
        let radius: f64 = rest.trim().parse().map_err(|_| invalid("circle", s))?;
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

/// Parses one parenthesized point and returns the remaining text.
fn take_point(input: &str) -> Result<(Point, &str), TypeError> {
    let text = input.trim_start();
    let rest = text
        .strip_prefix('(')
        .ok_or_else(|| invalid("point", input))?;
    let close = rest.find(')').ok_or_else(|| invalid("point", input))?;
    let values = parse_number_list(&rest[..close], 2).map_err(|_| invalid("point", input))?;
    Ok((Point::new(values[0], values[1]), &rest[close + 1..]))
}

/// Parses a comma-separated list of exactly `count` numbers.
fn parse_number_list(input: &str, count: usize) -> Result<Vec<f64>, TypeError> {
    let values: Vec<f64> = input
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<f64>()
                .map_err(|_| invalid("number", part))
        })
        .collect::<Result<_, _>>()?;
    if values.len() != count {
        return Err(TypeError::InvalidInput(format!(
            "expected {count} numbers, got {}",
            values.len()
        )));
    }
    Ok(values)
}

/// Parses a comma-separated list of points.
fn parse_point_list(input: &str) -> Result<Vec<Point>, TypeError> {
    let mut rest = input.trim();
    let mut points = Vec::new();
    if rest.is_empty() {
        return Ok(points);
    }
    loop {
        let (point, after) = take_point(rest)?;
        points.push(point);
        rest = after.trim_start();
        if rest.is_empty() {
            break;
        }
        rest = rest
            .strip_prefix(',')
            .ok_or_else(|| invalid("point list", input))?
            .trim_start();
    }
    Ok(points)
}

/// Formats a float with the shortest round-trip representation.
fn number(value: f64) -> String {
    if value == 0.0 {
        "0".to_owned()
    } else if value.is_nan() {
        "NaN".to_owned()
    } else if value == f64::INFINITY {
        "Infinity".to_owned()
    } else if value == f64::NEG_INFINITY {
        "-Infinity".to_owned()
    } else {
        value.to_string()
    }
}

/// Builds an invalid geometric-input error.
fn invalid(kind: &str, input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid {kind}"))
}

impl PartialOrd for Point {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        match self.x.partial_cmp(&other.x) {
            Some(Ordering::Equal) => self.y.partial_cmp(&other.y),
            ordering => ordering,
        }
    }
}
