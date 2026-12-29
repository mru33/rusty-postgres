//! Range and multirange types.
//!
//! [`Range<T>`] is a contiguous interval with inclusive, exclusive, or
//! unbounded endpoints. Empty ranges are detected structurally: `[1,1)`,
//! `(1,1]`, and `(1,1)` are empty, while `[1,1]` is a singleton. Range types
//! are treated as continuous over `T`; discrete canonicalization (for example
//! turning `(1,2)` into `[2,2)` for integers) is not applied.
//!
//! [`Multirange<T>`] is a normalized, sorted, disjoint union of ranges.
//! Adjacent and overlapping ranges are merged.
//!
//! PostgreSQL text syntax is supported: `[1,3)`, `(,5]`, `[1,3]`, and
//! `empty`. Bound values may be double-quoted with backslash escapes.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

use crate::datetime::{Date, Timestamp, TimestampTz};
use crate::error::TypeError;
use crate::numeric::Numeric;
use crate::oid::{
    OID_DATEMULTIRANGE, OID_DATERANGE, OID_INT4MULTIRANGE, OID_INT4RANGE, OID_INT8MULTIRANGE,
    OID_INT8RANGE, OID_NUMMULTIRANGE, OID_NUMRANGE, OID_TSMULTIRANGE, OID_TSRANGE,
    OID_TSTZMULTIRANGE, OID_TSTZRANGE,
};

/// One endpoint of a range.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Bound<T> {
    /// No endpoint: the range extends without limit in this direction.
    Unbounded,
    /// The endpoint is part of the range.
    Included(T),
    /// The endpoint is not part of the range.
    Excluded(T),
}

impl<T> Bound<T> {
    /// Returns `true` for [`Bound::Unbounded`].
    pub const fn is_unbounded(&self) -> bool {
        matches!(self, Self::Unbounded)
    }

    /// Returns the endpoint value, if any.
    pub const fn as_value(&self) -> Option<&T> {
        match self {
            Self::Included(value) | Self::Excluded(value) => Some(value),
            Self::Unbounded => None,
        }
    }

    /// Converts the endpoint value with `f`.
    pub fn map<U, F: FnOnce(T) -> U>(self, f: F) -> Bound<U> {
        match self {
            Self::Unbounded => Bound::Unbounded,
            Self::Included(value) => Bound::Included(f(value)),
            Self::Excluded(value) => Bound::Excluded(f(value)),
        }
    }

    /// Converts a borrowed endpoint value with `f`.
    pub fn map_ref<U, F: FnOnce(&T) -> U>(&self, f: F) -> Bound<U> {
        match self {
            Self::Unbounded => Bound::Unbounded,
            Self::Included(value) => Bound::Included(f(value)),
            Self::Excluded(value) => Bound::Excluded(f(value)),
        }
    }
}

/// A contiguous range of values.
///
/// Equality treats every empty range as equal, since the endpoints of an
/// empty range carry no values.
#[derive(Clone, Debug)]
pub struct Range<T> {
    /// Lower endpoint.
    pub lower: Bound<T>,
    /// Upper endpoint.
    pub upper: Bound<T>,
}

impl<T: PartialEq + Ord> PartialEq for Range<T> {
    fn eq(&self, other: &Self) -> bool {
        if self.is_empty() && other.is_empty() {
            return true;
        }
        self.lower == other.lower && self.upper == other.upper
    }
}

impl<T: Eq + Ord> Eq for Range<T> {}

impl<T: Hash + Ord> Hash for Range<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if self.is_empty() {
            0u8.hash(state);
        } else {
            1u8.hash(state);
            self.lower.hash(state);
            self.upper.hash(state);
        }
    }
}

impl<T> Range<T> {
    /// Creates a range from its endpoints.
    pub const fn new(lower: Bound<T>, upper: Bound<T>) -> Self {
        Self { lower, upper }
    }

    /// Creates the range containing every value.
    pub const fn unbounded() -> Self {
        Self {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
        }
    }

    /// Creates the singleton range `[value,value]`.
    pub fn singleton(value: T) -> Self
    where
        T: Clone,
    {
        Self {
            lower: Bound::Included(value.clone()),
            upper: Bound::Included(value),
        }
    }

    /// Returns the lower endpoint.
    pub const fn lower_bound(&self) -> &Bound<T> {
        &self.lower
    }

    /// Returns the upper endpoint.
    pub const fn upper_bound(&self) -> &Bound<T> {
        &self.upper
    }

    /// Returns both endpoints.
    pub fn into_bounds(self) -> (Bound<T>, Bound<T>) {
        (self.lower, self.upper)
    }
}

impl<T: Ord> Range<T> {
    /// Returns `true` when the range contains no values.
    pub fn is_empty(&self) -> bool {
        match (&self.lower, &self.upper) {
            (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
            (Bound::Included(lower), Bound::Included(upper)) => lower > upper,
            (Bound::Included(lower), Bound::Excluded(upper)) => lower >= upper,
            (Bound::Excluded(lower), Bound::Included(upper)) => lower >= upper,
            (Bound::Excluded(lower), Bound::Excluded(upper)) => lower >= upper,
        }
    }

    /// Returns `true` when `value` lies in the range.
    pub fn contains(&self, value: &T) -> bool {
        if self.is_empty() {
            return false;
        }
        let above_lower = match &self.lower {
            Bound::Unbounded => true,
            Bound::Included(lower) => value >= lower,
            Bound::Excluded(lower) => value > lower,
        };
        let below_upper = match &self.upper {
            Bound::Unbounded => true,
            Bound::Included(upper) => value <= upper,
            Bound::Excluded(upper) => value < upper,
        };
        above_lower && below_upper
    }

    /// Returns `true` when every value of `other` is in this range.
    pub fn contains_range(&self, other: &Self) -> bool {
        if other.is_empty() {
            return true;
        }
        if self.is_empty() {
            return false;
        }
        covers_lower(&self.lower, &other.lower) && covers_upper(&self.upper, &other.upper)
    }

    /// Returns `true` when both ranges are non-empty and share a value.
    pub fn overlaps(&self, other: &Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && lower_before_upper(&self.lower, &other.upper)
            && lower_before_upper(&other.lower, &self.upper)
    }

    /// Returns `true` when every value of this range is less than every value
    /// of `other`.
    pub fn strictly_left_of(&self, other: &Self) -> bool {
        if self.is_empty() {
            return true;
        }
        if other.is_empty() {
            return false;
        }
        upper_before_lower(&self.upper, &other.lower)
    }

    /// Returns `true` when every value of this range is greater than every
    /// value of `other`.
    pub fn strictly_right_of(&self, other: &Self) -> bool {
        other.strictly_left_of(self)
    }

    /// Returns `true` when the ranges touch without overlapping or leaving a
    /// gap.
    pub fn adjacent_to(&self, other: &Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        bounds_touch(&self.upper, &other.lower) || bounds_touch(&other.upper, &self.lower)
    }

    /// Parses PostgreSQL range text using `parse_value` for bound values.
    ///
    /// `empty_value` provides a value used to represent the `empty` literal;
    /// any structurally empty range is equivalent for operations and display.
    ///
    /// # Errors
    ///
    /// Returns [`TypeError::InvalidInput`] for malformed range text or a bound
    /// value rejected by `parse_value`.
    pub fn parse_with<F>(input: &str, parse_value: F, empty_value: T) -> Result<Self, TypeError>
    where
        F: Fn(&str) -> Result<T, TypeError>,
        T: Clone,
    {
        let text = input.trim();
        if text.eq_ignore_ascii_case("empty") {
            return Ok(Self {
                lower: Bound::Included(empty_value.clone()),
                upper: Bound::Excluded(empty_value),
            });
        }
        if text.len() < 2 {
            return Err(invalid_range(input));
        }
        let lower_inclusive = match text.as_bytes()[0] {
            b'[' => true,
            b'(' => false,
            _ => return Err(invalid_range(input)),
        };
        let upper_inclusive = match text.as_bytes()[text.len() - 1] {
            b']' => true,
            b')' => false,
            _ => return Err(invalid_range(input)),
        };
        let inner = &text[1..text.len() - 1];
        let (lower_text, upper_text) = split_bounds(inner)?;
        let lower = parse_bound(lower_text, lower_inclusive, &parse_value)?;
        let upper = parse_bound(upper_text, upper_inclusive, &parse_value)?;
        Ok(Self { lower, upper })
    }
}

impl<T: Ord + Clone> Range<T> {
    /// Returns a canonical form.
    ///
    /// Empty ranges are rewritten to `[x,x)` using their lower endpoint (or
    /// the fully unbounded range when no endpoint exists). Non-empty ranges
    /// are unchanged.
    pub fn canonical(self) -> Self {
        if !self.is_empty() {
            return self;
        }
        match self.lower {
            Bound::Included(value) | Bound::Excluded(value) => Self {
                lower: Bound::Included(value.clone()),
                upper: Bound::Excluded(value),
            },
            Bound::Unbounded => Self::unbounded(),
        }
    }

    /// Returns the smallest range covering both inputs, if they overlap or
    /// are adjacent.
    pub fn union(&self, other: &Self) -> Option<Self> {
        if self.is_empty() {
            return Some(other.clone());
        }
        if other.is_empty() {
            return Some(self.clone());
        }
        if !self.overlaps(other) && !self.adjacent_to(other) {
            return None;
        }
        Some(Self {
            lower: min_lower(&self.lower, &other.lower),
            upper: max_upper(&self.upper, &other.upper),
        })
    }

    /// Returns the common part of both ranges, if any.
    pub fn intersection(&self, other: &Self) -> Option<Self> {
        if self.is_empty() || other.is_empty() {
            return None;
        }
        let result = Self {
            lower: max_lower(&self.lower, &other.lower),
            upper: min_upper(&self.upper, &other.upper),
        };
        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }

    /// Returns the parts of this range not in `other`, as `(before, after)`.
    ///
    /// Each part is `None` when absent.
    pub fn difference(&self, other: &Self) -> (Option<Self>, Option<Self>) {
        if self.is_empty() {
            return (None, None);
        }
        if other.is_empty() || !self.overlaps(other) {
            return (Some(self.clone()), None);
        }
        let before = match &other.lower {
            Bound::Unbounded => None,
            Bound::Included(value) => Some(Self {
                lower: self.lower.clone(),
                upper: Bound::Excluded(value.clone()),
            }),
            Bound::Excluded(value) => Some(Self {
                lower: self.lower.clone(),
                upper: Bound::Included(value.clone()),
            }),
        }
        .and_then(|candidate| self.intersection(&candidate));
        let after = match &other.upper {
            Bound::Unbounded => None,
            Bound::Included(value) => Some(Self {
                lower: Bound::Excluded(value.clone()),
                upper: self.upper.clone(),
            }),
            Bound::Excluded(value) => Some(Self {
                lower: Bound::Included(value.clone()),
                upper: self.upper.clone(),
            }),
        }
        .and_then(|candidate| self.intersection(&candidate));
        (before, after)
    }
}

impl<T> FromStr for Range<T>
where
    T: Ord + Clone + FromStr + Default,
    T::Err: fmt::Display,
{
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let range = Self::parse_with(
            s,
            |text| {
                text.parse::<T>()
                    .map_err(|error| TypeError::InvalidInput(format!("{text:?}: {error}")))
            },
            T::default(),
        )?;
        Ok(range.canonical())
    }
}

impl<T: fmt::Display + Ord> fmt::Display for Range<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("empty");
        }
        match &self.lower {
            Bound::Included(value) => {
                f.write_str("[")?;
                write_bound_value(f, value)?;
            }
            Bound::Excluded(value) => {
                f.write_str("(")?;
                write_bound_value(f, value)?;
            }
            Bound::Unbounded => f.write_str("(")?,
        }
        f.write_str(",")?;
        match &self.upper {
            Bound::Included(value) => {
                write_bound_value(f, value)?;
                f.write_str("]")?;
            }
            Bound::Excluded(value) => {
                write_bound_value(f, value)?;
                f.write_str(")")?;
            }
            Bound::Unbounded => f.write_str(")")?,
        }
        Ok(())
    }
}

/// A multirange: a normalized sorted union of disjoint ranges.
#[derive(Clone, Debug, Default)]
pub struct Multirange<T> {
    ranges: Vec<Range<T>>,
}

impl<T: Ord + Clone> PartialEq for Multirange<T> {
    fn eq(&self, other: &Self) -> bool {
        self.ranges == other.ranges
    }
}

impl<T: Eq + Ord + Clone> Eq for Multirange<T> {}

impl<T: Ord + Clone> Multirange<T> {
    /// Creates an empty multirange.
    pub fn new() -> Self {
        Self { ranges: Vec::new() }
    }

    /// Creates a multirange from arbitrary ranges, normalizing them.
    pub fn from_ranges(ranges: impl IntoIterator<Item = Range<T>>) -> Self {
        let mut multirange = Self::new();
        for range in ranges {
            multirange.add(range);
        }
        multirange
    }

    /// Adds a range, merging it with overlapping or adjacent ranges.
    pub fn add(&mut self, range: Range<T>) {
        if range.is_empty() {
            return;
        }
        self.ranges.push(range.canonical());
        self.normalize();
    }

    /// Returns `true` when there are no ranges.
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Returns the number of disjoint ranges.
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    /// Returns the normalized ranges.
    pub fn ranges(&self) -> &[Range<T>] {
        &self.ranges
    }

    /// Iterates over the normalized ranges.
    pub fn iter(&self) -> std::slice::Iter<'_, Range<T>> {
        self.ranges.iter()
    }

    /// Returns `true` when `value` is in any range.
    pub fn contains(&self, value: &T) -> bool {
        self.ranges.iter().any(|range| range.contains(value))
    }

    /// Returns `true` when every value of `range` is covered.
    pub fn contains_range(&self, range: &Range<T>) -> bool {
        if range.is_empty() {
            return true;
        }
        self.ranges
            .iter()
            .any(|candidate| candidate.contains_range(range))
    }

    /// Returns `true` when any pair of ranges overlaps.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.ranges
            .iter()
            .any(|left| other.ranges.iter().any(|right| left.overlaps(right)))
    }

    /// Returns the union of both multiranges.
    pub fn union(&self, other: &Self) -> Self {
        Self::from_ranges(self.ranges.iter().chain(&other.ranges).cloned())
    }

    /// Returns the intersection of both multiranges.
    pub fn intersection(&self, other: &Self) -> Self {
        let mut result = Self::new();
        for left in &self.ranges {
            for right in &other.ranges {
                if let Some(range) = left.intersection(right) {
                    result.add(range);
                }
            }
        }
        result
    }

    /// Returns the difference of both multiranges.
    pub fn difference(&self, other: &Self) -> Self {
        let mut result = self.clone();
        for range in &other.ranges {
            let mut remaining = Vec::new();
            for existing in &result.ranges {
                let (before, after) = existing.difference(range);
                if let Some(before) = before {
                    remaining.push(before);
                }
                if let Some(after) = after {
                    remaining.push(after);
                }
            }
            result.ranges = remaining;
            result.normalize();
        }
        result
    }

    /// Sorts and merges the stored ranges.
    fn normalize(&mut self) {
        self.ranges.retain(|range| !range.is_empty());
        self.ranges.sort_by(|left, right| {
            cmp_lower(&left.lower, &right.lower).then_with(|| cmp_upper(&left.upper, &right.upper))
        });
        let mut merged: Vec<Range<T>> = Vec::with_capacity(self.ranges.len());
        for range in self.ranges.drain(..) {
            match merged.last_mut() {
                Some(last) if last.overlaps(&range) || last.adjacent_to(&range) => {
                    if let Some(union) = last.union(&range) {
                        *last = union;
                    }
                }
                _ => merged.push(range),
            }
        }
        self.ranges = merged;
    }
}

impl<T> FromStr for Multirange<T>
where
    T: Ord + Clone + FromStr + Default,
    T::Err: fmt::Display,
{
    type Err = TypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim();
        if text.len() < 2 || !text.starts_with('{') || !text.ends_with('}') {
            return Err(TypeError::InvalidInput(format!(
                "{s:?} is not a valid multirange"
            )));
        }
        let inner = &text[1..text.len() - 1];
        let mut multirange = Self::new();
        if inner.trim().is_empty() {
            return Ok(multirange);
        }
        for part in split_top_level(inner)? {
            multirange.add(part.trim().parse::<Range<T>>()?);
        }
        Ok(multirange)
    }
}

impl<T: fmt::Display + Ord + Clone> fmt::Display for Multirange<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("{")?;
        for (index, range) in self.ranges.iter().enumerate() {
            if index != 0 {
                f.write_str(",")?;
            }
            write!(f, "{range}")?;
        }
        f.write_str("}")
    }
}

/// A range value for [`crate::Datum`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeDatum {
    /// `int4range`.
    Int4(Int4Range),
    /// `int8range`.
    Int8(Int8Range),
    /// `numrange`.
    Numeric(NumericRange),
    /// `daterange`.
    Date(DateRange),
    /// `tsrange`.
    Timestamp(TimestampRange),
    /// `tstzrange`.
    TimestampTz(TimestampTzRange),
}

impl RangeDatum {
    /// Returns the PostgreSQL type OID.
    pub const fn type_oid(&self) -> u32 {
        match self {
            Self::Int4(_) => OID_INT4RANGE,
            Self::Int8(_) => OID_INT8RANGE,
            Self::Numeric(_) => OID_NUMRANGE,
            Self::Date(_) => OID_DATERANGE,
            Self::Timestamp(_) => OID_TSRANGE,
            Self::TimestampTz(_) => OID_TSTZRANGE,
        }
    }

    /// Returns the PostgreSQL type name.
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Int4(_) => "int4range",
            Self::Int8(_) => "int8range",
            Self::Numeric(_) => "numrange",
            Self::Date(_) => "daterange",
            Self::Timestamp(_) => "tsrange",
            Self::TimestampTz(_) => "tstzrange",
        }
    }
}

impl fmt::Display for RangeDatum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int4(value) => write!(f, "{value}"),
            Self::Int8(value) => write!(f, "{value}"),
            Self::Numeric(value) => write!(f, "{value}"),
            Self::Date(value) => write!(f, "{value}"),
            Self::Timestamp(value) => write!(f, "{value}"),
            Self::TimestampTz(value) => write!(f, "{value}"),
        }
    }
}

/// A multirange value for [`crate::Datum`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MultirangeDatum {
    /// `int4multirange`.
    Int4(Multirange<i32>),
    /// `int8multirange`.
    Int8(Multirange<i64>),
    /// `nummultirange`.
    Numeric(Multirange<Numeric>),
    /// `datemultirange`.
    Date(Multirange<Date>),
    /// `tsmultirange`.
    Timestamp(Multirange<Timestamp>),
    /// `tstzmultirange`.
    TimestampTz(Multirange<TimestampTz>),
}

impl MultirangeDatum {
    /// Returns the PostgreSQL type OID.
    pub const fn type_oid(&self) -> u32 {
        match self {
            Self::Int4(_) => OID_INT4MULTIRANGE,
            Self::Int8(_) => OID_INT8MULTIRANGE,
            Self::Numeric(_) => OID_NUMMULTIRANGE,
            Self::Date(_) => OID_DATEMULTIRANGE,
            Self::Timestamp(_) => OID_TSMULTIRANGE,
            Self::TimestampTz(_) => OID_TSTZMULTIRANGE,
        }
    }

    /// Returns the PostgreSQL type name.
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Int4(_) => "int4multirange",
            Self::Int8(_) => "int8multirange",
            Self::Numeric(_) => "nummultirange",
            Self::Date(_) => "datemultirange",
            Self::Timestamp(_) => "tsmultirange",
            Self::TimestampTz(_) => "tstzmultirange",
        }
    }
}

impl fmt::Display for MultirangeDatum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int4(value) => write!(f, "{value}"),
            Self::Int8(value) => write!(f, "{value}"),
            Self::Numeric(value) => write!(f, "{value}"),
            Self::Date(value) => write!(f, "{value}"),
            Self::Timestamp(value) => write!(f, "{value}"),
            Self::TimestampTz(value) => write!(f, "{value}"),
        }
    }
}

/// `int4range`.
pub type Int4Range = Range<i32>;
/// `int8range`.
pub type Int8Range = Range<i64>;
/// `numrange`.
pub type NumericRange = Range<Numeric>;
/// `daterange`.
pub type DateRange = Range<Date>;
/// `tsrange`.
pub type TimestampRange = Range<Timestamp>;
/// `tstzrange`.
pub type TimestampTzRange = Range<TimestampTz>;
/// `int4multirange`.
pub type Int4Multirange = Multirange<i32>;
/// `int8multirange`.
pub type Int8Multirange = Multirange<i64>;
/// `nummultirange`.
pub type NumericMultirange = Multirange<Numeric>;
/// `datemultirange`.
pub type DateMultirange = Multirange<Date>;
/// `tsmultirange`.
pub type TimestampMultirange = Multirange<Timestamp>;
/// `tstzmultirange`.
pub type TimestampTzMultirange = Multirange<TimestampTz>;

/// Compares lower bounds.
fn cmp_lower<T: Ord>(left: &Bound<T>, right: &Bound<T>) -> Ordering {
    match (left, right) {
        (Bound::Unbounded, Bound::Unbounded) => Ordering::Equal,
        (Bound::Unbounded, _) => Ordering::Less,
        (_, Bound::Unbounded) => Ordering::Greater,
        (Bound::Included(left), Bound::Included(right)) => left.cmp(right),
        (Bound::Included(left), Bound::Excluded(right)) => left.cmp(right).then(Ordering::Less),
        (Bound::Excluded(left), Bound::Included(right)) => left.cmp(right).then(Ordering::Greater),
        (Bound::Excluded(left), Bound::Excluded(right)) => left.cmp(right),
    }
}

/// Compares upper bounds.
fn cmp_upper<T: Ord>(left: &Bound<T>, right: &Bound<T>) -> Ordering {
    match (left, right) {
        (Bound::Unbounded, Bound::Unbounded) => Ordering::Equal,
        (Bound::Unbounded, _) => Ordering::Greater,
        (_, Bound::Unbounded) => Ordering::Less,
        (Bound::Included(left), Bound::Included(right)) => left.cmp(right),
        (Bound::Included(left), Bound::Excluded(right)) => left.cmp(right).then(Ordering::Greater),
        (Bound::Excluded(left), Bound::Included(right)) => left.cmp(right).then(Ordering::Less),
        (Bound::Excluded(left), Bound::Excluded(right)) => left.cmp(right),
    }
}

/// Returns the earlier of two lower bounds.
fn min_lower<T: Ord + Clone>(left: &Bound<T>, right: &Bound<T>) -> Bound<T> {
    if cmp_lower(left, right) == Ordering::Greater {
        right.clone()
    } else {
        left.clone()
    }
}

/// Returns the later of two lower bounds.
fn max_lower<T: Ord + Clone>(left: &Bound<T>, right: &Bound<T>) -> Bound<T> {
    if cmp_lower(left, right) == Ordering::Less {
        right.clone()
    } else {
        left.clone()
    }
}

/// Returns the earlier of two upper bounds.
fn min_upper<T: Ord + Clone>(left: &Bound<T>, right: &Bound<T>) -> Bound<T> {
    if cmp_upper(left, right) == Ordering::Greater {
        right.clone()
    } else {
        left.clone()
    }
}

/// Returns the later of two upper bounds.
fn max_upper<T: Ord + Clone>(left: &Bound<T>, right: &Bound<T>) -> Bound<T> {
    if cmp_upper(left, right) == Ordering::Less {
        right.clone()
    } else {
        left.clone()
    }
}

/// Returns whether `outer` starts at or before `inner`.
fn covers_lower<T: Ord>(outer: &Bound<T>, inner: &Bound<T>) -> bool {
    match (outer, inner) {
        (Bound::Unbounded, _) => true,
        (_, Bound::Unbounded) => false,
        (Bound::Included(outer), Bound::Included(inner) | Bound::Excluded(inner)) => outer <= inner,
        (Bound::Excluded(outer), Bound::Included(inner)) => outer < inner,
        (Bound::Excluded(outer), Bound::Excluded(inner)) => outer <= inner,
    }
}

/// Returns whether `outer` ends at or after `inner`.
fn covers_upper<T: Ord>(outer: &Bound<T>, inner: &Bound<T>) -> bool {
    match (outer, inner) {
        (Bound::Unbounded, _) => true,
        (_, Bound::Unbounded) => false,
        (Bound::Included(outer), Bound::Included(inner) | Bound::Excluded(inner)) => outer >= inner,
        (Bound::Excluded(outer), Bound::Included(inner)) => outer > inner,
        (Bound::Excluded(outer), Bound::Excluded(inner)) => outer >= inner,
    }
}

/// Returns whether a lower bound starts before an upper bound, with the
/// endpoints allowed to meet when at least one side includes the value.
fn lower_before_upper<T: Ord>(lower: &Bound<T>, upper: &Bound<T>) -> bool {
    match (lower, upper) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => true,
        (Bound::Included(lower), Bound::Included(upper)) => lower <= upper,
        (Bound::Included(lower), Bound::Excluded(upper)) => lower < upper,
        (Bound::Excluded(lower), Bound::Included(upper)) => lower < upper,
        (Bound::Excluded(lower), Bound::Excluded(upper)) => lower < upper,
    }
}

/// Returns whether an upper bound ends before a lower bound.
fn upper_before_lower<T: Ord>(upper: &Bound<T>, lower: &Bound<T>) -> bool {
    match (upper, lower) {
        (Bound::Unbounded, _) | (_, Bound::Unbounded) => false,
        (Bound::Included(upper), Bound::Included(lower)) => upper < lower,
        (Bound::Included(upper), Bound::Excluded(lower)) => upper <= lower,
        (Bound::Excluded(upper), Bound::Included(lower)) => upper <= lower,
        (Bound::Excluded(upper), Bound::Excluded(lower)) => upper <= lower,
    }
}

/// Returns whether an upper and lower bound touch with exactly one endpoint
/// included, making the ranges adjacent.
fn bounds_touch<T: PartialEq>(upper: &Bound<T>, lower: &Bound<T>) -> bool {
    match (upper, lower) {
        (Bound::Included(left), Bound::Excluded(right))
        | (Bound::Excluded(left), Bound::Included(right)) => left == right,
        _ => false,
    }
}

/// Writes a bound value, quoting it when PostgreSQL would.
fn write_bound_value<T: fmt::Display>(f: &mut fmt::Formatter<'_>, value: &T) -> fmt::Result {
    let text = value.to_string();
    if needs_range_quotes(&text) {
        f.write_str("\"")?;
        for character in text.chars() {
            if character == '"' || character == '\\' {
                f.write_str("\\")?;
            }
            write!(f, "{character}")?;
        }
        f.write_str("\"")
    } else {
        f.write_str(&text)
    }
}

/// Returns whether a range bound value needs quoting.
fn needs_range_quotes(text: &str) -> bool {
    text.is_empty()
        || text.eq_ignore_ascii_case("empty")
        || text.chars().any(|character| {
            matches!(
                character,
                ',' | '(' | ')' | '[' | ']' | '"' | '\\' | ' ' | '\t' | '\n' | '\r'
            )
        })
}

/// Splits range bounds at the top-level comma.
fn split_bounds(inner: &str) -> Result<(&str, &str), TypeError> {
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => return Ok((&inner[..index], &inner[index + 1..])),
            _ => {}
        }
    }
    Err(TypeError::InvalidInput(
        "range is missing a bound separator".to_owned(),
    ))
}

/// Splits a comma-separated list at top level, respecting quotes.
fn split_top_level(inner: &str) -> Result<Vec<&str>, TypeError> {
    let mut parts = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut depth: i32 = 0;
    let mut start = 0;
    for (index, character) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            '[' | '(' if !quoted => depth += 1,
            ']' | ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                parts.push(&inner[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if quoted {
        return Err(TypeError::InvalidInput(
            "unterminated quoted value".to_owned(),
        ));
    }
    parts.push(&inner[start..]);
    Ok(parts)
}

/// Parses one endpoint, or returns [`Bound::Unbounded`] for empty text.
fn parse_bound<T, F>(text: &str, inclusive: bool, parse_value: &F) -> Result<Bound<T>, TypeError>
where
    F: Fn(&str) -> Result<T, TypeError>,
{
    let text = text.trim();
    if text.is_empty() {
        return Ok(Bound::Unbounded);
    }
    let value = parse_value(&decode_bound(text)?)?;
    Ok(if inclusive {
        Bound::Included(value)
    } else {
        Bound::Excluded(value)
    })
}

/// Removes optional quotes and backslash escapes from a bound value.
fn decode_bound(text: &str) -> Result<String, TypeError> {
    let text = text.trim();
    let (quoted, content) = if text.starts_with('"') {
        if text.len() < 2 || !text.ends_with('"') {
            return Err(TypeError::InvalidInput(
                "unterminated quoted range bound".to_owned(),
            ));
        }
        (true, &text[1..text.len() - 1])
    } else {
        (false, text)
    };
    let mut output = String::new();
    let mut characters = content.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => match characters.next() {
                Some(escaped) => output.push(escaped),
                None => {
                    return Err(TypeError::InvalidInput(
                        "trailing backslash in range bound".to_owned(),
                    ));
                }
            },
            '"' if quoted => {
                return Err(TypeError::InvalidInput(
                    "unescaped quote in range bound".to_owned(),
                ));
            }
            character => output.push(character),
        }
    }
    Ok(output)
}

/// Builds an invalid range error.
fn invalid_range(input: &str) -> TypeError {
    TypeError::InvalidInput(format!("{input:?} is not a valid range"))
}
