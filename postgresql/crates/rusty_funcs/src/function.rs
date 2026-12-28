//! Function definitions and the metadata attached to them.

use rusty_types::datum::Datum;

use crate::aggregate::AggregateKind;
use crate::error::FuncError;

/// A scalar function implementation.
///
/// The slice holds exactly the arguments described by
/// [`FunctionDef::args`] (after implicit casts have been applied). A strict
/// function is never called with a [`Datum::Null`] argument.
pub type ScalarFn = fn(&[Datum]) -> Result<Datum, FuncError>;

/// How a function's result can change between calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Volatility {
    /// The result depends only on the arguments (for example `int4pl`).
    Immutable,
    /// The result can change within a statement (for example `now`).
    Stable,
    /// The result can change on every call (for example `random`).
    Volatile,
}

/// The execution class of a function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FunctionKind {
    /// An ordinary function returning one value per row.
    Scalar,
    /// An aggregate folding many rows into one value.
    Aggregate,
    /// A window function (recognized, not executed).
    Window,
}

/// A window function recognized by the registry.
///
/// Window functions need a frame and a partition, which the executor does not
/// provide, so calling one returns [`FuncError::Unsupported`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WindowKind {
    /// `row_number() OVER (...)`.
    RowNumber,
    /// `rank() OVER (...)`.
    Rank,
    /// `dense_rank() OVER (...)`.
    DenseRank,
    /// `percent_rank() OVER (...)`.
    PercentRank,
    /// `cume_dist() OVER (...)`.
    CumeDist,
    /// `ntile(buckets) OVER (...)`.
    Ntile,
    /// `lag(value [, offset [, default]]) OVER (...)`.
    Lag,
    /// `lead(value [, offset [, default]]) OVER (...)`.
    Lead,
    /// `first_value(value) OVER (...)`.
    FirstValue,
    /// `last_value(value) OVER (...)`.
    LastValue,
    /// `nth_value(value, n) OVER (...)`.
    NthValue,
}

/// The executable body of a registered function.
#[derive(Clone, Copy, Debug)]
pub enum Implementation {
    /// A scalar function.
    Scalar(ScalarFn),
    /// An aggregate, identified by its kind.
    Aggregate(AggregateKind),
    /// A window function stub.
    Window(WindowKind),
}

/// One row of the function registry, modelled on PostgreSQL's `pg_proc`.
#[derive(Clone, Copy, Debug)]
pub struct FunctionDef {
    /// The function's OID.
    pub oid: u32,
    /// The function name used for lookups.
    pub name: &'static str,
    /// The declared argument type OIDs, in order.
    ///
    /// [`crate::OID_ANY`] matches any type. A trailing `OID_ANY` also accepts
    /// additional arguments, modelling a variadic `"any"` parameter.
    pub args: &'static [u32],
    /// The result type OID.
    pub ret: u32,
    /// Scalar, aggregate or window.
    pub kind: FunctionKind,
    /// How the result can change between calls.
    pub volatility: Volatility,
    /// Whether a `NULL` argument short-circuits the call to `NULL`.
    pub strict: bool,
    /// The executable body.
    pub implementation: Implementation,
}
