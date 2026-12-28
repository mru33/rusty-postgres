//! Type OIDs, type names and the planner's basic coercion rules.
//!
//! The numeric OIDs come from [`rusty_types::oid`] and match PostgreSQL's
//! `pg_type.oid` assignments. A few PostgreSQL types that `rusty_types` does
//! not define (`unknown`, `varchar`, `bpchar`, `record`) are declared here
//! with their standard OIDs.
//!
//! Coercion is deliberately small: the planner only needs to know which type
//! an expression has and whether an implicit cast is legal. Full cast
//! resolution (and function/operator overloading) belongs to `rusty_funcs`.

use rusty_types::oid::{
    OID_BIT, OID_BOOL, OID_BYTEA, OID_CHAR, OID_DATE, OID_FLOAT4, OID_FLOAT8, OID_INT2, OID_INT4,
    OID_INT8, OID_INTERVAL, OID_JSON, OID_JSONB, OID_JSONPATH, OID_NAME, OID_NUMERIC, OID_OID,
    OID_PG_LSN, OID_REGCLASS, OID_REGCOLLATION, OID_REGCONFIG, OID_REGDICTIONARY,
    OID_REGNAMESPACE, OID_REGOPER, OID_REGOPERATOR, OID_REGPROC, OID_REGPROCEDURE, OID_REGROLE,
    OID_REGTYPE, OID_TEXT, OID_TIME, OID_TIMESTAMP, OID_TIMESTAMPTZ, OID_TIMETZ, OID_TSQUERY,
    OID_TSVECTOR, OID_UUID, OID_VARBIT,
};

use crate::error::PlannerError;
use crate::query::{Const, Expr, Param};

/// `unknown`: the pseudo-type of an untyped string or `NULL` literal.
pub const OID_UNKNOWN: u32 = 705;

/// `varchar` (`character varying`).
pub const OID_VARCHAR: u32 = 1043;

/// `bpchar` (`character`).
pub const OID_BPCHAR: u32 = 1042;

/// `record`: the pseudo-type of a row expression.
pub const OID_RECORD: u32 = 2249;

/// Returns the PostgreSQL type name for `oid`, or `???` when unknown.
#[must_use]
pub const fn type_name(oid: u32) -> &'static str {
    match oid {
        OID_BOOL => "boolean",
        OID_INT2 => "smallint",
        OID_INT4 => "integer",
        OID_INT8 => "bigint",
        OID_TEXT => "text",
        OID_VARCHAR => "character varying",
        OID_BPCHAR => "character",
        OID_NUMERIC => "numeric",
        OID_FLOAT4 => "real",
        OID_FLOAT8 => "double precision",
        OID_DATE => "date",
        OID_TIME => "time without time zone",
        OID_TIMETZ => "time with time zone",
        OID_TIMESTAMP => "timestamp without time zone",
        OID_TIMESTAMPTZ => "timestamp with time zone",
        OID_INTERVAL => "interval",
        OID_UUID => "uuid",
        OID_JSON => "json",
        OID_JSONB => "jsonb",
        OID_JSONPATH => "jsonpath",
        OID_TSVECTOR => "tsvector",
        OID_TSQUERY => "tsquery",
        OID_BYTEA => "bytea",
        OID_BIT => "bit",
        OID_VARBIT => "bit varying",
        OID_NAME => "name",
        OID_CHAR => "\"char\"",
        OID_OID => "oid",
        OID_PG_LSN => "pg_lsn",
        OID_REGCLASS => "regclass",
        OID_REGTYPE => "regtype",
        OID_REGPROC => "regproc",
        OID_REGPROCEDURE => "regprocedure",
        OID_REGOPER => "regoper",
        OID_REGOPERATOR => "regoperator",
        OID_REGCONFIG => "regconfig",
        OID_REGDICTIONARY => "regdictionary",
        OID_REGNAMESPACE => "regnamespace",
        OID_REGROLE => "regrole",
        OID_REGCOLLATION => "regcollation",
        OID_UNKNOWN => "unknown",
        OID_RECORD => "record",
        _ => "???",
    }
}

/// Returns `true` for the integer types (`int2`, `int4`, `int8`).
#[must_use]
pub const fn is_integer(oid: u32) -> bool {
    matches!(oid, OID_INT2 | OID_INT4 | OID_INT8)
}

/// Returns `true` for any numeric type (integers, `numeric`, `float4/8`).
#[must_use]
pub const fn is_numeric(oid: u32) -> bool {
    is_integer(oid) || matches!(oid, OID_NUMERIC | OID_FLOAT4 | OID_FLOAT8)
}

/// Returns `true` for the string types (`text`, `varchar`, `bpchar`, `name`).
#[must_use]
pub const fn is_string(oid: u32) -> bool {
    matches!(oid, OID_TEXT | OID_VARCHAR | OID_BPCHAR | OID_NAME)
}

/// Numeric promotion rank; higher wins in [`common_type`].
const fn numeric_rank(oid: u32) -> u8 {
    match oid {
        OID_INT2 => 1,
        OID_INT4 => 2,
        OID_INT8 => 3,
        OID_NUMERIC => 4,
        OID_FLOAT4 => 5,
        OID_FLOAT8 => 6,
        _ => 0,
    }
}

/// Returns the type an expression of type `left` and `right` should have in a
/// comparison or `CASE`/`COALESCE` branch, or `None` when they are
/// incompatible.
///
/// Rules, in order:
/// * equal types stay unchanged;
/// * `unknown` adopts the other type;
/// * numeric types promote by `int2 < int4 < int8 < numeric < float4 < float8`;
/// * string types collapse to `text`;
/// * `date` combined with a timestamp becomes the timestamp type.
#[must_use]
pub fn common_type(left: u32, right: u32) -> Option<u32> {
    if left == right {
        return Some(left);
    }
    if left == OID_UNKNOWN {
        return Some(right);
    }
    if right == OID_UNKNOWN {
        return Some(left);
    }
    if is_numeric(left) && is_numeric(right) {
        return Some(if numeric_rank(left) >= numeric_rank(right) {
            left
        } else {
            right
        });
    }
    if is_string(left) && is_string(right) {
        return Some(OID_TEXT);
    }
    if right == OID_OID && is_integer(left) {
        return Some(OID_OID);
    }
    if left == OID_OID && is_integer(right) {
        return Some(OID_OID);
    }
    match (left, right) {
        (OID_DATE, OID_TIMESTAMP) | (OID_TIMESTAMP, OID_DATE) => Some(OID_TIMESTAMP),
        (OID_DATE, OID_TIMESTAMPTZ) | (OID_TIMESTAMPTZ, OID_DATE) => Some(OID_TIMESTAMPTZ),
        (OID_TIMESTAMP, OID_TIMESTAMPTZ) | (OID_TIMESTAMPTZ, OID_TIMESTAMP) => {
            Some(OID_TIMESTAMPTZ)
        }
        (OID_DATE, OID_TIME) | (OID_TIME, OID_DATE) => Some(OID_TIMESTAMP),
        (OID_DATE, OID_TIMETZ) | (OID_TIMETZ, OID_DATE) => Some(OID_TIMESTAMPTZ),
        (OID_DATE, OID_INTERVAL) | (OID_INTERVAL, OID_DATE) => Some(OID_TIMESTAMP),
        (OID_TIME, OID_INTERVAL) | (OID_INTERVAL, OID_TIME) => Some(OID_TIME),
        (OID_TIMETZ, OID_INTERVAL) | (OID_INTERVAL, OID_TIMETZ) => Some(OID_TIMETZ),
        (OID_TIMESTAMP, OID_INTERVAL) | (OID_INTERVAL, OID_TIMESTAMP) => Some(OID_TIMESTAMP),
        (OID_TIMESTAMPTZ, OID_INTERVAL) | (OID_INTERVAL, OID_TIMESTAMPTZ) => Some(OID_TIMESTAMPTZ),
        (OID_INTERVAL, OID_INTERVAL) => Some(OID_INTERVAL),
        _ => None,
    }
}

/// Returns `true` when `from` can be implicitly coerced to `to`.
#[must_use]
pub fn can_coerce_implicit(from: u32, to: u32) -> bool {
    if from == to || from == OID_UNKNOWN {
        return true;
    }
    if is_numeric(from) && is_numeric(to) {
        return numeric_rank(from) <= numeric_rank(to);
    }
    if is_string(from) && is_string(to) {
        return true;
    }
    if to == OID_OID && is_integer(from) {
        return true;
    }
    matches!(
        (from, to),
        (OID_DATE, OID_TIMESTAMP) | (OID_DATE, OID_TIMESTAMPTZ) | (OID_TIMESTAMP, OID_TIMESTAMPTZ)
    )
}

/// Gives an untyped `Const`/`Param` its final type without adding a cast node.
fn assign_type(expr: Expr, target: u32) -> Expr {
    match expr {
        Expr::Const(mut constant) => {
            constant.const_type = target;
            Expr::Const(constant)
        }
        Expr::Param(mut param) => {
            param.param_type = target;
            Expr::Param(param)
        }
        other => Expr::Cast {
            expr: Box::new(other),
            target_type: target,
            typmod: -1,
        },
    }
}

/// Coerces `expr` to `target` with an implicit cast.
///
/// # Errors
///
/// Returns [`PlannerError::TypeMismatch`] (`42804`) when no implicit
/// coercion exists.
pub fn coerce_to(expr: Expr, target: u32, position: Option<usize>) -> Result<Expr, PlannerError> {
    let from = expr.expr_type();
    if from == target {
        return Ok(expr);
    }
    if from == OID_UNKNOWN {
        return Ok(assign_type(expr, target));
    }
    if can_coerce_implicit(from, target) {
        return Ok(Expr::Cast {
            expr: Box::new(expr),
            target_type: target,
            typmod: -1,
        });
    }
    Err(PlannerError::TypeMismatch {
        message: format!(
            "cannot cast type {} to {}",
            type_name(from),
            type_name(target)
        ),
        position,
    })
}

/// Coerces `expr` to `target` with an explicit `::` cast.
///
/// Explicit casts are permissive: the planner records the requested target
/// type and leaves validation to the executor's cast functions.
#[must_use]
pub fn coerce_explicit(expr: Expr, target: u32) -> Expr {
    coerce_explicit_typmod(expr, target, -1)
}

/// Coerces `expr` to `target` with an explicit cast carrying a type modifier.
///
/// When the expression already has the target type and there is no modifier,
/// no cast node is added.
#[must_use]
pub fn coerce_explicit_typmod(expr: Expr, target: u32, typmod: i32) -> Expr {
    if expr.expr_type() == target && typmod < 0 {
        expr
    } else {
        Expr::Cast {
            expr: Box::new(expr),
            target_type: target,
            typmod,
        }
    }
}

/// Coerces two operands to a common type and returns them with that type.
///
/// # Errors
///
/// Returns [`PlannerError::TypeMismatch`] when the types are incompatible.
pub fn coerce_pair(
    left: Expr,
    right: Expr,
    position: Option<usize>,
) -> Result<(Expr, Expr, u32), PlannerError> {
    let left_type = left.expr_type();
    let right_type = right.expr_type();
    let common = common_type(left_type, right_type).ok_or_else(|| PlannerError::TypeMismatch {
        message: format!(
            "operator does not exist: {} = {}",
            type_name(left_type),
            type_name(right_type)
        ),
        position,
    })?;
    let left = coerce_to(left, common, position)?;
    let right = coerce_to(right, common, position)?;
    Ok((left, right, common))
}

/// Builds a typed literal constant.
#[must_use]
pub fn const_expr(value: crate::query::ConstValue, const_type: u32) -> Expr {
    Expr::Const(Const { value, const_type })
}

/// Builds an untyped parameter.
#[must_use]
pub fn param_expr(number: u32) -> Expr {
    Expr::Param(Param {
        number,
        param_type: OID_UNKNOWN,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        OID_BPCHAR, OID_VARCHAR, can_coerce_implicit, coerce_pair, coerce_to, common_type,
        type_name,
    };
    use crate::query::{Const, ConstValue, Expr};
    use rusty_types::oid::{OID_BOOL, OID_INT2, OID_INT4, OID_INT8, OID_NUMERIC, OID_TEXT};

    fn int4(value: &str) -> Expr {
        Expr::Const(Const {
            value: ConstValue::Number(value.to_owned()),
            const_type: OID_INT4,
        })
    }

    #[test]
    fn names_and_promotions() {
        assert_eq!(type_name(OID_INT4), "integer");
        assert_eq!(type_name(OID_VARCHAR), "character varying");
        assert_eq!(common_type(OID_INT2, OID_INT8), Some(OID_INT8));
        assert_eq!(common_type(OID_INT4, OID_NUMERIC), Some(OID_NUMERIC));
        assert_eq!(common_type(OID_BPCHAR, OID_TEXT), Some(OID_TEXT));
        assert_eq!(common_type(OID_BOOL, OID_TEXT), None);
    }

    #[test]
    fn implicit_casts_are_directional() {
        assert!(can_coerce_implicit(OID_INT4, OID_INT8));
        assert!(!can_coerce_implicit(OID_INT8, OID_INT4));
        assert!(can_coerce_implicit(OID_UNKNOWN_PLACEHOLDER, OID_BOOL));
        assert!(can_coerce_implicit(OID_INT4, OID_NUMERIC));
    }

    const OID_UNKNOWN_PLACEHOLDER: u32 = super::OID_UNKNOWN;

    #[test]
    fn coerce_pair_assigns_unknown_literal_type() {
        let unknown = Expr::Const(Const {
            value: ConstValue::String("42".to_owned()),
            const_type: super::OID_UNKNOWN,
        });
        let (left, right, common) = coerce_pair(int4("7"), unknown, None).unwrap();
        assert_eq!(common, OID_INT4);
        assert_eq!(left.expr_type(), OID_INT4);
        assert_eq!(right.expr_type(), OID_INT4);
    }

    #[test]
    fn incompatible_pair_is_datatype_mismatch() {
        let err = coerce_pair(
            int4("7"),
            Expr::Const(Const {
                value: ConstValue::Boolean(true),
                const_type: OID_BOOL,
            }),
            Some(3),
        )
        .unwrap_err();
        assert_eq!(err.code(), "42804");
        assert_eq!(err.position(), Some(3));
    }

    #[test]
    fn coerce_to_rejects_narrowing() {
        let expr = Expr::Const(Const {
            value: ConstValue::Number("1".to_owned()),
            const_type: OID_INT8,
        });
        let err = coerce_to(expr, OID_INT4, None).unwrap_err();
        assert_eq!(err.code(), "42804");
    }
}
