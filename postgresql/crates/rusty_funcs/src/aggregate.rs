//! Aggregate functions and their state machine.

use std::cmp::Ordering;

use rusty_types::TypeError;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_FLOAT4, OID_FLOAT8, OID_FLOAT8_ARRAY, OID_INT2, OID_INT4, OID_INT8, OID_JSON,
    OID_JSONB, OID_NUMERIC, OID_TEXT, OID_XML,
};

use crate::compare::compare_values;
use crate::error::FuncError;
use crate::function::{FunctionKind, Implementation, Volatility};
use crate::numeric_ops;
use crate::registry::{OID_ANY, Registry};

/// The aggregate functions known to the registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AggregateKind {
    /// `count(*)`: counts rows, including rows that are all `NULL`.
    CountStar,
    /// `count(expr)`: counts non-`NULL` values.
    Count,
    /// `sum(expr)`: `bigint` for `int2`/`int4`, otherwise the widest type of
    /// the family (`numeric` for `int8`/`numeric`).
    Sum,
    /// `avg(expr)`: `numeric` for integer and `numeric` input, `double
    /// precision` for floating point.
    Avg,
    /// `min(expr)`: the smallest non-`NULL` value.
    Min,
    /// `max(expr)`: the largest non-`NULL` value.
    Max,
    /// `bool_and(expr)`: true when every non-`NULL` value is true.
    BoolAnd,
    /// `bool_or(expr)`: true when any non-`NULL` value is true.
    BoolOr,
    /// `string_agg(value, delimiter)`: concatenates non-`NULL` values.
    StringAgg,
    /// `jsonb_agg(expr)`: builds a JSONB array, keeping SQL `NULL` as JSON
    /// `null`.
    JsonbAgg,
    /// `jsonb_agg_strict(expr)`: builds a JSONB array, skipping SQL `NULL`.
    JsonbAggStrict,
    /// `array_agg(expr)`: collects values, including `NULL` elements.
    ArrayAgg,
    /// `range_agg(range_or_multirange)`: merges ranges into a multirange.
    RangeAgg,
    /// `range_intersect_agg(range_or_multirange)`: intersects ranges.
    RangeIntersectAgg,
    /// `stddev(expr)`: sample standard deviation.
    Stddev,
    /// `stddev_pop(expr)`: population standard deviation.
    StddevPop,
    /// `variance(expr)`: sample variance.
    Variance,
    /// `var_pop(expr)`: population variance.
    VarPop,
    /// `corr(y, x)`: correlation coefficient.
    Corr,
    /// `covar_pop(y, x)`: population covariance.
    CovarPop,
    /// `covar_samp(y, x)`: sample covariance.
    CovarSamp,
    /// `regr_count(y, x)`: number of non-null input pairs.
    RegrCount,
    /// `regr_avgx(y, x)`: average of the independent variable.
    RegrAvgx,
    /// `regr_avgy(y, x)`: average of the dependent variable.
    RegrAvgy,
    /// `regr_sxx(y, x)`: sum of squares of the independent variable.
    RegrSxx,
    /// `regr_syy(y, x)`: sum of squares of the dependent variable.
    RegrSyy,
    /// `regr_sxy(y, x)`: sum of products of the variables.
    RegrSxy,
    /// `regr_slope(y, x)`: slope of the least-squares fit.
    RegrSlope,
    /// `regr_intercept(y, x)`: y-intercept of the least-squares fit.
    RegrIntercept,
    /// `regr_r2(y, x)`: coefficient of determination.
    RegrR2,
    /// `percentile_cont(fraction)`: interpolated percentile.
    PercentileCont,
    /// `percentile_disc(fraction)`: first value at or above the fraction.
    PercentileDisc,
    /// `mode()`: the most frequent value.
    Mode,
    /// `bit_and(expr)`: bitwise AND of integer values.
    BitAnd,
    /// `bit_or(expr)`: bitwise OR of integer values.
    BitOr,
    /// `bit_xor(expr)`: bitwise XOR of integer values.
    BitXor,
    /// `json_agg(expr)`: collects values into a JSON array.
    JsonAgg,
    /// `json_agg_strict(expr)`: collects non-`NULL` values into a JSON array.
    JsonAggStrict,
    /// `xmlagg(expr)`: concatenates XML values.
    XmlAgg,
    /// `json_objectagg(key, value)`: a JSON object aggregate.
    JsonObjectAgg,
    /// `json_object_agg_strict(key, value)`: builds a JSON object, skipping
    /// pairs whose value is `NULL`.
    JsonObjectAggStrict,
    /// `jsonb_object_agg_strict(key, value)`: builds a JSONB object, skipping
    /// pairs whose value is `NULL`.
    JsonbObjectAggStrict,
    /// `json_object_agg_unique(key, value)`: builds a JSON object, rejecting
    /// duplicate keys.
    JsonObjectAggUnique,
    /// `jsonb_object_agg_unique(key, value)`: builds a JSONB object, rejecting
    /// duplicate keys.
    JsonbObjectAggUnique,
    /// `json_object_agg_unique_strict(key, value)`: builds a JSON object,
    /// skipping `NULL` values and rejecting duplicate keys.
    JsonObjectAggUniqueStrict,
    /// `jsonb_object_agg_unique_strict(key, value)`: builds a JSONB object,
    /// skipping `NULL` values and rejecting duplicate keys.
    JsonbObjectAggUniqueStrict,
    /// `any_value(expr)`: the first non-`NULL` value.
    AnyValue,
    /// `percentile_disc(fractions)`: per-fraction discrete percentiles.
    PercentileDiscArray,
}

/// Registers the built-in aggregates.
pub(crate) fn register(registry: &mut Registry) -> Result<(), FuncError> {
    let aggregate = |registry: &mut Registry,
                     name: &'static str,
                     args: &'static [u32],
                     ret: u32,
                     strict: bool,
                     kind: AggregateKind|
     -> Result<(), FuncError> {
        registry.register_builtin(
            name,
            args,
            ret,
            FunctionKind::Aggregate,
            Volatility::Immutable,
            strict,
            Implementation::Aggregate(kind),
        )?;
        Ok(())
    };

    aggregate(
        registry,
        "count",
        &[],
        OID_INT8,
        false,
        AggregateKind::CountStar,
    )?;
    aggregate(
        registry,
        "count",
        &[OID_ANY],
        OID_INT8,
        false,
        AggregateKind::Count,
    )?;
    aggregate(
        registry,
        "sum",
        &[OID_INT2],
        OID_INT8,
        true,
        AggregateKind::Sum,
    )?;
    aggregate(
        registry,
        "sum",
        &[OID_INT4],
        OID_INT8,
        true,
        AggregateKind::Sum,
    )?;
    aggregate(
        registry,
        "sum",
        &[OID_INT8],
        OID_NUMERIC,
        true,
        AggregateKind::Sum,
    )?;
    aggregate(
        registry,
        "sum",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        AggregateKind::Sum,
    )?;
    aggregate(
        registry,
        "sum",
        &[OID_FLOAT4],
        OID_FLOAT4,
        true,
        AggregateKind::Sum,
    )?;
    aggregate(
        registry,
        "sum",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        AggregateKind::Sum,
    )?;
    aggregate(
        registry,
        "avg",
        &[OID_INT2],
        OID_NUMERIC,
        true,
        AggregateKind::Avg,
    )?;
    aggregate(
        registry,
        "avg",
        &[OID_INT4],
        OID_NUMERIC,
        true,
        AggregateKind::Avg,
    )?;
    aggregate(
        registry,
        "avg",
        &[OID_INT8],
        OID_NUMERIC,
        true,
        AggregateKind::Avg,
    )?;
    aggregate(
        registry,
        "avg",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        AggregateKind::Avg,
    )?;
    aggregate(
        registry,
        "avg",
        &[OID_FLOAT4],
        OID_FLOAT8,
        true,
        AggregateKind::Avg,
    )?;
    aggregate(
        registry,
        "avg",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        AggregateKind::Avg,
    )?;
    aggregate(
        registry,
        "min",
        &[OID_ANY],
        OID_ANY,
        true,
        AggregateKind::Min,
    )?;
    aggregate(
        registry,
        "max",
        &[OID_ANY],
        OID_ANY,
        true,
        AggregateKind::Max,
    )?;
    aggregate(
        registry,
        "bool_and",
        &[OID_BOOL],
        OID_BOOL,
        true,
        AggregateKind::BoolAnd,
    )?;
    aggregate(
        registry,
        "bool_or",
        &[OID_BOOL],
        OID_BOOL,
        true,
        AggregateKind::BoolOr,
    )?;
    aggregate(
        registry,
        "string_agg",
        &[OID_TEXT, OID_TEXT],
        OID_TEXT,
        true,
        AggregateKind::StringAgg,
    )?;
    aggregate(
        registry,
        "stddev",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        AggregateKind::Stddev,
    )?;
    aggregate(
        registry,
        "stddev",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        AggregateKind::Stddev,
    )?;
    aggregate(
        registry,
        "stddev_samp",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        AggregateKind::Stddev,
    )?;
    aggregate(
        registry,
        "stddev_samp",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        AggregateKind::Stddev,
    )?;
    aggregate(
        registry,
        "stddev_pop",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        AggregateKind::StddevPop,
    )?;
    aggregate(
        registry,
        "stddev_pop",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        AggregateKind::StddevPop,
    )?;
    aggregate(
        registry,
        "variance",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        AggregateKind::Variance,
    )?;
    aggregate(
        registry,
        "variance",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        AggregateKind::Variance,
    )?;
    aggregate(
        registry,
        "var_samp",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        AggregateKind::Variance,
    )?;
    aggregate(
        registry,
        "var_samp",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        AggregateKind::Variance,
    )?;
    aggregate(
        registry,
        "var_pop",
        &[OID_NUMERIC],
        OID_NUMERIC,
        true,
        AggregateKind::VarPop,
    )?;
    aggregate(
        registry,
        "var_pop",
        &[OID_FLOAT8],
        OID_FLOAT8,
        true,
        AggregateKind::VarPop,
    )?;
    for (name, kind) in [
        ("corr", AggregateKind::Corr),
        ("covar_pop", AggregateKind::CovarPop),
        ("covar_samp", AggregateKind::CovarSamp),
    ] {
        registry.register_builtin(
            name,
            &[OID_FLOAT8, OID_FLOAT8],
            OID_FLOAT8,
            FunctionKind::Aggregate,
            Volatility::Immutable,
            true,
            Implementation::Aggregate(kind),
        )?;
    }
    for (name, kind, ret) in [
        ("regr_count", AggregateKind::RegrCount, OID_INT8),
        ("regr_avgx", AggregateKind::RegrAvgx, OID_FLOAT8),
        ("regr_avgy", AggregateKind::RegrAvgy, OID_FLOAT8),
        ("regr_sxx", AggregateKind::RegrSxx, OID_FLOAT8),
        ("regr_syy", AggregateKind::RegrSyy, OID_FLOAT8),
        ("regr_sxy", AggregateKind::RegrSxy, OID_FLOAT8),
        ("regr_slope", AggregateKind::RegrSlope, OID_FLOAT8),
        ("regr_intercept", AggregateKind::RegrIntercept, OID_FLOAT8),
        ("regr_r2", AggregateKind::RegrR2, OID_FLOAT8),
    ] {
        registry.register_builtin(
            name,
            &[OID_FLOAT8, OID_FLOAT8],
            ret,
            FunctionKind::Aggregate,
            Volatility::Immutable,
            true,
            Implementation::Aggregate(kind),
        )?;
    }
    aggregate(
        registry,
        "percentile_cont",
        &[OID_ANY, OID_FLOAT8],
        OID_FLOAT8,
        true,
        AggregateKind::PercentileCont,
    )?;
    aggregate(
        registry,
        "percentile_disc",
        &[OID_ANY, OID_FLOAT8],
        OID_ANY,
        true,
        AggregateKind::PercentileDisc,
    )?;
    aggregate(
        registry,
        "mode",
        &[OID_ANY],
        OID_ANY,
        true,
        AggregateKind::Mode,
    )?;
    aggregate(
        registry,
        "every",
        &[OID_BOOL],
        OID_BOOL,
        true,
        AggregateKind::BoolAnd,
    )?;
    aggregate(
        registry,
        "bit_and",
        &[OID_INT4],
        OID_INT4,
        true,
        AggregateKind::BitAnd,
    )?;
    aggregate(
        registry,
        "bit_and",
        &[OID_INT8],
        OID_INT8,
        true,
        AggregateKind::BitAnd,
    )?;
    aggregate(
        registry,
        "bit_or",
        &[OID_INT4],
        OID_INT4,
        true,
        AggregateKind::BitOr,
    )?;
    aggregate(
        registry,
        "bit_or",
        &[OID_INT8],
        OID_INT8,
        true,
        AggregateKind::BitOr,
    )?;
    aggregate(
        registry,
        "bit_xor",
        &[OID_INT2],
        OID_INT2,
        true,
        AggregateKind::BitXor,
    )?;
    aggregate(
        registry,
        "bit_xor",
        &[OID_INT4],
        OID_INT4,
        true,
        AggregateKind::BitXor,
    )?;
    aggregate(
        registry,
        "bit_xor",
        &[OID_INT8],
        OID_INT8,
        true,
        AggregateKind::BitXor,
    )?;
    aggregate(
        registry,
        "json_agg",
        &[OID_ANY],
        OID_JSON,
        false,
        AggregateKind::JsonAgg,
    )?;
    aggregate(
        registry,
        "json_agg_strict",
        &[OID_ANY],
        OID_JSON,
        false,
        AggregateKind::JsonAggStrict,
    )?;
    aggregate(
        registry,
        "jsonb_agg_strict",
        &[OID_ANY],
        OID_JSONB,
        false,
        AggregateKind::JsonbAggStrict,
    )?;
    aggregate(
        registry,
        "xmlagg",
        &[OID_XML],
        OID_XML,
        false,
        AggregateKind::XmlAgg,
    )?;
    aggregate(
        registry,
        "json_objectagg",
        &[OID_ANY, OID_ANY],
        OID_JSON,
        false,
        AggregateKind::JsonObjectAgg,
    )?;
    aggregate(
        registry,
        "json_objectagg_strict",
        &[OID_ANY, OID_ANY],
        OID_JSON,
        false,
        AggregateKind::JsonObjectAggStrict,
    )?;
    aggregate(
        registry,
        "json_arrayagg",
        &[OID_ANY],
        OID_JSON,
        false,
        AggregateKind::JsonAgg,
    )?;
    aggregate(
        registry,
        "json_arrayagg_strict",
        &[OID_ANY],
        OID_JSON,
        false,
        AggregateKind::JsonAggStrict,
    )?;
    aggregate(
        registry,
        "jsonb_objectagg",
        &[OID_ANY, OID_ANY],
        OID_JSONB,
        false,
        AggregateKind::JsonObjectAgg,
    )?;
    aggregate(
        registry,
        "json_object_agg",
        &[OID_TEXT, OID_ANY],
        OID_JSON,
        false,
        AggregateKind::JsonObjectAgg,
    )?;
    aggregate(
        registry,
        "jsonb_object_agg",
        &[OID_TEXT, OID_ANY],
        OID_JSONB,
        false,
        AggregateKind::JsonObjectAgg,
    )?;
    for (name, kind, ret) in [
        (
            "json_object_agg_strict",
            AggregateKind::JsonObjectAggStrict,
            OID_JSON,
        ),
        (
            "jsonb_object_agg_strict",
            AggregateKind::JsonbObjectAggStrict,
            OID_JSONB,
        ),
        (
            "json_object_agg_unique",
            AggregateKind::JsonObjectAggUnique,
            OID_JSON,
        ),
        (
            "jsonb_object_agg_unique",
            AggregateKind::JsonbObjectAggUnique,
            OID_JSONB,
        ),
        (
            "json_object_agg_unique_strict",
            AggregateKind::JsonObjectAggUniqueStrict,
            OID_JSON,
        ),
        (
            "jsonb_object_agg_unique_strict",
            AggregateKind::JsonbObjectAggUniqueStrict,
            OID_JSONB,
        ),
    ] {
        aggregate(registry, name, &[OID_TEXT, OID_ANY], ret, false, kind)?;
    }
    aggregate(
        registry,
        "any_value",
        &[OID_ANY],
        OID_ANY,
        false,
        AggregateKind::AnyValue,
    )?;
    aggregate(
        registry,
        "multirange_agg",
        &[OID_ANY],
        OID_ANY,
        false,
        AggregateKind::RangeAgg,
    )?;
    aggregate(
        registry,
        "percentile_disc",
        &[OID_ANY, OID_FLOAT8_ARRAY],
        OID_ANY,
        true,
        AggregateKind::PercentileDiscArray,
    )?;
    Ok(())
}

/// The partial state of one aggregate call.
///
/// Call [`AggregateState::init`] once per group, [`AggregateState::accumulate`]
/// for every input row, and [`AggregateState::finalize`] when the group ends.
/// `NULL` inputs are ignored (except by `count(*)`), and an aggregate that saw
/// no non-`NULL` input finalizes to `NULL` (`count` finalizes to zero).
///
/// Ordered-set aggregates (`percentile_cont`, `percentile_disc`, `mode`) take
/// the fraction as an extra argument. The executor is responsible for
/// supplying rows in `WITHIN GROUP` order; these implementations also sort at
/// finalize so the result is deterministic.
#[derive(Clone, Debug)]
pub struct AggregateState {
    kind: AggregateKind,
    state: State,
    order_descending: bool,
    preserve_order: bool,
}

/// The type-specific accumulator behind an [`AggregateState`].
#[derive(Clone, Debug)]
enum State {
    /// Row or value count.
    Count(i64),
    /// Sum, with the number of inputs for `avg`.
    Sum {
        accumulator: Option<Accumulator>,
        count: i64,
    },
    /// Running extremum.
    Extremum(Option<Datum>),
    /// Running boolean.
    Boolean(Option<bool>),
    /// Concatenated text.
    StringAgg {
        buffer: String,
        first: bool,
        valid: bool,
    },
    /// Collected JSON values.
    Jsonb(Vec<rusty_types::json::JsonValue>),
    /// Collected array elements.
    Array(Vec<Datum>),
    /// Merged ranges, typed by the first input.
    Range(Option<RangeAccumulator>),
    /// Intersected ranges, typed by the first input.
    RangeIntersect(Option<Datum>),
    /// Numeric samples for statistics aggregates.
    Statistic {
        values: Vec<f64>,
        pairs: Vec<(f64, f64)>,
        floating: bool,
    },
    /// Sorted-at-finalize values for percentile aggregates.
    Percentile {
        values: Vec<Datum>,
        fraction: Option<f64>,
    },
    /// Value frequencies for `mode`.
    Mode(Vec<(Datum, usize)>),
    /// Bitwise accumulator.
    Bits {
        value: Option<i64>,
        width: Option<BitWidth>,
    },
    /// Collected JSON values for `json_agg`.
    Json(Vec<rusty_types::json::JsonValue>),
    /// Collected JSON object entries, plus every key seen for uniqueness.
    JsonObject {
        entries: Vec<(String, rusty_types::json::JsonValue)>,
        keys: Vec<String>,
    },
    /// Concatenated XML text.
    Xml(String),
    /// First non-null value.
    AnyValue(Option<Datum>),
    /// Values and per-fraction percentile results.
    PercentileArray {
        values: Vec<Datum>,
        fractions: Vec<f64>,
    },
}

/// The integer width of a bitwise aggregate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BitWidth {
    /// `int2` (`smallint`).
    Int2,
    /// `int4` (`integer`).
    Int4,
    /// `int8` (`bigint`).
    Int8,
}

impl BitWidth {
    /// Returns the wider of two widths.
    fn widen(self, other: Self) -> Self {
        match (self, other) {
            (Self::Int8, _) | (_, Self::Int8) => Self::Int8,
            (Self::Int4, _) | (_, Self::Int4) => Self::Int4,
            _ => Self::Int2,
        }
    }
}

/// The typed multirange being built by `range_agg`.
#[derive(Clone, Debug)]
pub(crate) enum RangeAccumulator {
    /// `int4multirange`.
    Int4(rusty_types::range::Int4Multirange),
    /// `int8multirange`.
    Int8(rusty_types::range::Int8Multirange),
    /// `nummultirange`.
    Numeric(rusty_types::range::NumericMultirange),
    /// `datemultirange`.
    Date(rusty_types::range::DateMultirange),
    /// `tsmultirange`.
    Timestamp(rusty_types::range::TimestampMultirange),
    /// `tstzmultirange`.
    TimestampTz(rusty_types::range::TimestampTzMultirange),
}

/// A numeric accumulator that widens as needed.
#[derive(Clone, Debug)]
enum Accumulator {
    /// An `int8` sum (from `int2`/`int4`).
    Integer(i64),
    /// A `numeric` sum.
    Numeric(Numeric),
    /// A floating-point sum, remembering whether the input was `real`.
    Float { total: f64, single: bool },
}

impl AggregateState {
    /// Creates a fresh state for one aggregate kind.
    pub fn init(kind: AggregateKind) -> Self {
        let state = match kind {
            AggregateKind::CountStar | AggregateKind::Count => State::Count(0),
            AggregateKind::Sum | AggregateKind::Avg => State::Sum {
                accumulator: None,
                count: 0,
            },
            AggregateKind::Min | AggregateKind::Max => State::Extremum(None),
            AggregateKind::BoolAnd | AggregateKind::BoolOr => State::Boolean(None),
            AggregateKind::StringAgg => State::StringAgg {
                buffer: String::new(),
                first: true,
                valid: true,
            },
            AggregateKind::JsonbAgg | AggregateKind::JsonbAggStrict => State::Jsonb(Vec::new()),
            AggregateKind::ArrayAgg => State::Array(Vec::new()),
            AggregateKind::RangeAgg => State::Range(None),
            AggregateKind::RangeIntersectAgg => State::RangeIntersect(None),
            AggregateKind::Stddev
            | AggregateKind::StddevPop
            | AggregateKind::Variance
            | AggregateKind::VarPop
            | AggregateKind::Corr
            | AggregateKind::CovarPop
            | AggregateKind::CovarSamp
            | AggregateKind::RegrCount
            | AggregateKind::RegrAvgx
            | AggregateKind::RegrAvgy
            | AggregateKind::RegrSxx
            | AggregateKind::RegrSyy
            | AggregateKind::RegrSxy
            | AggregateKind::RegrSlope
            | AggregateKind::RegrIntercept
            | AggregateKind::RegrR2 => State::Statistic {
                values: Vec::new(),
                pairs: Vec::new(),
                floating: false,
            },
            AggregateKind::PercentileCont | AggregateKind::PercentileDisc => State::Percentile {
                values: Vec::new(),
                fraction: None,
            },
            AggregateKind::Mode => State::Mode(Vec::new()),
            AggregateKind::BitAnd | AggregateKind::BitOr | AggregateKind::BitXor => State::Bits {
                value: None,
                width: None,
            },
            AggregateKind::JsonAgg | AggregateKind::JsonAggStrict => State::Json(Vec::new()),
            AggregateKind::XmlAgg => State::Xml(String::new()),
            AggregateKind::JsonObjectAgg
            | AggregateKind::JsonObjectAggStrict
            | AggregateKind::JsonbObjectAggStrict
            | AggregateKind::JsonObjectAggUnique
            | AggregateKind::JsonbObjectAggUnique
            | AggregateKind::JsonObjectAggUniqueStrict
            | AggregateKind::JsonbObjectAggUniqueStrict => State::JsonObject {
                entries: Vec::new(),
                keys: Vec::new(),
            },
            AggregateKind::AnyValue => State::AnyValue(None),
            AggregateKind::PercentileDiscArray => State::PercentileArray {
                values: Vec::new(),
                fractions: Vec::new(),
            },
        };
        Self {
            kind,
            state,
            order_descending: false,
            preserve_order: false,
        }
    }

    /// Sets whether an ordered-set aggregate's `WITHIN GROUP` ordering is
    /// descending.
    #[must_use]
    pub fn with_order_descending(mut self, descending: bool) -> Self {
        self.order_descending = descending;
        self
    }

    /// Creates a fresh state for one aggregate kind whose input order is
    /// significant (for `WITHIN GROUP (ORDER BY ...)`).
    #[must_use]
    pub fn init_ordered(kind: AggregateKind) -> Self {
        let mut state = Self::init(kind);
        state.preserve_order = true;
        state
    }

    /// Returns the aggregate this state belongs to.
    pub fn kind(&self) -> AggregateKind {
        self.kind
    }

    /// Folds one row's arguments into the state.
    ///
    /// `count(*)` ignores the arguments entirely; every other aggregate uses
    /// the first argument as its value and `string_agg` uses the second as the
    /// delimiter.
    ///
    /// # Errors
    ///
    /// Returns [`FuncError::InvalidArgument`] for an argument of the wrong
    /// type or a missing argument, and [`FuncError::Overflow`] when the sum
    /// exceeds its type.
    pub fn accumulate(&mut self, args: &[Datum]) -> Result<(), FuncError> {
        let kind = self.kind;
        match &mut self.state {
            State::Count(count) => {
                let counts = match kind {
                    AggregateKind::CountStar => true,
                    _ => args.first().is_some_and(|value| !value.is_null()),
                };
                if counts {
                    *count = count.checked_add(1).ok_or(FuncError::Overflow)?;
                }
            }
            State::Sum { accumulator, count } => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if value.is_null() {
                    return Ok(());
                }
                *accumulator = Some(accumulate_sum(accumulator.take(), value)?);
                *count = count.checked_add(1).ok_or(FuncError::Overflow)?;
            }
            State::Extremum(current) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if value.is_null() {
                    return Ok(());
                }
                let keep_new = match current {
                    None => true,
                    Some(existing) => {
                        let ordering = compare_values(value, existing)?;
                        match kind {
                            AggregateKind::Min => ordering == Ordering::Less,
                            _ => ordering == Ordering::Greater,
                        }
                    }
                };
                if keep_new {
                    *current = Some(value.clone());
                }
            }
            State::Boolean(current) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                match value {
                    Datum::Null => {}
                    Datum::Bool(value) => {
                        *current = Some(match (kind, *current) {
                            (AggregateKind::BoolAnd, Some(previous)) => previous && *value,
                            (AggregateKind::BoolOr, Some(previous)) => previous || *value,
                            _ => *value,
                        });
                    }
                    other => return Err(wrong_type("boolean", other)),
                }
            }
            State::StringAgg {
                buffer,
                first,
                valid,
            } => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                let delimiter = args.get(1).ok_or_else(|| missing_argument("delimiter"))?;
                if value.is_null() {
                    return Ok(());
                }
                let delimiter = match delimiter {
                    Datum::Null => {
                        *valid = false;
                        return Ok(());
                    }
                    Datum::Text(delimiter) => delimiter,
                    other => return Err(wrong_type("text", other)),
                };
                let value = match value {
                    Datum::Text(value) => value,
                    other => return Err(wrong_type("text", other)),
                };
                if !*first {
                    buffer.push_str(delimiter);
                }
                buffer.push_str(value);
                *first = false;
            }
            State::Jsonb(values) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if kind == AggregateKind::JsonbAggStrict && value.is_null() {
                    return Ok(());
                }
                let json = value_to_json(value)?;
                values.push(json);
            }
            State::Array(values) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                values.push(value.clone());
            }
            State::Range(accumulator) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if !value.is_null() {
                    crate::range::extend_accumulator(accumulator, value)?;
                }
            }
            State::RangeIntersect(current) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if !value.is_null() {
                    *current = Some(match current.take() {
                        None => value.clone(),
                        Some(existing) => {
                            crate::range::intersect_aggregate_values(&existing, value)?
                        }
                    });
                }
            }
            State::Statistic {
                values,
                pairs,
                floating,
            } => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if value.is_null() {
                    return Ok(());
                }
                if matches!(value, Datum::Float4(_) | Datum::Float8(_)) {
                    *floating = true;
                }
                let number = datum_as_f64(value)?;
                if matches!(
                    kind,
                    AggregateKind::Corr
                        | AggregateKind::CovarPop
                        | AggregateKind::CovarSamp
                        | AggregateKind::RegrCount
                        | AggregateKind::RegrAvgx
                        | AggregateKind::RegrAvgy
                        | AggregateKind::RegrSxx
                        | AggregateKind::RegrSyy
                        | AggregateKind::RegrSxy
                        | AggregateKind::RegrSlope
                        | AggregateKind::RegrIntercept
                        | AggregateKind::RegrR2
                ) {
                    let other = args
                        .get(1)
                        .ok_or_else(|| missing_argument("second value"))?;
                    if other.is_null() {
                        return Ok(());
                    }
                    pairs.push((number, datum_as_f64(other)?));
                } else {
                    values.push(number);
                }
            }
            State::Percentile { values, fraction } => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if value.is_null() {
                    return Ok(());
                }
                let requested = args.get(1).ok_or_else(|| missing_argument("fraction"))?;
                if requested.is_null() {
                    return Ok(());
                }
                let requested = datum_as_f64(requested)?;
                if !(0.0..=1.0).contains(&requested) {
                    return Err(FuncError::InvalidArgument(format!(
                        "percentile value {requested} is not between 0 and 1"
                    )));
                }
                *fraction = Some(requested);
                values.push(value.clone());
            }
            State::Mode(counts) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if value.is_null() {
                    return Ok(());
                }
                match counts.iter_mut().find(|(existing, _)| existing == value) {
                    Some((_, count)) => *count += 1,
                    None => counts.push((value.clone(), 1)),
                }
            }
            State::Bits {
                value: current,
                width,
            } => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                let (number, input_width) = match value {
                    Datum::Null => return Ok(()),
                    Datum::Int2(value) => (i64::from(*value), BitWidth::Int2),
                    Datum::Int4(value) => (i64::from(*value), BitWidth::Int4),
                    Datum::Int8(value) => (*value, BitWidth::Int8),
                    other => return Err(wrong_type("integer", other)),
                };
                *width = Some(match *width {
                    Some(existing) => existing.widen(input_width),
                    None => input_width,
                });
                *current = Some(match (*current, kind) {
                    (Some(previous), AggregateKind::BitOr) => previous | number,
                    (Some(previous), AggregateKind::BitXor) => previous ^ number,
                    (Some(previous), _) => previous & number,
                    (None, _) => number,
                });
            }
            State::Json(values) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if kind == AggregateKind::JsonAggStrict && value.is_null() {
                    return Ok(());
                }
                let json = value_to_json(value)?;
                values.push(json);
            }
            State::JsonObject { entries, keys } => {
                let key = args.first().ok_or_else(|| missing_argument("key"))?;
                let value = args.get(1).ok_or_else(|| missing_argument("value"))?;
                let key = match key {
                    Datum::Text(key) => key.clone(),
                    Datum::Null => {
                        return Err(FuncError::NullValueNotAllowed(
                            "null value not allowed for object key".into(),
                        ));
                    }
                    other => return Err(wrong_type("text", other)),
                };
                let skip = is_json_object_strict(kind) && value.is_null();
                if is_json_object_unique(kind) {
                    if keys.iter().any(|existing| existing == &key) {
                        return Err(FuncError::DuplicateJsonObjectKey(format!(
                            "duplicate JSON object key value: {}",
                            rusty_types::json::JsonValue::String(key)
                        )));
                    }
                    keys.push(key.clone());
                }
                if skip {
                    return Ok(());
                }
                let json = value_to_json(value)?;
                entries.push((key, json));
            }
            State::Xml(buffer) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                match value {
                    Datum::Null => {}
                    Datum::Xml(xml) => buffer.push_str(xml.as_str()),
                    other => return Err(wrong_type("xml", other)),
                }
            }
            State::AnyValue(current) => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if !value.is_null() && current.is_none() {
                    *current = Some(value.clone());
                }
            }
            State::PercentileArray { values, fractions } => {
                let value = args.first().ok_or_else(|| missing_argument("value"))?;
                if value.is_null() {
                    return Ok(());
                }
                let requested = args.get(1).ok_or_else(|| missing_argument("fractions"))?;
                if requested.is_null() {
                    return Ok(());
                }
                let requested = match requested {
                    Datum::Array(items) => items,
                    other => return Err(wrong_type("double precision[]", other)),
                };
                for fraction in requested {
                    if fraction.is_null() {
                        continue;
                    }
                    let fraction = datum_as_f64(fraction)?;
                    if !(0.0..=1.0).contains(&fraction) {
                        return Err(FuncError::InvalidArgument(format!(
                            "percentile value {fraction} is not between 0 and 1"
                        )));
                    }
                    if !fractions.contains(&fraction) {
                        fractions.push(fraction);
                    }
                }
                values.push(value.clone());
            }
        }
        Ok(())
    }

    /// Produces the aggregate's result.
    ///
    /// # Errors
    ///
    /// Returns [`FuncError::Overflow`] when a sum or average cannot be
    /// represented, and [`FuncError::DivisionByZero`] never occurs because an
    /// empty average is `NULL`.
    pub fn finalize(self) -> Result<Datum, FuncError> {
        let kind = self.kind;
        let order_descending = self.order_descending;
        let preserve_order = self.preserve_order;
        match self.state {
            State::Count(count) => Ok(Datum::Int8(count)),
            State::Sum { accumulator, count } => {
                if kind == AggregateKind::Avg {
                    return finalize_average(accumulator, count);
                }
                match accumulator {
                    None => Ok(Datum::Null),
                    Some(Accumulator::Integer(total)) => Ok(Datum::Int8(total)),
                    Some(Accumulator::Numeric(total)) => Ok(Datum::Numeric(total)),
                    Some(Accumulator::Float { total, single }) => Ok(if single {
                        Datum::Float4(total as f32)
                    } else {
                        Datum::Float8(total)
                    }),
                }
            }
            State::Extremum(value) => Ok(value.unwrap_or(Datum::Null)),
            State::Boolean(value) => Ok(value.map_or(Datum::Null, Datum::Bool)),
            State::StringAgg {
                buffer,
                first,
                valid,
            } => {
                if !valid || first {
                    Ok(Datum::Null)
                } else {
                    Ok(Datum::Text(buffer))
                }
            }
            State::Jsonb(values) => {
                if values.is_empty() {
                    Ok(Datum::Null)
                } else {
                    let array = rusty_types::jsonb::Jsonb::from_value(
                        rusty_types::json::JsonValue::Array(values),
                    )
                    .map_err(|_| FuncError::InvalidArgument("invalid jsonb".into()))?;
                    Ok(Datum::Jsonb(array.to_string()))
                }
            }
            State::Array(values) => {
                if values.is_empty() {
                    Ok(Datum::Null)
                } else {
                    Ok(Datum::Array(values))
                }
            }
            State::Range(accumulator) => Ok(match accumulator {
                None => Datum::Null,
                Some(RangeAccumulator::Int4(ranges)) => {
                    Datum::Multirange(Box::new(rusty_types::range::MultirangeDatum::Int4(ranges)))
                }
                Some(RangeAccumulator::Int8(ranges)) => {
                    Datum::Multirange(Box::new(rusty_types::range::MultirangeDatum::Int8(ranges)))
                }
                Some(RangeAccumulator::Numeric(ranges)) => Datum::Multirange(Box::new(
                    rusty_types::range::MultirangeDatum::Numeric(ranges),
                )),
                Some(RangeAccumulator::Date(ranges)) => {
                    Datum::Multirange(Box::new(rusty_types::range::MultirangeDatum::Date(ranges)))
                }
                Some(RangeAccumulator::Timestamp(ranges)) => Datum::Multirange(Box::new(
                    rusty_types::range::MultirangeDatum::Timestamp(ranges),
                )),
                Some(RangeAccumulator::TimestampTz(ranges)) => Datum::Multirange(Box::new(
                    rusty_types::range::MultirangeDatum::TimestampTz(ranges),
                )),
            }),
            State::RangeIntersect(value) => Ok(value.unwrap_or(Datum::Null)),
            State::Statistic {
                values,
                pairs,
                floating,
            } => finalize_statistic(kind, &values, &pairs, floating),
            State::Percentile {
                mut values,
                fraction,
            } => finalize_percentile(
                kind,
                &mut values,
                fraction,
                order_descending,
                preserve_order,
            ),
            State::Mode(counts) => {
                let mut best: Option<(Datum, usize)> = None;
                for (value, count) in counts {
                    if best
                        .as_ref()
                        .is_none_or(|(_, best_count)| count > *best_count)
                    {
                        best = Some((value, count));
                    }
                }
                Ok(best.map_or(Datum::Null, |(value, _)| value))
            }
            State::Bits { value, width } => Ok(match value {
                None => Datum::Null,
                Some(value) => match width.unwrap_or(BitWidth::Int4) {
                    BitWidth::Int2 => Datum::Int2(value as i16),
                    BitWidth::Int4 => Datum::Int4(value as i32),
                    BitWidth::Int8 => Datum::Int8(value),
                },
            }),
            State::Json(values) => {
                if values.is_empty() {
                    Ok(Datum::Null)
                } else {
                    Ok(Datum::Json(
                        rusty_types::json::JsonValue::Array(values).to_string(),
                    ))
                }
            }
            State::JsonObject { entries, .. } => {
                if entries.is_empty() {
                    Ok(Datum::Null)
                } else if is_json_object_jsonb(kind) {
                    let object = rusty_types::jsonb::Jsonb::from_value(
                        rusty_types::json::JsonValue::Object(entries),
                    )
                    .map_err(|_| FuncError::InvalidArgument("invalid jsonb".into()))?;
                    Ok(Datum::Jsonb(object.to_string()))
                } else {
                    Ok(Datum::Json(
                        rusty_types::json::JsonValue::Object(entries).to_string(),
                    ))
                }
            }
            State::Xml(buffer) => {
                if buffer.is_empty() {
                    Ok(Datum::Null)
                } else {
                    rusty_types::Xml::parse(&buffer)
                        .map(Datum::Xml)
                        .map_err(|error| {
                            FuncError::InvalidArgument(format!("invalid XML document: {error}"))
                        })
                }
            }
            State::AnyValue(value) => Ok(value.unwrap_or(Datum::Null)),
            State::PercentileArray {
                mut values,
                fractions,
            } => finalize_percentile_array(&mut values, &fractions, preserve_order),
        }
    }
}

/// Sorts values and returns the discrete percentile for every fraction.
fn finalize_percentile_array(
    values: &mut Vec<Datum>,
    fractions: &[f64],
    preserve_order: bool,
) -> Result<Datum, FuncError> {
    values.retain(|value| !value.is_null());
    if !preserve_order {
        sort_values(values)?;
    }
    if values.is_empty() || fractions.is_empty() {
        return Ok(Datum::Array(Vec::new()));
    }
    let length = values.len();
    let mut results = Vec::with_capacity(fractions.len());
    for fraction in fractions {
        let index = ((fraction * length as f64).ceil() as usize)
            .saturating_sub(1)
            .min(length - 1);
        results.push(values[index].clone());
    }
    Ok(Datum::Array(results))
}

/// Sorts datums with the registry comparison, propagating a type error.
fn sort_values(values: &mut [Datum]) -> Result<(), FuncError> {
    let mut failure = None;
    values.sort_by(|left, right| match compare_values(left, right) {
        Ok(ordering) => ordering,
        Err(error) => {
            failure = Some(error);
            Ordering::Equal
        }
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Converts a numeric-family datum to `f64` for statistical aggregates.
fn datum_as_f64(value: &Datum) -> Result<f64, FuncError> {
    match value {
        Datum::Int2(value) => Ok(f64::from(*value)),
        Datum::Int4(value) => Ok(f64::from(*value)),
        Datum::Int8(value) => Ok(*value as f64),
        Datum::Float4(value) => Ok(f64::from(*value)),
        Datum::Float8(value) => Ok(*value),
        Datum::Numeric(value) => Ok(value.to_string().parse().unwrap_or(f64::NAN)),
        other => Err(wrong_type("numeric", other)),
    }
}

/// Renders a statistical result: `numeric` for exact inputs, `float8` for
/// floating-point inputs.
fn statistic_result(value: f64, floating: bool) -> Datum {
    if floating {
        return Datum::Float8(value);
    }
    Numeric::parse(&format!("{value:.16}"))
        .map(Datum::Numeric)
        .unwrap_or(Datum::Float8(value))
}

/// Finalizes a statistical aggregate.
fn finalize_statistic(
    kind: AggregateKind,
    values: &[f64],
    pairs: &[(f64, f64)],
    floating: bool,
) -> Result<Datum, FuncError> {
    if kind == AggregateKind::RegrCount {
        return Ok(Datum::Int8(
            i64::try_from(pairs.len()).unwrap_or(i64::MAX),
        ));
    }
    if matches!(
        kind,
        AggregateKind::RegrAvgx
            | AggregateKind::RegrAvgy
            | AggregateKind::RegrSxx
            | AggregateKind::RegrSyy
            | AggregateKind::RegrSxy
            | AggregateKind::RegrSlope
            | AggregateKind::RegrIntercept
            | AggregateKind::RegrR2
    ) {
        if pairs.is_empty() {
            return Ok(Datum::Null);
        }
        let count = pairs.len() as f64;
        let sum_x = pairs.iter().map(|(_, x)| *x).sum::<f64>();
        let sum_y = pairs.iter().map(|(y, _)| *y).sum::<f64>();
        let mean_x = sum_x / count;
        let mean_y = sum_y / count;
        let sxx = pairs
            .iter()
            .map(|(_, x)| (x - mean_x).powi(2))
            .sum::<f64>();
        let syy = pairs
            .iter()
            .map(|(y, _)| (y - mean_y).powi(2))
            .sum::<f64>();
        let sxy = pairs
            .iter()
            .map(|(y, x)| (y - mean_y) * (x - mean_x))
            .sum::<f64>();
        let value = match kind {
            AggregateKind::RegrAvgx => mean_x,
            AggregateKind::RegrAvgy => mean_y,
            AggregateKind::RegrSxx => sxx,
            AggregateKind::RegrSyy => syy,
            AggregateKind::RegrSxy => sxy,
            AggregateKind::RegrSlope => {
                if sxx == 0.0 {
                    return Ok(Datum::Null);
                }
                sxy / sxx
            }
            AggregateKind::RegrIntercept => {
                if sxx == 0.0 {
                    return Ok(Datum::Null);
                }
                (sum_y - sum_x * sxy / sxx) / count
            }
            AggregateKind::RegrR2 => {
                if sxx == 0.0 || syy == 0.0 {
                    return Ok(Datum::Null);
                }
                (sxy * sxy) / (sxx * syy)
            }
            _ => unreachable!(),
        };
        return Ok(Datum::Float8(value));
    }
    let result = match kind {
        AggregateKind::Variance | AggregateKind::Stddev => {
            if values.len() < 2 {
                return Ok(Datum::Null);
            }
            let variance = sample_variance(values);
            if kind == AggregateKind::Stddev {
                variance.sqrt()
            } else {
                variance
            }
        }
        AggregateKind::VarPop | AggregateKind::StddevPop => {
            if values.is_empty() {
                return Ok(Datum::Null);
            }
            let variance = population_variance(values);
            if kind == AggregateKind::StddevPop {
                variance.sqrt()
            } else {
                variance
            }
        }
        AggregateKind::CovarPop => {
            if pairs.is_empty() {
                return Ok(Datum::Null);
            }
            covariance(pairs, false)
        }
        AggregateKind::CovarSamp => {
            if pairs.len() < 2 {
                return Ok(Datum::Null);
            }
            covariance(pairs, true)
        }
        AggregateKind::Corr => {
            if pairs.len() < 2 {
                return Ok(Datum::Null);
            }
            let xx = population_variance(&pairs.iter().map(|(_, x)| *x).collect::<Vec<_>>());
            let yy = population_variance(&pairs.iter().map(|(y, _)| *y).collect::<Vec<_>>());
            if xx == 0.0 || yy == 0.0 {
                return Ok(Datum::Null);
            }
            covariance(pairs, false) / (xx.sqrt() * yy.sqrt())
        }
        _ => return Ok(Datum::Null),
    };
    Ok(statistic_result(result, floating))
}

/// Arithmetic mean.
fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Population variance.
fn population_variance(values: &[f64]) -> f64 {
    let mean = mean(values);
    values
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / values.len() as f64
}

/// Sample variance.
fn sample_variance(values: &[f64]) -> f64 {
    let mean = mean(values);
    values
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / (values.len() as f64 - 1.0)
}

/// Covariance of pairs, population or sample.
fn covariance(pairs: &[(f64, f64)], sample: bool) -> f64 {
    let mean_y = pairs.iter().map(|(y, _)| *y).sum::<f64>() / pairs.len() as f64;
    let mean_x = pairs.iter().map(|(_, x)| *x).sum::<f64>() / pairs.len() as f64;
    let total: f64 = pairs.iter().map(|(y, x)| (y - mean_y) * (x - mean_x)).sum();
    if sample {
        total / (pairs.len() as f64 - 1.0)
    } else {
        total / pairs.len() as f64
    }
}

/// Finalizes a percentile aggregate.
fn finalize_percentile(
    kind: AggregateKind,
    values: &mut Vec<Datum>,
    fraction: Option<f64>,
    descending: bool,
    preserve_order: bool,
) -> Result<Datum, FuncError> {
    let Some(fraction) = fraction else {
        return Ok(Datum::Null);
    };
    values.retain(|value| !value.is_null());
    if values.is_empty() {
        return Ok(Datum::Null);
    }
    if !preserve_order {
        let mut failure = None;
        values.sort_by(|left, right| match compare_values(left, right) {
            Ok(ordering) => {
                if descending {
                    ordering.reverse()
                } else {
                    ordering
                }
            }
            Err(error) => {
                failure = Some(error);
                Ordering::Equal
            }
        });
        if let Some(error) = failure {
            return Err(error);
        }
    }
    let length = values.len();
    if kind == AggregateKind::PercentileDisc {
        let index = ((fraction * length as f64).ceil() as usize)
            .saturating_sub(1)
            .min(length - 1);
        return Ok(values[index].clone());
    }
    let position = fraction * (length - 1) as f64;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    let low = datum_as_f64(&values[lower])?;
    let high = datum_as_f64(&values[upper])?;
    let weight = position - lower as f64;
    Ok(Datum::Float8(low + (high - low) * weight))
}

/// Finalizes an `avg` from its sum and count.
fn finalize_average(accumulator: Option<Accumulator>, count: i64) -> Result<Datum, FuncError> {
    let Some(accumulator) = accumulator else {
        return Ok(Datum::Null);
    };
    if count == 0 {
        return Ok(Datum::Null);
    }
    match accumulator {
        Accumulator::Integer(total) => numeric_average(Numeric::from_i64(total), count),
        Accumulator::Numeric(total) => numeric_average(total, count),
        Accumulator::Float { total, .. } => Ok(Datum::Float8(total / count as f64)),
    }
}

/// Divides a numeric sum by a count, using PostgreSQL's division scale.
fn numeric_average(total: Numeric, count: i64) -> Result<Datum, FuncError> {
    let count = Numeric::from_i64(count);
    let average = numeric_ops::divide(&total, &count, numeric_ops::division_scale(&total, &count))?;
    Ok(Datum::Numeric(average))
}

/// Adds one value to a sum accumulator, widening the accumulator as needed.
fn accumulate_sum(
    accumulator: Option<Accumulator>,
    value: &Datum,
) -> Result<Accumulator, FuncError> {
    let accumulator = accumulator.unwrap_or_else(|| match value {
        Datum::Int2(_) | Datum::Int4(_) => Accumulator::Integer(0),
        Datum::Int8(_) | Datum::Numeric(_) => Accumulator::Numeric(Numeric::zero()),
        Datum::Float4(_) => Accumulator::Float {
            total: 0.0,
            single: true,
        },
        Datum::Float8(_) => Accumulator::Float {
            total: 0.0,
            single: false,
        },
        _ => Accumulator::Integer(0),
    });
    match (accumulator, value) {
        (Accumulator::Integer(total), Datum::Int2(value)) => total
            .checked_add(i64::from(*value))
            .map(Accumulator::Integer)
            .ok_or(FuncError::Overflow),
        (Accumulator::Integer(total), Datum::Int4(value)) => total
            .checked_add(i64::from(*value))
            .map(Accumulator::Integer)
            .ok_or(FuncError::Overflow),
        (Accumulator::Integer(total), Datum::Int8(value)) => {
            add_numeric(Numeric::from_i64(total), &Numeric::from_i64(*value))
        }
        (Accumulator::Integer(total), Datum::Numeric(value)) => {
            add_numeric(Numeric::from_i64(total), value)
        }
        (Accumulator::Integer(total), Datum::Float4(value)) => Ok(Accumulator::Float {
            total: total as f64 + f64::from(*value),
            single: true,
        }),
        (Accumulator::Integer(total), Datum::Float8(value)) => Ok(Accumulator::Float {
            total: total as f64 + value,
            single: false,
        }),
        (Accumulator::Numeric(total), Datum::Int2(value)) => {
            add_numeric(total, &Numeric::from_i64(i64::from(*value)))
        }
        (Accumulator::Numeric(total), Datum::Int4(value)) => {
            add_numeric(total, &Numeric::from_i64(i64::from(*value)))
        }
        (Accumulator::Numeric(total), Datum::Int8(value)) => {
            add_numeric(total, &Numeric::from_i64(*value))
        }
        (Accumulator::Numeric(total), Datum::Numeric(value)) => add_numeric(total, value),
        (Accumulator::Numeric(total), Datum::Float4(value)) => Ok(Accumulator::Float {
            total: numeric_as_f64(&total) + f64::from(*value),
            single: false,
        }),
        (Accumulator::Numeric(total), Datum::Float8(value)) => Ok(Accumulator::Float {
            total: numeric_as_f64(&total) + value,
            single: false,
        }),
        (Accumulator::Float { total, single }, Datum::Int2(value)) => Ok(Accumulator::Float {
            total: total + f64::from(*value),
            single,
        }),
        (Accumulator::Float { total, single }, Datum::Int4(value)) => Ok(Accumulator::Float {
            total: total + f64::from(*value),
            single,
        }),
        (Accumulator::Float { total, single }, Datum::Int8(value)) => Ok(Accumulator::Float {
            total: total + *value as f64,
            single,
        }),
        (Accumulator::Float { total, .. }, Datum::Numeric(value)) => Ok(Accumulator::Float {
            total: total + numeric_as_f64(value),
            single: false,
        }),
        (Accumulator::Float { total, single }, Datum::Float4(value)) => Ok(Accumulator::Float {
            total: total + f64::from(*value),
            single,
        }),
        (Accumulator::Float { total, .. }, Datum::Float8(value)) => Ok(Accumulator::Float {
            total: total + value,
            single: false,
        }),
        (_, other) => Err(wrong_type("numeric", other)),
    }
}

/// Adds two numerics, mapping overflow.
fn add_numeric(left: Numeric, right: &Numeric) -> Result<Accumulator, FuncError> {
    left.checked_add(right)
        .map(Accumulator::Numeric)
        .map_err(|error| match error {
            TypeError::NumericOverflow => FuncError::Overflow,
            other => FuncError::InvalidArgument(other.to_string()),
        })
}

/// Converts a numeric to `f64` for mixed floating-point accumulation.
fn numeric_as_f64(value: &Numeric) -> f64 {
    value.to_string().parse().unwrap_or(f64::NAN)
}

/// Converts an aggregate input value to its JSON representation.
fn value_to_json(value: &Datum) -> Result<rusty_types::json::JsonValue, FuncError> {
    rusty_types::jsonb::to_jsonb(value)
        .map(rusty_types::jsonb::Jsonb::into_value)
        .map_err(|error| match error {
            rusty_types::JsonError::Unsupported => {
                FuncError::Unsupported("jsonb number is outside the supported range".into())
            }
            _ => FuncError::InvalidArgument(format!(
                "invalid input syntax for type json: \"{value}\""
            )),
        })
}

/// Returns whether a JSON object aggregate skips `NULL` values.
fn is_json_object_strict(kind: AggregateKind) -> bool {
    matches!(
        kind,
        AggregateKind::JsonObjectAggStrict
            | AggregateKind::JsonbObjectAggStrict
            | AggregateKind::JsonObjectAggUniqueStrict
            | AggregateKind::JsonbObjectAggUniqueStrict
    )
}

/// Returns whether a JSON object aggregate rejects duplicate keys.
fn is_json_object_unique(kind: AggregateKind) -> bool {
    matches!(
        kind,
        AggregateKind::JsonObjectAggUnique
            | AggregateKind::JsonbObjectAggUnique
            | AggregateKind::JsonObjectAggUniqueStrict
            | AggregateKind::JsonbObjectAggUniqueStrict
    )
}

/// Returns whether a JSON object aggregate produces `jsonb`.
fn is_json_object_jsonb(kind: AggregateKind) -> bool {
    matches!(
        kind,
        AggregateKind::JsonbObjectAggStrict
            | AggregateKind::JsonbObjectAggUnique
            | AggregateKind::JsonbObjectAggUniqueStrict
    )
}

/// Builds an error for a missing aggregate argument.
fn missing_argument(name: &str) -> FuncError {
    FuncError::InvalidArgument(format!("missing {name} argument"))
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: &Datum) -> FuncError {
    FuncError::InvalidArgument(format!("expected {expected}, got {}", actual.type_name()))
}
