//! Aggregate functions and their state machine.

use std::cmp::Ordering;

use rusty_types::TypeError;
use rusty_types::datum::Datum;
use rusty_types::numeric::Numeric;
use rusty_types::oid::{
    OID_BOOL, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4, OID_INT8, OID_NUMERIC, OID_TEXT,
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
    /// `array_agg(expr)`: collects values, including `NULL` elements.
    ArrayAgg,
    /// `range_agg(range_or_multirange)`: merges ranges into a multirange.
    RangeAgg,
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
    Ok(())
}

/// The partial state of one aggregate call.
///
/// Call [`AggregateState::init`] once per group, [`AggregateState::accumulate`]
/// for every input row, and [`AggregateState::finalize`] when the group ends.
/// `NULL` inputs are ignored (except by `count(*)`), and an aggregate that saw
/// no non-`NULL` input finalizes to `NULL` (`count` finalizes to zero).
#[derive(Clone, Debug)]
pub struct AggregateState {
    kind: AggregateKind,
    state: State,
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
            AggregateKind::JsonbAgg => State::Jsonb(Vec::new()),
            AggregateKind::ArrayAgg => State::Array(Vec::new()),
            AggregateKind::RangeAgg => State::Range(None),
        };
        Self { kind, state }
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
                let json = rusty_types::jsonb::to_jsonb(value).map_err(|error| match error {
                    rusty_types::JsonError::Unsupported => {
                        FuncError::Unsupported("jsonb number is outside the supported range".into())
                    }
                    _ => FuncError::InvalidArgument(format!(
                        "invalid input syntax for type json: \"{value}\""
                    )),
                })?;
                values.push(json.into_value());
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
                    Ok(Datum::Jsonb(
                        rusty_types::json::JsonValue::Array(values).to_string(),
                    ))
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
            }),
        }
    }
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

/// Builds an error for a missing aggregate argument.
fn missing_argument(name: &str) -> FuncError {
    FuncError::InvalidArgument(format!("missing {name} argument"))
}

/// Builds an error for an argument of an unexpected type.
fn wrong_type(expected: &str, actual: &Datum) -> FuncError {
    FuncError::InvalidArgument(format!("expected {expected}, got {}", actual.type_name()))
}
