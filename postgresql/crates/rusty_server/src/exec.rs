//! Constant expression evaluation for the executor.
//!
//! The executor understands only constant expressions: literals, arithmetic on
//! integers and numerics, string concatenation, comparisons, `IS NULL`, a few
//! casts, and a handful of session functions (`version()`,
//! `current_database()`, ...). Anything that would need a table, a planner or
//! parameters is rejected with SQLSTATE `0A000` (or `42883` for an unknown
//! function/operator) instead of being guessed at.

use std::cmp::Ordering;
use std::sync::OnceLock;

use rusty_funcs::{
    FuncError, JsonBehaviorKind, JsonFuncKind, Registry, ResolvedJsonOutcome, eval_json_function,
    resolve_json_outcome,
};
use rusty_regex::{
    Regex, RegexError, like_match_with_escape, like_to_regex_with_escape,
    similar_to_regex_with_escape,
};
use rusty_sql::ast::{
    AnyAllExpr, AnyAllRight, BinaryOp, CaseExpr, Expr, ExprKind, FunctionArg, Literal,
    Quantifier, SelectStmt, UnaryOp,
};
use rusty_types::bitstring::BitString;
use rusty_types::oid;
use rusty_types::typeio::TypeIo;
use rusty_types::{Datum, Numeric};

use crate::error::DbError;
use crate::state::SessionState;

/// An evaluated expression: a value plus the type OID to report on the wire.
#[derive(Clone, Debug, PartialEq)]
pub struct Value {
    /// The value, possibly `NULL`.
    pub datum: Datum,
    /// The PostgreSQL type OID of the value.
    pub type_oid: u32,
}

impl Value {
    /// A `NULL` of the given type.
    #[must_use]
    pub fn null(type_oid: u32) -> Self {
        Self {
            datum: Datum::Null,
            type_oid,
        }
    }

    /// Wraps a non-null `datum`, deriving its type OID.
    #[must_use]
    pub fn from_datum(datum: Datum) -> Self {
        let oid = datum.type_oid();
        Self {
            datum,
            type_oid: if oid == oid::OID_INVALID {
                oid::OID_TEXT
            } else {
                oid
            },
        }
    }
}

/// Evaluates `expr` against the session.
///
/// # Errors
///
/// Returns a [`DbError`] when the expression is not a supported constant
/// expression, when an operator or function is unknown, or when evaluation
/// fails (division by zero, numeric overflow, invalid cast, ...).
pub fn eval_expr(state: &SessionState, expr: &Expr) -> Result<Value, DbError> {
    match &expr.kind {
        ExprKind::Literal(literal) => eval_literal(literal),
        // The optional fractional-seconds precision is accepted by the parser
        // but not applied to the value, which keeps full microsecond precision.
        ExprKind::CurrentDate => eval_function(state, "current_date", &[]),
        ExprKind::CurrentTime(_) => eval_function(state, "current_time", &[]),
        ExprKind::CurrentTimestamp(_) => eval_function(state, "current_timestamp", &[]),
        ExprKind::LocalTime(_) => eval_function(state, "localtime", &[]),
        ExprKind::LocalTimestamp(_) => eval_function(state, "localtimestamp", &[]),
        ExprKind::ColumnRef(reference) => {
            if reference.parts.len() != 1 {
                return Err(DbError::undefined_column(
                    &reference
                        .parts
                        .iter()
                        .map(|part| part.value.as_str())
                        .collect::<Vec<_>>()
                        .join("."),
                ));
            }
            let name = reference.parts[0].value.as_str();
            match name {
                "current_user" | "user" => Ok(text(state.effective_user())),
                "session_user" | "system_user" => Ok(text(state.session_user())),
                "current_database" | "current_catalog" => Ok(text(state.database.clone())),
                "current_schema" => Ok(text("public".to_owned())),
                other => Err(DbError::undefined_column(other)),
            }
        }
        ExprKind::Parameter(index) => {
            let i = usize::try_from(*index).ok().and_then(|n| n.checked_sub(1)).unwrap_or(usize::MAX);
            let datum = state.params.get(i).cloned().unwrap_or(Datum::Null);
            Ok(Value::from_datum(datum))
        }
        ExprKind::Unary { op, expr } => eval_unary(op.clone(), eval_expr(state, expr)?),
        ExprKind::Binary { op, left, right } => {
            let left = eval_expr(state, left)?;
            let right = eval_expr(state, right)?;
            eval_binary(op, left, right)
        }
        ExprKind::IsNull { expr, negated } => {
            let value = eval_expr(state, expr)?;
            let is_null = value.datum.is_null();
            Ok(Value::from_datum(Datum::Bool(if *negated {
                !is_null
            } else {
                is_null
            })))
        }
        ExprKind::IsBool {
            expr,
            value,
            negated,
        } => {
            let evaluated = eval_expr(state, expr)?;
            let matches = match (&evaluated.datum, value) {
                (Datum::Null, _) => false,
                (Datum::Bool(actual), Some(expected)) => actual == expected,
                (Datum::Bool(actual), None) => !*actual,
                _ => {
                    return Err(operator_error("IS", &evaluated));
                }
            };
            Ok(Value::from_datum(Datum::Bool(if *negated {
                !matches
            } else {
                matches
            })))
        }
        ExprKind::IsJson {
            expr,
            negated,
            item_type,
            unique_keys,
        } => {
            let evaluated = eval_expr(state, expr)?;
            if !matches!(
                evaluated.type_oid,
                oid::OID_TEXT | oid::OID_JSON | oid::OID_JSONB | oid::OID_BYTEA
            ) {
                return Err(DbError::new(
                    crate::error::sqlstate::DATATYPE_MISMATCH,
                    format!(
                        "cannot use type {} in IS JSON predicate",
                        rusty_funcs::type_name(evaluated.type_oid)
                    ),
                ));
            }
            let item_type = match item_type {
                None | Some(rusty_sql::ast::JsonItemType::Value) => "value",
                Some(rusty_sql::ast::JsonItemType::Array) => "array",
                Some(rusty_sql::ast::JsonItemType::Object) => "object",
                Some(rusty_sql::ast::JsonItemType::Scalar) => "scalar",
            };
            let datum = registry()
                .call(
                    "pg_is_json",
                    &[
                        evaluated.datum,
                        Datum::Text(item_type.to_owned()),
                        Datum::Bool(*unique_keys),
                    ],
                )
                .map_err(function_error)?;
            let datum = match datum {
                Datum::Null => Datum::Null,
                Datum::Bool(flag) => Datum::Bool(flag != *negated),
                other => other,
            };
            Ok(Value::from_datum(datum))
        }
        ExprKind::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let left = eval_expr(state, left)?;
            let right = eval_expr(state, right)?;
            let distinct = match (left.datum.is_null(), right.datum.is_null()) {
                (true, true) => false,
                (true, false) | (false, true) => true,
                (false, false) => compare_values(&left.datum, &right.datum)? != Ordering::Equal,
            };
            Ok(Value::from_datum(Datum::Bool(if *negated {
                !distinct
            } else {
                distinct
            })))
        }
        ExprKind::Function(call) => {
            if call.distinct || call.star {
                return Err(DbError::feature_not_supported(
                    "DISTINCT/star function arguments",
                ));
            }
            if !call.order_by.is_empty() || call.filter.is_some() {
                return Err(DbError::feature_not_supported(
                    "ORDER BY/FILTER in a function call",
                ));
            }
            let name = call
                .name
                .last()
                .map(|ident| ident.value.as_str())
                .unwrap_or("");
            let resolved_args = if call
                .args
                .iter()
                .any(|arg| matches!(arg, FunctionArg::Named { .. }))
            {
                let Some(names) = rusty_funcs::function_arg_names(name) else {
                    return Err(DbError::new(
                        crate::error::sqlstate::UNDEFINED_FUNCTION,
                        format!("function {name}(...) does not exist"),
                    ));
                };
                match rusty_sql::ast::resolve_function_arguments(&call.args, names) {
                    Ok(Some(args)) => Some(args),
                    Ok(None) => None,
                    Err(rusty_sql::ast::FunctionArgError::DuplicateName(argument)) => {
                        return Err(DbError::new(
                            crate::error::sqlstate::SYNTAX_ERROR,
                            format!("argument name \"{argument}\" used more than once"),
                        ));
                    }
                    Err(rusty_sql::ast::FunctionArgError::PositionalAfterNamed) => {
                        return Err(DbError::new(
                            crate::error::sqlstate::SYNTAX_ERROR,
                            "positional argument cannot follow named argument",
                        ));
                    }
                    Err(_) => {
                        return Err(DbError::new(
                            crate::error::sqlstate::UNDEFINED_FUNCTION,
                            format!("function {name}(...) does not exist"),
                        ));
                    }
                }
            } else {
                None
            };
            let call_args = resolved_args.as_deref().unwrap_or(&call.args);
            let mut args = Vec::with_capacity(call_args.len());
            for arg in call_args {
                args.push(eval_expr(state, arg.expr())?);
            }
            eval_function(state, name, &args)
        }
        ExprKind::Cast { expr, type_name } => {
            let value = eval_expr(state, expr)?;
            let modifiers = type_modifiers(state, &type_name.modifiers)?;
            cast_value(value, &type_name.words, &modifiers)
        }
        ExprKind::Case(case) => eval_case(state, case),
        ExprKind::Coalesce(args) => eval_coalesce(state, args),
        ExprKind::NullIf { left, right } => eval_nullif(state, left, right),
        ExprKind::Greatest(args) => eval_extremum(state, args, true),
        ExprKind::Least(args) => eval_extremum(state, args, false),
        ExprKind::InList {
            expr,
            list,
            negated,
        } => eval_in_list(state, expr, list, *negated),
        ExprKind::Between {
            expr,
            low,
            high,
            negated,
            symmetric,
        } => eval_between(state, expr, low, high, *negated, *symmetric),
        ExprKind::Like {
            expr,
            pattern,
            escape,
            case_insensitive,
            similar,
            negated,
        } => eval_like(
            state,
            expr,
            pattern,
            escape.as_deref(),
            *case_insensitive,
            *similar,
            *negated,
        ),
        ExprKind::TypedLiteral(typed) => {
            let value = Value {
                datum: Datum::Text(typed.value.clone()),
                type_oid: oid::OID_TEXT,
            };
            let modifiers = type_modifiers(state, &typed.type_name.modifiers)?;
            cast_value(value, &typed.type_name.words, &modifiers)
        }
        ExprKind::Interval(interval) => eval_interval(&interval.value, &interval.fields),
        ExprKind::JsonFunction(function) => eval_sql_json_function(state, function),
        ExprKind::Subquery(select) => eval_scalar_subquery(state, select),
        ExprKind::Exists(select) => eval_exists_subquery(state, select),
        ExprKind::InSubquery {
            expr,
            subquery,
            negated,
        } => eval_in_subquery(state, expr, subquery, *negated),
        ExprKind::ArraySubquery(select) => eval_array_subquery(state, select),
        ExprKind::Array(items) => {
            let mut datums = Vec::with_capacity(items.len());
            let mut element_oid = None;
            for item in items {
                let value = eval_expr(state, item)?;
                if !value.datum.is_null() && element_oid.is_none() {
                    element_oid = Some(value.type_oid);
                }
                datums.push(value.datum);
            }
            let type_oid = element_oid
                .and_then(rusty_types::typeio::array_type_oid)
                .unwrap_or(oid::OID_TEXT_ARRAY);
            Ok(Value {
                datum: Datum::Array(datums),
                type_oid,
            })
        }
        ExprKind::Subscript {
            expr,
            lower,
            upper,
            is_slice,
        } => {
            let base = eval_expr(state, expr)?;
            let lower = lower
                .as_ref()
                .map(|item| eval_expr(state, item))
                .transpose()?;
            let upper = upper
                .as_ref()
                .map(|item| eval_expr(state, item))
                .transpose()?;
            eval_subscript(base, lower.as_ref(), upper.as_ref(), *is_slice)
        }
        ExprKind::AnyAll(any_all) => eval_any_all(state, any_all),
        ExprKind::Row(items) => {
            let mut datums = Vec::with_capacity(items.len());
            let mut element_oid = None;
            for item in items {
                let value = eval_expr(state, item)?;
                if !value.datum.is_null() && element_oid.is_none() {
                    element_oid = Some(value.type_oid);
                }
                datums.push(value.datum);
            }
            let type_oid = element_oid
                .and_then(rusty_types::typeio::array_type_oid)
                .unwrap_or(oid::OID_TEXT_ARRAY);
            Ok(Value {
                datum: Datum::Array(datums),
                type_oid,
            })
        }
        ExprKind::Nested(inner) => eval_expr(state, inner),
        ExprKind::Default => Err(DbError::new(
            crate::error::sqlstate::SYNTAX_ERROR,
            "DEFAULT is not allowed in this context",
        )),
        other => Err(DbError::feature_not_supported(&format!(
            "expression {}",
            expression_name(other)
        ))),
    }
}

/// Converts a SQL/JSON function kind from the AST.
fn sql_json_kind(kind: &rusty_sql::ast::JsonFunctionKind) -> JsonFuncKind {
    match kind {
        rusty_sql::ast::JsonFunctionKind::Exists => JsonFuncKind::Exists,
        rusty_sql::ast::JsonFunctionKind::Value => JsonFuncKind::Value,
        rusty_sql::ast::JsonFunctionKind::Query => JsonFuncKind::Query,
    }
}

/// Converts a SQL/JSON behavior kind from the AST.
fn sql_json_behavior_kind(kind: &rusty_sql::ast::JsonBehaviorKind) -> JsonBehaviorKind {
    match kind {
        rusty_sql::ast::JsonBehaviorKind::Error => JsonBehaviorKind::Error,
        rusty_sql::ast::JsonBehaviorKind::Null => JsonBehaviorKind::Null,
        rusty_sql::ast::JsonBehaviorKind::Default => JsonBehaviorKind::Default,
        rusty_sql::ast::JsonBehaviorKind::Empty => JsonBehaviorKind::Empty,
        rusty_sql::ast::JsonBehaviorKind::EmptyArray => JsonBehaviorKind::EmptyArray,
        rusty_sql::ast::JsonBehaviorKind::EmptyObject => JsonBehaviorKind::EmptyObject,
        rusty_sql::ast::JsonBehaviorKind::True => JsonBehaviorKind::True,
        rusty_sql::ast::JsonBehaviorKind::False => JsonBehaviorKind::False,
        rusty_sql::ast::JsonBehaviorKind::Unknown => JsonBehaviorKind::Unknown,
    }
}

/// Evaluates a `DEFAULT` expression of a SQL/JSON behavior.
fn eval_json_default(
    state: &SessionState,
    behavior: Option<&rusty_sql::ast::JsonBehavior>,
    result_type: u32,
) -> Result<Datum, DbError> {
    let Some(expr) = behavior.and_then(|behavior| behavior.expr.as_deref()) else {
        return Ok(Datum::Null);
    };
    let value = eval_expr(state, expr)?;
    if value.datum.is_null()
        || value.type_oid == result_type
        || result_type == oid::OID_INVALID
        || result_type == 705
        || result_type == rusty_funcs::OID_ANY
    {
        Ok(value.datum)
    } else {
        rusty_funcs::cast(&value.datum, result_type).map_err(function_error)
    }
}

/// Evaluates a SQL/JSON query function (`JSON_EXISTS`, `JSON_VALUE` or
/// `JSON_QUERY`) in a constant expression.
fn eval_sql_json_function(
    state: &SessionState,
    function: &rusty_sql::ast::JsonFunction,
) -> Result<Value, DbError> {
    let kind = sql_json_kind(&function.kind);
    let result_type = match kind {
        JsonFuncKind::Exists => oid::OID_BOOL,
        JsonFuncKind::Value | JsonFuncKind::Query => match &function.returning {
            Some(type_name) => cast_target_oid(&type_name.words).ok_or_else(|| {
                DbError::new(
                    "42704",
                    format!("type \"{}\" does not exist", type_name.words.join(" ")),
                )
            })?,
            None => kind.default_returning(),
        },
    };
    let context = eval_expr(state, &function.context)?;
    let path = eval_expr(state, &function.path)?;
    let outcome = eval_json_function(kind, &context.datum, &path.datum, result_type)
        .map_err(function_error)?;
    let empty_behavior = function
        .on_empty
        .as_ref()
        .map_or(JsonBehaviorKind::Null, |behavior| {
            sql_json_behavior_kind(&behavior.kind)
        });
    let default_error = match kind {
        JsonFuncKind::Exists => JsonBehaviorKind::False,
        JsonFuncKind::Value | JsonFuncKind::Query => JsonBehaviorKind::Null,
    };
    let error_behavior = function
        .on_error
        .as_ref()
        .map_or(default_error, |behavior| {
            sql_json_behavior_kind(&behavior.kind)
        });
    let datum = match resolve_json_outcome(outcome, empty_behavior, error_behavior, result_type)
        .map_err(function_error)?
    {
        ResolvedJsonOutcome::Value(value) => value,
        ResolvedJsonOutcome::DefaultEmpty => {
            eval_json_default(state, function.on_empty.as_ref(), result_type)?
        }
        ResolvedJsonOutcome::DefaultError => {
            eval_json_default(state, function.on_error.as_ref(), result_type)?
        }
    };
    Ok(Value {
        datum,
        type_oid: result_type,
    })
}

fn eval_literal(literal: &Literal) -> Result<Value, DbError> {
    match literal {
        Literal::Null => Ok(Value::null(oid::OID_TEXT)),
        Literal::Boolean(value) => Ok(Value::from_datum(Datum::Bool(*value))),
        Literal::String(value) => Ok(text(value.clone())),
        Literal::BitString(value) => BitString::parse(&format!("B'{value}'"))
            .map(|bits| Value::from_datum(Datum::Bit(bits)))
            .map_err(|error| DbError::new("22P02", error.to_string())),
        Literal::HexString(value) => BitString::parse(&format!("X'{value}'"))
            .map(|bits| Value::from_datum(Datum::Bit(bits)))
            .map_err(|error| DbError::new("22P02", error.to_string())),
        Literal::Number(text) => {
            if let Ok(value) = text.parse::<i32>() {
                return Ok(Value::from_datum(Datum::Int4(value)));
            }
            if let Ok(value) = text.parse::<i64>() {
                return Ok(Value::from_datum(Datum::Int8(value)));
            }
            match Numeric::parse(text) {
                Ok(value) => Ok(Value::from_datum(Datum::Numeric(value))),
                Err(error) => Err(DbError::new(
                    crate::error::sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
                    format!("invalid numeric literal \"{text}\": {error}"),
                )),
            }
        }
    }
}

fn eval_unary(op: UnaryOp, value: Value) -> Result<Value, DbError> {
    if value.datum.is_null() {
        return Ok(value);
    }
    match op {
        UnaryOp::Plus => match value.datum {
            Datum::Int2(_)
            | Datum::Int4(_)
            | Datum::Int8(_)
            | Datum::Numeric(_)
            | Datum::Float4(_)
            | Datum::Float8(_) => Ok(value),
            _ => Err(operator_error("+", &value)),
        },
        UnaryOp::Minus => match value.datum {
            Datum::Int2(number) => Ok(Value::from_datum(Datum::Int4(-i32::from(number)))),
            Datum::Int4(number) => match number.checked_neg() {
                Some(negated) => Ok(Value::from_datum(Datum::Int4(negated))),
                None => Ok(Value::from_datum(Datum::Int8(-i64::from(number)))),
            },
            Datum::Int8(number) => match number.checked_neg() {
                Some(negated) => Ok(Value::from_datum(Datum::Int8(negated))),
                None => negate_numeric(number),
            },
            Datum::Numeric(number) => negate_numeric_text(&number),
            Datum::Float4(number) => Ok(Value::from_datum(Datum::Float4(-number))),
            Datum::Float8(number) => Ok(Value::from_datum(Datum::Float8(-number))),
            _ => Err(operator_error("-", &value)),
        },
        UnaryOp::Not => match value.datum {
            Datum::Bool(flag) => Ok(Value::from_datum(Datum::Bool(!flag))),
            _ => Err(operator_error("NOT", &value)),
        },
        UnaryOp::Other(op) => match registry().call(&op, std::slice::from_ref(&value.datum)) {
            Ok(datum) => Ok(Value::from_datum(datum)),
            Err(FuncError::UndefinedFunction { .. }) => Err(operator_error(&op, &value)),
            Err(error) => Err(function_error(error)),
        },
    }
}

fn negate_numeric(number: i64) -> Result<Value, DbError> {
    let text = format!("-{number}");
    match Numeric::parse(&text) {
        Ok(value) => Ok(Value::from_datum(Datum::Numeric(value))),
        Err(_) => Err(numeric_overflow()),
    }
}

fn negate_numeric_text(number: &Numeric) -> Result<Value, DbError> {
    let text = format!("-{number}");
    match Numeric::parse(&text) {
        Ok(value) => Ok(Value::from_datum(Datum::Numeric(value))),
        Err(_) => Err(numeric_overflow()),
    }
}

fn eval_binary(op: &BinaryOp, left: Value, right: Value) -> Result<Value, DbError> {
    match op {
        BinaryOp::And | BinaryOp::Or => {
            let left = truth(&left)?;
            let right = truth(&right)?;
            let value = match op {
                BinaryOp::And => tri_and(left, right),
                _ => tri_or(left, right),
            };
            Ok(tri_bool(value))
        }
        BinaryOp::Eq
        | BinaryOp::NotEq
        | BinaryOp::Lt
        | BinaryOp::LtEq
        | BinaryOp::Gt
        | BinaryOp::GtEq => {
            if left.datum.is_null() || right.datum.is_null() {
                return Ok(Value::null(oid::OID_BOOL));
            }
            let ordering = compare_values(&left.datum, &right.datum)?;
            let result = match op {
                BinaryOp::Eq => ordering == Ordering::Equal,
                BinaryOp::NotEq => ordering != Ordering::Equal,
                BinaryOp::Lt => ordering == Ordering::Less,
                BinaryOp::LtEq => ordering != Ordering::Greater,
                BinaryOp::Gt => ordering == Ordering::Greater,
                _ => ordering != Ordering::Less,
            };
            Ok(Value::from_datum(Datum::Bool(result)))
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            let non_numeric = as_i64(&left.datum).is_none() && as_numeric(&left.datum).is_none()
                || as_i64(&right.datum).is_none() && as_numeric(&right.datum).is_none();
            if non_numeric {
                let datums = [left.datum.clone(), right.datum.clone()];
                if let Ok(datum) = registry().call(operator_symbol(op), &datums) {
                    return Ok(Value::from_datum(datum));
                }
            }
            arithmetic(op, left, right)
        }
        BinaryOp::Exp => {
            let numeric = (matches!(left.datum, Datum::Numeric(_))
                || matches!(right.datum, Datum::Numeric(_)))
                && !matches!(left.datum, Datum::Float4(_) | Datum::Float8(_))
                && !matches!(right.datum, Datum::Float4(_) | Datum::Float8(_));
            let target = if numeric {
                oid::OID_NUMERIC
            } else {
                oid::OID_FLOAT8
            };
            if left.datum.is_null() || right.datum.is_null() {
                return Ok(Value::null(target));
            }
            let left_datum = if left.datum.type_oid() == target {
                left.datum
            } else {
                rusty_funcs::cast(&left.datum, target).map_err(function_error)?
            };
            let right_datum = if right.datum.type_oid() == target {
                right.datum
            } else {
                rusty_funcs::cast(&right.datum, target).map_err(function_error)?
            };
            let result = registry()
                .call("power", &[left_datum, right_datum])
                .map_err(function_error)?;
            Ok(Value::from_datum(result))
        }
        BinaryOp::Other(operator) => {
            let datums = [left.datum.clone(), right.datum.clone()];
            match registry().call(operator, &datums) {
                Ok(datum) => Ok(Value::from_datum(datum)),
                Err(FuncError::UndefinedFunction { .. }) if operator == "||" => {
                    if left.datum.is_null() || right.datum.is_null() {
                        return Ok(Value::null(oid::OID_TEXT));
                    }
                    Ok(text(format!("{}{}", left.datum, right.datum)))
                }
                Err(FuncError::UndefinedFunction { .. }) => Err(DbError::new(
                    crate::error::sqlstate::UNDEFINED_FUNCTION,
                    format!(
                        "operator does not exist: {} {} {}",
                        left.datum.type_name(),
                        operator,
                        right.datum.type_name()
                    ),
                )),
                Err(error) => Err(function_error(error)),
            }
        }
        other => Err(DbError::new(
            crate::error::sqlstate::UNDEFINED_FUNCTION,
            format!("operator {other:?} is not supported yet"),
        )),
    }
}

/// The shared built-in function registry used by constant expressions.
fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::bootstrap)
}

/// Converts a function error into a server error with its SQLSTATE.
fn function_error(error: FuncError) -> DbError {
    DbError::new(error.sqlstate(), error.to_string())
}

/// Reads a value as a SQL boolean, preserving `NULL` as `None`.
fn truth(value: &Value) -> Result<Option<bool>, DbError> {
    match &value.datum {
        Datum::Bool(flag) => Ok(Some(*flag)),
        Datum::Null => Ok(None),
        _ => Err(operator_error("boolean", value)),
    }
}

/// Wraps a three-valued truth result as a boolean [`Value`].
fn tri_bool(value: Option<bool>) -> Value {
    match value {
        Some(flag) => Value::from_datum(Datum::Bool(flag)),
        None => Value::null(oid::OID_BOOL),
    }
}

/// SQL three-valued `NOT`.
fn tri_not(value: Option<bool>) -> Option<bool> {
    value.map(|flag| !flag)
}

/// SQL three-valued `AND`.
fn tri_and(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// SQL three-valued `OR`.
fn tri_or(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// Evaluates a `CASE` expression with simple and searched forms.
fn eval_case(state: &SessionState, case: &CaseExpr) -> Result<Value, DbError> {
    if let Some(operand) = &case.operand {
        let operand = eval_expr(state, operand)?;
        for when in &case.whens {
            let condition = eval_expr(state, &when.condition)?;
            if operand.datum.is_null() || condition.datum.is_null() {
                continue;
            }
            if compare_values(&operand.datum, &condition.datum)? == Ordering::Equal {
                return eval_expr(state, &when.result);
            }
        }
    } else {
        for when in &case.whens {
            let condition = eval_expr(state, &when.condition)?;
            if truth(&condition)? == Some(true) {
                return eval_expr(state, &when.result);
            }
        }
    }
    match &case.else_result {
        Some(result) => eval_expr(state, result),
        None => Ok(Value::null(oid::OID_TEXT)),
    }
}

/// Evaluates `COALESCE(...)`, returning the first non-null argument.
fn eval_coalesce(state: &SessionState, args: &[Expr]) -> Result<Value, DbError> {
    let mut last_type = oid::OID_TEXT;
    for arg in args {
        let value = eval_expr(state, arg)?;
        last_type = value.type_oid;
        if !value.datum.is_null() {
            return Ok(value);
        }
    }
    Ok(Value::null(last_type))
}

/// Evaluates `NULLIF(left, right)`.
fn eval_nullif(state: &SessionState, left: &Expr, right: &Expr) -> Result<Value, DbError> {
    let left = eval_expr(state, left)?;
    let right = eval_expr(state, right)?;
    if left.datum.is_null() || right.datum.is_null() {
        return Ok(left);
    }
    if compare_values(&left.datum, &right.datum)? == Ordering::Equal {
        Ok(Value::null(left.type_oid))
    } else {
        Ok(left)
    }
}

/// Evaluates `GREATEST(...)` or `LEAST(...)`, ignoring `NULL` inputs.
fn eval_extremum(state: &SessionState, args: &[Expr], greatest: bool) -> Result<Value, DbError> {
    let mut selected: Option<Value> = None;
    let mut null_type = oid::OID_TEXT;
    for arg in args {
        let value = eval_expr(state, arg)?;
        if value.datum.is_null() {
            null_type = value.type_oid;
            continue;
        }
        if let Some(current) = &selected {
            let ordering = compare_values(&value.datum, &current.datum)?;
            let replace = if greatest {
                ordering == Ordering::Greater
            } else {
                ordering == Ordering::Less
            };
            if !replace {
                continue;
            }
        }
        selected = Some(value);
    }
    Ok(selected.unwrap_or_else(|| Value::null(null_type)))
}

/// Evaluates `expr [NOT] IN (value, ...)` with SQL three-valued logic.
fn eval_in_list(
    state: &SessionState,
    expr: &Expr,
    list: &[Expr],
    negated: bool,
) -> Result<Value, DbError> {
    let left = eval_expr(state, expr)?;
    let mut matched = false;
    let mut has_null = false;
    for item in list {
        let right = eval_expr(state, item)?;
        if left.datum.is_null() || right.datum.is_null() {
            has_null = true;
            continue;
        }
        if compare_values(&left.datum, &right.datum)? == Ordering::Equal {
            matched = true;
        }
    }
    let result = if matched {
        Some(true)
    } else if has_null {
        None
    } else {
        Some(false)
    };
    let result = if negated { tri_not(result) } else { result };
    Ok(tri_bool(result))
}

/// Compares two values, returning `None` when either operand is `NULL`.
fn sql_compare(
    left: &Value,
    right: &Value,
    predicate: impl Fn(Ordering) -> bool,
) -> Result<Option<bool>, DbError> {
    if left.datum.is_null() || right.datum.is_null() {
        return Ok(None);
    }
    Ok(Some(predicate(compare_values(&left.datum, &right.datum)?)))
}

/// Evaluates `expr [NOT] BETWEEN [SYMMETRIC|ASYMMETRIC] low AND high`.
fn eval_between(
    state: &SessionState,
    expr: &Expr,
    low: &Expr,
    high: &Expr,
    negated: bool,
    symmetric: bool,
) -> Result<Value, DbError> {
    let value = eval_expr(state, expr)?;
    let low = eval_expr(state, low)?;
    let high = eval_expr(state, high)?;
    let ge_low = sql_compare(&value, &low, |ordering| ordering != Ordering::Less)?;
    let le_high = sql_compare(&value, &high, |ordering| ordering != Ordering::Greater)?;
    let result = if symmetric {
        let ge_high = sql_compare(&value, &high, |ordering| ordering != Ordering::Less)?;
        let le_low = sql_compare(&value, &low, |ordering| ordering != Ordering::Greater)?;
        tri_or(tri_and(ge_low, le_high), tri_and(ge_high, le_low))
    } else {
        tri_and(ge_low, le_high)
    };
    let result = if negated { tri_not(result) } else { result };
    Ok(tri_bool(result))
}

/// Evaluates `expr op ANY/ALL (array)` with three-valued NULL semantics.
fn eval_any_all(state: &SessionState, any_all: &AnyAllExpr) -> Result<Value, DbError> {
    let comparison = match &any_all.op {
        BinaryOp::Eq => "eq",
        BinaryOp::NotEq => "ne",
        BinaryOp::Lt => "lt",
        BinaryOp::LtEq => "le",
        BinaryOp::Gt => "gt",
        BinaryOp::GtEq => "ge",
        BinaryOp::Like => "textlike",
        BinaryOp::NotLike => "textnlike",
        BinaryOp::ILike => "texticlike",
        BinaryOp::NotILike => "texticnlike",
        BinaryOp::SimilarTo => "similar_to",
        BinaryOp::NotSimilarTo => "notsimilar_to",
        BinaryOp::Other(symbol) => match symbol.as_str() {
            "~" => "textregexeq",
            "~*" => "texticregexeq",
            "!~" => "textregexne",
            "!~*" => "texticregexne",
            _ => {
                return Err(DbError::new(
                    "42804",
                    format!("operator Other({symbol:?}) is not a comparison"),
                ));
            }
        },
        other => {
            return Err(DbError::new(
                "42804",
                format!("operator {other:?} is not a comparison"),
            ));
        }
    };
    let all = match any_all.quantifier {
        Quantifier::Any | Quantifier::Some => false,
        Quantifier::All => true,
    };
    let left = eval_expr(state, &any_all.left)?;
    let right = match &any_all.right {
        AnyAllRight::Array(array) => eval_expr(state, array)?,
        AnyAllRight::Subquery(_) => {
            return Err(DbError::feature_not_supported(
                "ANY/ALL with a subquery",
            ));
        }
    };
    if right.datum.is_null() {
        return Ok(Value::null(oid::OID_BOOL));
    }
    let elements = match right.datum {
        Datum::Array(elements) => elements,
        other => {
            return Err(DbError::new(
                "42809",
                format!("ANY/ALL expects an array, got {}", other.type_name()),
            ));
        }
    };
    let mut saw_null = false;
    for element in elements {
        match registry().call(comparison, &[left.datum.clone(), element]) {
            Ok(Datum::Bool(true)) => {
                if !all {
                    return Ok(Value::from_datum(Datum::Bool(true)));
                }
            }
            Ok(Datum::Bool(false)) => {
                if all {
                    return Ok(Value::from_datum(Datum::Bool(false)));
                }
            }
            Ok(Datum::Null) => saw_null = true,
            Ok(other) => {
                return Err(DbError::new(
                    "42804",
                    format!(
                        "comparison returned {} instead of boolean",
                        other.type_name()
                    ),
                ));
            }
            Err(error) => return Err(function_error(error)),
        }
    }
    if saw_null {
        Ok(Value::null(oid::OID_BOOL))
    } else {
        Ok(Value::from_datum(Datum::Bool(all)))
    }
}

/// Evaluates `LIKE`, `ILIKE` and `SIMILAR TO` with optional `ESCAPE`.
fn eval_like(
    state: &SessionState,
    expr: &Expr,
    pattern: &Expr,
    escape: Option<&Expr>,
    case_insensitive: bool,
    similar: bool,
    negated: bool,
) -> Result<Value, DbError> {
    let text = eval_expr(state, expr)?;
    let pattern = eval_expr(state, pattern)?;
    let escape_char = match escape {
        Some(escape) => {
            let value = eval_expr(state, escape)?;
            match &value.datum {
                Datum::Null => return Ok(Value::null(oid::OID_BOOL)),
                Datum::Text(text) => {
                    let mut characters = text.chars();
                    match (characters.next(), characters.next()) {
                        (None, _) => None,
                        (Some(character), None) => Some(character),
                        _ => {
                            return Err(DbError::new(
                                crate::error::sqlstate::INVALID_PARAMETER_VALUE,
                                "invalid escape string",
                            ));
                        }
                    }
                }
                _ => return Err(operator_error("LIKE", &value)),
            }
        }
        None => Some('\\'),
    };
    if text.datum.is_null() || pattern.datum.is_null() {
        return Ok(Value::null(oid::OID_BOOL));
    }
    let Datum::Text(text) = &text.datum else {
        return Err(operator_error(if similar { "SIMILAR TO" } else { "LIKE" }, &text));
    };
    let Datum::Text(pattern) = &pattern.datum else {
        return Err(operator_error(
            if similar { "SIMILAR TO" } else { "LIKE" },
            &pattern,
        ));
    };
    if let Some(escape_char) = escape_char {
        let mut characters = pattern.chars();
        while let Some(character) = characters.next() {
            if character == escape_char && characters.next().is_none() {
                return Err(DbError::new(
                    "22025",
                    if similar {
                        "SIMILAR TO pattern must not end with escape character"
                    } else {
                        "LIKE pattern must not end with escape character"
                    },
                ));
            }
        }
    }
    let matched = if similar {
        let source =
            similar_to_regex_with_escape(pattern, escape_char).map_err(pattern_error)?;
        Regex::new(&source).map_err(regex_compile_error)?.is_match(text)
    } else if case_insensitive {
        let source = like_to_regex_with_escape(pattern, escape_char).map_err(pattern_error)?;
        Regex::new_with_flags(&source, true)
            .map_err(regex_compile_error)?
            .is_match(text)
    } else {
        like_match_with_escape(pattern, text, escape_char)
    };
    let matched = if negated { !matched } else { matched };
    Ok(Value::from_datum(Datum::Bool(matched)))
}

/// Converts a pattern-translation error into a server error.
fn pattern_error(error: RegexError) -> DbError {
    match error {
        RegexError::Parse(_) => DbError::new(
            "22025",
            "LIKE pattern must not end with escape character",
        ),
        other => DbError::new("2201B", other.to_string()),
    }
}

/// Converts a regular-expression compilation error into a server error.
fn regex_compile_error(error: RegexError) -> DbError {
    DbError::new("2201B", error.to_string())
}

/// Evaluates an `INTERVAL` literal, applying any trailing field names.
fn eval_interval(value: &str, fields: &[String]) -> Result<Value, DbError> {
    let mut candidates = Vec::new();
    if fields.is_empty() {
        candidates.push(value.to_owned());
    } else if fields.len() == 1 {
        candidates.push(format!("{} {}", value, fields[0]));
    } else {
        // `INTERVAL '1 02:03:04' DAY TO SECOND` and similar ranges: attach
        // the leading field to the first token and keep the time field.
        let words: Vec<&str> = value.split_whitespace().collect();
        if words.len() > 1 && words[1].contains(':') {
            candidates.push(format!("{} {} {}", words[0], fields[0], words[1..].join(" ")));
        } else if value.contains(':') {
            candidates.push(value.to_owned());
        } else {
            candidates.push(format!("{} {}", value, fields[0]));
        }
        candidates.push(format!("{} {}", value, fields.join(" ")));
    }
    candidates.push(value.to_owned());
    let mut last_error = None;
    for candidate in candidates {
        match TypeIo::from_text(oid::OID_INTERVAL, &candidate) {
            Ok(datum) => return Ok(Value::from_datum(datum)),
            Err(error) => last_error = Some(error),
        }
    }
    let error = last_error.expect("at least one interval candidate");
    Err(DbError::new(error.sqlstate(), error.message().to_owned()))
}

/// Evaluates a constant scalar subquery.
fn eval_scalar_subquery(state: &SessionState, select: &SelectStmt) -> Result<Value, DbError> {
    let targets = evaluate_subquery(state, select)?;
    if targets.len() != 1 {
        return Err(DbError::new(
            crate::error::sqlstate::SYNTAX_ERROR,
            "subquery must return only one column",
        ));
    }
    Ok(targets.into_iter().next().map(|(_, value)| value).unwrap_or_else(|| Value::null(oid::OID_TEXT)))
}

/// Evaluates a constant `EXISTS (subquery)`.
fn eval_exists_subquery(state: &SessionState, select: &SelectStmt) -> Result<Value, DbError> {
    let targets = evaluate_subquery(state, select)?;
    Ok(Value::from_datum(Datum::Bool(!targets.is_empty())))
}

/// Evaluates `expr [NOT] IN (subquery)` with SQL three-valued logic.
fn eval_in_subquery(
    state: &SessionState,
    expr: &Expr,
    select: &SelectStmt,
    negated: bool,
) -> Result<Value, DbError> {
    let left = eval_expr(state, expr)?;
    let targets = evaluate_subquery(state, select)?;
    if targets.len() != 1 {
        return Err(DbError::new(
            crate::error::sqlstate::SYNTAX_ERROR,
            "subquery has too many columns",
        ));
    }
    let mut matched = false;
    let mut has_null = false;
    for (_, right) in &targets {
        if left.datum.is_null() || right.datum.is_null() {
            has_null = true;
            continue;
        }
        if compare_values(&left.datum, &right.datum)? == Ordering::Equal {
            matched = true;
        }
    }
    let result = if matched {
        Some(true)
    } else if has_null {
        None
    } else {
        Some(false)
    };
    let result = if negated { tri_not(result) } else { result };
    Ok(tri_bool(result))
}

/// Evaluates an array subscript or slice on a constant array value.
fn eval_subscript(
    base: Value,
    lower: Option<&Value>,
    upper: Option<&Value>,
    is_slice: bool,
) -> Result<Value, DbError> {
    let element_oid = rusty_types::typeio::array_element_oid(base.type_oid);
    let result_type = if is_slice {
        base.type_oid
    } else {
        element_oid.unwrap_or(base.type_oid)
    };
    if base.datum.is_null() {
        return Ok(Value::null(result_type));
    }
    let Datum::Array(values) = base.datum else {
        return Err(DbError::new(
            "42804",
            format!("cannot subscript type {}", base.datum.type_name()),
        ));
    };
    let index = |value: Option<&Value>| -> Result<Option<i64>, DbError> {
        match value {
            Some(value) => subscript_index(&value.datum),
            None => Ok(Some(0)),
        }
    };
    if is_slice {
        let start = match lower {
            Some(_) => match index(lower)? {
                Some(index) => index,
                None => return Ok(Value::null(result_type)),
            },
            None => 1,
        };
        let end = match upper {
            Some(_) => match index(upper)? {
                Some(index) => index,
                None => return Ok(Value::null(result_type)),
            },
            None => values.len() as i64,
        };
        let start = start.max(1);
        let end = end.min(values.len() as i64);
        let slice = if start > end {
            Vec::new()
        } else {
            values[(start - 1) as usize..end as usize].to_vec()
        };
        Ok(Value {
            datum: Datum::Array(slice),
            type_oid: result_type,
        })
    } else {
        let position = match lower {
            Some(_) => index(lower)?,
            None => Some(1),
        };
        match position {
            Some(position) if position >= 1 && position <= values.len() as i64 => {
                let value = values[(position - 1) as usize].clone();
                if value.is_null() {
                    Ok(Value::null(result_type))
                } else {
                    Ok(Value::from_datum(value))
                }
            }
            _ => Ok(Value::null(result_type)),
        }
    }
}

/// Extracts an integer array subscript from a datum.
fn subscript_index(value: &Datum) -> Result<Option<i64>, DbError> {
    match value {
        Datum::Null => Ok(None),
        Datum::Int2(value) => Ok(Some(i64::from(*value))),
        Datum::Int4(value) => Ok(Some(i64::from(*value))),
        Datum::Int8(value) => Ok(Some(*value)),
        Datum::Oid(value) => Ok(Some(i64::from(*value))),
        other => Err(DbError::new(
            "42804",
            format!(
                "array subscript must be an integer, got {}",
                other.type_name()
            ),
        )),
    }
}

/// Evaluates `ARRAY(SELECT ...)` for a constant subquery.
fn eval_array_subquery(state: &SessionState, select: &SelectStmt) -> Result<Value, DbError> {
    let targets = evaluate_subquery(state, select)?;
    if targets.len() != 1 {
        return Err(DbError::new(
            crate::error::sqlstate::SYNTAX_ERROR,
            "subquery must return only one column",
        ));
    }
    let value = targets.into_iter().next().map(|(_, value)| value);
    let (datums, element_oid) = match value {
        Some(value) if !value.datum.is_null() => (vec![value.datum], Some(value.type_oid)),
        Some(value) => (vec![value.datum], None),
        None => (Vec::new(), None),
    };
    let type_oid = element_oid
        .and_then(rusty_types::typeio::array_type_oid)
        .unwrap_or(oid::OID_TEXT_ARRAY);
    Ok(Value {
        datum: Datum::Array(datums),
        type_oid,
    })
}

/// Evaluates a constant subquery, rejecting clauses that need a query executor.
fn evaluate_subquery(
    state: &SessionState,
    select: &SelectStmt,
) -> Result<Vec<(String, Value)>, DbError> {
    if select.with.is_some() {
        return Err(DbError::feature_not_supported("WITH in a subquery"));
    }
    if select.fetch.is_some() {
        return Err(DbError::feature_not_supported("FETCH in a subquery"));
    }
    if !select.locking.is_empty() {
        return Err(DbError::feature_not_supported("row locking in a subquery"));
    }
    crate::dispatch::evaluate_select(state, select)
}

/// Promotes an integer datum to `i64`, if it is one.
fn as_i64(datum: &Datum) -> Option<i64> {
    match datum {
        Datum::Int2(value) => Some(i64::from(*value)),
        Datum::Int4(value) => Some(i64::from(*value)),
        Datum::Int8(value) => Some(*value),
        _ => None,
    }
}

/// Converts an integer or numeric datum to [`Numeric`].
fn as_numeric(datum: &Datum) -> Option<Numeric> {
    match datum {
        Datum::Int2(value) => Some(Numeric::from_i64(i64::from(*value))),
        Datum::Int4(value) => Some(Numeric::from_i64(i64::from(*value))),
        Datum::Int8(value) => Some(Numeric::from_i64(*value)),
        Datum::Numeric(value) => Some(value.clone()),
        _ => None,
    }
}

/// Interprets a datum as an object OID.
fn as_oid(datum: &Datum) -> Option<u32> {
    match datum {
        Datum::Oid(value) => Some(*value),
        Datum::Int4(value) => u32::try_from(*value).ok(),
        Datum::Int8(value) => u32::try_from(*value).ok(),
        _ => None,
    }
}

fn arithmetic(op: &BinaryOp, left: Value, right: Value) -> Result<Value, DbError> {
    if left.datum.is_null() || right.datum.is_null() {
        let type_oid = if left.datum.is_null() {
            right.type_oid
        } else {
            left.type_oid
        };
        return Ok(Value::null(type_oid));
    }

    if let (Some(a), Some(b)) = (as_i64(&left.datum), as_i64(&right.datum)) {
        let both_int4 = matches!(left.datum, Datum::Int2(_) | Datum::Int4(_))
            && matches!(right.datum, Datum::Int2(_) | Datum::Int4(_));
        if both_int4 {
            let a = i32::try_from(a).map_err(|_| numeric_overflow())?;
            let b = i32::try_from(b).map_err(|_| numeric_overflow())?;
            let value = int4_arithmetic(op, a, b)?;
            return Ok(Value::from_datum(Datum::Int4(value)));
        }
        let value = int8_arithmetic(op, a, b)?;
        return Ok(Value::from_datum(Datum::Int8(value)));
    }

    if let (Some(a), Some(b)) = (as_numeric(&left.datum), as_numeric(&right.datum)) {
        let value = numeric_arithmetic(op, &a, &b)?;
        return Ok(Value::from_datum(Datum::Numeric(value)));
    }

    Err(DbError::new(
        crate::error::sqlstate::UNDEFINED_FUNCTION,
        format!(
            "operator does not exist: {} {} {}",
            left.datum.type_name(),
            operator_symbol(op),
            right.datum.type_name()
        ),
    ))
}

fn int4_arithmetic(op: &BinaryOp, a: i32, b: i32) -> Result<i32, DbError> {
    if matches!(op, BinaryOp::Div | BinaryOp::Mod) && b == 0 {
        return Err(division_by_zero());
    }
    let result = match op {
        BinaryOp::Add => a.checked_add(b),
        BinaryOp::Sub => a.checked_sub(b),
        BinaryOp::Mul => a.checked_mul(b),
        BinaryOp::Div => a.checked_div(b),
        BinaryOp::Mod => a.checked_rem(b),
        _ => None,
    };
    result.ok_or_else(numeric_overflow)
}

fn int8_arithmetic(op: &BinaryOp, a: i64, b: i64) -> Result<i64, DbError> {
    if matches!(op, BinaryOp::Div | BinaryOp::Mod) && b == 0 {
        return Err(division_by_zero());
    }
    let result = match op {
        BinaryOp::Add => a.checked_add(b),
        BinaryOp::Sub => a.checked_sub(b),
        BinaryOp::Mul => a.checked_mul(b),
        BinaryOp::Div => a.checked_div(b),
        BinaryOp::Mod => a.checked_rem(b),
        _ => None,
    };
    result.ok_or_else(numeric_overflow)
}

fn numeric_arithmetic(op: &BinaryOp, a: &Numeric, b: &Numeric) -> Result<Numeric, DbError> {
    match op {
        BinaryOp::Add => numeric_add(a, b, false),
        BinaryOp::Sub => numeric_add(a, b, true),
        BinaryOp::Mul => numeric_mul(a, b),
        BinaryOp::Div | BinaryOp::Mod => {
            let name = if matches!(op, BinaryOp::Div) {
                "numeric_div"
            } else {
                "numeric_mod"
            };
            let args = [
                Datum::Numeric(a.clone()),
                Datum::Numeric(b.clone()),
            ];
            match registry().call(name, &args).map_err(function_error)? {
                Datum::Numeric(value) => Ok(value),
                _ => Err(operator_error(operator_symbol(op), &Value::from_datum(args[0].clone()))),
            }
        }
        _ => Err(DbError::feature_not_supported("numeric operator")),
    }
}

fn rescale(coefficient: i128, by: i16) -> Result<i128, DbError> {
    let factor = 10i128
        .checked_pow(u32::try_from(by).map_err(|_| numeric_overflow())?)
        .ok_or_else(numeric_overflow)?;
    coefficient.checked_mul(factor).ok_or_else(numeric_overflow)
}

fn numeric_add(a: &Numeric, b: &Numeric, subtract: bool) -> Result<Numeric, DbError> {
    let scale = a.scale().max(b.scale());
    let ac = rescale(a.coefficient(), scale - a.scale())?;
    let bc = rescale(b.coefficient(), scale - b.scale())?;
    let coefficient = if subtract {
        ac.checked_sub(bc)
    } else {
        ac.checked_add(bc)
    }
    .ok_or_else(numeric_overflow)?;
    Numeric::new(coefficient, scale).map_err(|_| numeric_overflow())
}

fn numeric_mul(a: &Numeric, b: &Numeric) -> Result<Numeric, DbError> {
    let scale = a
        .scale()
        .checked_add(b.scale())
        .ok_or_else(numeric_overflow)?;
    let coefficient = a
        .coefficient()
        .checked_mul(b.coefficient())
        .ok_or_else(numeric_overflow)?;
    Numeric::new(coefficient, scale).map_err(|_| numeric_overflow())
}

fn compare_values(left: &Datum, right: &Datum) -> Result<Ordering, DbError> {
    match (left, right) {
        (Datum::Bool(a), Datum::Bool(b)) => Ok(a.cmp(b)),
        (Datum::Text(a), Datum::Text(b)) => Ok(a.cmp(b)),
        (Datum::Json(a), Datum::Json(b)) | (Datum::Jsonb(a), Datum::Jsonb(b)) => Ok(a.cmp(b)),
        _ => {
            if let (Some(a), Some(b)) = (as_numeric(left), as_numeric(right)) {
                return numeric_compare(&a, &b);
            }
            let left_value = left.clone();
            let right_value = right.clone();
            if matches!(
                registry().call("lt", &[left_value.clone(), right_value.clone()]),
                Ok(Datum::Bool(true))
            ) {
                return Ok(Ordering::Less);
            }
            if matches!(
                registry().call("gt", &[left_value.clone(), right_value.clone()]),
                Ok(Datum::Bool(true))
            ) {
                return Ok(Ordering::Greater);
            }
            if matches!(
                registry().call("eq", &[left_value, right_value]),
                Ok(Datum::Bool(true))
            ) {
                return Ok(Ordering::Equal);
            }
            Err(DbError::new(
                crate::error::sqlstate::UNDEFINED_FUNCTION,
                format!(
                    "operator does not exist: {} = {}",
                    left.type_name(),
                    right.type_name()
                ),
            ))
        }
    }
}

fn numeric_compare(a: &Numeric, b: &Numeric) -> Result<Ordering, DbError> {
    let scale = a.scale().max(b.scale());
    let maybe = (|| {
        let ac = rescale(a.coefficient(), scale - a.scale()).ok()?;
        let bc = rescale(b.coefficient(), scale - b.scale()).ok()?;
        Some(ac.cmp(&bc))
    })();
    if let Some(ordering) = maybe {
        return Ok(ordering);
    }
    // Extremely large values: fall back to floating point rather than lie.
    let left = a.coefficient() as f64 / 10f64.powi(i32::from(a.scale()));
    let right = b.coefficient() as f64 / 10f64.powi(i32::from(b.scale()));
    left.partial_cmp(&right).ok_or_else(|| {
        DbError::new(
            crate::error::sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
            "numeric comparison is out of range",
        )
    })
}

fn eval_function(state: &SessionState, name: &str, args: &[Value]) -> Result<Value, DbError> {
    let started = std::time::Instant::now();
    let result = eval_function_inner(state, name, args);
    if let Some(stats) = state.stats() {
        stats.record_function(name, started.elapsed());
    }
    result
}

fn comment_class_oid(name: &str) -> Option<u32> {
    match name {
        "pg_class" => Some(rusty_catalog::PG_CLASS_RELATION.value()),
        "pg_namespace" => Some(rusty_catalog::PG_NAMESPACE_RELATION.value()),
        "pg_type" => Some(rusty_catalog::PG_TYPE_RELATION.value()),
        "pg_proc" => Some(rusty_catalog::PG_PROC_RELATION.value()),
        "pg_database" => Some(rusty_catalog::PG_DATABASE_RELATION.value()),
        "pg_authid" => Some(rusty_catalog::PG_AUTHID_RELATION.value()),
        "pg_language" => Some(rusty_catalog::PG_LANGUAGE_RELATION.value()),
        "pg_constraint" => Some(rusty_catalog::PG_CONSTRAINT_RELATION.value()),
        "pg_trigger" => Some(rusty_catalog::PG_TRIGGER_RELATION.value()),
        "pg_rewrite" => Some(rusty_catalog::PG_REWRITE_RELATION.value()),
        _ => None,
    }
}

fn lookup_comment(state: &SessionState, classoid: u32, objoid: u32, objsubid: i32) -> Option<String> {
    let dir = state.data_dir.as_ref()?;
    let ddl = crate::ddl::read_ddl_state(&dir.join("global").join(crate::ddl::DDL_FILE)).ok()?;
    ddl.comments.get(&(classoid, objoid, objsubid)).cloned()
}

fn arg_oid(value: &Value) -> Option<u32> {
    match &value.datum {
        Datum::Oid(v) => Some(*v),
        Datum::Int4(v) if *v >= 0 => Some(*v as u32),
        Datum::Int8(v) if *v >= 0 => Some(*v as u32),
        _ => None,
    }
}

fn eval_function_inner(state: &SessionState, name: &str, args: &[Value]) -> Result<Value, DbError> {
    match name {
        "obj_description" => {
            if args.len() != 1 && args.len() != 2 {
                return Err(DbError::new(
                    crate::error::sqlstate::UNDEFINED_FUNCTION,
                    format!("function {name}() does not exist"),
                ));
            }
            if matches!(args[0].datum, Datum::Null) {
                return Ok(Value::null(oid::OID_TEXT));
            }
            let Some(oid) = arg_oid(&args[0]) else {
                return Err(DbError::new(
                    "42804",
                    "obj_description expects oid argument",
                ));
            };
            let classoid = if args.len() == 2 {
                match &args[1].datum {
                    Datum::Text(catalog) => comment_class_oid(catalog),
                    Datum::Null => return Ok(Value::null(oid::OID_TEXT)),
                    _ => None,
                }
            } else {
                Some(rusty_catalog::PG_CLASS_RELATION.value())
            };
            let Some(classoid) = classoid else {
                return Ok(Value::null(oid::OID_TEXT));
            };
            Ok(match lookup_comment(state, classoid, oid, 0) {
                Some(v) => text(v),
                None => Value::null(oid::OID_TEXT),
            })
        }
        "col_description" => {
            expect_arg_count(name, args, 2)?;
            if matches!(args[0].datum, Datum::Null) || matches!(args[1].datum, Datum::Null) {
                return Ok(Value::null(oid::OID_TEXT));
            }
            let Some(oid) = arg_oid(&args[0]) else {
                return Err(DbError::new(
                    "42804",
                    "col_description expects oid argument",
                ));
            };
            let subobj = match &args[1].datum {
                Datum::Int4(v) => *v,
                Datum::Int2(v) => i32::from(*v),
                Datum::Int8(v) => i32::try_from(*v).unwrap_or(i32::MAX),
                _ => {
                    return Err(DbError::new(
                        "42804",
                        "col_description expects integer argument",
                    ));
                }
            };
            Ok(
                match lookup_comment(state, rusty_catalog::PG_CLASS_RELATION.value(), oid, subobj) {
                    Some(v) => text(v),
                    None => Value::null(oid::OID_TEXT),
                },
            )
        }
        "shobj_description" => {
            expect_arg_count(name, args, 2)?;
            if matches!(args[0].datum, Datum::Null) || matches!(args[1].datum, Datum::Null) {
                return Ok(Value::null(oid::OID_TEXT));
            }
            let Some(oid) = arg_oid(&args[0]) else {
                return Err(DbError::new(
                    "42804",
                    "shobj_description expects oid argument",
                ));
            };
            let classoid = match &args[1].datum {
                Datum::Text(catalog) => comment_class_oid(catalog),
                _ => None,
            };
            let Some(classoid) = classoid else {
                return Ok(Value::null(oid::OID_TEXT));
            };
            Ok(match lookup_comment(state, classoid, oid, 0) {
                Some(v) => text(v),
                None => Value::null(oid::OID_TEXT),
            })
        }
        "version" => {
            expect_arg_count(name, args, 0)?;
            Ok(text(crate::version::version_string()))
        }
        "current_database" => {
            expect_arg_count(name, args, 0)?;
            Ok(text(state.database.clone()))
        }
        "current_catalog" => {
            expect_arg_count(name, args, 0)?;
            Ok(text(state.database.clone()))
        }
        "current_user" | "user" => {
            expect_arg_count(name, args, 0)?;
            Ok(text(state.effective_user()))
        }
        "session_user" | "system_user" => {
            expect_arg_count(name, args, 0)?;
            Ok(text(state.session_user()))
        }
        "current_schema" => {
            expect_arg_count(name, args, 0)?;
            Ok(text("public".to_owned()))
        }
        "pg_backend_pid" => {
            expect_arg_count(name, args, 0)?;
            Ok(Value::from_datum(Datum::Int4(state.backend_pid)))
        }
        "pg_postmaster_start_time" => {
            expect_arg_count(name, args, 0)?;
            let started = state
                .stats()
                .map_or_else(std::time::SystemTime::now, |stats| stats.started());
            let micros = started
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_micros() as i128)
                - 946_684_800_i128 * 1_000_000;
            let micros = i64::try_from(micros).unwrap_or(0);
            Ok(Value::from_datum(Datum::TimestampTz(
                rusty_types::datetime::TimestampTz::from_micros(micros),
            )))
        }
        "pg_stat_reset" => {
            expect_arg_count(name, args, 0)?;
            if let Some(stats) = state.stats() {
                stats.reset();
            }
            Ok(Value {
                datum: Datum::Null,
                type_oid: oid::OID_VOID,
            })
        }
        "pg_stat_reset_single_table_counters" => {
            expect_arg_count(name, args, 1)?;
            if let Some(stats) = state.stats()
                && let Some(oid_value) = as_oid(&args[0].datum)
            {
                stats.reset_table(oid_value);
            }
            Ok(Value {
                datum: Datum::Null,
                type_oid: oid::OID_VOID,
            })
        }
        "current_setting" => {
            if args.is_empty() || args.len() > 2 {
                return Err(undefined_function(name));
            }
            let Datum::Text(parameter) = &args[0].datum else {
                return Err(DbError::new(
                    crate::error::sqlstate::UNDEFINED_FUNCTION,
                    "current_setting() requires a text parameter name",
                ));
            };
            match state.gucs.get(parameter) {
                Some(value) => Ok(text(value.to_owned())),
                None => {
                    let missing_ok = args
                        .get(1)
                        .is_some_and(|value| matches!(value.datum, Datum::Bool(true)));
                    if missing_ok {
                        Ok(Value::null(oid::OID_TEXT))
                    } else {
                        Err(DbError::unrecognized_parameter(parameter))
                    }
                }
            }
        }
        _ => {
            let datums: Vec<Datum> = args.iter().map(|arg| arg.datum.clone()).collect();
            match registry().call(name, &datums) {
                Ok(datum) => Ok(Value::from_datum(datum)),
                Err(FuncError::UndefinedFunction { .. }) => Err(undefined_function(name)),
                Err(error) => Err(function_error(error)),
            }
        }
    }
}

fn expect_arg_count(name: &str, args: &[Value], expected: usize) -> Result<(), DbError> {
    if args.len() == expected {
        Ok(())
    } else {
        Err(DbError::new(
            crate::error::sqlstate::UNDEFINED_FUNCTION,
            format!(
                "function {name}({}) does not exist",
                args.iter()
                    .map(|arg| arg.datum.type_name())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ))
    }
}

fn undefined_function(name: &str) -> DbError {
    DbError::new(
        crate::error::sqlstate::UNDEFINED_FUNCTION,
        format!("function {name}() does not exist"),
    )
}

/// Evaluates the parenthesized type modifiers of a cast or typed literal.
fn type_modifiers(state: &SessionState, modifiers: &[Expr]) -> Result<Vec<String>, DbError> {
    let mut evaluated = Vec::with_capacity(modifiers.len());
    for modifier in modifiers {
        evaluated.push(eval_expr(state, modifier)?.datum.to_string());
    }
    Ok(evaluated)
}

fn cast_value(value: Value, words: &[String], modifiers: &[String]) -> Result<Value, DbError> {
    let type_name = words.join(" ");
    let target = match cast_target_oid(words) {
        Some(target) => target,
        None => {
            let enum_oid = rusty_funcs::catalog_introspect()
                .and_then(|data| data.enum_oid_by_name(&type_name));
            match enum_oid {
                Some(oid) => oid,
                None => {
                    return Err(DbError::feature_not_supported(&format!(
                        "cast to type {type_name}"
                    )));
                }
            }
        }
    };
    let is_enum = rusty_funcs::catalog_introspect()
        .is_some_and(|data| data.enum_by_oid(target).is_some());

    if value.datum.is_null() {
        if is_enum {
            return Ok(Value {
                datum: Datum::Enum {
                    oid: target,
                    label: String::new(),
                },
                type_oid: target,
            });
        }
        return Ok(Value::null(target));
    }

    let datum = match target {
        oid::OID_TEXT => Datum::Text(value.datum.to_string()),
        oid::OID_VARCHAR | oid::OID_BPCHAR => {
            rusty_funcs::cast(&value.datum, target).map_err(function_error)?
        }
        oid::OID_INT4 => Datum::Int4(parse_i32(&value.datum)?),
        oid::OID_INT2 => Datum::Int2(i16::try_from(parse_i32(&value.datum)?).map_err(|_| {
            DbError::new(
                crate::error::sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
                "smallint out of range",
            )
        })?),
        oid::OID_INT8 => Datum::Int8(parse_i64(&value.datum)?),
        oid::OID_FLOAT4 => rusty_funcs::cast(&value.datum, oid::OID_FLOAT4)
            .map_err(function_error)?,
        oid::OID_FLOAT8 => rusty_funcs::cast(&value.datum, oid::OID_FLOAT8)
            .map_err(function_error)?,
        oid::OID_BOOL => Datum::Bool(parse_bool(&value.datum)?),
        oid::OID_OID => parse_oid(&value.datum)?,
        oid::OID_REGCLASS
        | oid::OID_REGTYPE
        | oid::OID_REGPROC
        | oid::OID_REGPROCEDURE
        | oid::OID_REGOPER
        | oid::OID_REGOPERATOR
        | oid::OID_REGCONFIG
        | oid::OID_REGDICTIONARY
        | oid::OID_REGNAMESPACE
        | oid::OID_REGROLE
        | oid::OID_REGCOLLATION => rusty_funcs::cast(&value.datum, target).map_err(function_error)?,
        oid::OID_NUMERIC => match as_numeric(&value.datum) {
            Some(numeric) => Datum::Numeric(numeric),
            None => match Numeric::parse(&value.datum.to_string()) {
                Ok(numeric) => Datum::Numeric(numeric),
                Err(_) => return Err(invalid_cast(&value.datum, "numeric")),
            },
        },
        oid::OID_DATE
        | oid::OID_TIME
        | oid::OID_TIMETZ
        | oid::OID_TIMESTAMP
        | oid::OID_TIMESTAMPTZ
        | oid::OID_INTERVAL
        | oid::OID_BIT
        | oid::OID_VARBIT
        | oid::OID_XID8
        | oid::OID_PG_LSN => rusty_funcs::cast(&value.datum, target).map_err(function_error)?,
        other => {
            if is_enum {
                rusty_funcs::cast(&value.datum, other).map_err(function_error)?
            } else {
                let source = value.datum.type_oid();
                let compatible = matches!(value.datum, Datum::Text(_))
                    || source == other
                    || matches!(
                        (source, other),
                        (oid::OID_JSON, oid::OID_JSONB) | (oid::OID_JSONB, oid::OID_JSON)
                    );
                if !compatible {
                    return Err(invalid_cast(&value.datum, rusty_funcs::type_name(other)));
                }
                let text = value.datum.to_string();
                match TypeIo::from_text(other, &text) {
                    Ok(datum) => datum,
                    Err(error) => {
                        return Err(DbError::new(error.sqlstate(), error.message().to_owned()));
                    }
                }
            }
        }
    };
    let datum = if modifiers.is_empty() || target == oid::OID_TEXT {
        datum
    } else {
        let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
        let typmod = TypeIo::typmod_in(target, &modifier_refs)
            .map_err(|error| DbError::new(error.sqlstate(), error.message().to_owned()))?;
        TypeIo::coerce_typmod(target, datum, Some(typmod))
            .map_err(|error| DbError::new(error.sqlstate(), error.message().to_owned()))?
    };
    Ok(Value {
        datum,
        type_oid: target,
    })
}

fn parse_oid(datum: &Datum) -> Result<Datum, DbError> {
    let parsed: i128 = match datum {
        Datum::Oid(value) => return Ok(Datum::Oid(*value)),
        Datum::Int2(value) => i128::from(*value),
        Datum::Int4(value) => i128::from(*value),
        Datum::Int8(value) => i128::from(*value),
        Datum::Text(text) => text
            .trim()
            .parse::<i128>()
            .map_err(|_| invalid_cast(datum, "oid"))?,
        _ => return Err(invalid_cast(datum, "oid")),
    };
    if !(0..=i128::from(u32::MAX)).contains(&parsed) {
        return Err(DbError::new(
            crate::error::sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
            "OID out of range",
        ));
    }
    Ok(Datum::Oid(parsed as u32))
}

/// Maps a SQL type name to its PostgreSQL OID for casts.
fn cast_target_oid(words: &[String]) -> Option<u32> {
    let first = words.first()?.to_ascii_lowercase();
    let joined = words.join(" ").to_ascii_lowercase();
    let target = match joined.as_str() {
        "character varying" => oid::OID_VARCHAR,
        "char" | "character" | "bpchar" => oid::OID_BPCHAR,
        "bit varying" => oid::OID_VARBIT,
        _ => match first.as_str() {
            "text" => oid::OID_TEXT,
            "varchar" => oid::OID_VARCHAR,
            "name" => oid::OID_NAME,
            "int" | "int4" | "integer" => oid::OID_INT4,
            "int2" | "smallint" => oid::OID_INT2,
            "int8" | "bigint" => oid::OID_INT8,
            "bool" | "boolean" => oid::OID_BOOL,
            "numeric" | "decimal" => oid::OID_NUMERIC,
            "float4" | "real" => oid::OID_FLOAT4,
            "float8" | "double" => oid::OID_FLOAT8,
            "oid" => oid::OID_OID,
            "xid8" => oid::OID_XID8,
            "pg_lsn" => oid::OID_PG_LSN,
            "regclass" => oid::OID_REGCLASS,
            "regtype" => oid::OID_REGTYPE,
            "regproc" => oid::OID_REGPROC,
            "regprocedure" => oid::OID_REGPROCEDURE,
            "regoper" => oid::OID_REGOPER,
            "regoperator" => oid::OID_REGOPERATOR,
            "regconfig" => oid::OID_REGCONFIG,
            "regdictionary" => oid::OID_REGDICTIONARY,
            "regnamespace" => oid::OID_REGNAMESPACE,
            "regrole" => oid::OID_REGROLE,
            "regcollation" => oid::OID_REGCOLLATION,
            "int4range" => oid::OID_INT4RANGE,
            "int8range" => oid::OID_INT8RANGE,
            "numrange" => oid::OID_NUMRANGE,
            "daterange" => oid::OID_DATERANGE,
            "tsrange" => oid::OID_TSRANGE,
            "tstzrange" => oid::OID_TSTZRANGE,
            "int4multirange" => oid::OID_INT4MULTIRANGE,
            "int8multirange" => oid::OID_INT8MULTIRANGE,
            "nummultirange" => oid::OID_NUMMULTIRANGE,
            "datemultirange" => oid::OID_DATEMULTIRANGE,
            "tsmultirange" => oid::OID_TSMULTIRANGE,
            "bytea" => oid::OID_BYTEA,
            "date" => oid::OID_DATE,
            "time" if joined.contains("time zone") => oid::OID_TIMETZ,
            "time" => oid::OID_TIME,
            "timetz" => oid::OID_TIMETZ,
            "timestamp" if joined.contains("time zone") => oid::OID_TIMESTAMPTZ,
            "timestamp" => oid::OID_TIMESTAMP,
            "timestamptz" => oid::OID_TIMESTAMPTZ,
            "interval" => oid::OID_INTERVAL,
            "json" => oid::OID_JSON,
            "jsonb" => oid::OID_JSONB,
            "jsonpath" => oid::OID_JSONPATH,
            "tsvector" => oid::OID_TSVECTOR,
            "tsquery" => oid::OID_TSQUERY,
            "uuid" => oid::OID_UUID,
            "inet" => oid::OID_INET,
            "cidr" => oid::OID_CIDR,
            "macaddr" => oid::OID_MACADDR,
            "macaddr8" => oid::OID_MACADDR8,
            "money" => oid::OID_MONEY,
            "xml" => oid::OID_XML,
            "bit" => oid::OID_BIT,
            "varbit" => oid::OID_VARBIT,
            _ => return None,
        },
    };
    Some(target)
}

fn parse_i32(datum: &Datum) -> Result<i32, DbError> {
    match datum {
        Datum::Int2(value) => Ok(i32::from(*value)),
        Datum::Int4(value) => Ok(*value),
        Datum::Int8(value) => i32::try_from(*value).map_err(|_| {
            DbError::new(
                crate::error::sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
                "integer out of range",
            )
        }),
        Datum::Text(value) => value.trim().parse::<i32>().map_err(|_| {
            DbError::new(
                "22P02",
                format!("invalid input syntax for type integer: \"{value}\""),
            )
        }),
        Datum::Numeric(value) => {
            let text = value.to_string();
            text.parse::<i32>()
                .map_err(|_| invalid_cast(datum, "integer"))
        }
        Datum::Bit(bits) | Datum::VarBit(bits) => {
            let value = bits.to_i64().ok_or_else(|| {
                DbError::new(
                    crate::error::sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
                    "integer out of range",
                )
            })?;
            i32::try_from(value).map_err(|_| {
                DbError::new(
                    crate::error::sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
                    "integer out of range",
                )
            })
        }
        _ => Err(invalid_cast(datum, "integer")),
    }
}

fn parse_i64(datum: &Datum) -> Result<i64, DbError> {
    match datum {
        Datum::Int2(value) => Ok(i64::from(*value)),
        Datum::Int4(value) => Ok(i64::from(*value)),
        Datum::Int8(value) => Ok(*value),
        Datum::Text(value) => value.trim().parse::<i64>().map_err(|_| {
            DbError::new(
                "22P02",
                format!("invalid input syntax for type bigint: \"{value}\""),
            )
        }),
        Datum::Numeric(value) => {
            let text = value.to_string();
            text.parse::<i64>()
                .map_err(|_| invalid_cast(datum, "bigint"))
        }
        Datum::Bit(bits) | Datum::VarBit(bits) => bits.to_i64().ok_or_else(|| {
            DbError::new(
                crate::error::sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
                "bigint out of range",
            )
        }),
        _ => Err(invalid_cast(datum, "bigint")),
    }
}

fn parse_bool(datum: &Datum) -> Result<bool, DbError> {
    match datum {
        Datum::Bool(value) => Ok(*value),
        Datum::Text(value) => match value.trim().to_ascii_lowercase().as_str() {
            "t" | "true" | "on" | "1" | "yes" | "y" => Ok(true),
            "f" | "false" | "off" | "0" | "no" | "n" => Ok(false),
            other => Err(DbError::new(
                "22P02",
                format!("invalid input syntax for type boolean: \"{other}\""),
            )),
        },
        Datum::Int4(value) => Ok(*value != 0),
        _ => Err(invalid_cast(datum, "boolean")),
    }
}

fn invalid_cast(datum: &Datum, target: &str) -> DbError {
    DbError::new(
        crate::error::sqlstate::CANNOT_COERCE,
        format!("cannot cast type {} to {target}", datum.type_name()),
    )
}

fn text(value: String) -> Value {
    Value::from_datum(Datum::Text(value))
}

fn operator_error(operator: &str, value: &Value) -> DbError {
    DbError::new(
        crate::error::sqlstate::UNDEFINED_FUNCTION,
        format!(
            "operator does not exist: {operator} {}",
            value.datum.type_name()
        ),
    )
}

fn operator_symbol(op: &BinaryOp) -> &str {
    match op {
        BinaryOp::Or => "OR",
        BinaryOp::And => "AND",
        BinaryOp::Eq => "=",
        BinaryOp::NotEq => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
        BinaryOp::Exp => "^",
        BinaryOp::Like => "~~",
        BinaryOp::NotLike => "!~~",
        BinaryOp::ILike => "~~*",
        BinaryOp::NotILike => "!~~*",
        BinaryOp::SimilarTo => "SIMILAR TO",
        BinaryOp::NotSimilarTo => "NOT SIMILAR TO",
        BinaryOp::Other(value) => value,
    }
}

fn expression_name(kind: &ExprKind) -> &'static str {
    match kind {
        ExprKind::Between { .. } => "BETWEEN",
        ExprKind::InList { .. } => "IN",
        ExprKind::InSubquery { .. } => "IN (subquery)",
        ExprKind::Like { .. } => "LIKE",
        ExprKind::Case(_) => "CASE",
        ExprKind::Subscript { .. } => "subscript",
        ExprKind::FieldAccess { .. } => "field access",
        ExprKind::Coalesce(_) => "COALESCE",
        ExprKind::NullIf { .. } => "NULLIF",
        ExprKind::Greatest(_) => "GREATEST",
        ExprKind::Least(_) => "LEAST",
        ExprKind::Array(_) => "ARRAY",
        ExprKind::ArraySubquery(_) => "ARRAY (subquery)",
        ExprKind::Row(_) => "ROW",
        ExprKind::Subquery(_) => "subquery",
        ExprKind::Exists(_) => "EXISTS",
        ExprKind::AnyAll(_) => "ANY/ALL",
        _ => "expression",
    }
}

fn numeric_overflow() -> DbError {
    DbError::new(
        crate::error::sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
        "numeric value out of range",
    )
}

fn division_by_zero() -> DbError {
    DbError::new(crate::error::sqlstate::DIVISION_BY_ZERO, "division by zero")
}

#[cfg(test)]
mod tests {
    use rusty_sql::parse_sql;

    use super::*;
    use crate::guc::GucMap;

    fn state() -> SessionState {
        SessionState::new(
            GucMap::with_defaults(),
            "tester".to_owned(),
            "testdb".to_owned(),
            42,
            7,
        )
    }

    fn eval(sql: &str) -> Result<Value, DbError> {
        let statements = parse_sql(sql).expect("query parses");
        let rusty_sql::ast::Statement::Select(select) = &statements[0] else {
            panic!("expected SELECT");
        };
        let rusty_sql::ast::SelectBody::Simple(simple) = &select.body else {
            panic!("expected simple select");
        };
        let rusty_sql::ast::SelectItemKind::Expr(expr) = &simple.targets[0].kind else {
            panic!("expected expression target");
        };
        eval_expr(&state(), expr)
    }

    #[test]
    fn integer_literals_and_arithmetic() {
        assert_eq!(eval("SELECT 1").unwrap().datum, Datum::Int4(1));
        assert_eq!(eval("SELECT 2 + 3").unwrap().datum, Datum::Int4(5));
        assert_eq!(eval("SELECT 7 / 2").unwrap().datum, Datum::Int4(3));
        assert_eq!(eval("SELECT 7 % 4").unwrap().datum, Datum::Int4(3));
        assert_eq!(eval("SELECT -5").unwrap().datum, Datum::Int4(-5));
        assert_eq!(
            eval("SELECT 2147483648").unwrap().datum,
            Datum::Int8(2_147_483_648)
        );
    }

    #[test]
    fn unary_minus_and_plus_float() {
        assert_eq!(
            eval("SELECT -1.5::float8").unwrap().datum,
            Datum::Float8(-1.5)
        );
        assert_eq!(
            eval("SELECT -1.5::float4").unwrap().datum,
            Datum::Float4(-1.5)
        );
        assert_eq!(
            eval("SELECT -(-1.5::float8)").unwrap().datum,
            Datum::Float8(1.5)
        );
        assert_eq!(
            eval("SELECT -abs(-2.5::float8)").unwrap().datum,
            Datum::Float8(-2.5)
        );
        assert_eq!(
            eval("SELECT +1.5::float8").unwrap().datum,
            Datum::Float8(1.5)
        );
        assert_eq!(
            eval("SELECT +1.5::float4").unwrap().datum,
            Datum::Float4(1.5)
        );
        assert_eq!(
            eval("SELECT - 'Infinity'::float8").unwrap().datum,
            Datum::Float8(f64::NEG_INFINITY)
        );
        assert_eq!(
            eval("SELECT - '-Infinity'::float8").unwrap().datum,
            Datum::Float8(f64::INFINITY)
        );
        let nan = eval("SELECT - 'NaN'::float8").unwrap().datum;
        match nan {
            Datum::Float8(v) => assert!(v.is_nan()),
            other => panic!("expected float8 NaN, got {other:?}"),
        }
        let neg_zero = eval("SELECT -0.0::float8").unwrap().datum;
        match neg_zero {
            Datum::Float8(v) => {
                assert_eq!(v, 0.0);
                assert!(v.is_sign_negative());
            }
            other => panic!("expected float8 -0.0, got {other:?}"),
        }
        let neg_zero_f4 = eval("SELECT -0.0::float4").unwrap().datum;
        match neg_zero_f4 {
            Datum::Float4(v) => {
                assert_eq!(v, 0.0);
                assert!(v.is_sign_negative());
            }
            other => panic!("expected float4 -0.0, got {other:?}"),
        }
        let err = eval("SELECT - 'abc'::text").unwrap_err();
        assert_eq!(err.code, "42883");
    }

    #[test]
    fn division_by_zero_is_an_error() {
        let error = eval("SELECT 1 / 0").unwrap_err();
        assert_eq!(error.code, "22012");
    }

    #[test]
    fn integer_overflow_is_an_error() {
        let error = eval("SELECT 2147483647 + 1").unwrap_err();
        assert_eq!(error.code, "22003");
    }

    #[test]
    fn string_literals_and_concatenation() {
        assert_eq!(
            eval("SELECT 'hello'").unwrap().datum,
            Datum::Text("hello".to_owned())
        );
        assert_eq!(
            eval("SELECT 'a' || 'b'").unwrap().datum,
            Datum::Text("ab".to_owned())
        );
    }

    #[test]
    fn comparisons_produce_booleans() {
        assert_eq!(eval("SELECT 1 = 1").unwrap().datum, Datum::Bool(true));
        assert_eq!(eval("SELECT 1 < 2").unwrap().datum, Datum::Bool(true));
        assert_eq!(eval("SELECT 'a' <> 'b'").unwrap().datum, Datum::Bool(true));
    }

    #[test]
    fn null_propagates() {
        assert!(eval("SELECT 1 + NULL").unwrap().datum.is_null());
        assert_eq!(
            eval("SELECT NULL IS NULL").unwrap().datum,
            Datum::Bool(true)
        );
    }

    #[test]
    fn session_functions() {
        assert_eq!(
            eval("SELECT current_database()").unwrap().datum,
            Datum::Text("testdb".to_owned())
        );
        assert_eq!(
            eval("SELECT current_user").unwrap().datum,
            Datum::Text("tester".to_owned())
        );
        let version = eval("SELECT version()").unwrap();
        let Datum::Text(version) = version.datum else {
            panic!("version() must return text");
        };
        assert!(version.starts_with("PostgreSQL "));
    }

    #[test]
    fn casts_work_for_common_types() {
        assert_eq!(eval("SELECT '42'::int").unwrap().datum, Datum::Int4(42));
        assert_eq!(
            eval("SELECT 42::text").unwrap().datum,
            Datum::Text("42".to_owned())
        );
        assert_eq!(
            eval("SELECT 't'::boolean").unwrap().datum,
            Datum::Bool(true)
        );
    }

    #[test]
    fn unknown_function_is_reported() {
        let error = eval("SELECT no_such_function()").unwrap_err();
        assert_eq!(error.code, "42883");
    }

    #[test]
    fn unknown_column_is_reported() {
        let error = eval("SELECT no_such_column").unwrap_err();
        assert_eq!(error.code, "42703");
    }

    #[test]
    fn numeric_literals_keep_their_scale() {
        let value = eval("SELECT 1.50").unwrap();
        assert_eq!(value.datum, Datum::Numeric(Numeric::parse("1.50").unwrap()));
        assert_eq!(value.datum.to_string(), "1.50");
    }

    #[test]
    fn numeric_arithmetic() {
        assert_eq!(eval("SELECT 1.5 + 2.25").unwrap().datum.to_string(), "3.75");
        assert_eq!(eval("SELECT 1.5 * 2").unwrap().datum.to_string(), "3.0");
    }
}
